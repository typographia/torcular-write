//! Full-rewrite optimization (PdfCraft `optimize` surface, `edit` feature).
//!
//! [`optimize`] parses the document, optionally prunes unreachable objects,
//! deduplicates identical streams, compresses unfiltered streams and writes a
//! full rewrite (optionally with object/xref streams).  Every transformation
//! is structural: page content, fonts, metadata values and the object graph's
//! reachable semantics are preserved.  Linearized input is rewritten as a
//! normal (non-linearized) file; generation of new linearized files remains a
//! separate feature.
//!
//! By default a rewrite is only used when it does not increase the file size;
//! otherwise the original bytes are returned unchanged and reported via
//! [`OptimizeReport::kept_original`].  This is the size/no-growth half of the
//! A13 optimize gate.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, ObjectId, Stream};
use torcular_syntax::{Document, PdfFile, SaveOptions};

use crate::protect::ProtectOptions;
use crate::WriteError;

/// Options for one [`optimize`] run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizeOptions {
    /// Remove objects unreachable from the trailer/root graph.
    pub garbage_collect: bool,
    /// Collapse identical indirect stream objects.
    pub deduplicate_streams: bool,
    /// Flate-compress unfiltered streams when it is profitable.
    pub compress_streams: bool,
    /// Write the rewrite with object streams and cross-reference streams.
    pub object_streams: bool,
    /// Emit a linearized (fast-web-view) layout (ISO 32000-1 Annex F) instead
    /// of the normal full rewrite.
    pub linearize: bool,
    /// Return the original bytes if the rewritten candidate is larger.
    pub keep_original_if_larger: bool,
    /// Re-encode embedded raster images as JPEG (off by default).
    pub compress_images: bool,
    /// JPEG quality (25..=95) used when `compress_images` is enabled.
    pub image_quality: u8,
    /// Longest-side pixel cap for recompressed images (`None` keeps size).
    pub max_image_dimension: Option<u32>,
    /// Drop page `/Thumb` thumbnail streams (default true).
    pub remove_thumbnails: bool,
    /// Drop image XObject `/Alternate` references (default true).
    pub remove_alternate_images: bool,
    /// Merge multi-fragment page `/Contents` arrays into one stream (default true).
    pub merge_content_streams: bool,
    /// Password or owner password for decrypting an encrypted input before
    /// optimizing.  Without it encrypted inputs are rejected.
    pub input_password: Option<String>,
    /// Re-encrypt the optimized output with these Standard AES-256 settings.
    /// When set, the output is always written (no keep-original fallback) and
    /// `linearize`/`object_streams` are not applied.
    pub protect: Option<ProtectOptions>,
}

impl Default for OptimizeOptions {
    fn default() -> Self {
        Self {
            garbage_collect: true,
            deduplicate_streams: true,
            compress_streams: true,
            object_streams: true,
            linearize: false,
            keep_original_if_larger: true,
            compress_images: false,
            image_quality: 75,
            max_image_dimension: None,
            remove_thumbnails: true,
            remove_alternate_images: true,
            merge_content_streams: true,
            input_password: None,
            protect: None,
        }
    }
}

/// Serialized size of one object in the optimized graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectSpace {
    pub object: u32,
    pub generation: u16,
    pub kind: String,
    pub bytes: usize,
}

/// What one optimization run did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeReport {
    pub input_bytes: usize,
    pub output_bytes: usize,
    /// True when the candidate was larger and the original bytes were kept.
    pub kept_original: bool,
    pub removed_objects: usize,
    pub deduplicated_objects: usize,
    pub compressed_streams: usize,
    /// The input carried linearization hints, which a full rewrite drops.
    pub linearized_input: bool,
    /// Whether the candidate used object/xref streams (false when kept
    /// original or linearized).
    pub object_streams: bool,
    /// Whether the output is a linearized layout.
    pub linearized_output: bool,
    /// Image streams re-encoded as smaller JPEGs when `compress_images` ran.
    pub images_recompressed: usize,
    /// Page `/Thumb` entries removed by the thumbnail-discard step.
    pub removed_thumbnails: usize,
    /// Image XObject `/Alternate` entries removed by the alternate-image step.
    pub removed_alternate_images: usize,
    /// Page content stream fragments folded into a single merged stream
    /// (`sum(fragments - 1)` over merged pages).
    pub merged_content_fragments: usize,
    /// The input carried encryption and was decrypted with `input_password`.
    pub input_encrypted: bool,
    /// The output was encrypted by `protect` (Standard AES-256).
    pub output_encrypted: bool,
    /// Per-object serialized space accounting for the output graph, largest
    /// first.  The size is the object's serialized token/stream byte count as
    /// written by the PDF writer (including stream data, excluding xref).
    pub object_spaces: Vec<ObjectSpace>,
}

/// Rewrites and compacts `file`, returning the chosen bytes and a report.
pub fn optimize(
    file: &PdfFile,
    options: &OptimizeOptions,
) -> Result<(Vec<u8>, OptimizeReport), WriteError> {
    let input_bytes = file.bytes.len();
    let linearized_input = torcular_syntax::linearization(&file.bytes).is_some();
    let input_encrypted = file
        .was_encrypted()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    if input_encrypted && options.input_password.is_none() {
        return Err(WriteError::EncryptedInput);
    }
    let mut document = match &options.input_password {
        Some(password) if input_encrypted => file
            .document_with_password(Some(password))
            .map_err(|error| WriteError::Parse(error.to_string()))?,
        _ => file
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?,
    };
    if document.is_encrypted() || document.get_encrypted().is_ok() {
        return if input_encrypted {
            Err(WriteError::Parse(
                "encrypted input could not be unlocked with the supplied password".to_string(),
            ))
        } else {
            Err(WriteError::EncryptedInput)
        };
    }
    let mut removed_thumbnails = 0;
    if options.remove_thumbnails {
        removed_thumbnails = remove_thumbnails(&mut document);
    }
    let mut removed_alternate_images = 0;
    if options.remove_alternate_images {
        removed_alternate_images = remove_alternate_images(&mut document);
    }
    let mut removed_objects = 0;
    if options.garbage_collect {
        removed_objects = document.prune_objects().len();
        recalculate_max_id(&mut document);
    }
    let mut deduplicated_objects = 0;
    if options.deduplicate_streams {
        deduplicated_objects = deduplicate_streams(&mut document);
        if deduplicated_objects > 0 {
            recalculate_max_id(&mut document);
        }
    }
    let merged_content_fragments = if options.merge_content_streams {
        merge_page_content_streams(&mut document)
    } else {
        0
    };
    if merged_content_fragments > 0 && options.garbage_collect {
        removed_objects += document.prune_objects().len();
        recalculate_max_id(&mut document);
    }
    let compressed_streams = if options.compress_streams {
        compress_unfiltered_streams(&mut document)
    } else {
        0
    };
    let images_recompressed = if options.compress_images {
        crate::optimize_images::recompress_images(
            &mut document,
            options.image_quality,
            options.max_image_dimension,
        )
    } else {
        0
    };

    let mut linearized_output = false;
    let mut kept_original = false;
    let mut output_encrypted = false;
    let output = if let Some(protect_options) = &options.protect {
        let candidate_object_spaces = object_spaces(&document);
        let (bytes, _protect_report) =
            crate::protect::protect_document(document, input_bytes, protect_options)
                .map_err(|error| WriteError::Edit(format!("protect failed: {error}")))?;
        output_encrypted = true;
        let report = OptimizeReport {
            input_bytes,
            output_bytes: bytes.len(),
            kept_original: false,
            removed_objects,
            deduplicated_objects,
            compressed_streams,
            linearized_input,
            object_streams: false,
            linearized_output: false,
            images_recompressed,
            removed_thumbnails,
            removed_alternate_images,
            merged_content_fragments,
            input_encrypted,
            output_encrypted,
            object_spaces: candidate_object_spaces,
        };
        return Ok((bytes, report));
    } else if options.linearize {
        linearized_output = true;
        crate::linearize::linearize_document(&mut document, &file.bytes)?
    } else {
        let mut candidate = Vec::new();
        let save_options = SaveOptions {
            use_object_streams: options.object_streams,
            use_xref_streams: options.object_streams,
            ..SaveOptions::default()
        };
        document
            .save_with_options(&mut candidate, save_options)
            .map_err(|error| WriteError::Serialize(error.to_string()))?;
        candidate
    };

    let output = if options.keep_original_if_larger && output.len() > input_bytes {
        kept_original = true;
        linearized_output = false;
        file.bytes.clone()
    } else {
        output
    };
    let object_spaces = if kept_original {
        match file.document() {
            Ok(original) => object_spaces(&original),
            Err(error) => return Err(WriteError::Parse(error.to_string())),
        }
    } else {
        object_spaces(&document)
    };
    let report = OptimizeReport {
        input_bytes,
        output_bytes: output.len(),
        kept_original,
        removed_objects,
        deduplicated_objects,
        compressed_streams,
        linearized_input,
        object_streams: options.object_streams && !kept_original && !linearized_output,
        linearized_output,
        images_recompressed,
        removed_thumbnails,
        removed_alternate_images,
        merged_content_fragments,
        input_encrypted,
        output_encrypted,
        object_spaces,
    };
    Ok((output, report))
}

fn count_object_references(object: &Object, counts: &mut HashMap<ObjectId, usize>) {
    match object {
        Object::Reference(id) => {
            *counts.entry(*id).or_default() += 1;
        }
        Object::Array(items) => {
            for item in items {
                count_object_references(item, counts);
            }
        }
        Object::Dictionary(dict) => {
            for (_, value) in dict.iter() {
                count_object_references(value, counts);
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter() {
                count_object_references(value, counts);
            }
        }
        _ => {}
    }
}

fn merge_page_content_streams(document: &mut Document) -> usize {
    let mut ref_counts: HashMap<ObjectId, usize> = HashMap::new();
    for value in document.objects.values() {
        count_object_references(value, &mut ref_counts);
    }
    for (_, value) in document.trailer.iter() {
        count_object_references(value, &mut ref_counts);
    }
    let pages: Vec<ObjectId> = document.get_pages().into_values().collect();
    let mut merged_fragments = 0usize;
    for page_id in pages {
        let Some(contents) = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Contents").ok().cloned())
        else {
            continue;
        };
        let (array_owner, parts) = match contents {
            Object::Array(parts) => (None, parts),
            Object::Reference(id) => {
                if ref_counts.get(&id).copied().unwrap_or(0) != 1 {
                    continue;
                }
                match document.get_object(id) {
                    Ok(Object::Array(parts)) => (Some(id), parts.clone()),
                    _ => continue,
                }
            }
            _ => continue,
        };
        if parts.len() < 2 {
            continue;
        }
        let mut fragment_ids = Vec::with_capacity(parts.len());
        let mut ok = true;
        for part in &parts {
            let Ok(id) = part.as_reference() else {
                ok = false;
                break;
            };
            if ref_counts.get(&id).copied().unwrap_or(0) != 1 {
                ok = false;
                break;
            }
            if !matches!(document.get_object(id), Ok(Object::Stream(_))) {
                ok = false;
                break;
            }
            fragment_ids.push(id);
        }
        if !ok {
            continue;
        }
        let mut merged = Vec::new();
        for &id in &fragment_ids {
            let Ok(Object::Stream(stream)) = document.get_object(id) else {
                ok = false;
                break;
            };
            let Ok(bytes) = stream.decompressed_content() else {
                ok = false;
                break;
            };
            if !merged.is_empty() {
                merged.push(b'\n');
            }
            merged.extend_from_slice(&bytes);
        }
        if !ok {
            continue;
        }
        let merged_id = document.add_object(Stream::new(dictionary! {}, merged));
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            page.set("Contents", Object::Reference(merged_id));
        } else {
            continue;
        }
        if let Some(owner) = array_owner {
            if let Ok(object) = document.get_object_mut(owner) {
                if let Object::Array(items) = object {
                    items.clear();
                }
            }
        }
        merged_fragments += fragment_ids.len() - 1;
    }
    merged_fragments
}

fn remove_thumbnails(document: &mut Document) -> usize {
    let mut removed = 0;
    let pages: Vec<ObjectId> = document.get_pages().into_values().collect();
    for page_id in pages {
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            if page.remove(b"Thumb").is_some() {
                removed += 1;
            }
        }
    }
    removed
}

fn remove_alternate_images(document: &mut Document) -> usize {
    let mut removed = 0;
    let ids: Vec<ObjectId> = document.objects.keys().copied().collect();
    for id in ids {
        let Ok(object) = document.get_object_mut(id) else {
            continue;
        };
        let Object::Stream(stream) = object else {
            continue;
        };
        let is_image = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|value| value.as_name().ok())
            == Some(b"Image".as_slice());
        if is_image && stream.dict.remove(b"Alternate").is_some() {
            removed += 1;
        }
    }
    removed
}

fn object_kind(object: &Object) -> String {
    match object {
        Object::Stream(stream) => {
            let subtype = stream
                .dict
                .get(b"Subtype")
                .ok()
                .and_then(|value| value.as_name().ok());
            let kind = stream
                .dict
                .get(b"Type")
                .ok()
                .and_then(|value| value.as_name().ok());
            let label = match (kind, subtype) {
                (_, Some(b"Image")) => "image",
                (_, Some(b"Form")) => "form",
                (Some(b"ObjStm"), _) => "objectStream",
                (Some(b"XRef"), _) => "xrefStream",
                (Some(b"Metadata"), _) => "metadata",
                (Some(b"XObject"), _) => "xobject",
                (Some(b"Font"), _) | (Some(b"FontDescriptor"), _) => "font",
                (Some(b"XFA"), _) => "xfa",
                _ => "stream",
            };
            label.to_string()
        }
        Object::Dictionary(dict) => {
            let kind = dict
                .get(b"Type")
                .ok()
                .and_then(|value| value.as_name().ok());
            let label = match kind {
                Some(b"Page") => "page",
                Some(b"Pages") => "pages",
                Some(b"Catalog") => "catalog",
                Some(b"Annot") => "annotation",
                Some(b"Font") | Some(b"FontDescriptor") => "font",
                Some(b"XObject") => "xobject",
                Some(b"Outlines") => "outline",
                _ => "dictionary",
            };
            label.to_string()
        }
        Object::Array(_) => "array".to_string(),
        _ => "value".to_string(),
    }
}

fn object_spaces(document: &Document) -> Vec<ObjectSpace> {
    let mut spaces: Vec<ObjectSpace> = Vec::with_capacity(document.objects.len());
    for (&(object, generation), value) in &document.objects {
        let mut buf = Vec::new();
        if torcular_syntax::lopdf::Writer::write_object(&mut buf, value).is_err() {
            continue;
        }
        spaces.push(ObjectSpace {
            object,
            generation,
            kind: object_kind(value),
            bytes: buf.len(),
        });
    }
    spaces.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.object.cmp(&b.object))
            .then_with(|| a.generation.cmp(&b.generation))
    });
    spaces
}

fn recalculate_max_id(document: &mut Document) {
    document.max_id = document
        .objects
        .keys()
        .map(|id| id.0)
        .max()
        .unwrap_or(0);
}

fn deduplicate_streams(document: &mut Document) -> usize {
    let protected = trailer_references(document);
    let mut buckets: HashMap<u64, Vec<ObjectId>> = HashMap::new();
    let mut replacements: HashMap<ObjectId, ObjectId> = HashMap::new();
    for (id, object) in &document.objects {
        let Object::Stream(stream) = object else {
            continue;
        };
        if protected.contains(id) || is_generated_stream(&stream.dict) {
            continue;
        }
        let fingerprint = hash_stream(stream);
        let mut duplicate_of = None;
        if let Some(candidates) = buckets.get(&fingerprint) {
            for candidate in candidates {
                if document
                    .objects
                    .get(candidate)
                    .and_then(|object| object.as_stream().ok())
                    .is_some_and(|existing| stream_equal(existing, stream))
                {
                    duplicate_of = Some(*candidate);
                    break;
                }
            }
        }
        if let Some(canonical) = duplicate_of {
            replacements.insert(*id, canonical);
        } else {
            buckets.entry(fingerprint).or_default().push(*id);
        }
    }
    if replacements.is_empty() {
        return 0;
    }
    document.traverse_objects(|object| {
        if let Object::Reference(id) = object {
            if let Some(canonical) = replacements.get(id) {
                *id = *canonical;
            }
        }
    });
    let count = replacements.len();
    for id in replacements.keys() {
        document.objects.remove(id);
    }
    count
}

fn trailer_references(document: &Document) -> BTreeSet<ObjectId> {
    let mut references = BTreeSet::new();
    for key in [b"Root".as_slice(), b"Info", b"Encrypt"] {
        if let Ok(Object::Reference(id)) = document.trailer.get(key) {
            references.insert(*id);
        }
    }
    references
}

fn is_generated_stream(dictionary: &Dictionary) -> bool {
    dictionary
        .get(b"Type")
        .ok()
        .and_then(|object| object.as_name().ok())
        .is_some_and(|name| name == b"XRef" || name == b"ObjStm" || name == b"Linearized")
}

fn stream_equal(left: &Stream, right: &Stream) -> bool {
    left.dict == right.dict
        && left.content == right.content
        && left.allows_compression == right.allows_compression
}

fn compress_unfiltered_streams(document: &mut Document) -> usize {
    let mut count = 0;
    for object in document.objects.values_mut() {
        let Object::Stream(stream) = object else {
            continue;
        };
        if !stream.allows_compression
            || stream.content.is_empty()
            || stream.dict.has(b"Filter")
            || is_generated_stream(&stream.dict)
        {
            continue;
        }
        if stream.compress().is_ok() && stream.dict.has(b"Filter") {
            count += 1;
        }
    }
    count
}

fn hash_stream(stream: &Stream) -> u64 {
    let mut hash = Fnv64(0xcbf2_9ce4_8422_2325);
    hash_dictionary(&mut hash, &stream.dict);
    hash.bytes(&stream.content);
    hash.byte(u8::from(stream.allows_compression));
    hash.0
}

fn hash_dictionary(hash: &mut Fnv64, dictionary: &Dictionary) {
    let mut entries: Vec<(&[u8], &Object)> = dictionary
        .iter()
        .map(|(key, value)| (key.as_slice(), value))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    hash.usize(entries.len());
    for (key, value) in entries {
        hash.bytes(key);
        hash_object(hash, value);
    }
}

fn hash_object(hash: &mut Fnv64, object: &Object) {
    match object {
        Object::Null => hash.byte(0),
        Object::Boolean(value) => {
            hash.byte(1);
            hash.byte(u8::from(*value));
        }
        Object::Integer(value) => {
            hash.byte(2);
            hash.bytes(&value.to_le_bytes());
        }
        Object::Real(value) => {
            hash.byte(3);
            hash.bytes(&value.to_bits().to_le_bytes());
        }
        Object::Name(name) => {
            hash.byte(4);
            hash.bytes(name.as_slice());
        }
        Object::String(value, format) => {
            hash.byte(5);
            hash.byte(match format {
                torcular_syntax::lopdf::StringFormat::Literal => 0,
                torcular_syntax::lopdf::StringFormat::Hexadecimal => 1,
            });
            hash.bytes(value.as_slice());
        }
        Object::Array(values) => {
            hash.byte(6);
            hash.usize(values.len());
            for value in values {
                hash_object(hash, value);
            }
        }
        Object::Dictionary(dictionary) => {
            hash.byte(7);
            hash_dictionary(hash, dictionary);
        }
        Object::Stream(stream) => {
            hash.byte(8);
            hash_dictionary(hash, &stream.dict);
            hash.bytes(&stream.content);
            hash.byte(u8::from(stream.allows_compression));
        }
        Object::Reference((id, generation)) => {
            hash.byte(9);
            hash.bytes(&id.to_le_bytes());
            hash.bytes(&generation.to_le_bytes());
        }
    }
}

struct Fnv64(u64);

impl Fnv64 {
    fn byte(&mut self, byte: u8) {
        self.0 ^= u64::from(byte);
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.byte(*byte);
        }
    }

    fn usize(&mut self, value: usize) {
        self.bytes(&(value as u64).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn fixture() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let text = b"BT 12 Tf 72 720 Td (Hello) Tj ET ".repeat(200);
        let content_id = document.add_object(Stream::new(dictionary! {}, text.clone()));
        let duplicate_content_id = document.add_object(Stream::new(dictionary! {}, text));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Array(vec![
                Object::Reference(content_id),
                Object::Reference(duplicate_content_id),
            ]),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        for index in 0..4 {
            let payload = format!("unreachable payload {index} ").repeat(100).into_bytes();
            document.add_object(Stream::new(dictionary! {}, payload));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        bytes
    }

    #[test]
    fn default_optimization_compacts_and_preserves_content() {
        let original = fixture();
        let file = PdfFile::from_bytes(original.clone());
        let (output, report) = optimize(&file, &OptimizeOptions::default()).expect("optimize");
        assert!(!report.kept_original, "{report:?}");
        assert!(report.output_bytes < report.input_bytes, "{report:?}");
        assert_eq!(report.output_bytes, output.len());
        assert!(report.removed_objects >= 4, "{report:?}");
        assert_eq!(report.deduplicated_objects, 1, "{report:?}");
        assert!(report.compressed_streams >= 1, "{report:?}");
        assert!(report.object_streams);
        let parsed = PdfFile::from_bytes(output).document().expect("output parses");
        assert_eq!(parsed.get_pages().len(), 1);
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let content = parsed.get_page_content(page_id);
        assert!(content.starts_with(b"BT 12 Tf 72 720 Td (Hello) Tj ET"));
        assert!(content.len() >= 33 * 200 * 2);
        assert!(content.windows(7).any(|window| window == b"(Hello)"));
        let input_objects = file.document().unwrap().objects.len();
        let output_objects = parsed.objects.len();
        assert!(
            output_objects < input_objects,
            "objects were not compacted: input={input_objects} output={output_objects} {report:?}"
        );
    }

    #[test]
    fn optimization_never_grows_output_when_requested() {
        let original = fixture();
        let file = PdfFile::from_bytes(original.clone());
        let options = OptimizeOptions {
            garbage_collect: false,
            deduplicate_streams: false,
            compress_streams: false,
            object_streams: true,
            linearize: false,
            keep_original_if_larger: true,
            compress_images: false,
            image_quality: 75,
            max_image_dimension: None,
            remove_thumbnails: true,
            remove_alternate_images: true,
            merge_content_streams: false,
            input_password: None,
            protect: None,
        };
        let (output, report) = optimize(&file, &options).expect("optimize");
        assert!(output.len() <= original.len(), "{report:?}");
        assert_eq!(report.output_bytes, output.len());
        if report.kept_original {
            assert_eq!(output, original);
            assert!(!report.object_streams);
        }
    }

    #[test]
    fn disabled_steps_leave_the_candidate_clean() {
        let original = fixture();
        let file = PdfFile::from_bytes(original.clone());
        let options = OptimizeOptions {
            garbage_collect: false,
            deduplicate_streams: false,
            compress_streams: false,
            object_streams: false,
            linearize: false,
            keep_original_if_larger: false,
            compress_images: false,
            image_quality: 75,
            max_image_dimension: None,
            remove_thumbnails: true,
            remove_alternate_images: true,
            merge_content_streams: false,
            input_password: None,
            protect: None,
        };
        let (output, report) = optimize(&file, &options).expect("optimize");
        assert_eq!(report.removed_objects, 0);
        assert_eq!(report.deduplicated_objects, 0);
        assert_eq!(report.compressed_streams, 0);
        assert!(!report.kept_original);
        assert_eq!(report.output_bytes, output.len());
        assert!(PdfFile::from_bytes(output).document().is_ok());
    }

    #[test]
    fn default_options_are_the_safe_optimizer() {
        let options = OptimizeOptions::default();
        assert!(options.garbage_collect);
        assert!(options.deduplicate_streams);
        assert!(options.compress_streams);
        assert!(options.object_streams);
        assert!(!options.linearize);
        assert!(options.keep_original_if_larger);
        assert!(!options.compress_images);
        assert_eq!(options.image_quality, 75);
        assert_eq!(options.max_image_dimension, None);
        assert!(options.remove_thumbnails);
        assert!(options.remove_alternate_images);
        assert!(options.merge_content_streams);
        assert!(options.input_password.is_none());
        assert!(options.protect.is_none());
    }

    fn image_fixture() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let width = 200u32;
        let height = 120u32;
        let mut raw = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                raw.push((x * 255 / width) as u8);
                raw.push((y * 255 / height) as u8);
                raw.push(((x + y) % 256) as u8);
            }
        }
        let mut image = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "ColorSpace" => Object::Name(b"DeviceRGB".to_vec().into()),
                "BitsPerComponent" => 8,
            },
            raw,
        );
        image.compress().expect("compress image");
        let image_id = document.add_object(image);
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 200 0 0 120 72 600 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
            "Contents" => Object::Reference(content_id),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("serialise fixture");
        bytes
    }

    #[test]
    fn image_compression_reencodes_and_downsamples_when_enabled() {
        let original = image_fixture();
        let file = PdfFile::from_bytes(original);
        let options = OptimizeOptions {
            compress_images: true,
            image_quality: 70,
            max_image_dimension: Some(100),
            ..OptimizeOptions::default()
        };
        let (output, report) = optimize(&file, &options).expect("optimize images");
        assert_eq!(report.images_recompressed, 1, "{report:?}");
        let parsed = PdfFile::from_bytes(output).document().expect("parses");
        let image = parsed
            .objects
            .values()
            .find_map(|object| object.as_stream().ok())
            .filter(|stream| stream.dict.has(b"Subtype"))
            .expect("image stream");
        assert_eq!(
            image.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"DCTDecode"
        );
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 100);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 60);
        assert!(image::load_from_memory(&image.content).is_ok());
    }

    #[test]
    fn image_compression_stays_off_by_default() {
        let original = image_fixture();
        let file = PdfFile::from_bytes(original);
        let (_, report) = optimize(&file, &OptimizeOptions::default()).expect("optimize");
        assert_eq!(report.images_recompressed, 0);
    }

    #[test]
    fn linearize_option_emits_a_linearized_document() {
        let original = fixture();
        let file = PdfFile::from_bytes(original.clone());
        let options = OptimizeOptions {
            linearize: true,
            keep_original_if_larger: false,
            ..OptimizeOptions::default()
        };
        let (output, report) = optimize(&file, &options).expect("optimize linearized");
        assert!(report.linearized_output, "{report:?}");
        assert!(!report.kept_original);
        assert!(!report.object_streams);
        assert_eq!(report.output_bytes, output.len());
        let linearization =
            torcular_syntax::linearization(&output).expect("linearization hints");
        assert_eq!(linearization.page_count, 1);
        assert_eq!(linearization.file_length, output.len() as u64);
        assert!(!linearization.needed_ranges().is_empty());
        let parsed = PdfFile::from_bytes(output).document().expect("parsed");
        assert_eq!(parsed.get_pages().len(), 1);
        let page_id = *parsed.get_pages().get(&1).unwrap();
        assert!(parsed.get_page_content(page_id).starts_with(b"BT 12 Tf"));
    }
    fn thumbnail_and_alternate_fixture() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let thumb_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 8,
                "Height" => 8,
                "ColorSpace" => Object::Name(b"DeviceGray".to_vec().into()),
                "BitsPerComponent" => 8,
            },
            vec![0x55; 64],
        ));
        let alternate_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "ColorSpace" => Object::Name(b"DeviceGray".to_vec().into()),
                "BitsPerComponent" => 8,
            },
            vec![0xAA; 16],
        ));
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "ColorSpace" => Object::Name(b"DeviceGray".to_vec().into()),
                "BitsPerComponent" => 8,
                "Alternate" => Object::Reference(alternate_id),
            },
            vec![0x11; 16],
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 8 0 0 8 10 10 cm /Im1 Do Q".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! {
                    "Im1" => Object::Reference(image_id),
                    "ThumbIm" => Object::Reference(thumb_id),
                },
            },
            "Contents" => Object::Reference(content_id),
            "Thumb" => Object::Reference(thumb_id),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        bytes
    }

    #[test]
    fn thumbnails_and_alternate_images_are_dropped_by_default() {
        let file = PdfFile::from_bytes(thumbnail_and_alternate_fixture());
        let (output, report) = optimize(&file, &OptimizeOptions::default()).expect("optimize");
        assert_eq!(report.removed_thumbnails, 1, "{report:?}");
        assert_eq!(report.removed_alternate_images, 1, "{report:?}");
        let parsed = PdfFile::from_bytes(output).document().expect("output parses");
        let page = parsed.get_dictionary(*parsed.get_pages().get(&1).unwrap()).unwrap();
        assert!(page.get(b"Thumb").is_err(), "thumbnail reference survived");
        let image = parsed
            .objects
            .values()
            .filter_map(|object| object.as_stream().ok())
            .find(|stream| {
                stream
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|value| value.as_name().ok())
                    == Some(b"Image".as_slice())
                    && stream
                        .dict
                        .get(b"Width")
                        .ok()
                        .and_then(|value| value.as_i64().ok())
                        == Some(4)
            })
            .expect("image kept");
        assert!(image.dict.get(b"Alternate").is_err(), "alternate survived");
        assert!(!report.object_spaces.is_empty());
        assert!(report.object_spaces.windows(2).all(|pair| pair[0].bytes >= pair[1].bytes));
        assert!(report.object_spaces.iter().any(|entry| entry.kind == "image"));
    }

    #[test]
    fn thumbnail_and_alternate_discard_can_be_disabled() {
        let file = PdfFile::from_bytes(thumbnail_and_alternate_fixture());
        let options = OptimizeOptions {
            remove_thumbnails: false,
            remove_alternate_images: false,
            ..OptimizeOptions::default()
        };
        let (output, report) = optimize(&file, &options).expect("optimize");
        assert_eq!(report.removed_thumbnails, 0, "{report:?}");
        assert_eq!(report.removed_alternate_images, 0, "{report:?}");
        let parsed = PdfFile::from_bytes(output).document().expect("output parses");
        let page = parsed.get_dictionary(*parsed.get_pages().get(&1).unwrap()).unwrap();
        assert!(page.get(b"Thumb").is_ok());
        assert!(parsed.objects.values().filter_map(|o| o.as_stream().ok()).any(|s| s.dict.get(b"Alternate").is_ok()));
    }
    #[test]
    fn page_content_fragments_are_merged_into_one_stream() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let f1 = document.add_object(Stream::new(dictionary! {}, b"BT 12 Tf".to_vec()));
        let f2 = document.add_object(Stream::new(dictionary! {}, b"72 720 Td (Hello) Tj ET".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Array(vec![Object::Reference(f1), Object::Reference(f2)]),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let file = PdfFile::from_bytes(bytes);
        let (output, report) = optimize(&file, &OptimizeOptions::default()).expect("optimize");
        assert_eq!(report.merged_content_fragments, 1, "{report:?}");
        let parsed = PdfFile::from_bytes(output).document().expect("parses");
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let contents = parsed.get_dictionary(page_id).unwrap().get(b"Contents").unwrap().as_reference().expect("merged stream reference");
        let stream = parsed.get_object(contents).unwrap().as_stream().unwrap();
        let text = stream.decompressed_content().unwrap();
        assert!(text.starts_with(b"BT 12 Tf"), "{text:?}");
        assert!(text.windows(13).any(|window| window == b"(Hello) Tj ET"));
        assert!(parsed.objects.get(&f1).is_none());
        assert!(parsed.objects.get(&f2).is_none());
    }

    #[test]
    fn content_fragment_merge_can_be_disabled() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let f1 = document.add_object(Stream::new(dictionary! {}, b"BT 12 Tf".to_vec()));
        let f2 = document.add_object(Stream::new(dictionary! {}, b"72 720 Td (Hello) Tj ET".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Array(vec![Object::Reference(f1), Object::Reference(f2)]),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let file = PdfFile::from_bytes(bytes);
        let options = OptimizeOptions {
            merge_content_streams: false,
            ..OptimizeOptions::default()
        };
        let (_output, report) = optimize(&file, &options).expect("optimize");
        assert_eq!(report.merged_content_fragments, 0, "{report:?}");
    }
    #[test]
    fn optimize_reencrypts_protected_input_with_new_password() {
        let original = image_fixture();
        let file = PdfFile::from_bytes(original);
        let (protected, _) = crate::protect::protect(
            &file,
            &ProtectOptions {
                user_password: "old-secret".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect("protect fixture");
        let protected_file = PdfFile::from_bytes(protected);
        assert!(protected_file
            .document()
            .expect("structure")
            .get_encrypted()
            .is_ok());
        let options = OptimizeOptions {
            input_password: Some("old-secret".to_string()),
            protect: Some(ProtectOptions {
                user_password: "new-secret".to_string(),
                ..ProtectOptions::default()
            }),
            ..OptimizeOptions::default()
        };
        let (output, report) = optimize(&protected_file, &options).expect("reoptimize");
        assert!(report.input_encrypted, "{report:?}");
        assert!(report.output_encrypted, "{report:?}");
        assert!(!report.kept_original, "{report:?}");
        assert!(output.len() < protected_file.bytes.len(), "{report:?}");
        let out_file = PdfFile::from_bytes(output);
        let locked = out_file.document().expect("outer parser");
        assert!(locked.get_encrypted().is_ok(), "output is not encrypted");
        assert!(out_file.document_with_password(Some("old-secret")).is_err());
        let opened = out_file
            .document_with_password(Some("new-secret"))
            .expect("new password");
        assert_eq!(opened.get_pages().len(), 1);
        assert!(opened
            .get_page_content(*opened.get_pages().get(&1).unwrap())
            .windows(4)
            .any(|window| window == b"Im1 "));
    }

    #[test]
    fn encrypted_input_without_password_is_still_rejected() {
        let original = image_fixture();
        let file = PdfFile::from_bytes(original);
        let (protected, _) = crate::protect::protect(
            &file,
            &ProtectOptions {
                user_password: "secret".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect("protect fixture");
        let protected_file = PdfFile::from_bytes(protected);
        let error = optimize(&protected_file, &OptimizeOptions::default())
            .expect_err("encrypted input must be rejected");
        assert!(matches!(error, WriteError::EncryptedInput), "{error:?}");
    }

    #[test]
    fn plaintext_input_can_be_protected_by_optimize() {
        let file = PdfFile::from_bytes(image_fixture());
        let options = OptimizeOptions {
            protect: Some(ProtectOptions {
                user_password: "guard".to_string(),
                ..ProtectOptions::default()
            }),
            ..OptimizeOptions::default()
        };
        let (output, report) = optimize(&file, &options).expect("protect");
        assert!(report.output_encrypted, "{report:?}");
        assert!(!report.input_encrypted, "{report:?}");
        let out_file = PdfFile::from_bytes(output);
        assert!(out_file.document().unwrap().get_encrypted().is_ok());
        assert!(out_file.document_with_password(Some("guard")).is_ok());
    }
}

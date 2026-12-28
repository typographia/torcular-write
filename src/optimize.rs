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
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId, Stream};
use torcular_syntax::{Document, PdfFile, SaveOptions};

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
        }
    }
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
}

/// Rewrites and compacts `file`, returning the chosen bytes and a report.
pub fn optimize(
    file: &PdfFile,
    options: &OptimizeOptions,
) -> Result<(Vec<u8>, OptimizeReport), WriteError> {
    let input_bytes = file.bytes.len();
    let linearized_input = torcular_syntax::linearization(&file.bytes).is_some();
    let mut document = file
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    if document.was_encrypted() || document.is_encrypted() || document.get_encrypted().is_ok() {
        return Err(WriteError::EncryptedInput);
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
    let mut candidate = if options.linearize {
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

    let mut kept_original = false;
    let output = if options.keep_original_if_larger && candidate.len() > input_bytes {
        kept_original = true;
        linearized_output = false;
        file.bytes.clone()
    } else {
        std::mem::take(&mut candidate)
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
    };
    Ok((output, report))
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
}

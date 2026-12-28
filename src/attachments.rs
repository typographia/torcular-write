//! Embedded files (`/Names /EmbeddedFiles`, ISO 32000-1 §7.11.4).
//!
//! This module only edits the object graph; persistence goes through the
//! shared save path (`EditTransaction`, see `edit.rs`).  Each
//! attachment is a `/Filespec` dictionary whose `/EF /F` points at a Flate
//! `/EmbeddedFile` stream.  The catalog `/Names /EmbeddedFiles` name tree is
//! rebuilt as one sorted `/Names` array (leaves under `/Kids` once the entry
//! count exceeds 64), sorted by the raw bytes of the key string as the spec
//! requires.  Name collisions are resolved by replacement: an entry whose
//! `/F` (or display name) matches the new attachment is dropped first, so no
//! duplicate key is created.
//!
//! `/AF` associated files and encrypted documents are out of scope: this
//! module never produces `/AF`, and callers must save through the usual path
//! that refuses encrypted input.

use std::io::Write;

use torcular_content::metadata::decode_pdf_string;
use torcular_syntax::lopdf::{Dictionary, ObjectId, PdfString, Stream, StringFormat};
use torcular_syntax::{Document, Object};

use crate::edit::{Edit, EditTransaction};
use crate::metadata::text_object;
use crate::WriteError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    pub created: Option<String>,
    pub modified: Option<String>,
    /// PDF 2.0 `/AFRelationship` (`Source`, `Data`, `Alternative`,
    /// `Supplement`, `EncryptedPayload`, `FormData`, `Schema`, `Unspecified`).
    pub af_relationship: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentSummary {
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<u64>,
    pub created: Option<String>,
    pub modified: Option<String>,
}

/// Result of a batch attachment edit.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentEditReport {
    pub added: usize,
    pub removed: usize,
    /// Entries present after the edit.
    pub total: usize,
    /// Display names of the attachments added in this batch.
    pub names: Vec<String>,
}

const AF_RELATIONSHIPS: [&str; 8] = [
    "Source",
    "Data",
    "Alternative",
    "Supplement",
    "EncryptedPayload",
    "FormData",
    "Schema",
    "Unspecified",
];

/// Applies removals first, then adds/replacements, inside one caller-owned
/// graph transaction (so incremental saves include the whole batch).
pub fn apply_attachment_edits(
    document: &mut Document,
    remove: &[String],
    add: &[Attachment],
) -> Result<AttachmentEditReport, WriteError> {
    let mut report = AttachmentEditReport::default();
    for name in remove {
        if remove_attachment(document, name)? {
            report.removed += 1;
        }
    }
    for attachment in add {
        add_attachment(document, attachment)?;
        report.added += 1;
        report.names.push(attachment.name.clone());
    }
    report.total = list_attachments(document)?.len();
    Ok(report)
}

fn edit(error: impl std::fmt::Display) -> WriteError {
    WriteError::Edit(error.to_string())
}

/// Adds `attachment`, replacing an existing entry with the same `/F` (or the
/// same display name).  The payload is Flate-compressed and the name tree is
/// re-sorted.
pub fn add_attachment(
    document: &mut Document,
    attachment: &Attachment,
) -> Result<(), WriteError> {
    let key = ascii_safe_name(&attachment.name).into_bytes();
    let mut entries = collect_entries(document)?;
    entries.retain(|(existing_key, value)| {
        existing_key != &key && entry_name(document, value, existing_key) != attachment.name
    });
    let (mut edits, filespec) = filespec_edits(document, attachment, &key)?;
    entries.push((key, filespec));
    edits.extend(name_tree_edits(document, &entries)?);

    let mut transaction = EditTransaction::new(document);
    for edit in edits {
        transaction.apply(edit).map_err(WriteError::from)?;
    }
    transaction.finish().map_err(WriteError::from)
}

/// Removes every entry whose display name (or `/F`) equals `name`.  Returns
/// `Ok(false)` when nothing matched; removing the last entry leaves an empty
/// but well-formed `/Names` tree.
pub fn remove_attachment(document: &mut Document, name: &str) -> Result<bool, WriteError> {
    let key = ascii_safe_name(name).into_bytes();
    let mut entries = collect_entries(document)?;
    let before = entries.len();
    entries.retain(|(existing_key, value)| {
        existing_key != &key && entry_name(document, value, existing_key) != name
    });
    if entries.len() == before {
        return Ok(false);
    }
    let edits = name_tree_edits(document, &entries)?;
    let mut transaction = EditTransaction::new(document);
    for edit in edits {
        transaction.apply(edit).map_err(WriteError::from)?;
    }
    transaction.finish().map_err(WriteError::from)?;
    Ok(true)
}

/// Lists the embedded files through the existing read path in
/// `torcular-content`.
pub fn list_attachments(document: &Document) -> Result<Vec<AttachmentSummary>, WriteError> {
    Ok(torcular_content::attachments::document_attachments(document)
        .into_iter()
        .map(|attachment| AttachmentSummary {
            name: attachment.name,
            description: attachment.description,
            mime_type: attachment.mime_type,
            size: attachment.size,
            created: None,
            modified: attachment.modification_date,
        })
        .collect())
}

/// Builds the `/EmbeddedFile` stream and `/Filespec` dictionary as queued
/// edits.  Ids are allocated in the same order the old direct writer used, so
/// the saved object numbering is unchanged.
fn filespec_edits(
    document: &mut Document,
    attachment: &Attachment,
    key: &[u8],
) -> Result<(Vec<Edit>, Object), WriteError> {
    let mut params = Dictionary::new();
    params.set("Size", Object::Integer(attachment.data.len() as i64));
    params.set(
        "CheckSum",
        Object::String(
            PdfString::new(md5(&attachment.data).to_vec()),
            StringFormat::Hexadecimal,
        ),
    );
    if let Some(created) = &attachment.created {
        params.set("CreationDate", text_object(created));
    }
    if let Some(modified) = &attachment.modified {
        params.set("ModDate", text_object(modified));
    }

    let compressed = deflate(&attachment.data)?;
    let mut stream_dict = Dictionary::new();
    stream_dict.set("Type", Object::Name("EmbeddedFile".into()));
    if let Some(mime_type) = &attachment.mime_type {
        stream_dict.set("Subtype", Object::Name(encode_pdf_name(mime_type).into()));
    }
    stream_dict.set("Filter", Object::Name("FlateDecode".into()));
    stream_dict.set("Params", Object::Dictionary(params.clone()));
    let stream_id = document.new_object_id();

    let mut ef = Dictionary::new();
    ef.set("F", Object::Reference(stream_id));
    ef.set("UF", Object::Reference(stream_id));

    let mut spec = Dictionary::new();
    spec.set("Type", Object::Name("Filespec".into()));
    spec.set("F", Object::string_literal(key.to_vec()));
    spec.set("UF", text_object(&attachment.name));
    if let Some(description) = &attachment.description {
        spec.set("Desc", text_object(description));
    }
    if let Some(relationship) = &attachment.af_relationship {
        if !AF_RELATIONSHIPS.contains(&relationship.as_str()) {
            return Err(edit(format!(
                "invalid AFRelationship {relationship:?}; expected one of {}",
                AF_RELATIONSHIPS.join(", ")
            )));
        }
        spec.set(
            "AFRelationship",
            Object::Name(relationship.as_bytes().to_vec().into()),
        );
    }
    spec.set("EF", Object::Dictionary(ef));
    spec.set("Params", Object::Dictionary(params));
    let spec_id = document.new_object_id();

    let edits = vec![
        Edit::SetObject {
            id: stream_id,
            value: Object::Stream(Stream::new(stream_dict, compressed)),
        },
        Edit::SetObject {
            id: spec_id,
            value: Object::Dictionary(spec),
        },
    ];
    Ok((edits, Object::Reference(spec_id)))
}

fn deflate(data: &[u8]) -> Result<Vec<u8>, WriteError> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(data)
        .map_err(|error| edit(format!("attachment compression failed: {error}")))?;
    encoder
        .finish()
        .map_err(|error| edit(format!("attachment compression failed: {error}")))
}

/// Queues the name-tree objects and the catalog link.  The tree ids are
/// allocated before any `/Names` dictionary id, matching the old direct
/// writer's allocation order.
fn name_tree_edits(
    document: &mut Document,
    entries: &[(Vec<u8>, Object)],
) -> Result<Vec<Edit>, WriteError> {
    let mut edits = Vec::new();
    let tree_id = build_name_tree_edits(document, entries, &mut edits);

    enum Slot {
        Reference(ObjectId),
        Inline(Dictionary),
        Missing,
    }
    let slot = {
        let catalog = document.catalog().map_err(edit)?;
        match catalog.get_opt(b"Names") {
            Some(Object::Reference(id))
                if matches!(document.objects.get(id), Some(Object::Dictionary(_))) =>
            {
                Slot::Reference(*id)
            }
            Some(Object::Dictionary(dict)) => Slot::Inline(dict.clone()),
            _ => Slot::Missing,
        }
    };
    match slot {
        Slot::Reference(id) => {
            let mut names = document
                .get_dictionary(id)
                .map_err(edit)?
                .clone();
            names.set("EmbeddedFiles", Object::Reference(tree_id));
            edits.push(Edit::SetObject {
                id,
                value: Object::Dictionary(names),
            });
        }
        Slot::Inline(mut names) => {
            names.set("EmbeddedFiles", Object::Reference(tree_id));
            edits.push(Edit::SetCatalog {
                key: b"Names".to_vec(),
                value: Some(Object::Dictionary(names)),
            });
        }
        Slot::Missing => {
            let names_id = document.new_object_id();
            let mut names = Dictionary::new();
            names.set("EmbeddedFiles", Object::Reference(tree_id));
            edits.push(Edit::SetObject {
                id: names_id,
                value: Object::Dictionary(names),
            });
            edits.push(Edit::SetCatalog {
                key: b"Names".to_vec(),
                value: Some(Object::Reference(names_id)),
            });
        }
    }
    Ok(edits)
}

fn build_name_tree_edits(
    document: &mut Document,
    entries: &[(Vec<u8>, Object)],
    edits: &mut Vec<Edit>,
) -> ObjectId {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    sorted.dedup_by(|left, right| left.0 == right.0);

    if sorted.len() <= 64 {
        let id = document.new_object_id();
        edits.push(Edit::SetObject {
            id,
            value: Object::Dictionary(leaf_node(&sorted)),
        });
        return id;
    }

    let mut kids = Vec::new();
    for chunk in sorted.chunks(64) {
        let mut leaf = leaf_node(chunk);
        leaf.set("Limits", limits(chunk));
        let id = document.new_object_id();
        edits.push(Edit::SetObject {
            id,
            value: Object::Dictionary(leaf),
        });
        kids.push(Object::Reference(id));
    }
    let mut root = Dictionary::new();
    root.set("Kids", Object::Array(kids));
    root.set("Limits", limits(&sorted));
    let id = document.new_object_id();
    edits.push(Edit::SetObject {
        id,
        value: Object::Dictionary(root),
    });
    id
}

fn leaf_node(entries: &[(Vec<u8>, Object)]) -> Dictionary {
    let mut names = Vec::with_capacity(entries.len() * 2);
    for (key, value) in entries {
        names.push(Object::string_literal(key.clone()));
        names.push(value.clone());
    }
    let mut leaf = Dictionary::new();
    leaf.set("Names", Object::Array(names));
    leaf
}

fn limits(entries: &[(Vec<u8>, Object)]) -> Object {
    let first = entries.first().map(|entry| entry.0.clone()).unwrap_or_default();
    let last = entries.last().map(|entry| entry.0.clone()).unwrap_or_default();
    Object::Array(vec![
        Object::string_literal(first),
        Object::string_literal(last),
    ])
}

fn collect_entries(document: &Document) -> Result<Vec<(Vec<u8>, Object)>, WriteError> {
    let catalog = document.catalog().map_err(edit)?;
    let names = match catalog.get_opt(b"Names") {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        _ => None,
    };
    let Some(names) = names else {
        return Ok(Vec::new());
    };
    let embedded = match names.get_opt(b"EmbeddedFiles") {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        _ => None,
    };
    let Some(embedded) = embedded else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    collect_from_node(document, embedded, &mut entries, 0);
    Ok(entries)
}

fn collect_from_node(
    document: &Document,
    node: &Dictionary,
    entries: &mut Vec<(Vec<u8>, Object)>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(names) = node.get(b"Names").and_then(Object::as_array) {
        let mut iter = names.iter();
        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
            let key = match key {
                Object::String(bytes, _) => bytes.to_vec(),
                Object::Name(bytes) => bytes.to_vec(),
                _ => continue,
            };
            entries.push((key, value.clone()));
        }
    }
    if let Ok(kids) = node.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            let dict = match kid {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                collect_from_node(document, dict, entries, depth + 1);
            }
        }
    }
}

fn entry_name(document: &Document, value: &Object, key: &[u8]) -> String {
    let dict = match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    };
    if let Some(dict) = dict {
        for name_key in [b"UF".as_slice(), b"F".as_slice()] {
            if let Some(bytes) = dict.get_opt(name_key).and_then(|object| object.as_str().ok()) {
                return decode_pdf_string(bytes);
            }
        }
    }
    decode_pdf_string(key)
}

/// `/F` must be ASCII; a non-ASCII display name lives in `/UF` (UTF-16BE).
/// Non-ASCII and path-separator characters become `_` here so the two keys
/// cannot collide with a document separator.
fn ascii_safe_name(name: &str) -> String {
    let mut safe = String::with_capacity(name.len());
    for character in name.chars() {
        if character.is_ascii() && !matches!(character, '/' | '\\') {
            safe.push(character);
        } else {
            safe.push('_');
        }
    }
    if safe.is_empty() {
        "attachment".to_string()
    } else {
        safe
    }
}

/// Encodes a MIME type as a PDF name (`text/plain` -> `text#2Fplain`).
fn encode_pdf_name(value: &str) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(value.len());
    for &byte in value.as_bytes() {
        let regular = byte > 0x20
            && byte < 0x7f
            && !matches!(
                byte,
                b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%' | b'#' | b'\\'
            );
        if regular {
            encoded.push(byte);
        } else {
            encoded.extend_from_slice(format!("#{byte:02X}").as_bytes());
        }
    }
    encoded
}

const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_CONSTANTS: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// MD5 (RFC 1321) for the `/CheckSum` entry.  The workspace has no direct
/// MD5 dependency, so the digest is implemented here.
fn md5(data: &[u8]) -> [u8; 16] {
    let mut message = data.to_vec();
    let bit_length = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_le_bytes());

    let mut state = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in message.chunks_exact(64) {
        let mut words = [0u32; 16];
        for (index, word) in words.iter_mut().enumerate() {
            let offset = index * 4;
            *word = u32::from_le_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for round in 0..64 {
            let (function, index) = match round {
                0..=15 => ((b & c) | (!b & d), round),
                16..=31 => ((d & b) | (!d & c), (5 * round + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * round + 5) % 16),
                _ => (c ^ (b | !d), (7 * round) % 16),
            };
            let rotated = a
                .wrapping_add(function)
                .wrapping_add(MD5_CONSTANTS[round])
                .wrapping_add(words[index])
                .rotate_left(MD5_SHIFTS[round]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(rotated);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    for (index, value) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document};
    use torcular_syntax::PdfFile;

    fn empty_catalog(document: &mut Document) {
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(Vec::new()),
            "Count" => 0,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
        });
        document.trailer.set("Root", Object::Reference(catalog));
    }

    fn sample() -> Document {
        let mut document = Document::new();
        empty_catalog(&mut document);
        document
    }

    fn saved(document: &mut Document) -> PdfFile {
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn attachment(name: &str, data: &[u8]) -> Attachment {
        Attachment {
            name: name.to_string(),
            description: None,
            mime_type: Some("text/plain".to_string()),
            created: None,
            modified: None,
            af_relationship: None,
            data: data.to_vec(),
        }
    }

    fn embedded_tree(document: &Document) -> Dictionary {
        let names = match document.catalog().unwrap().get(b"Names").unwrap() {
            Object::Reference(id) => document.get_dictionary(*id).unwrap().clone(),
            Object::Dictionary(dict) => dict.clone(),
            other => panic!("Names is not a dictionary: {other:?}"),
        };
        match names.get(b"EmbeddedFiles").unwrap() {
            Object::Reference(id) => document.get_dictionary(*id).unwrap().clone(),
            Object::Dictionary(dict) => dict.clone(),
            other => panic!("EmbeddedFiles is not a dictionary: {other:?}"),
        }
    }

    fn keys(tree: &Dictionary) -> Vec<Vec<u8>> {
        tree.get(b"Names")
            .unwrap()
            .as_array()
            .unwrap()
            .chunks(2)
            .map(|pair| match &pair[0] {
                Object::String(bytes, _) => bytes.to_vec(),
                other => panic!("key is not a string: {other:?}"),
            })
            .collect()
    }

    fn stream_of(document: &Document, name: &str) -> (Dictionary, Vec<u8>) {
        let summary = list_attachments(document).unwrap();
        let attachment = torcular_content::attachments::document_attachments(document)
            .into_iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing attachment; summaries: {summary:?}"));
        let stream = document
            .get_object(attachment.stream.unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        (stream.dict.clone(), stream.get_plain_content().unwrap())
    }

    // ---- The pre-A3 direct-mutation path, kept for one commit. ----

    fn legacy_filespec_object(
        document: &mut Document,
        attachment: &Attachment,
        key: &[u8],
    ) -> Result<Object, WriteError> {
        let mut params = Dictionary::new();
        params.set("Size", Object::Integer(attachment.data.len() as i64));
        params.set(
            "CheckSum",
            Object::String(
                PdfString::new(md5(&attachment.data).to_vec()),
                StringFormat::Hexadecimal,
            ),
        );
        if let Some(created) = &attachment.created {
            params.set("CreationDate", text_object(created));
        }
        if let Some(modified) = &attachment.modified {
            params.set("ModDate", text_object(modified));
        }
        let compressed = deflate(&attachment.data)?;
        let mut stream_dict = Dictionary::new();
        stream_dict.set("Type", Object::Name("EmbeddedFile".into()));
        if let Some(mime_type) = &attachment.mime_type {
            stream_dict.set("Subtype", Object::Name(encode_pdf_name(mime_type).into()));
        }
        stream_dict.set("Filter", Object::Name("FlateDecode".into()));
        stream_dict.set("Params", Object::Dictionary(params.clone()));
        let stream_id = document.add_object(Stream::new(stream_dict, compressed));
        let mut ef = Dictionary::new();
        ef.set("F", Object::Reference(stream_id));
        ef.set("UF", Object::Reference(stream_id));
        let mut spec = Dictionary::new();
        spec.set("Type", Object::Name("Filespec".into()));
        spec.set("F", Object::string_literal(key.to_vec()));
        spec.set("UF", text_object(&attachment.name));
        if let Some(description) = &attachment.description {
            spec.set("Desc", text_object(description));
        }
        spec.set("EF", Object::Dictionary(ef));
        spec.set("Params", Object::Dictionary(params));
        Ok(Object::Reference(document.add_object(spec)))
    }

    fn legacy_build_name_tree(
        document: &mut Document,
        entries: &[(Vec<u8>, Object)],
    ) -> ObjectId {
        let mut sorted = entries.to_vec();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        sorted.dedup_by(|left, right| left.0 == right.0);
        if sorted.len() <= 64 {
            return document.add_object(leaf_node(&sorted));
        }
        let mut kids = Vec::new();
        for chunk in sorted.chunks(64) {
            let mut leaf = leaf_node(chunk);
            leaf.set("Limits", limits(chunk));
            kids.push(Object::Reference(document.add_object(leaf)));
        }
        let mut root = Dictionary::new();
        root.set("Kids", Object::Array(kids));
        root.set("Limits", limits(&sorted));
        document.add_object(root)
    }

    fn legacy_ensure_names_dict_mut(document: &mut Document) -> &mut Dictionary {
        enum Slot {
            Reference(ObjectId),
            Inline,
            Missing,
        }
        let slot = {
            let catalog = document.catalog().unwrap();
            match catalog.get_opt(b"Names") {
                Some(Object::Reference(id))
                    if matches!(document.objects.get(id), Some(Object::Dictionary(_))) =>
                {
                    Slot::Reference(*id)
                }
                Some(Object::Dictionary(_)) => Slot::Inline,
                _ => Slot::Missing,
            }
        };
        match slot {
            Slot::Reference(id) => document
                .objects
                .get_mut(&id)
                .and_then(|object| object.as_dict_mut().ok())
                .unwrap(),
            Slot::Inline => document
                .catalog_mut()
                .unwrap()
                .get_mut(b"Names")
                .and_then(Object::as_dict_mut)
                .unwrap(),
            Slot::Missing => {
                let id = document.add_object(Dictionary::new());
                document
                    .catalog_mut()
                    .unwrap()
                    .set("Names", Object::Reference(id));
                document
                    .objects
                    .get_mut(&id)
                    .and_then(|object| object.as_dict_mut().ok())
                    .unwrap()
            }
        }
    }

    fn legacy_store_entries(document: &mut Document, entries: &[(Vec<u8>, Object)]) {
        let tree_id = legacy_build_name_tree(document, entries);
        let names = legacy_ensure_names_dict_mut(document);
        names.set("EmbeddedFiles", Object::Reference(tree_id));
    }

    fn legacy_add_attachment(document: &mut Document, attachment: &Attachment) {
        let key = ascii_safe_name(&attachment.name).into_bytes();
        let mut entries = collect_entries(document).unwrap();
        entries.retain(|(existing_key, value)| {
            existing_key != &key && entry_name(document, value, existing_key) != attachment.name
        });
        let object = legacy_filespec_object(document, attachment, &key).unwrap();
        entries.push((key, object));
        legacy_store_entries(document, &entries);
    }

    fn legacy_remove_attachment(document: &mut Document, name: &str) {
        let key = ascii_safe_name(name).into_bytes();
        let mut entries = collect_entries(document).unwrap();
        entries.retain(|(existing_key, value)| {
            existing_key != &key && entry_name(document, value, existing_key) != name
        });
        legacy_store_entries(document, &entries);
    }

    #[test]
    fn transaction_mutation_is_byte_identical_to_the_legacy_writer() {
        let mut legacy = sample();
        legacy_add_attachment(&mut legacy, &attachment("a.txt", b"hello"));
        legacy_add_attachment(&mut legacy, &attachment("b.txt", b"world"));
        legacy_remove_attachment(&mut legacy, "a.txt");

        let mut migrated = sample();
        add_attachment(&mut migrated, &attachment("a.txt", b"hello")).unwrap();
        add_attachment(&mut migrated, &attachment("b.txt", b"world")).unwrap();
        remove_attachment(&mut migrated, "a.txt").unwrap();

        let mut legacy_bytes = Vec::new();
        legacy.save_to(&mut legacy_bytes).unwrap();
        let mut migrated_bytes = Vec::new();
        migrated.save_to(&mut migrated_bytes).unwrap();
        assert_eq!(legacy_bytes, migrated_bytes);
    }

    #[test]
    fn md5_matches_known_vectors() {
        assert_eq!(
            md5(b""),
            [
                0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8,
                0x42, 0x7e
            ]
        );
        assert_eq!(
            md5(b"abc"),
            [
                0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
                0x7f, 0x72
            ]
        );
    }

    #[test]
    fn add_one_attachment_round_trips() {
        let mut document = sample();
        let payload = b"hello embedded world";
        add_attachment(&mut document, &attachment("a.txt", payload)).unwrap();

        let file = saved(&mut document);
        let reopened = file.document().unwrap();

        let summaries = list_attachments(&reopened).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].name, "a.txt");
        assert_eq!(summaries[0].mime_type.as_deref(), Some("text/plain"));
        assert_eq!(summaries[0].size, Some(payload.len() as u64));

        let (dict, bytes) = stream_of(&reopened, "a.txt");
        assert_eq!(bytes, payload);
        assert_eq!(
            dict.get(b"Subtype").unwrap().as_name().unwrap(),
            b"text#2Fplain"
        );
        let raw = reopened
            .get_object(
                torcular_content::attachments::document_attachments(&reopened)[0]
                    .stream
                    .unwrap(),
            )
            .unwrap()
            .as_stream()
            .unwrap()
            .content
            .len() as i64;
        assert_eq!(dict.get(b"Length").unwrap().as_i64().unwrap(), raw);
        assert_eq!(keys(&embedded_tree(&reopened)), vec![b"a.txt".to_vec()]);
    }

    #[test]
    fn three_entries_are_sorted_by_key() {
        let mut document = sample();
        add_attachment(&mut document, &attachment("b.txt", b"b")).unwrap();
        add_attachment(&mut document, &attachment("a.txt", b"a")).unwrap();
        add_attachment(&mut document, &attachment("c.txt", b"c")).unwrap();

        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        assert_eq!(
            keys(&embedded_tree(&reopened)),
            vec![b"a.txt".to_vec(), b"b.txt".to_vec(), b"c.txt".to_vec()]
        );
    }

    #[test]
    fn add_with_existing_name_replaces_the_payload() {
        let mut document = sample();
        add_attachment(&mut document, &attachment("a.txt", b"old")).unwrap();
        add_attachment(&mut document, &attachment("a.txt", b"new")).unwrap();

        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        assert_eq!(list_attachments(&reopened).unwrap().len(), 1);
        let (_, bytes) = stream_of(&reopened, "a.txt");
        assert_eq!(bytes, b"new");
    }

    #[test]
    fn more_than_64_entries_use_sorted_kids() {
        let mut document = sample();
        for index in (0..65).rev() {
            let name = format!("f{index:02}.txt");
            add_attachment(&mut document, &attachment(&name, b"x")).unwrap();
        }

        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        let tree = embedded_tree(&reopened);
        assert_eq!(tree.get(b"Kids").unwrap().as_array().unwrap().len(), 2);
        assert_eq!(list_attachments(&reopened).unwrap().len(), 65);

        let entries = collect_entries(&reopened).unwrap();
        let keys: Vec<&[u8]> = entries.iter().map(|(key, _)| key.as_slice()).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn remove_and_missing_name() {
        let mut document = sample();
        add_attachment(&mut document, &attachment("a.txt", b"a")).unwrap();
        add_attachment(&mut document, &attachment("b.txt", b"b")).unwrap();

        assert!(remove_attachment(&mut document, "a.txt").unwrap());
        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        assert_eq!(
            keys(&embedded_tree(&reopened)),
            vec![b"b.txt".to_vec()]
        );

        let mut document = reopened;
        assert!(remove_attachment(&mut document, "b.txt").unwrap());
        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        let tree = embedded_tree(&reopened);
        assert!(keys(&tree).is_empty());
        assert!(list_attachments(&reopened).unwrap().is_empty());

        let mut document = reopened;
        assert!(!remove_attachment(&mut document, "missing.txt").unwrap());
    }

    #[test]
    fn non_ascii_name_uses_utf16_uf_and_ascii_f() {
        let mut document = sample();
        add_attachment(&mut document, &attachment("附件.txt", b"data")).unwrap();

        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        let tree = embedded_tree(&reopened);
        let key = keys(&tree)[0].clone();
        assert!(key.is_ascii());

        let spec = match tree.get(b"Names").unwrap().as_array().unwrap()[1].clone() {
            Object::Reference(id) => reopened.get_dictionary(id).unwrap().clone(),
            Object::Dictionary(dict) => dict,
            other => panic!("filespec is not a dictionary: {other:?}"),
        };
        match spec.get(b"UF").unwrap() {
            Object::String(bytes, format) => {
                assert_eq!(*format, StringFormat::Hexadecimal);
                assert_eq!(&bytes[..2], &[0xFE, 0xFF]);
            }
            other => panic!("/UF is not a string: {other:?}"),
        }
        assert_eq!(spec.get(b"F").unwrap().as_str().unwrap(), key.as_slice());
        assert_eq!(list_attachments(&reopened).unwrap()[0].name, "附件.txt");
    }

    #[test]
    fn content_reader_round_trips_name_and_bytes() {
        let mut document = sample();
        let payload = b"round trip payload";
        add_attachment(&mut document, &attachment("round.txt", payload)).unwrap();

        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        let read = torcular_content::attachments::document_attachments(&reopened);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].name, "round.txt");
        let stream = reopened
            .get_object(read[0].stream.unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        assert_eq!(stream.get_plain_content().unwrap(), payload);
    }

    #[test]
    fn af_relationship_is_written_and_validated() {
        let mut document = sample();
        let mut with_relationship = attachment("data.json", b"{}");
        with_relationship.af_relationship = Some("Data".to_string());
        add_attachment(&mut document, &with_relationship).unwrap();
        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        let tree = embedded_tree(&reopened);
        let spec = match tree.get(b"Names").unwrap().as_array().unwrap()[1].clone() {
            Object::Reference(id) => reopened.get_dictionary(id).unwrap().clone(),
            Object::Dictionary(dict) => dict,
            other => panic!("filespec is not a dictionary: {other:?}"),
        };
        assert_eq!(
            spec.get(b"AFRelationship").unwrap().as_name().unwrap(),
            b"Data"
        );

        let mut invalid = attachment("bad.bin", b"x");
        invalid.af_relationship = Some("data".to_string());
        assert!(add_attachment(&mut document, &invalid).is_err());
    }

    #[test]
    fn batch_edits_remove_then_add_and_report_counts() {
        let mut document = sample();
        add_attachment(&mut document, &attachment("old.txt", b"old")).unwrap();
        let replacement = attachment("new.txt", b"new");
        let report = apply_attachment_edits(
            &mut document,
            &["old.txt".to_string(), "missing.txt".to_string()],
            std::slice::from_ref(&replacement),
        )
        .unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(report.added, 1);
        assert_eq!(report.total, 1);
        assert_eq!(report.names, vec!["new.txt".to_string()]);
        let file = saved(&mut document);
        let reopened = file.document().unwrap();
        assert_eq!(list_attachments(&reopened).unwrap()[0].name, "new.txt");
    }
}

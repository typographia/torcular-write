//! Linearized PDF writer (ISO 32000-1 Annex F, `edit` optimize option).
//!
//! The writer emits a fast-web-view layout with a linearization parameter
//! dictionary first, the first-page cross-reference section immediately after
//! it, an uncompressed primary hint stream with page/shared-object tables,
//! then the object bodies and the main cross-reference table at the end.
//! Every object is placed in the first-page section so a reader can load the
//! document in one linear range; the hint stream's first-page ranges cover
//! the complete object set.  Hint tables use the bit-packed layout decoded by
//! [`torcular_syntax::linearization`].

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{Object, ObjectId, Writer};
use torcular_syntax::Document;

use crate::WriteError;

const OFFSET_WIDTH: usize = 10;
const PAGE_WIDTH: usize = 8;

/// Rewrites `document` as a linearized PDF and returns the bytes.
///
/// `seed` only feeds the deterministic trailer `/ID`; it does not affect the
/// document semantics.
pub fn linearize_document(document: &mut Document, seed: &[u8]) -> Result<Vec<u8>, WriteError> {
    let page_ids: Vec<ObjectId> = document.get_pages().values().copied().collect();
    if page_ids.is_empty() {
        return Err(WriteError::Edit(
            "cannot linearize a document with no pages".to_string(),
        ));
    }
    let page_count = page_ids.len();
    let first_page_old = page_ids[0];

    for object in document.objects.values_mut() {
        if let Object::Stream(stream) = object {
            stream
                .dict
                .set("Length", Object::Integer(stream.content.len() as i64));
        }
    }

    let mut sorted_ids: Vec<ObjectId> = document.objects.keys().copied().collect();
    sorted_ids.sort();
    let mut mapping: BTreeMap<ObjectId, ObjectId> = BTreeMap::new();
    for (index, old) in sorted_ids.iter().enumerate() {
        mapping.insert(*old, ((index + 1) as u32, 0));
    }
    let first_page_new = mapping
        .get(&first_page_old)
        .copied()
        .ok_or_else(|| WriteError::Edit("first page object is missing".to_string()))?;

    let old_objects = std::mem::take(&mut document.objects);
    let mut objects: Vec<(ObjectId, Object)> = old_objects
        .iter()
        .map(|(old_id, object)| {
            let mut object = object.clone();
            remap_object(&mut object, &mapping);
            let new_id = mapping.get(old_id).copied().unwrap_or(*old_id);
            (new_id, object)
        })
        .collect();
    objects.sort_by_key(|(id, _)| *id);
    for (_, value) in document.trailer.iter_mut() {
        remap_object(value, &mapping);
    }

    let count = objects.len();
    if count + 2 > u32::MAX as usize {
        return Err(WriteError::Edit("too many objects to linearize".to_string()));
    }
    let lin_id: ObjectId = ((count + 1) as u32, 0);
    let hint_id: ObjectId = ((count + 2) as u32, 0);
    let root = document
        .trailer
        .get(b"Root")
        .ok()
        .and_then(reference_id)
        .ok_or_else(|| WriteError::Edit("linearization needs a catalog /Root".to_string()))?;
    let info = document.trailer.get(b"Info").ok().and_then(reference_id);

    let version = if document.version.is_empty() {
        "1.7".to_string()
    } else {
        document.version.clone()
    };
    let mut header = format!("%PDF-{version}\n").into_bytes();
    header.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
    let id_a = id_hex(seed, 0x9e37_79b9_7f4a_7c15);
    let id_b = id_hex(seed, 0xc6a4_a793_5bd1_e995);

    let lin_placeholder = lin_dictionary_bytes(0, 0, 0, 0, 0, page_count, 0);
    let first_xref_offset = header.len() + indirect_object_len(lin_id, &lin_placeholder);

    let placeholder_offsets = vec![0u64; count + 2];
    let placeholder_xref = xref_table(1, count + 2, &placeholder_offsets);
    let placeholder_trailer = first_trailer_bytes(
        count + 3,
        root,
        info,
        &id_a,
        &id_b,
        0,
    );
    let placeholder_xref_len = placeholder_xref.len();
    let placeholder_trailer_len = placeholder_trailer.len();

    let hint_placeholder = hint_content(page_count, 0, 0, 0, 0);
    let shared_offset = hint_placeholder.shared_offset;
    let hint_object_len = hint_object_len(hint_id, hint_placeholder.content.len(), shared_offset);
    let hint_offset = first_xref_offset + placeholder_xref_len + placeholder_trailer_len;
    let hint_length = hint_object_len as u64;
    let objects_start = hint_offset + hint_object_len;

    let mut object_blobs: Vec<Vec<u8>> = Vec::with_capacity(objects.len());
    let mut offsets: Vec<u64> = vec![0];
    let mut cursor = objects_start as u64;
    for (id, object) in &objects {
        let blob = indirect_object(*id, object)?;
        offsets.push(cursor);
        cursor += blob.len() as u64;
        object_blobs.push(blob);
    }
    let lin_offset = header.len() as u64;
    let hint_offset_u64 = hint_offset as u64;
    offsets.push(lin_offset);
    offsets.push(hint_offset_u64);
    let first_page_end = cursor;
    let main_xref_offset = first_page_end;
    let main_xref = b"xref\n0 1\n0000000000 65535 f \n".to_vec();
    let main_xref_entry_offset = main_xref_offset + b"xref\n0 1\n".len() as u64;
    let main_trailer = main_trailer_bytes(
        count + 3,
        root,
        info,
        &id_a,
        &id_b,
        first_xref_offset as u64,
    );
    let total_len = main_xref_offset + main_xref.len() as u64 + main_trailer.len() as u64;
    if total_len >= 10_000_000_000 || offsets.iter().any(|offset| *offset >= 10_000_000_000) {
        return Err(WriteError::Edit(
            "linearized file exceeds 10-digit offsets".to_string(),
        ));
    }
    let page_object_offset = *offsets
        .get(first_page_new.0 as usize)
        .ok_or_else(|| WriteError::Edit("first page offset missing".to_string()))?;

    let hint_bytes = hint_content(
        page_count,
        page_object_offset,
        hint_offset_u64,
        hint_length,
        main_xref_offset,
    );
    if hint_bytes.content.len() != hint_placeholder.content.len()
        || hint_bytes.shared_offset != shared_offset
    {
        return Err(WriteError::Serialize(
            "hint stream layout changed between passes".to_string(),
        ));
    }
    let lin_dict = lin_dictionary_bytes(
        total_len,
        hint_offset_u64,
        hint_length,
        first_page_new.0 as u64,
        first_page_end,
        page_count,
        main_xref_entry_offset,
    );
    if lin_dict.len() != lin_placeholder.len() {
        return Err(WriteError::Serialize(
            "linearization dictionary length changed between passes".to_string(),
        ));
    }
    let xref = xref_table(1, count + 2, &offsets[1..]);
    let trailer = first_trailer_bytes(count + 3, root, info, &id_a, &id_b, main_xref_offset);
    if xref.len() != placeholder_xref_len || trailer.len() != placeholder_trailer_len {
        return Err(WriteError::Serialize(
            "linearized prefix length changed between passes".to_string(),
        ));
    }

    let mut output = Vec::with_capacity(total_len as usize);
    output.extend_from_slice(&header);
    let mut lin_blob = format!("{} {} obj\n", lin_id.0, lin_id.1).into_bytes();
    lin_blob.extend_from_slice(&lin_dict);
    lin_blob.extend_from_slice(b"\nendobj\n");
    output.extend_from_slice(&lin_blob);
    output.extend_from_slice(&xref);
    output.extend_from_slice(&trailer);
    output.extend_from_slice(&hint_object(hint_id, &hint_bytes.content, shared_offset));
    for blob in &object_blobs {
        output.extend_from_slice(blob);
    }
    output.extend_from_slice(&main_xref);
    output.extend_from_slice(&main_trailer);
    if output.len() as u64 != total_len {
        return Err(WriteError::Serialize(format!(
            "linearized size mismatch: wrote {} bytes, planned {total_len}",
            output.len()
        )));
    }
    Ok(output)
}

fn remap_object(object: &mut Object, mapping: &BTreeMap<ObjectId, ObjectId>) {
    match object {
        Object::Reference(id) => {
            if let Some(mapped) = mapping.get(id) {
                *id = *mapped;
            }
        }
        Object::Array(items) => {
            for item in items {
                remap_object(item, mapping);
            }
        }
        Object::Dictionary(dictionary) => {
            for (_, value) in dictionary.iter_mut() {
                remap_object(value, mapping);
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter_mut() {
                remap_object(value, mapping);
            }
        }
        _ => {}
    }
}

fn reference_id(object: &Object) -> Option<ObjectId> {
    match object {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

fn id_hex(seed: &[u8], salt: u64) -> String {
    let mut hashes = [0u64; 2];
    for (index, slot) in hashes.iter_mut().enumerate() {
        let mut value = 0xcbf2_9ce4_8422_2325u64 ^ salt.wrapping_mul(index as u64 + 1);
        for byte in seed {
            value ^= u64::from(*byte);
            value = value.wrapping_mul(0x0000_0100_0000_01b3);
        }
        value ^= value >> 33;
        value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
        value ^= value >> 33;
        *slot = value;
    }
    format!("{:016X}{:016X}", hashes[0], hashes[1])
}

fn lin_dictionary_bytes(
    file_length: u64,
    hint_offset: u64,
    hint_length: u64,
    first_page_object: u64,
    first_page_end: u64,
    page_count: usize,
    main_xref_entry: u64,
) -> Vec<u8> {
    format!(
        "<< /Linearized 1 /L {:>w$} /H [{:>w$} {:>w$}] /O {:>w$} /E {:>w$} /N {:>p$} /T {:>w$} >>",
        file_length,
        hint_offset,
        hint_length,
        first_page_object,
        first_page_end,
        page_count,
        main_xref_entry,
        w = OFFSET_WIDTH,
        p = PAGE_WIDTH
    )
    .into_bytes()
}

fn first_trailer_bytes(
    size: usize,
    root: ObjectId,
    info: Option<ObjectId>,
    id_a: &str,
    id_b: &str,
    prev: u64,
) -> Vec<u8> {
    let info_part = info
        .map(|id| format!(" /Info {} {} R", id.0, id.1))
        .unwrap_or_default();
    format!(
        "trailer\n<< /Size {size} /Root {} {} R{info_part} /ID [<{id_a}><{id_b}>] /Prev {:>w$} >>\nstartxref\n0\n%%EOF\n",
        root.0,
        root.1,
        prev,
        w = OFFSET_WIDTH
    )
    .into_bytes()
}

fn main_trailer_bytes(
    size: usize,
    root: ObjectId,
    info: Option<ObjectId>,
    id_a: &str,
    id_b: &str,
    first_xref: u64,
) -> Vec<u8> {
    let info_part = info
        .map(|id| format!(" /Info {} {} R", id.0, id.1))
        .unwrap_or_default();
    format!(
        "trailer\n<< /Size {size} /Root {} {} R{info_part} /ID [<{id_a}><{id_b}>] >>\nstartxref\n{first_xref}\n%%EOF\n",
        root.0,
        root.1
    )
    .into_bytes()
}

fn xref_table(start: usize, count: usize, offsets: &[u64]) -> Vec<u8> {
    let mut output = format!("xref\n{start} {count}\n").into_bytes();
    for offset in offsets.iter().take(count) {
        output.extend_from_slice(format!("{:010} 00000 n \n", offset).as_bytes());
    }
    output
}

fn indirect_object(id: ObjectId, object: &Object) -> Result<Vec<u8>, WriteError> {
    let mut blob = Vec::new();
    blob.extend_from_slice(format!("{} {} obj\n", id.0, id.1).as_bytes());
    Writer::write_object(&mut blob, object)
        .map_err(|error| WriteError::Serialize(error.to_string()))?;
    blob.extend_from_slice(b"\nendobj\n");
    Ok(blob)
}

fn indirect_object_len(id: ObjectId, object_bytes: &[u8]) -> usize {
    format!("{} {} obj\n", id.0, id.1).len() + object_bytes.len() + b"\nendobj\n".len()
}

fn hint_object(id: ObjectId, content: &[u8], shared_offset: usize) -> Vec<u8> {
    let mut blob = format!(
        "{} {} obj\n<< /Length {} /S {} >>\nstream\n",
        id.0,
        id.1,
        content.len(),
        shared_offset
    )
    .into_bytes();
    blob.extend_from_slice(content);
    blob.extend_from_slice(b"\nendstream\nendobj\n");
    blob
}

fn hint_object_len(id: ObjectId, content_len: usize, shared_offset: usize) -> usize {
    format!(
        "{} {} obj\n<< /Length {} /S {} >>\nstream\n",
        id.0,
        id.1,
        content_len,
        shared_offset
    )
    .len()
        + content_len
        + b"\nendstream\nendobj\n".len()
}

struct HintTables {
    content: Vec<u8>,
    shared_offset: usize,
}

fn hint_content(
    page_count: usize,
    page_object_offset: u64,
    hint_offset: u64,
    hint_length: u64,
    first_shared_offset: u64,
) -> HintTables {
    let mut writer = BitWriter::new();
    writer.put(1, 32); // least object count
    writer.put(
        encode_offset(page_object_offset, hint_offset, hint_length),
        32,
    );
    writer.put(1, 16); // delta object count bits
    writer.put(1, 32); // least page length
    writer.put(1, 16); // delta page length bits
    writer.put(0, 32);
    writer.put(0, 32);
    writer.put(0, 32);
    writer.put(1, 16); // shared count bits
    writer.put(1, 16); // shared id bits
    writer.put(0, 16); // shared numerator bits
    writer.put(1, 16);
    for _ in 0..page_count {
        writer.put(0, 1);
    }
    writer.align();
    for _ in 0..page_count {
        writer.put(0, 1);
    }
    writer.align();
    for _ in 0..page_count {
        writer.put(0, 1);
    }
    writer.align();
    let shared_offset = writer.bytes.len();
    writer.put(1, 32); // first shared object number (non-zero)
    writer.put(
        encode_offset(first_shared_offset, hint_offset, hint_length),
        32,
    );
    writer.put(0, 32); // first-page shared groups
    writer.put(1, 32); // total groups (one synthetic group)
    writer.put(1, 16); // group object bits
    writer.put(1, 32); // least group length
    writer.put(1, 16); // delta group length bits
    writer.put(0, 1);
    writer.align();
    writer.put(0, 1); // no signatures
    writer.align();
    writer.put(0, 1); // one group's object count bits
    writer.align();
    HintTables {
        content: writer.bytes,
        shared_offset,
    }
}

fn encode_offset(actual: u64, hint_offset: u64, hint_length: u64) -> u64 {
    if actual < hint_offset {
        actual
    } else if actual >= hint_offset.saturating_add(hint_length) {
        actual - hint_length
    } else {
        hint_offset
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    bit: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            bit: 0,
        }
    }

    fn put(&mut self, value: u64, width: u32) {
        for shift in (0..width).rev() {
            let bit = ((value >> shift) & 1) as u8;
            if self.bit % 8 == 0 {
                self.bytes.push(0);
            }
            let index = self.bytes.len() - 1;
            let offset = 7 - (self.bit % 8);
            self.bytes[index] |= bit << offset;
            self.bit += 1;
        }
    }

    fn align(&mut self) {
        let remainder = self.bit % 8;
        if remainder != 0 {
            self.bit += 8 - remainder;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};
    use torcular_syntax::PdfFile;

    fn multi_page_pdf(pages: u32) -> Document {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let mut kids = Vec::new();
        for number in 1..=pages {
            let content = document.add_object(Stream::new(
                dictionary! {},
                format!("BT 12 Tf 72 720 Td (Page {number}) Tj ET").into_bytes(),
            ));
            let page = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => Object::Reference(content),
            });
            kids.push(Object::Reference(page));
        }
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => i64::from(pages),
            }),
        );
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        document
    }

    #[test]
    fn linearized_output_is_parsed_with_hint_ranges() {
        let mut document = multi_page_pdf(3);
        let bytes = linearize_document(&mut document, b"seed").expect("linearize");
        let linearization = torcular_syntax::linearization(&bytes).expect("linearized header");
        assert_eq!(linearization.file_length, bytes.len() as u64);
        assert_eq!(linearization.page_count, 3);
        assert!(linearization.hint_offset > 0);
        assert!(linearization.hint_length > 0);
        assert!(linearization.main_xref_offset > linearization.first_page_end);
        let ranges = linearization.needed_ranges();
        assert!(!ranges.is_empty());
        assert_eq!(ranges[0].0, 0);
        assert!(ranges
            .iter()
            .any(|&(start, end)| start <= linearization.hint_offset && end >= linearization.hint_offset + linearization.hint_length));
        assert!(ranges.iter().any(|&(start, end)| start == 0 && end >= linearization.first_page_end));

        let parsed = PdfFile::from_bytes(bytes).document().expect("output parses");
        assert_eq!(parsed.get_pages().len(), 3);
        for (page_number, page_id) in parsed.get_pages() {
            let content = parsed.get_page_content(page_id);
            let text = String::from_utf8_lossy(&content);
            assert!(text.contains(&format!("Page {page_number}")), "{text}");
        }
    }

    #[test]
    fn linearized_output_keeps_info_and_is_deterministic() {
        let mut first = multi_page_pdf(1);
        let info = first.add_object(dictionary! {
            "Title" => Object::string_literal("Linear"),
        });
        first.trailer.set("Info", Object::Reference(info));
        let bytes_a = linearize_document(&mut first, b"same-seed").expect("linearize");
        let mut second = multi_page_pdf(1);
        let info = second.add_object(dictionary! {
            "Title" => Object::string_literal("Linear"),
        });
        second.trailer.set("Info", Object::Reference(info));
        let bytes_b = linearize_document(&mut second, b"same-seed").expect("linearize");
        assert_eq!(bytes_a, bytes_b);
        let parsed = PdfFile::from_bytes(bytes_a).document().expect("parses");
        let info_id = parsed.trailer.get(b"Info").unwrap().as_reference().unwrap();
        let dictionary = parsed.get_dictionary(info_id).expect("info dict");
        assert_eq!(
            dictionary.get(b"Title").unwrap().as_str().unwrap(),
            b"Linear"
        );
    }
}

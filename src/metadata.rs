//! Writing document metadata: `/Info` and the catalog XMP packet.
//!
//! Values go through the one save path ([`crate::edit::EditTransaction`]); this
//! module only edits the object graph.  Text strings follow ISO 32000-1
//! §7.9.2.2: a plain literal string for ASCII, UTF-16BE with a `FE FF` BOM for
//! anything else.  Dates follow §7.9.4: `D:YYYYMMDDHHmmSSOHH'mm'`, with `Z`
//! for UTC.

#![cfg_attr(not(feature = "edit"), allow(dead_code))]

use std::collections::BTreeMap;

use torcular_syntax::lopdf::{dictionary, Dictionary, Object, PdfString, Stream, StringFormat};
use torcular_syntax::{Document, PdfFile};

use crate::WriteError;

#[cfg(feature = "edit")]
/// One editable `/Info` key set.  Only `Some` fields and the `custom` map are
/// written; every other existing key is left untouched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InfoEdits {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
    pub creation_date: Option<String>,
    pub modification_date: Option<String>,
    pub custom: BTreeMap<String, String>,
}

#[cfg(feature = "edit")]
impl InfoEdits {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.author.is_none()
            && self.subject.is_none()
            && self.keywords.is_none()
            && self.creator.is_none()
            && self.producer.is_none()
            && self.creation_date.is_none()
            && self.modification_date.is_none()
            && self.custom.is_empty()
    }
}

/// A parsed PDF date.  `offset_minutes` is east of UTC, so `+02'00'` is 120.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdfDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub offset_minutes: i32,
}

#[cfg(feature = "edit")]
/// Applies `edits` to the document information dictionary.  The dictionary is
/// created on first use; absent edits never touch it.
#[cfg(feature = "edit")]
pub fn set_document_info(document: &mut Document, edits: &InfoEdits) -> Result<(), WriteError> {
    if edits.is_empty() {
        return Ok(());
    }
    let dict = info_dictionary_mut(document);
    if let Some(value) = &edits.title {
        set_text(dict, "Title", value);
    }
    if let Some(value) = &edits.author {
        set_text(dict, "Author", value);
    }
    if let Some(value) = &edits.subject {
        set_text(dict, "Subject", value);
    }
    if let Some(value) = &edits.keywords {
        set_text(dict, "Keywords", value);
    }
    if let Some(value) = &edits.creator {
        set_text(dict, "Creator", value);
    }
    if let Some(value) = &edits.producer {
        set_text(dict, "Producer", value);
    }
    if let Some(value) = &edits.creation_date {
        set_date(dict, "CreationDate", value)?;
    }
    if let Some(value) = &edits.modification_date {
        set_date(dict, "ModDate", value)?;
    }
    for (key, value) in &edits.custom {
        set_text(dict, key, value);
    }
    Ok(())
}

pub(crate) fn info_dictionary_mut(document: &mut Document) -> &mut Dictionary {
    enum Slot {
        Reference(torcular_syntax::ObjectId),
        Inline,
        Missing,
    }
    let slot = match document.trailer.get_opt(b"Info") {
        Some(Object::Reference(id)) => Slot::Reference(*id),
        Some(Object::Dictionary(_)) => Slot::Inline,
        _ => Slot::Missing,
    };
    match slot {
        Slot::Reference(id) => {
            let valid = matches!(document.objects.get(&id), Some(Object::Dictionary(_)));
            if !valid {
                document
                    .objects
                    .insert(id, Object::Dictionary(Dictionary::new()));
            }
            document
                .objects
                .get_mut(&id)
                .and_then(|object| object.as_dict_mut().ok())
                .expect("Info reference was normalised to a dictionary")
        }
        Slot::Inline => match document.trailer.get_mut(b"Info") {
            Ok(Object::Dictionary(dict)) => dict,
            _ => unreachable!("Info slot was classified as inline"),
        },
        Slot::Missing => {
            let id = document.add_object(Dictionary::new());
            document.trailer.set("Info", Object::Reference(id));
            document
                .objects
                .get_mut(&id)
                .and_then(|object| object.as_dict_mut().ok())
                .expect("freshly added Info object is a dictionary")
        }
    }
}

/// Encodes a PDF text string: ASCII stays a literal, everything else is
/// UTF-16BE with a BOM in hexadecimal form.
pub(crate) fn text_object(value: &str) -> Object {
    if value.is_ascii() {
        Object::String(
            PdfString::new(value.as_bytes().to_vec()),
            StringFormat::Literal,
        )
    } else {
        let mut bytes = vec![0xFE, 0xFF];
        for unit in value.encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(PdfString::new(bytes), StringFormat::Hexadecimal)
    }
}

fn set_text(dict: &mut Dictionary, key: &str, value: &str) {
    dict.set(key, text_object(value));
}

fn set_date(dict: &mut Dictionary, key: &str, value: &str) -> Result<(), WriteError> {
    let date = pdf_date_from_iso(value)
        .ok_or_else(|| WriteError::Edit(format!("invalid PDF date {value:?}")))?;
    set_text(dict, key, &format_pdf_date(&date));
    Ok(())
}

#[cfg(feature = "edit")]
/// Replaces (or creates) the catalog `/Metadata` stream.  The packet is stored
/// uncompressed (no `/Filter`) and the stream keeps its required
/// `/Type /Metadata /Subtype /XML`.
#[cfg(feature = "edit")]
pub fn set_xmp_packet(document: &mut Document, packet: &str) -> Result<(), WriteError> {
    let existing = {
        let catalog = document
            .catalog()
            .map_err(|error| WriteError::Edit(error.to_string()))?;
        match catalog.get_opt(b"Metadata") {
            Some(Object::Reference(id))
                if matches!(document.objects.get(id), Some(Object::Stream(_))) =>
            {
                Some(*id)
            }
            _ => None,
        }
    };
    let id = match existing {
        Some(id) => id,
        None => {
            let stream = Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                packet.as_bytes().to_vec(),
            )
            .with_compression(false);
            let id = document.add_object(stream);
            document
                .catalog_mut()
                .map_err(|error| WriteError::Edit(error.to_string()))?
                .set("Metadata", Object::Reference(id));
            id
        }
    };
    let stream = document
        .objects
        .get_mut(&id)
        .and_then(|object| object.as_stream_mut().ok())
        .ok_or_else(|| WriteError::Edit("Metadata is not a stream".to_string()))?;
    stream.dict.set("Type", "Metadata");
    stream.dict.set("Subtype", "XML");
    stream.set_plain_content(packet.as_bytes().to_vec());
    stream.allows_compression = false;
    Ok(())
}

#[cfg(feature = "edit")]
/// Rebuilds the XMP packet from the current `/Info` values so the two sources
/// cannot disagree.
#[cfg(feature = "edit")]
pub fn sync_xmp_from_info(document: &mut Document) -> Result<(), WriteError> {
    let metadata = torcular_content::document_metadata(document);
    let packet = minimal_xmp(&metadata);
    set_xmp_packet(document, &packet)
}

fn minimal_xmp(metadata: &torcular_content::DocumentMetadata) -> String {
    let mut packet = String::from(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
         <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
         <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
         <rdf:Description rdf:about=\"\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:pdf=\"http://ns.adobe.com/pdf/1.3/\" \
         xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">\n",
    );
    if let Some(title) = &metadata.title {
        packet.push_str(&format!(
            "  <dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:title>\n",
            escape_xml(title)
        ));
    }
    if let Some(author) = &metadata.author {
        packet.push_str(&format!(
            "  <dc:creator><rdf:Seq><rdf:li>{}</rdf:li></rdf:Seq></dc:creator>\n",
            escape_xml(author)
        ));
    }
    if let Some(subject) = &metadata.subject {
        packet.push_str(&format!(
            "  <dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:description>\n",
            escape_xml(subject)
        ));
    }
    if let Some(keywords) = &metadata.keywords {
        packet.push_str(&format!(
            "  <pdf:Keywords>{}</pdf:Keywords>\n",
            escape_xml(keywords)
        ));
    }
    if let Some(producer) = &metadata.producer {
        packet.push_str(&format!(
            "  <pdf:Producer>{}</pdf:Producer>\n",
            escape_xml(producer)
        ));
    }
    if let Some(date) = &metadata.creation_date {
        packet.push_str(&format!(
            "  <xmp:CreateDate>{}</xmp:CreateDate>\n",
            escape_xml(&iso_date(date))
        ));
    }
    if let Some(date) = &metadata.modification_date {
        packet.push_str(&format!(
            "  <xmp:ModifyDate>{}</xmp:ModifyDate>\n",
            escape_xml(&iso_date(date))
        ));
    }
    packet.push_str("  </rdf:Description>\n</rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>");
    packet
}

fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// XMP dates are ISO 8601.  A `/Info` date that parses is re-expressed; one
/// that does not is copied verbatim.
fn iso_date(value: &str) -> String {
    match parse_pdf_date(value) {
        Some(date) => format_iso_date(&date),
        None => value.to_string(),
    }
}

#[cfg(feature = "edit")]
/// Runs `edit` against the parsed object graph and saves through the shared
/// edit transaction (full rewrite, no incremental update).
#[cfg(feature = "edit")]
pub fn write_with_metadata(
    input: &PdfFile,
    edit: impl FnOnce(&mut Document) -> Result<(), WriteError>,
) -> Result<Vec<u8>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    edit(&mut document)?;
    let transaction = crate::edit::EditTransaction::from_file(&mut document, input);
    transaction
        .save(crate::edit::SaveMode::Full)
        .map_err(WriteError::from)
}

/// Formats a PDF date: `D:YYYYMMDDHHmmSSZ` for UTC, `…±HH'mm'` otherwise.
pub fn format_pdf_date(date: &PdfDate) -> String {
    let base = format!(
        "D:{:04}{:02}{:02}{:02}{:02}{:02}",
        date.year, date.month, date.day, date.hour, date.minute, date.second
    );
    if date.offset_minutes == 0 {
        return format!("{base}Z");
    }
    let sign = if date.offset_minutes < 0 { '-' } else { '+' };
    let minutes = date.offset_minutes.unsigned_abs();
    format!("{base}{sign}{:02}'{:02}'", minutes / 60, minutes % 60)
}

fn format_iso_date(date: &PdfDate) -> String {
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        date.year, date.month, date.day, date.hour, date.minute, date.second
    );
    if date.offset_minutes == 0 {
        return format!("{base}Z");
    }
    let sign = if date.offset_minutes < 0 { '-' } else { '+' };
    let minutes = date.offset_minutes.unsigned_abs();
    format!("{base}{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Parses a `D:…` PDF date.  Missing trailing fields default to zero; a
/// missing offset is UTC.
pub fn parse_pdf_date(text: &str) -> Option<PdfDate> {
    let rest = text.trim().strip_prefix("D:")?;
    let bytes = rest.as_bytes();
    let mut index = 0;
    let mut next = |width: usize| -> Option<u32> {
        let end = index + width;
        if end > bytes.len() {
            return None;
        }
        let digits = &bytes[index..end];
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        index = end;
        Some(
            digits
                .iter()
                .fold(0u32, |acc, d| acc * 10 + u32::from(d - b'0')),
        )
    };
    let year = next(4)? as i32;
    let month = next(2).unwrap_or(0) as u8;
    let day = next(2).unwrap_or(0) as u8;
    let hour = next(2).unwrap_or(0) as u8;
    let minute = next(2).unwrap_or(0) as u8;
    let second = next(2).unwrap_or(0) as u8;
    let offset_minutes = match bytes.get(index).copied() {
        Some(b'Z') | None => 0,
        Some(b'+' | b'-') => parse_offset(&rest[index..])?,
        Some(_) => return None,
    };
    if !(1..=12).contains(&month.max(1)) || day > 31 || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(PdfDate {
        year,
        month: month.max(1),
        day: day.max(1),
        hour,
        minute,
        second,
        offset_minutes,
    })
}

fn parse_offset(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    let sign = match bytes.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &text[1..];
    let body = body.strip_suffix('\'').unwrap_or(body);
    let (hours, minutes) = match body.split_once('\'') {
        Some((hours, minutes)) => (hours, minutes),
        None => match body.split_once(':') {
            Some((hours, minutes)) => (hours, minutes),
            None => {
                if body.len() >= 4 {
                    (&body[..2], &body[2..4])
                } else {
                    (body, "")
                }
            }
        },
    };
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = if minutes.is_empty() {
        0
    } else {
        minutes.parse().ok()?
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

/// Parses an ISO 8601 date or an already-PDF `D:…` date into a [`PdfDate`].
///
/// Accepted shapes: `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`, an optional
/// fractional second, and a trailing `Z` or `±HH:MM` / `±HHMM` offset.
pub fn pdf_date_from_iso(text: &str) -> Option<PdfDate> {
    let text = text.trim();
    if text.starts_with("D:") {
        return parse_pdf_date(text);
    }
    let (date_part, rest) = match text.find(['T', ' ']) {
        Some(index) => (&text[..index], &text[index + 1..]),
        None => (text, ""),
    };
    let mut date_iter = date_part.split('-');
    let year: i32 = date_iter.next()?.parse().ok()?;
    let month = match date_iter.next() {
        Some(value) => value.parse::<u8>().ok()?,
        None => 1,
    };
    let day = match date_iter.next() {
        Some(value) => value.parse::<u8>().ok()?,
        None => 1,
    };
    let (time_part, offset_minutes) = split_iso_offset(rest)?;
    let (hour, minute, second) = if time_part.is_empty() {
        (0, 0, 0)
    } else {
        let mut time_iter = time_part.split(':');
        let hour = time_iter.next()?.parse::<u8>().ok()?;
        let minute = match time_iter.next() {
            Some(value) => value.parse::<u8>().ok()?,
            None => 0,
        };
        let second = match time_iter.next() {
            Some(value) => value.split('.').next()?.parse::<u8>().ok()?,
            None => 0,
        };
        (hour, minute, second)
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some(PdfDate {
        year,
        month,
        day,
        hour,
        minute,
        second,
        offset_minutes,
    })
}

fn split_iso_offset(rest: &str) -> Option<(&str, i32)> {
    if let Some(stripped) = rest.strip_suffix('Z') {
        return Some((stripped, 0));
    }
    if let Some(position) = rest.rfind(['+', '-']) {
        let (time, offset) = rest.split_at(position);
        return Some((time, parse_offset(offset)?));
    }
    Some((rest, 0))
}

#[cfg(all(test, feature = "edit"))]
mod tests {
    use super::*;
    use torcular_content::{document_metadata, xmp_packet};
    use torcular_syntax::lopdf::{dictionary, Document};
    use torcular_syntax::PdfFile;

    /// The pre-A3 implementation, kept for one commit to prove byte identity.
    fn legacy_write_with_metadata(
        input: &PdfFile,
        edit: impl FnOnce(&mut Document) -> Result<(), WriteError>,
    ) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        edit(&mut document)?;
        crate::edit::EditTransaction::save_document(document, input, None)
            .map_err(crate::WriteError::from)
    }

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
        let info = document.add_object(dictionary! {
            "Title" => Object::string_literal("Original title".as_bytes().to_vec()),
            "Author" => Object::string_literal("Original author".as_bytes().to_vec()),
            "Producer" => Object::string_literal("original producer".as_bytes().to_vec()),
        });
        document.trailer.set("Info", Object::Reference(info));
        let packet = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
                      <x:xmpmeta><rdf:RDF><rdf:Description>\
                      <dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">Original title</rdf:li></rdf:Alt></dc:title>\
                      <pdf:Producer>original producer</pdf:Producer>\
                      </rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>";
        let stream = document.add_object(
            Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                packet.as_bytes().to_vec(),
            )
            .with_compression(false),
        );
        document
            .catalog_mut()
            .unwrap()
            .set("Metadata", Object::Reference(stream));
        document
    }

    fn saved(document: &mut Document) -> PdfFile {
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn info_dict(document: &torcular_syntax::Document) -> Dictionary {
        match document.trailer.get_opt(b"Info") {
            Some(Object::Reference(id)) => document.get_dictionary(*id).unwrap().clone(),
            Some(Object::Dictionary(dict)) => dict.clone(),
            _ => Dictionary::new(),
        }
    }

    #[test]
    fn empty_edits_leave_info_and_xmp_byte_identical() {
        let mut document = sample();
        let before_info = format!("{:?}", info_dict(&document));
        let before_xmp = xmp_packet(&document).unwrap();

        let file = saved(&mut document);
        let written = write_with_metadata(&file, |document| {
            set_document_info(document, &InfoEdits::default())
        })
        .unwrap();
        let reopened = PdfFile::from_bytes(written);
        let document = reopened.document().unwrap();

        assert_eq!(format!("{:?}", info_dict(&document)), before_info);
        assert_eq!(xmp_packet(&document).unwrap(), before_xmp);

        // A write that does nothing must still be a readable file.
        assert!(document.catalog().is_ok());
    }

    #[test]
    fn transaction_output_is_byte_identical_to_the_legacy_writer() {
        let mut document = sample();
        let file = saved(&mut document);
        let edits = InfoEdits {
            title: Some("Transaction title".to_string()),
            author: Some("Author".to_string()),
            ..InfoEdits::default()
        };
        let legacy =
            legacy_write_with_metadata(&file, |document| set_document_info(document, &edits))
                .unwrap();
        let migrated =
            write_with_metadata(&file, |document| set_document_info(document, &edits)).unwrap();
        assert_eq!(legacy, migrated);
    }

    #[test]
    fn setting_one_key_leaves_others_and_xmp_alone() {
        let mut document = sample();
        let before_xmp = xmp_packet(&document).unwrap();
        let before = info_dict(&document);

        let file = saved(&mut document);
        let edits = InfoEdits {
            title: Some("New title".to_string()),
            ..InfoEdits::default()
        };
        let written =
            write_with_metadata(&file, |document| set_document_info(document, &edits)).unwrap();
        let reopened = PdfFile::from_bytes(written);
        let document = reopened.document().unwrap();

        let after = info_dict(&document);
        assert_eq!(after.get(b"Title").unwrap().as_str().unwrap(), b"New title");
        assert_eq!(
            after.get(b"Author").unwrap().as_str().unwrap(),
            before.get(b"Author").unwrap().as_str().unwrap()
        );
        assert_eq!(
            after.get(b"Producer").unwrap().as_str().unwrap(),
            before.get(b"Producer").unwrap().as_str().unwrap()
        );
        let keys_before = before.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        let keys_after = after.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        assert_eq!(keys_before, keys_after);
        assert_eq!(xmp_packet(&document).unwrap(), before_xmp);

        let metadata = document_metadata(&document);
        assert_eq!(metadata.title.as_deref(), Some("New title"));
        assert_eq!(metadata.author.as_deref(), Some("Original author"));
    }

    #[test]
    fn non_ascii_value_round_trips_as_utf16() {
        let mut document = sample();
        let file = saved(&mut document);
        let edits = InfoEdits {
            title: Some("标题".to_string()),
            ..InfoEdits::default()
        };
        let written =
            write_with_metadata(&file, |document| set_document_info(document, &edits)).unwrap();
        let reopened = PdfFile::from_bytes(written);
        let document = reopened.document().unwrap();

        let dict = info_dict(&document);
        let Object::String(bytes, format) = dict.get(b"Title").unwrap() else {
            panic!("Title is not a string");
        };
        assert_eq!(*format, StringFormat::Hexadecimal);
        assert_eq!(&bytes.as_slice()[..2], &[0xFE, 0xFF]);
        assert_eq!(document_metadata(&document).title.as_deref(), Some("标题"));
    }

    #[test]
    fn dates_serialise_and_parse_back() {
        let date = pdf_date_from_iso("2024-01-02T03:04:05Z").unwrap();
        assert_eq!(date.offset_minutes, 0);
        assert_eq!(format_pdf_date(&date), "D:20240102030405Z");
        assert_eq!(parse_pdf_date("D:20240102030405Z"), Some(date));

        let offset = pdf_date_from_iso("2024-01-02T03:04:05+02:30").unwrap();
        assert_eq!(format_pdf_date(&offset), "D:20240102030405+02'30'");
        assert_eq!(parse_pdf_date("D:20240102030405+02'30'"), Some(offset));

        let negative = pdf_date_from_iso("2024-01-02T03:04:05-05:00").unwrap();
        assert_eq!(format_pdf_date(&negative), "D:20240102030405-05'00'");
        assert_eq!(parse_pdf_date("D:20240102030405-05'00'"), Some(negative));
    }

    #[test]
    fn date_edit_round_trips_through_the_writer() {
        let mut document = sample();
        let before_xmp = xmp_packet(&document).unwrap();
        let file = saved(&mut document);
        let edits = InfoEdits {
            creation_date: Some("2024-01-02T03:04:05Z".to_string()),
            ..InfoEdits::default()
        };
        let written =
            write_with_metadata(&file, |document| set_document_info(document, &edits)).unwrap();
        let reopened = PdfFile::from_bytes(written);
        let document = reopened.document().unwrap();

        let metadata = document_metadata(&document);
        assert_eq!(metadata.creation_date.as_deref(), Some("D:20240102030405Z"));
        assert_eq!(xmp_packet(&document).unwrap(), before_xmp);
    }

    #[test]
    fn set_xmp_packet_replaces_the_stream() {
        let mut document = sample();
        let packet = "<x:xmpmeta><rdf:RDF>replacement</rdf:RDF></x:xmpmeta>";
        set_xmp_packet(&mut document, packet).unwrap();

        let catalog = document.catalog().unwrap();
        let stream = match catalog.get(b"Metadata").unwrap() {
            Object::Reference(id) => document.get_object(*id).unwrap().as_stream().unwrap(),
            Object::Stream(stream) => stream,
            other => panic!("Metadata is {other:?}"),
        };
        assert_eq!(
            stream.dict.get(b"Type").unwrap().as_name().unwrap(),
            b"Metadata"
        );
        assert_eq!(
            stream.dict.get(b"Subtype").unwrap().as_name().unwrap(),
            b"XML"
        );
        assert!(stream.dict.get(b"Filter").is_err());
        assert_eq!(stream.get_plain_content().unwrap(), packet.as_bytes());

        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reopened = PdfFile::from_bytes(bytes);
        let document = reopened.document().unwrap();
        assert_eq!(xmp_packet(&document).as_deref(), Some(packet));
    }

    #[test]
    fn set_xmp_packet_creates_a_stream_when_missing() {
        let mut document = Document::new();
        empty_catalog(&mut document);
        set_xmp_packet(&mut document, "<x:xmpmeta/>").unwrap();
        assert_eq!(xmp_packet(&document).as_deref(), Some("<x:xmpmeta/>"));
    }

    #[test]
    fn sync_xmp_from_info_regenerates_a_parsable_packet() {
        let mut document = sample();
        let before_xmp = xmp_packet(&document).unwrap();
        let edits = InfoEdits {
            title: Some("Synced title".to_string()),
            author: Some("Synced author".to_string()),
            subject: Some("Synced subject".to_string()),
            keywords: Some("alpha, beta".to_string()),
            producer: Some("torcular".to_string()),
            ..InfoEdits::default()
        };
        set_document_info(&mut document, &edits).unwrap();
        sync_xmp_from_info(&mut document).unwrap();

        let packet = xmp_packet(&document).unwrap();
        assert_ne!(packet, before_xmp);
        let parsed = torcular_content::parse_xmp(&packet);
        assert_eq!(parsed.title.as_deref(), Some("Synced title"));
        assert_eq!(parsed.author.as_deref(), Some("Synced author"));
        assert_eq!(parsed.subject.as_deref(), Some("Synced subject"));
        assert_eq!(parsed.keywords.as_deref(), Some("alpha, beta"));
        assert_eq!(parsed.producer.as_deref(), Some("torcular"));

        // The merged reader still prefers /Info and agrees with the packet.
        let metadata = document_metadata(&document);
        assert_eq!(metadata.title.as_deref(), Some("Synced title"));
        assert_eq!(metadata.author.as_deref(), Some("Synced author"));
    }
}

//! W — the PDF writer and editor.
//!
//! The writer edits the object graph and serialises it.  It deliberately does
//! not consume the renderer's display list: incremental updates, signatures,
//! annotations and metadata all need the original object structure.

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, IncrementalDocument, Object, PdfFile, PdfVersion, SaveOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMode {
    /// Renumbering and compaction are allowed.
    Full,
    /// The original file prefix is preserved byte-for-byte.
    Incremental,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOptions {
    pub mode: WriteMode,
    pub preserve_signatures: bool,
    pub compress_streams: bool,
    pub object_streams: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            mode: WriteMode::Incremental,
            preserve_signatures: true,
            compress_streams: true,
            object_streams: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The requested operation is not implemented yet.
    NotImplemented(&'static str),
    /// The writer refuses to invalidate a signature.
    WouldInvalidateSignature,
    /// The input is not a PDF.
    NotPdf,
    /// The input could not be parsed.
    Parse(String),
    /// The serialiser failed.
    Serialize(String),
    /// The edit could not be applied.
    Edit(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented(what) => write!(f, "not implemented: {what}"),
            Self::WouldInvalidateSignature => write!(f, "would invalidate a signature"),
            Self::NotPdf => write!(f, "not a PDF file"),
            Self::Parse(message) => write!(f, "parse failed: {message}"),
            Self::Serialize(message) => write!(f, "serialise failed: {message}"),
            Self::Edit(message) => write!(f, "edit failed: {message}"),
        }
    }
}

impl std::error::Error for WriteError {}

/// One translated string to draw over an existing page.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayText {
    /// 1-based page number.
    pub page: u32,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub text: String,
}

/// The writer facade.  The object graph and edit API are the next slice; this
/// type fixes the mode and error boundary.
pub struct PdfWriter;

fn has_signature(document: &Document) -> bool {
    document.objects.values().any(|object| match object {
        torcular_syntax::Object::Dictionary(dict) => {
            dict.has(b"ByteRange") || dict.has_type(b"Sig")
        }
        torcular_syntax::Object::Stream(stream) => {
            stream.dict.has(b"ByteRange") || stream.dict.has_type(b"Sig")
        }
        _ => false,
    })
}

impl PdfWriter {
    pub fn write(&self, input: &PdfFile, opts: &WriteOptions) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;

        match opts.mode {
            WriteMode::Full => {
                if opts.preserve_signatures && has_signature(&document) {
                    return Err(WriteError::WouldInvalidateSignature);
                }
                let mut output = Vec::new();
                let save_options = SaveOptions {
                    use_object_streams: opts.object_streams,
                    use_xref_streams: opts.object_streams,
                    ..SaveOptions::default()
                };
                let mut document = document;
                document
                    .save_with_options(&mut output, save_options)
                    .map_err(|error| WriteError::Serialize(error.to_string()))?;
                Ok(output)
            }
            WriteMode::Incremental => {
                let mut document = IncrementalDocument::create_from(input.bytes.clone(), document);
                let mut output = Vec::new();
                document
                    .save_to(&mut output)
                    .map_err(|error| WriteError::Serialize(error.to_string()))?;
                Ok(output)
            }
        }
    }

    /// Appends a text overlay to an existing PDF and returns a full rewrite.
    ///
    /// This is the first translation write-back primitive: it uses the
    /// standard Helvetica font for ASCII/WinAnsi text and leaves the original
    /// content stream intact.  CJK/embedded-font overlays are a later slice.
    pub fn append_text_overlay(
        input: &PdfFile,
        items: &[OverlayText],
    ) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let pages = document.get_pages();

        for item in items {
            let page_id = *pages
                .get(&item.page)
                .ok_or_else(|| WriteError::Edit(format!("page {} not found", item.page)))?;
            ensure_overlay_font(&mut document, page_id)?;
            let content = overlay_content(item)?;
            let stream = document.add_object(Stream::new(dictionary! {}, content));
            append_page_content(&mut document, page_id, stream)?;
        }

        let mut output = Vec::new();
        document
            .save_to(&mut output)
            .map_err(|error| WriteError::Serialize(error.to_string()))?;
        Ok(output)
    }

    /// The header a fresh file would use.  Kept here so the writer owns the
    /// version contract.
    pub fn header(version: PdfVersion) -> String {
        format!("%PDF-{}.{}\n", version.major, version.minor)
    }
}

fn overlay_content(item: &OverlayText) -> Result<Vec<u8>, WriteError> {
    let operations = vec![
        Operation::new("q", vec![]),
        Operation::new("BT", vec![]),
        Operation::new(
            "Tf",
            vec![
                Object::Name(b"FOverlay".to_vec()),
                Object::Real(item.size.max(0.1)),
            ],
        ),
        Operation::new(
            "Tm",
            vec![
                Object::Real(1.0),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(1.0),
                Object::Real(item.x),
                Object::Real(item.y),
            ],
        ),
        Operation::new("Tj", vec![Object::string_literal(item.text.as_bytes())]),
        Operation::new("ET", vec![]),
        Operation::new("Q", vec![]),
    ];
    Content { operations }
        .encode()
        .map_err(|error| WriteError::Edit(error.to_string()))
}

fn ensure_overlay_font(document: &mut Document, page_id: ObjectId) -> Result<ObjectId, WriteError> {
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });

    let resources_id = document
        .get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"Resources").and_then(Object::as_reference).ok());

    if let Some(resources_id) = resources_id {
        let font_ref = document
            .get_dictionary(resources_id)
            .ok()
            .and_then(|resources| resources.get(b"Font").and_then(Object::as_reference).ok());
        if let Some(font_ref) = font_ref {
            document
                .get_dictionary_mut(font_ref)
                .map_err(|error| WriteError::Edit(error.to_string()))?
                .set(b"FOverlay", font_id);
        } else {
            let resources = document
                .get_dictionary_mut(resources_id)
                .map_err(|error| WriteError::Edit(error.to_string()))?;
            if !resources.has(b"Font") {
                resources.set(b"Font", Dictionary::new());
            }
            resources
                .get_mut(b"Font")
                .and_then(Object::as_dict_mut)
                .map_err(|error| WriteError::Edit(error.to_string()))?
                .set(b"FOverlay", font_id);
        }
        return Ok(font_id);
    }

    let font_ref = document
        .get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"Resources").ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|resources| resources.get(b"Font").and_then(Object::as_reference).ok());
    if let Some(font_ref) = font_ref {
        document
            .get_dictionary_mut(font_ref)
            .map_err(|error| WriteError::Edit(error.to_string()))?
            .set(b"FOverlay", font_id);
        return Ok(font_id);
    }

    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    if !page.has(b"Resources") {
        page.set(b"Resources", Dictionary::new());
    }
    let resources = page
        .get_mut(b"Resources")
        .and_then(Object::as_dict_mut)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    if !resources.has(b"Font") {
        resources.set(b"Font", Dictionary::new());
    }
    resources
        .get_mut(b"Font")
        .and_then(Object::as_dict_mut)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .set(b"FOverlay", font_id);
    Ok(font_id)
}

fn append_page_content(
    document: &mut Document,
    page_id: ObjectId,
    content_id: ObjectId,
) -> Result<(), WriteError> {
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let existing = page.get(b"Contents").ok().cloned();
    let contents = match existing {
        Some(Object::Array(mut array)) => {
            array.push(Object::Reference(content_id));
            Object::Array(array)
        }
        Some(Object::Reference(id)) => {
            Object::Array(vec![Object::Reference(id), Object::Reference(content_id)])
        }
        Some(other) => Object::Array(vec![other, Object::Reference(content_id)]),
        None => Object::Reference(content_id),
    };
    page.set(b"Contents", contents);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn sample_pdf() -> Vec<u8> {
        use torcular_syntax::lopdf::dictionary;

        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![torcular_syntax::Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document
            .objects
            .insert(pages_id, torcular_syntax::Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn rejects_non_pdf() {
        let writer = PdfWriter;
        let err = writer
            .write(
                &PdfFile::from_bytes(b"nope".to_vec()),
                &WriteOptions::default(),
            )
            .unwrap_err();
        assert_eq!(err, WriteError::NotPdf);
    }

    #[test]
    fn incremental_is_the_default() {
        assert_eq!(WriteOptions::default().mode, WriteMode::Incremental);
    }

    #[test]
    fn header_is_written_from_the_version() {
        assert_eq!(
            PdfWriter::header(PdfVersion { major: 2, minor: 0 }),
            "%PDF-2.0\n"
        );
    }

    #[test]
    fn full_write_produces_a_readable_pdf() {
        let input = PdfFile::from_bytes(sample_pdf());
        let output = PdfWriter
            .write(
                &input,
                &WriteOptions {
                    mode: WriteMode::Full,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        assert!(output.starts_with(b"%PDF-"));
        let reparsed = Document::load_mem(&output).unwrap();
        assert_eq!(reparsed.get_pages().len(), 1);
    }

    #[test]
    fn full_write_refuses_to_invalidate_a_signature() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        document.add_object(dictionary! {
            "Type" => "Sig",
            "ByteRange" => vec![0.into(), 0.into(), 0.into(), 0.into()],
        });
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let err = PdfWriter
            .write(
                &input,
                &WriteOptions {
                    mode: WriteMode::Full,
                    ..WriteOptions::default()
                },
            )
            .unwrap_err();
        assert_eq!(err, WriteError::WouldInvalidateSignature);
    }

    #[test]
    fn a_text_overlay_is_appended_to_the_page() {
        let input = PdfFile::from_bytes(sample_pdf());
        let output = PdfWriter::append_text_overlay(
            &input,
            &[OverlayText {
                page: 1,
                x: 100.0,
                y: 200.0,
                size: 12.0,
                text: "Hello".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("FOverlay"));
        assert!(text.contains("Hello"));
    }

    #[test]
    fn incremental_write_preserves_the_input_prefix() {
        let bytes = sample_pdf();
        let input = PdfFile::from_bytes(bytes.clone());
        let output = PdfWriter.write(&input, &WriteOptions::default()).unwrap();
        assert_eq!(&output[..bytes.len()], &bytes[..]);
        let reparsed = Document::load_mem(&output).unwrap();
        assert_eq!(reparsed.get_pages().len(), 1);
    }
}

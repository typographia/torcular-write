//! W — the PDF writer and editor.
//!
//! The writer edits the object graph and serialises it.  It deliberately does
//! not consume the renderer's display list: incremental updates, signatures,
//! annotations and metadata all need the original object structure.

use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, MetadataProvider};
use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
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

/// Measures a string with a TrueType font at `size` points, in points.
/// Returns `None` when the font or a glyph cannot be resolved.
pub fn measure_text_width(font_data: &[u8], text: &str, size: f64) -> Option<f64> {
    let font = FontRef::new(font_data).ok()?;
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let mut width = 0.0;
    for ch in text.chars() {
        let gid = font.charmap().map(ch)?;
        width += f64::from(metrics.advance_width(gid)?) * size / 1000.0;
    }
    Some(width)
}

/// One translated string to draw over an existing page.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayText {
    /// 1-based page number.
    pub page: u32,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub text: String,
    /// Optional opaque background `[x, y, width, height]` in PDF points.
    pub cover: Option<[f32; 4]>,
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

    /// Appends a text overlay using an embedded TrueType font.  This is the
    /// CJK-capable path: the font is embedded as a Type0/CIDFontType2 with an
    /// Identity-H encoding and a generated ToUnicode map.
    pub fn append_text_overlay_with_font(
        input: &PdfFile,
        items: &[OverlayText],
        font_data: &[u8],
    ) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let font = FontRef::new(font_data)
            .map_err(|error| WriteError::Edit(format!("font parse failed: {error}")))?;
        let missing: Vec<char> = items
            .iter()
            .flat_map(|item| item.text.chars())
            .filter(|ch| !ch.is_whitespace() && font.charmap().map(*ch).is_none())
            .collect();
        if !missing.is_empty() {
            return Err(WriteError::Edit(format!(
                "font does not cover: {}",
                missing.into_iter().collect::<String>()
            )));
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let (font_id, remapper) = create_cjk_font(&mut document, font_data, items, &font)?;
        let pages = document.get_pages();

        for item in items {
            let page_id = *pages
                .get(&item.page)
                .ok_or_else(|| WriteError::Edit(format!("page {} not found", item.page)))?;
            add_font_resource(&mut document, page_id, font_id)?;
            let content = overlay_content_cjk(item, &font, &remapper)?;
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

fn create_cjk_font(
    document: &mut Document,
    font_data: &[u8],
    items: &[OverlayText],
    font: &FontRef<'_>,
) -> Result<(ObjectId, subsetter::GlyphRemapper), WriteError> {
    let mut glyphs = std::collections::BTreeMap::<u16, char>::new();
    for item in items {
        for ch in item.text.chars() {
            if let Some(gid) = font.charmap().map(ch) {
                glyphs.entry(gid.to_u32() as u16).or_insert(ch);
            }
        }
    }

    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let mut remapper = subsetter::GlyphRemapper::new();
    for gid in glyphs.keys() {
        remapper.remap(*gid);
    }
    let subset_data = subsetter::subset(font_data, 0, &remapper)
        .map_err(|error| WriteError::Edit(format!("font subset failed: {error}")))?;

    let mut widths = Vec::new();
    let mut remapped_glyphs = std::collections::BTreeMap::new();
    for (old_gid, ch) in &glyphs {
        let Some(new_gid) = remapper.get(*old_gid) else {
            continue;
        };
        let width = metrics
            .advance_width(skrifa::GlyphId::new(u32::from(*old_gid)))
            .unwrap_or(1000.0)
            .round();
        widths.push(Object::Integer(i64::from(new_gid)));
        widths.push(Object::Array(vec![Object::Real(width)]));
        remapped_glyphs.insert(new_gid, *ch);
    }

    let font_file_id = document.add_object(Stream::new(
        dictionary! {
            "Length1" => subset_data.len() as i64,
        },
        subset_data,
    ));
    let descriptor_id = document.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "CJKOverlay",
        "Flags" => 4,
        "FontBBox" => vec![
            Object::Integer(-1000),
            Object::Integer(-1000),
            Object::Integer(3000),
            Object::Integer(3000),
        ],
        "ItalicAngle" => 0,
        "Ascent" => 1000,
        "Descent" => -300,
        "CapHeight" => 700,
        "StemV" => 80,
        "FontFile2" => font_file_id,
    });
    let cid_font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "CJKOverlay",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal(b"Adobe".to_vec()),
            "Ordering" => Object::string_literal(b"Identity".to_vec()),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW" => 1000,
        "W" => Object::Array(widths),
        "CIDToGIDMap" => "Identity",
    });

    let cmap = to_unicode_cmap(&remapped_glyphs);
    let cmap_id = document.add_object(Stream::new(dictionary! {}, cmap));
    let type0_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "CJKOverlay",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(cid_font_id)],
        "ToUnicode" => cmap_id,
    });
    Ok((type0_id, remapper))
}

fn to_unicode_cmap(glyphs: &std::collections::BTreeMap<u16, char>) -> Vec<u8> {
    let mut text = String::from(
        "/CIDInit /ProcSet findresource begin\n         12 dict begin\n         begincmap\n         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n         /CMapName /Adobe-Identity-UCS def\n         /CMapType 2 def\n         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for chunk in glyphs.iter().collect::<Vec<_>>().chunks(100) {
        text.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (gid, ch) in chunk {
            let units: Vec<u16> = ch.to_string().encode_utf16().collect();
            let hex: String = units.iter().map(|unit| format!("{unit:04X}")).collect();
            text.push_str(&format!("<{gid:04X}> <{hex}>\n"));
        }
        text.push_str("endbfchar\n");
    }
    text.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    text.into_bytes()
}

fn overlay_content_cjk(
    item: &OverlayText,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
) -> Result<Vec<u8>, WriteError> {
    let mut bytes = Vec::new();
    for ch in item.text.chars() {
        let old_gid = font.charmap().map(ch).unwrap_or(skrifa::GlyphId::NOTDEF);
        let gid = remapper.get(old_gid.to_u32() as u16).unwrap_or(0);
        bytes.extend_from_slice(&gid.to_be_bytes());
    }
    let mut operations = cover_operations(item.cover);
    operations.extend([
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
        Operation::new("Tj", vec![Object::String(bytes, StringFormat::Hexadecimal)]),
        Operation::new("ET", vec![]),
        Operation::new("Q", vec![]),
    ]);
    Content { operations }
        .encode()
        .map_err(|error| WriteError::Edit(error.to_string()))
}

fn cover_operations(cover: Option<[f32; 4]>) -> Vec<Operation> {
    let Some([x, y, width, height]) = cover else {
        return Vec::new();
    };
    vec![
        Operation::new("q", vec![]),
        Operation::new(
            "rg",
            vec![Object::Real(1.0), Object::Real(1.0), Object::Real(1.0)],
        ),
        Operation::new(
            "re",
            vec![
                Object::Real(x),
                Object::Real(y),
                Object::Real(width.max(0.0)),
                Object::Real(height.max(0.0)),
            ],
        ),
        Operation::new("f", vec![]),
        Operation::new("Q", vec![]),
    ]
}

fn overlay_content(item: &OverlayText) -> Result<Vec<u8>, WriteError> {
    let mut operations = cover_operations(item.cover);
    operations.extend([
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
    ]);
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
    add_font_resource(document, page_id, font_id)?;
    Ok(font_id)
}

fn add_font_resource(
    document: &mut Document,
    page_id: ObjectId,
    font_id: ObjectId,
) -> Result<(), WriteError> {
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
        return Ok(());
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
        return Ok(());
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
    Ok(())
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
                cover: None,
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

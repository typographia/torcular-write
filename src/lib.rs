//! W — the PDF writer and editor.
//!
//! The writer edits the object graph and serialises it.  It deliberately does
//! not consume the renderer's display list: incremental updates, signatures,
//! annotations and metadata all need the original object structure.
#[cfg(feature = "edit")]
pub mod annot_model;
#[cfg(feature = "edit")]
pub mod annot_spec;
pub mod annotation;
#[cfg(feature = "edit")]
pub mod attachments;
mod content_edit;
#[cfg(feature = "docmodel")]
pub mod docmodel_overlay;
#[cfg(feature = "edit")]
pub mod document_edit;
pub mod edit;
mod errors;
#[cfg(feature = "edit")]
pub mod watermark;
use crate::edit::EditTransaction;
#[cfg(feature = "edit")]
pub mod field_spec;
#[cfg(feature = "edit")]
pub mod form_mutate;
#[cfg(feature = "edit")]
pub mod form_ocg;
pub mod formfill;
pub mod formula;
#[cfg(feature = "edit")]
pub mod icons;
mod image_embed;
#[cfg(feature = "edit")]
pub mod linearize;
pub mod llm;
pub mod metadata;
#[cfg(feature = "edit")]
pub mod optimize;
#[cfg(feature = "edit")]
mod optimize_images;
#[cfg(feature = "edit")]
pub mod outline;
#[cfg(feature = "edit")]
pub mod pages;
#[cfg(feature = "edit")]
pub mod preflight;
#[cfg(feature = "edit")]
pub mod protect;
#[cfg(feature = "edit")]
pub mod redact;
#[cfg(feature = "edit")]
pub mod sanitize;
mod select;
pub mod shaping;
#[cfg(feature = "edit")]
pub mod sign;
#[cfg(feature = "edit")]
pub mod tagging;
pub mod translate;
pub mod xfa_datasets;
pub mod xfa_image;
pub mod xfa_pages;
#[cfg(feature = "edit")]
pub mod xfdf;

use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, MetadataProvider};
use std::collections::{BTreeMap, BTreeSet};
use torcular_content::{page_fonts_with_search, Font, FontSearch};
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
    /// The input is encrypted; writing encrypted output is not supported.
    EncryptedInput,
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
            Self::EncryptedInput => write!(
                f,
                "encrypted input cannot be rewritten (write-time crypto is not supported)"
            ),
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
///
/// Per-character advances only: no kerning, ligatures or script joining.  The
/// reflow layout measures through [`shaping::measure_text_width_shaped`], which
/// shapes first and falls back to this function.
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

/// Measures WinAnsi text with the standard Helvetica metrics.  Used by the
/// reflow policy when the caller does not supply an embedded font.
pub fn measure_standard_text_width(text: &str, size: f64) -> f64 {
    let mut font = Font::helvetica();
    font.win_ansi = true;
    text.chars()
        .map(|ch| match win_ansi_code(ch) {
            Some(code) => font.width(u32::from(code)) * font.font_matrix_a * size,
            None => size * 0.5,
        })
        .sum()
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
    /// Paint with shaped advances: a Type0/Identity-H run whose glyphs advance
    /// by `hmtx` gets per-glyph TJ adjustments so the ink width matches the
    /// shaped measurement.  Only plain one-to-one runs qualify; ligatures and
    /// joined scripts fall back to `Tj`.  Off (the default) is byte-identical
    /// to the unshaped writer.
    pub shaped: bool,
    /// Compress closing CJK punctuation by 0.5 em through TJ adjustments.
    pub punctuation_compression: bool,
    /// Marked-content id of the source line this text replaces.  When set,
    /// the writer wraps the painted text in `/P <</MCID m>> BDC … EMC` so a
    /// structure-order text extractor still finds it through the page's
    /// existing `/StructParents` / ParentTree.  `None` (the default) keeps
    /// the historical unmarked byte stream.
    pub mcid: Option<u32>,
}

/// What the surgical write did to one page, for the QA report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StrippedPageStats {
    /// 1-based page number.
    pub page: u32,
    pub stats: crate::translate::ClonePageStats,
}

/// Output of [`PdfWriter::append_text_overlay_surgical`]: the rewritten file
/// plus per-page strip statistics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurgicalWrite {
    pub bytes: Vec<u8>,
    pub pages: Vec<StrippedPageStats>,
}

/// One source string to replace in a page content stream.  Unlike
/// [`OverlayText`], this edits the original text operators instead of painting
/// a cover and a new run on top.
#[derive(Clone, Debug, PartialEq)]
pub struct TextReplacement {
    /// 1-based page number.
    pub page: u32,
    pub source: String,
    pub target: String,
}

/// A PDF text matrix in row-vector order `[a b c d e f]`.
type TextMatrix = [f64; 6];

const IDENTITY_MATRIX: TextMatrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

#[derive(Clone, Debug)]
struct EditTextState {
    font: Option<Font>,
    font_name: Option<Vec<u8>>,
    size: f64,
    h_scale: f64,
    char_spacing: f64,
    word_spacing: f64,
    /// Current text line matrix (`Tlm`).  Text-showing operators advance `Tm`
    /// but never `Tlm`, so `Tlm` is what the next `Td`/`T*` is relative to.
    line_matrix: TextMatrix,
    leading: f64,
}

impl Default for EditTextState {
    fn default() -> Self {
        Self {
            font: None,
            font_name: None,
            size: 0.0,
            h_scale: 1.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            line_matrix: IDENTITY_MATRIX,
            leading: 0.0,
        }
    }
}

fn matrix_operand(operation: &Operation, index: usize) -> Option<f64> {
    operation
        .operands
        .get(index)
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
        .filter(|value| value.is_finite())
}

fn translate_line_matrix(matrix: TextMatrix, tx: f64, ty: f64) -> TextMatrix {
    [
        matrix[0],
        matrix[1],
        matrix[2],
        matrix[3],
        matrix[0] * tx + matrix[2] * ty + matrix[4],
        matrix[1] * tx + matrix[3] * ty + matrix[5],
    ]
}

/// Applies a text-positioning operator to `state`.  Returns `true` when the
/// operator positions text and therefore may appear between two fragments of
/// the same line.
fn apply_text_positioning(operation: &Operation, state: &mut EditTextState) -> bool {
    match operation.operator.as_ref() {
        "BT" => {
            state.line_matrix = IDENTITY_MATRIX;
            true
        }
        "Tm" => {
            let mut matrix = IDENTITY_MATRIX;
            for (index, slot) in matrix.iter_mut().enumerate() {
                let Some(value) = matrix_operand(operation, index) else {
                    return true;
                };
                *slot = value;
            }
            state.line_matrix = matrix;
            true
        }
        "Td" | "TD" => {
            let tx = matrix_operand(operation, 0).unwrap_or(0.0);
            let ty = matrix_operand(operation, 1).unwrap_or(0.0);
            if operation.operator == "TD" {
                state.leading = -ty;
            }
            state.line_matrix = translate_line_matrix(state.line_matrix, tx, ty);
            true
        }
        "T*" => {
            state.line_matrix = translate_line_matrix(state.line_matrix, 0.0, -state.leading);
            true
        }
        "TL" => {
            state.leading = matrix_operand(operation, 0).unwrap_or(0.0);
            true
        }
        _ => false,
    }
}

/// Two text placements share a baseline when their text-space linear part
/// agrees and the offset between them is parallel to the text x-axis.  The
/// cross product, rather than `f == f`, keeps rotated text on one line when a
/// `Td` moves along its own baseline.
fn same_baseline(left: TextMatrix, right: TextMatrix, vertical: bool) -> bool {
    const LINEAR_EPSILON: f64 = 1e-4;
    const OFFSET_EPSILON: f64 = 0.01;
    if (0..4).any(|index| (left[index] - right[index]).abs() > LINEAR_EPSILON) {
        return false;
    }
    let dx = left[4] - right[4];
    let dy = left[5] - right[5];
    // Horizontal text advances along the text x-axis; vertical text advances
    // down the text y-axis.  The offset must be parallel to that axis.
    let (axis_x, axis_y) = if vertical {
        (left[2], left[3])
    } else {
        (left[0], left[1])
    };
    let cross = dx * axis_y - dy * axis_x;
    let scale = (axis_x * axis_x + axis_y * axis_y).sqrt().max(1.0);
    cross.abs() <= OFFSET_EPSILON * scale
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
        if input.was_encrypted().unwrap_or(false) {
            return Err(WriteError::EncryptedInput);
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
    /// standard Helvetica font for WinAnsi text and leaves the original
    /// content stream intact.
    pub fn append_text_overlay(
        input: &PdfFile,
        items: &[OverlayText],
    ) -> Result<Vec<u8>, WriteError> {
        Self::append_text_overlay_with_options(input, items, None, WriteMode::Full)
    }

    /// Appends a text overlay using an embedded TrueType font.  This is the
    /// CJK-capable path: the font is embedded as a Type0/CIDFontType2 with an
    /// Identity-H encoding and a generated ToUnicode map.
    pub fn append_text_overlay_with_font(
        input: &PdfFile,
        items: &[OverlayText],
        font_data: &[u8],
    ) -> Result<Vec<u8>, WriteError> {
        Self::append_text_overlay_with_options(input, items, Some(font_data), WriteMode::Full)
    }

    /// Overlay with an explicit write mode.  Incremental mode appends the new
    /// content streams and font objects without rewriting the signed prefix.
    pub fn append_text_overlay_with_options(
        input: &PdfFile,
        items: &[OverlayText],
        font_data: Option<&[u8]>,
        mode: WriteMode,
    ) -> Result<Vec<u8>, WriteError> {
        Self::append_text_overlay_with_options_and_annotations(input, items, font_data, mode, &[])
    }

    /// Overlay plus annotation text edits in one serialisation pass.  Empty
    /// edits take exactly the no-annotation path, so existing output stays
    /// byte-identical.
    pub fn append_text_overlay_with_options_and_annotations(
        input: &PdfFile,
        items: &[OverlayText],
        font_data: Option<&[u8]>,
        mode: WriteMode,
        annotations: &[annotation::AnnotationTextEdit],
    ) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let original = (mode == WriteMode::Incremental).then(|| document.clone());

        write_overlay_body(&mut document, items, font_data)?;
        annotation::update_annotation_texts_with_search_and_font(
            &mut document,
            annotations,
            &FontSearch::default(),
            font_data,
        )?;

        EditTransaction::save_document(document, input, original).map_err(WriteError::from)
    }

    /// Strips the source text of every page that has overlay items, then
    /// appends the translated overlay to the same page objects.  This is the
    /// non-destructive mono write-back: the page keeps its identity, /Annots
    /// and every non-text operator, and no white cover is painted (callers
    /// set `OverlayText::cover` to `None`).
    ///
    /// Only pages referenced by `items` are stripped; a page without a
    /// translation keeps its original text.
    pub fn append_text_overlay_surgical(
        input: &PdfFile,
        items: &[OverlayText],
        font_data: Option<&[u8]>,
        mode: WriteMode,
    ) -> Result<SurgicalWrite, WriteError> {
        Self::append_text_overlay_surgical_selected(
            input,
            items,
            None,
            &FontSearch::default(),
            font_data,
            mode,
        )
    }

    /// [`PdfWriter::append_text_overlay_surgical`] with a rectangle-scoped
    /// strip: each page with translations deletes only the source text whose
    /// box intersects one of its selection rectangles (the source line boxes
    /// of the lines the map translated).  Untranslated lines keep their
    /// original text operators.  `None` selects every text operator, which is
    /// the legacy whole-page behaviour.
    pub fn append_text_overlay_surgical_selected(
        input: &PdfFile,
        items: &[OverlayText],
        selection: Option<&BTreeMap<u32, Vec<torcular_layout::Rect>>>,
        search: &FontSearch,
        font_data: Option<&[u8]>,
        mode: WriteMode,
    ) -> Result<SurgicalWrite, WriteError> {
        Self::append_text_overlay_surgical_selected_and_annotations(
            input,
            items,
            selection,
            search,
            font_data,
            mode,
            &[],
        )
    }

    /// Surgical overlay plus annotation text edits in one write.
    pub fn append_text_overlay_surgical_selected_and_annotations(
        input: &PdfFile,
        items: &[OverlayText],
        selection: Option<&BTreeMap<u32, Vec<torcular_layout::Rect>>>,
        search: &FontSearch,
        font_data: Option<&[u8]>,
        mode: WriteMode,
        annotations: &[annotation::AnnotationTextEdit],
    ) -> Result<SurgicalWrite, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let original = (mode == WriteMode::Incremental).then(|| document.clone());
        let pages = document.get_pages();
        let mut page_numbers: BTreeSet<u32> = BTreeSet::new();
        for item in items {
            if !pages.contains_key(&item.page) {
                return Err(WriteError::Edit(format!("page {} not found", item.page)));
            }
            page_numbers.insert(item.page);
        }
        let mut stripped = Vec::with_capacity(page_numbers.len());
        for page in page_numbers {
            let page_id = pages[&page];
            // Each overlay MCID is re-emitted in the appended content stream,
            // so the now-empty source BDC/EMC pair has to be spliced out
            // (ISO 32000-1 §14.8.4.4: one sequence per MCID on a page).
            let unmark: std::collections::BTreeSet<u32> = items
                .iter()
                .filter(|item| item.page == page)
                .filter_map(|item| item.mcid)
                .collect();
            let stats = match selection.and_then(|selection| selection.get(&page)) {
                Some(boxes) => crate::translate::strip_text_spans_in_place_unmark(
                    &mut document,
                    page_id,
                    boxes,
                    search,
                    &unmark,
                )?,
                None => {
                    crate::translate::strip_text_in_place_unmark(&mut document, page_id, &unmark)?
                }
            };
            stripped.push(StrippedPageStats { page, stats });
        }
        write_overlay_body(&mut document, items, font_data)?;
        annotation::update_annotation_texts_with_search_and_font(
            &mut document,
            annotations,
            search,
            font_data,
        )?;
        let bytes =
            EditTransaction::save_document(document, input, original).map_err(WriteError::from)?;
        Ok(SurgicalWrite {
            bytes,
            pages: stripped,
        })
    }

    /// Replaces text inside the existing page content streams.
    ///
    /// This is a true in-place edit: matching `Tj`/`TJ` operators are rewritten
    /// with the same font resource, and the page's `/Contents` is replaced by
    /// the edited stream.  A glyph the source font cannot encode is an error
    /// unless a fallback font is supplied through
    /// [`PdfWriter::replace_text_in_place_with_font`].
    pub fn replace_text_in_place(
        input: &PdfFile,
        replacements: &[TextReplacement],
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(
            input,
            replacements,
            &FontSearch::default(),
            None,
            WriteMode::Full,
            &[],
        )
    }

    /// Like [`PdfWriter::replace_text_in_place`], but resolves non-embedded
    /// font metrics with an explicit substitute-font search.
    pub fn replace_text_in_place_with_search(
        input: &PdfFile,
        replacements: &[TextReplacement],
        search: &FontSearch,
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(input, replacements, search, None, WriteMode::Full, &[])
    }

    /// In-place replacement with an embedded fallback font for targets the
    /// page's own font cannot encode.  The fallback is subset to the translated
    /// characters and becomes a new `/Font` resource on the affected page.
    pub fn replace_text_in_place_with_font(
        input: &PdfFile,
        replacements: &[TextReplacement],
        font_data: &[u8],
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(
            input,
            replacements,
            &FontSearch::default(),
            Some(font_data),
            WriteMode::Full,
            &[],
        )
    }

    /// [`PdfWriter::replace_text_in_place_with_font`] plus an explicit
    /// substitute-font search for the source fonts.
    pub fn replace_text_in_place_with_search_and_font(
        input: &PdfFile,
        replacements: &[TextReplacement],
        search: &FontSearch,
        font_data: &[u8],
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(
            input,
            replacements,
            search,
            Some(font_data),
            WriteMode::Full,
            &[],
        )
    }

    /// In-place replacement with an explicit write mode.  Full mode rewrites
    /// the object graph; incremental mode appends only changed and new objects
    /// and leaves the original file bytes as a prefix.
    pub fn replace_text_in_place_with_options(
        input: &PdfFile,
        replacements: &[TextReplacement],
        search: &FontSearch,
        font_data: Option<&[u8]>,
        mode: WriteMode,
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(input, replacements, search, font_data, mode, &[])
    }

    /// In-place text replacement plus annotation text edits in one write.
    /// When only annotations need editing, an empty replacement list is
    /// allowed.
    pub fn replace_text_in_place_with_options_and_annotations(
        input: &PdfFile,
        replacements: &[TextReplacement],
        search: &FontSearch,
        font_data: Option<&[u8]>,
        mode: WriteMode,
        annotations: &[annotation::AnnotationTextEdit],
    ) -> Result<Vec<u8>, WriteError> {
        Self::replace_text_in_place_impl(input, replacements, search, font_data, mode, annotations)
    }

    fn replace_text_in_place_impl(
        input: &PdfFile,
        replacements: &[TextReplacement],
        search: &FontSearch,
        font_data: Option<&[u8]>,
        mode: WriteMode,
        annotations: &[annotation::AnnotationTextEdit],
    ) -> Result<Vec<u8>, WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        if replacements.is_empty() && annotations.is_empty() {
            return Err(WriteError::Edit("no replacements supplied".to_string()));
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let original = (mode == WriteMode::Incremental).then(|| document.clone());
        let pages = document.get_pages();
        let mut by_page: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
        for replacement in replacements {
            if !pages.contains_key(&replacement.page) {
                return Err(WriteError::Edit(format!(
                    "page {} not found",
                    replacement.page
                )));
            }
            by_page
                .entry(replacement.page)
                .or_default()
                .insert(replacement.source.clone(), replacement.target.clone());
        }
        // One subset serves every page.  It is still built lazily, on the
        // first glyph the source fonts cannot encode.
        let mut fallback = match font_data {
            Some(data) => {
                let font = FontRef::new(data)
                    .map_err(|error| WriteError::Edit(format!("font parse failed: {error}")))?;
                Some(InPlaceFallback {
                    font,
                    font_data: data,
                    texts: replacements
                        .iter()
                        .map(|replacement| replacement.target.clone())
                        .collect(),
                    built: None,
                    added_pages: BTreeSet::new(),
                })
            }
            None => None,
        };
        let mut stats = EditStats::default();
        for (page_number, mapping) in by_page {
            let page_id = *pages
                .get(&page_number)
                .ok_or_else(|| WriteError::Edit(format!("page {page_number} not found")))?;
            let request = EditRequest {
                mapping: &mapping,
                search,
            };
            replace_page_text(
                &mut document,
                page_id,
                &request,
                fallback.as_mut(),
                &mut stats,
            )?;
        }
        if !replacements.is_empty() {
            if stats.replaced == 0 {
                return Err(WriteError::Edit(
                    "no matching text operators were found".to_string(),
                ));
            }
            let expected = replacements
                .iter()
                .map(|replacement| normalize_source(&replacement.source))
                .collect::<BTreeSet<_>>();
            let missing = expected
                .difference(&stats.matched)
                .cloned()
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                return Err(WriteError::Edit(format!(
                    "text not found in the page content streams: {}",
                    missing.join(", ")
                )));
            }
        }
        annotation::update_annotation_texts_with_search_and_font(
            &mut document,
            annotations,
            search,
            font_data,
        )?;
        EditTransaction::save_document(document, input, original).map_err(WriteError::from)
    }

    /// The header a fresh file would use.  Kept here so the writer owns the
    /// version contract.
    pub fn header(version: PdfVersion) -> String {
        format!("%PDF-{}.{}\n", version.major, version.minor)
    }
}

struct EditRequest<'a> {
    mapping: &'a BTreeMap<String, String>,
    search: &'a FontSearch,
}

#[derive(Default)]
struct EditStats {
    matched: BTreeSet<String>,
    replaced: usize,
    visited_forms: BTreeSet<ObjectId>,
}

#[derive(Clone, Copy)]
enum FormOwner {
    Page(ObjectId),
    Form(ObjectId),
}

impl FormOwner {
    fn id(self) -> ObjectId {
        match self {
            Self::Page(id) | Self::Form(id) => id,
        }
    }

    fn is_page(self) -> bool {
        matches!(self, Self::Page(_))
    }
}

fn replace_page_text(
    document: &mut Document,
    page_id: ObjectId,
    request: &EditRequest<'_>,
    mut fallback: Option<&mut InPlaceFallback<'_>>,
    stats: &mut EditStats,
) -> Result<(), WriteError> {
    let fonts = page_fonts_with_search(document, page_id, request.search);
    let fallback_name = fallback.as_ref().map(|_| fallback_resource_name(&fonts));

    let content_ids = document.get_page_contents(page_id);
    let mut operations = Vec::new();
    for content_id in content_ids {
        let Ok(stream) = document.get_object(content_id).and_then(Object::as_stream) else {
            continue;
        };
        let Ok(data) = stream.get_plain_content() else {
            continue;
        };
        if let Ok(content) = Content::decode(&data) {
            operations.extend(content.operations);
        }
    }

    if !operations.is_empty() {
        let (content, page_matched, page_replaced) = edit_operations(
            document,
            &operations,
            &fonts,
            request.mapping,
            fallback.as_deref_mut(),
            fallback_name.as_deref(),
            Some(page_id),
        )?;
        stats.matched.extend(page_matched);
        stats.replaced += page_replaced;
        if page_replaced > 0 {
            let stream_id = document.add_object(Stream::new(dictionary! {}, content));
            let page = document
                .get_dictionary_mut(page_id)
                .map_err(|error| WriteError::Edit(error.to_string()))?;
            page.set(b"Contents", Object::Reference(stream_id));
        }
    }

    replace_forms(
        document,
        FormOwner::Page(page_id),
        &fonts,
        request,
        fallback,
        stats,
        0,
    )
}

/// Edits the operations of one content stream (page or Form XObject).  It
/// returns the encoded stream, the source keys it replaced and the number of
/// replacements; callers decide whether to write the stream back.
fn edit_operations(
    document: &mut Document,
    operations: &[Operation],
    fonts: &BTreeMap<Vec<u8>, Font>,
    mapping: &BTreeMap<String, String>,
    mut fallback: Option<&mut InPlaceFallback<'_>>,
    fallback_name: Option<&[u8]>,
    resource_target: Option<ObjectId>,
) -> Result<(Vec<u8>, BTreeSet<String>, usize), WriteError> {
    let resource_target = resource_target.unwrap_or((0, 0));
    let mut state = EditTextState::default();
    let mut stack: Vec<EditTextState> = Vec::new();
    let mut matched: BTreeSet<String> = BTreeSet::new();
    let mut replaced = 0usize;

    let mut output = Vec::with_capacity(operations.len());
    let mut index = 0usize;
    while index < operations.len() {
        let mut operation = operations[index].clone();
        match operation.operator.as_ref() {
            "q" => {
                stack.push(state.clone());
                output.push(operation);
            }
            "Q" => {
                if let Some(saved) = stack.pop() {
                    state = saved;
                }
                output.push(operation);
            }
            "Tf" => {
                state.size = operation
                    .operands
                    .get(1)
                    .and_then(|object| object.as_float().ok())
                    .map(f64::from)
                    .unwrap_or(0.0);
                state.font_name = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_name().ok())
                    .map(<[u8]>::to_vec);
                state.font = match state.font_name.as_ref() {
                    Some(name) => Some(fonts.get(name).cloned().unwrap_or_else(Font::helvetica)),
                    // A malformed `Tf` with only a size falls back to
                    // Helvetica in the content interpreter as well.
                    None => Some(Font::helvetica()),
                };
                output.push(operation);
            }
            "Tz" => {
                state.h_scale = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_float().ok())
                    .map(|value| f64::from(value) / 100.0)
                    .unwrap_or(1.0);
                output.push(operation);
            }
            "Tc" => {
                state.char_spacing = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_float().ok())
                    .map(f64::from)
                    .unwrap_or(0.0);
                output.push(operation);
            }
            "Tw" => {
                state.word_spacing = operation
                    .operands
                    .first()
                    .and_then(|object| object.as_float().ok())
                    .map(f64::from)
                    .unwrap_or(0.0);
                output.push(operation);
            }
            "BT" | "Tm" | "Td" | "TD" | "T*" | "TL" => {
                apply_text_positioning(&operation, &mut state);
                output.push(operation);
            }
            "Tj" | "TJ" | "'" | "\"" => {
                let line_break = matches!(operation.operator.as_ref(), "'" | "\"");
                let from_quote = operation.operator == "\"";
                let mut line_move = Vec::new();
                if from_quote {
                    // `aw ac string "` = Tw aw, Tc ac, T*, string Tj.  The
                    // spacing applies before the show, so update the state used
                    // to measure the source and target.
                    let word_spacing = matrix_operand(&operation, 0).unwrap_or(0.0);
                    let char_spacing = matrix_operand(&operation, 1).unwrap_or(0.0);
                    state.word_spacing = word_spacing;
                    state.char_spacing = char_spacing;
                    line_move.push(Operation::new(
                        "Tw",
                        vec![Object::Real(word_spacing as f32)],
                    ));
                    line_move.push(Operation::new(
                        "Tc",
                        vec![Object::Real(char_spacing as f32)],
                    ));
                }
                if line_break {
                    line_move.push(Operation::new("T*", vec![]));
                }

                let Some(font) = state.font.clone() else {
                    output.push(operation);
                    index += 1;
                    continue;
                };
                // A line is often emitted as several show operators, with
                // `Td`/`Tm` moves between them.  Find the run that stays on
                // one baseline before falling back to a per-operator match: a
                // translation map built from `layout dump` is keyed by line
                // text, not by the producer's arbitrary operator split.
                if matches!(operation.operator.as_ref(), "Tj" | "TJ") {
                    if let Some(group) = scan_show_group(operations, index, &state, &font)? {
                        if let Some((source, target, original_width)) =
                            match_show_group(&group, mapping)
                        {
                            let prepared = prepare_replacement(
                                &font,
                                &state,
                                &target,
                                fallback.as_deref_mut(),
                                fallback_name,
                                document,
                                resource_target,
                            )?;
                            append_replacement(
                                &mut output,
                                &mut operation,
                                &state,
                                &target,
                                original_width,
                                &prepared,
                            )?;
                            for (offset, other) in
                                operations[index + 1..group.end].iter().enumerate()
                            {
                                if !group.show_indices.contains(&(index + 1 + offset)) {
                                    output.push(other.clone());
                                }
                            }
                            matched.insert(source);
                            replaced += 1;
                            state = group.state_after;
                            index = group.end;
                            continue;
                        }
                    }
                }
                let Some(shown) = show_text(&operation, &font) else {
                    output.push(operation);
                    index += 1;
                    continue;
                };
                let source = normalize_source(&shown);
                let Some(target) = mapping.get(&source) else {
                    output.push(operation);
                    index += 1;
                    continue;
                };
                let original_width = show_width(&operation, &font, &state)
                    .ok_or_else(|| WriteError::Edit("unsupported text operator".to_string()))?;
                let prepared = prepare_replacement(
                    &font,
                    &state,
                    target,
                    fallback.as_deref_mut(),
                    fallback_name,
                    document,
                    resource_target,
                )?;
                output.append(&mut line_move);
                append_replacement(
                    &mut output,
                    &mut operation,
                    &state,
                    target,
                    original_width,
                    &prepared,
                )?;
                if line_break {
                    state.line_matrix =
                        translate_line_matrix(state.line_matrix, 0.0, -state.leading);
                }
                matched.insert(source.to_string());
                replaced += 1;
            }
            _ => output.push(operation),
        }
        index += 1;
    }

    let content = Content { operations: output }
        .encode()
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    Ok((content, matched, replaced))
}

/// Walks every Form XObject reachable from a page or another form and edits
/// its content stream in place.  The form object keeps its id and resources, so
/// all references see the edited stream.  `visited` prevents shared forms from
/// being edited twice and stops reference cycles.
fn replace_forms(
    document: &mut Document,
    owner: FormOwner,
    fallback_fonts: &BTreeMap<Vec<u8>, Font>,
    request: &EditRequest<'_>,
    mut fallback: Option<&mut InPlaceFallback<'_>>,
    stats: &mut EditStats,
    depth: usize,
) -> Result<(), WriteError> {
    if depth > 16 {
        return Ok(());
    }
    let owner_id = owner.id();

    let mut resources = Vec::new();
    if owner.is_page() {
        if let Ok((inline, ids)) = document.get_page_resources(owner_id) {
            if let Some(inline) = inline {
                resources.push(inline.clone());
            }
            for id in ids {
                if let Ok(dict) = document.get_dictionary(id) {
                    resources.push(dict.clone());
                }
            }
        }
    } else if let Some(dict) = owner_resources(document, owner_id) {
        resources.push(dict);
    }

    let mut form_ids = BTreeSet::new();
    for resource in &resources {
        let Ok(xobjects) = resource
            .get_deref(b"XObject", document)
            .and_then(Object::as_dict)
        else {
            continue;
        };
        for (_, value) in xobjects.iter() {
            if let Ok(id) = value.as_reference() {
                form_ids.insert(id);
            }
        }
    }

    for form_id in form_ids {
        if !stats.visited_forms.insert(form_id) {
            continue;
        }
        let Some(mut stream) = document
            .get_object(form_id)
            .and_then(Object::as_stream)
            .ok()
            .cloned()
        else {
            continue;
        };
        if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Form") {
            continue;
        }
        let own_resources = owner_resources(document, form_id);
        let form_fonts = own_resources
            .as_ref()
            .map(|resources| fonts_from_resources(document, resources, request.search))
            .unwrap_or_default();
        let fonts = if form_fonts.is_empty() {
            fallback_fonts.clone()
        } else {
            form_fonts
        };
        let data = match stream.get_plain_content() {
            Ok(data) => data,
            Err(_) => continue,
        };
        let content = match Content::decode(&data) {
            Ok(content) => content,
            Err(_) => continue,
        };
        let (edited, form_matched, form_replaced) = {
            // A form without its own /Resources cannot receive a fallback
            // font without hiding the resources it inherits from its caller.
            let form_fallback = if own_resources.is_some() {
                fallback.as_deref_mut()
            } else {
                None
            };
            let form_fallback_name = form_fallback
                .as_ref()
                .map(|_| fallback_resource_name(&fonts));
            edit_operations(
                document,
                &content.operations,
                &fonts,
                request.mapping,
                form_fallback,
                form_fallback_name.as_deref(),
                Some(form_id),
            )?
        };
        stats.matched.extend(form_matched);
        stats.replaced += form_replaced;
        if form_replaced > 0 {
            stream.set_plain_content(edited);
            document.objects.insert(form_id, Object::Stream(stream));
        }

        replace_forms(
            document,
            FormOwner::Form(form_id),
            &fonts,
            request,
            fallback.as_deref_mut(),
            stats,
            depth + 1,
        )?;
    }
    Ok(())
}

fn owner_resources(document: &Document, owner_id: ObjectId) -> Option<Dictionary> {
    let owner = object_dict(document, owner_id)?;
    match owner.get(b"Resources").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
        Object::Dictionary(dict) => Some(dict.clone()),
        _ => None,
    }
}

fn fonts_from_resources(
    document: &Document,
    resources: &Dictionary,
    search: &FontSearch,
) -> BTreeMap<Vec<u8>, Font> {
    let mut fonts = BTreeMap::new();
    let Ok(entries) = resources
        .get_deref(b"Font", document)
        .and_then(Object::as_dict)
    else {
        return fonts;
    };
    for (name, value) in entries.iter() {
        let dict = match value {
            Object::Reference(id) => document.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        if let Some(dict) = dict {
            fonts.insert(
                name.to_vec(),
                Font::from_dict_with_search(document, dict, search),
            );
        }
    }
    fonts
}

/// A run of show operators that share one baseline, possibly separated by
/// `Td`, `TD`, `T*` or `Tm` moves.  `end` is the operator index just after the
/// last show operator, so trailing positioning stays for the main loop.
struct ScannedShowGroup {
    show_indices: Vec<usize>,
    end: usize,
    fragments: Vec<String>,
    width: f64,
    state_after: EditTextState,
}

/// Scans forward from a show operator and collects every later show that remains
/// on the same baseline, allowing text-positioning operators between fragments.
/// Any other operator ends the line, so fonts, spacing, paths and graphics
/// state are never merged across.
fn scan_show_group(
    operations: &[Operation],
    start: usize,
    state: &EditTextState,
    font: &Font,
) -> Result<Option<ScannedShowGroup>, WriteError> {
    let Some(first_text) = show_text(&operations[start], font) else {
        return Ok(None);
    };
    if first_text.is_empty() {
        return Ok(None);
    }

    let baseline = state.line_matrix;
    let mut simulated = state.clone();
    let mut show_indices = vec![start];
    let mut fragments = vec![first_text];
    let mut width = show_width(&operations[start], font, state)
        .ok_or_else(|| WriteError::Edit("unsupported text operator".to_string()))?;
    let mut state_after = simulated.clone();
    let mut end = start + 1;
    let mut index = start + 1;

    while index < operations.len() {
        match operations[index].operator.as_ref() {
            "Tj" | "TJ" => {
                if !same_baseline(simulated.line_matrix, baseline, font.vertical) {
                    break;
                }
                let Some(text) = show_text(&operations[index], font) else {
                    break;
                };
                if text.is_empty() {
                    break;
                }
                width += show_width(&operations[index], font, &simulated)
                    .ok_or_else(|| WriteError::Edit("unsupported text operator".to_string()))?;
                fragments.push(text);
                show_indices.push(index);
                state_after = simulated.clone();
                end = index + 1;
                index += 1;
            }
            "Tm" | "Td" | "TD" | "T*" | "TL" => {
                apply_text_positioning(&operations[index], &mut simulated);
                index += 1;
            }
            _ => break,
        }
    }

    if show_indices.len() < 2 {
        return Ok(None);
    }
    Ok(Some(ScannedShowGroup {
        show_indices,
        end,
        fragments,
        width,
        state_after,
    }))
}

/// Matches a scanned line against one map entry.  Both the raw concatenation
/// and the same texts joined with one space are considered, because producers
/// split a line either inside a word or at a word boundary.  If any individual
/// fragment is itself a map key, the caller's per-operator path wins; that keeps
/// existing per-fragment maps working.
fn match_show_group(
    group: &ScannedShowGroup,
    mapping: &BTreeMap<String, String>,
) -> Option<(String, String, f64)> {
    if group
        .fragments
        .iter()
        .any(|fragment| mapping.contains_key(&normalize_source(fragment)))
    {
        return None;
    }

    let raw = group.fragments.concat();
    let mut candidates = vec![raw.clone()];
    let mut spaced = String::new();
    for fragment in &group.fragments {
        let fragment = fragment.trim();
        if fragment.is_empty() {
            continue;
        }
        if !spaced.is_empty() && !spaced.chars().last().is_some_and(char::is_whitespace) {
            spaced.push(' ');
        }
        spaced.push_str(fragment);
    }
    if spaced != raw {
        candidates.push(spaced);
    }
    for candidate in candidates {
        let candidate = normalize_source(&candidate);
        if let Some(target) = mapping.get(&candidate) {
            return Some((candidate, target.clone(), group.width));
        }
    }
    None
}

/// One encoded replacement run, independent of whether it came from the source
/// font or from the embedded fallback.
struct EncodedRun {
    bytes: Vec<u8>,
    code_len: usize,
    vertical: bool,
    /// Advance in text space at the state's current size and horizontal scale.
    width: f64,
}

fn encode_source_run(
    font: &Font,
    state: &EditTextState,
    target: &str,
) -> Result<EncodedRun, WriteError> {
    let bytes = font.encode_text(target).ok_or_else(|| {
        WriteError::Edit(format!(
            "font {:?} cannot encode {:?}",
            font.base_name, target
        ))
    })?;
    if bytes.is_empty() {
        return Err(WriteError::Edit("replacement text is empty".to_string()));
    }
    let width = if font.vertical {
        bytes_vertical_width(font, &bytes, state)
    } else {
        bytes_width(font, &bytes, state)
    };
    Ok(EncodedRun {
        bytes,
        code_len: usize::from(font.code_len.max(1)),
        vertical: font.vertical,
        width,
    })
}

fn encode_subset_run(
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
    state: &EditTextState,
    target: &str,
) -> Result<EncodedRun, WriteError> {
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let mut bytes = Vec::with_capacity(target.len() * 2);
    let mut width = 0.0;
    for ch in target.chars() {
        let gid = font
            .charmap()
            .map(ch)
            .ok_or_else(|| WriteError::Edit(format!("fallback font does not cover {ch:?}")))?;
        let new_gid = remapper.get(gid.to_u32() as u16).ok_or_else(|| {
            WriteError::Edit(format!("fallback font has no subset glyph for {ch:?}"))
        })?;
        bytes.extend_from_slice(&new_gid.to_be_bytes());
        let advance = metrics
            .advance_width(gid)
            .ok_or_else(|| WriteError::Edit(format!("fallback font has no advance for {ch:?}")))?;
        width += f64::from(advance) * state.size * state.h_scale / 1000.0 + state.char_spacing;
    }
    if bytes.is_empty() {
        return Err(WriteError::Edit("replacement text is empty".to_string()));
    }
    Ok(EncodedRun {
        bytes,
        code_len: 2,
        vertical: false,
        width,
    })
}

/// Rewrites one show operator with `run`, optionally switching to another font
/// resource and shrinking the size so a longer translation stays inside the
/// source line's advance.  `show_name` and `restore_name` differ when the
/// replacement uses the embedded fallback.
fn append_replacement(
    output: &mut Vec<Operation>,
    operation: &mut Operation,
    state: &EditTextState,
    target: &str,
    original_width: f64,
    prepared: &PreparedReplacement,
) -> Result<(), WriteError> {
    let run = &prepared.run;
    let show_name = prepared.show_name.as_deref();
    let restore_name = prepared.restore_name.as_deref();
    let needs_fit = original_width > 0.0 && run.width > original_width * 1.01;
    let fit_size = if needs_fit {
        state.size * original_width / run.width
    } else {
        state.size
    };
    if needs_fit && fit_size < 4.0 {
        return Err(WriteError::Edit(format!(
            "replacement for {:?} needs {:.1} pt; use overlay or reflow",
            target, fit_size
        )));
    }
    let switching = needs_fit || show_name != restore_name;
    if switching && (show_name.is_none() || restore_name.is_none()) {
        return Err(WriteError::Edit(
            "text operator has no font resource".to_string(),
        ));
    }
    let display_size = if needs_fit { fit_size } else { state.size };
    if switching {
        output.push(Operation::new(
            "Tf",
            vec![
                Object::Name(show_name.expect("checked above").to_vec().into()),
                Object::Real(display_size as f32),
            ],
        ));
    }
    let target_width = if state.size.abs() > 1e-9 {
        run.width * display_size / state.size
    } else {
        run.width
    };
    replace_operation_with_bytes(
        operation,
        &run.bytes,
        BytePlacement {
            code_len: run.code_len,
            vertical: run.vertical,
            target_width,
            original_width,
            h_scale: state.h_scale,
            size: display_size,
        },
    )?;
    output.push(operation.clone());
    if switching {
        output.push(Operation::new(
            "Tf",
            vec![
                Object::Name(restore_name.expect("checked above").to_vec().into()),
                Object::Real(state.size as f32),
            ],
        ));
    }
    Ok(())
}

/// Layout extraction collapses runs of whitespace so a line key is stable.
/// Apply the same rule before looking a source line up in the map.
fn normalize_source(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_with_font(font: &Font, bytes: &[u8]) -> String {
    let code_len = usize::from(font.code_len.max(1));
    let mut text = String::new();
    for chunk in bytes.chunks(code_len) {
        let code = chunk
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
        text.push_str(&font.decode(code, chunk.len() as u8));
    }
    text
}

fn show_text(operation: &Operation, font: &Font) -> Option<String> {
    match operation.operator.as_ref() {
        "Tj" | "'" => operation
            .operands
            .last()
            .and_then(|object| object.as_str().ok())
            .map(|bytes| decode_with_font(font, bytes)),
        "\"" => operation
            .operands
            .get(2)
            .and_then(|object| object.as_str().ok())
            .map(|bytes| decode_with_font(font, bytes)),
        "TJ" => {
            let array = operation.operands.first()?.as_array().ok()?;
            let mut text = String::new();
            let mut pending_space = false;
            for object in array {
                if let Ok(bytes) = object.as_str() {
                    let piece = decode_with_font(font, bytes);
                    if pending_space
                        && !text.chars().last().is_some_and(char::is_whitespace)
                        && !piece.chars().next().is_some_and(char::is_whitespace)
                    {
                        // A negative TJ number moves the next glyph right.
                        // Large enough gaps are word breaks in the text layer.
                        text.push(' ');
                    }
                    pending_space = false;
                    text.push_str(&piece);
                } else if let Ok(value) = object.as_float() {
                    if f64::from(value) < -150.0 {
                        pending_space = true;
                    }
                }
            }
            Some(text)
        }
        _ => None,
    }
}

fn glyph_advance(font: &Font, code: u32, state: &EditTextState) -> f64 {
    let width = font.width(code) * font.font_matrix_a;
    let word_space = !font.composite && code == 32;
    width * state.size * state.h_scale
        + state.char_spacing
        + if word_space { state.word_spacing } else { 0.0 }
}

fn bytes_width(font: &Font, bytes: &[u8], state: &EditTextState) -> f64 {
    let code_len = usize::from(font.code_len.max(1));
    bytes
        .chunks(code_len)
        .map(|chunk| {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            glyph_advance(font, code, state)
        })
        .sum()
}

/// Magnitude of a vertical-writing advance, in text space.  `W2` widths are
/// negative, so the sign is flipped to keep fit comparisons positive.
fn bytes_vertical_width(font: &Font, bytes: &[u8], state: &EditTextState) -> f64 {
    let code_len = usize::from(font.code_len.max(1));
    bytes
        .chunks(code_len)
        .map(|chunk| {
            let code = chunk
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
            let w_text = font.vertical_width(code) * font.font_matrix_a;
            let word_space = !font.composite && code == 32;
            -(w_text * state.size
                + state.char_spacing
                + if word_space { state.word_spacing } else { 0.0 })
        })
        .sum()
}

fn show_width(operation: &Operation, font: &Font, state: &EditTextState) -> Option<f64> {
    let width_of = |bytes: &[u8]| {
        if font.vertical {
            bytes_vertical_width(font, bytes, state)
        } else {
            bytes_width(font, bytes, state)
        }
    };
    match operation.operator.as_ref() {
        "Tj" | "'" => operation
            .operands
            .last()
            .and_then(|object| object.as_str().ok())
            .map(width_of),
        "\"" => operation
            .operands
            .get(2)
            .and_then(|object| object.as_str().ok())
            .map(width_of),
        "TJ" => {
            let array = operation.operands.first()?.as_array().ok()?;
            let mut width = 0.0;
            for object in array {
                if let Ok(bytes) = object.as_str() {
                    width += width_of(bytes);
                } else if let Ok(value) = object.as_float() {
                    if font.vertical {
                        width += f64::from(value) / 1000.0 * state.size;
                    } else {
                        width -= f64::from(value) / 1000.0 * state.size * state.h_scale;
                    }
                }
            }
            Some(width)
        }
        _ => None,
    }
}

/// An embedded font added for targets the source font cannot encode.  The
/// subset and resource are created once per page; the resource entry is added
/// lazily so a page whose translation is entirely encodable does not grow.
struct InPlaceFallback<'a> {
    font: FontRef<'a>,
    font_data: &'a [u8],
    /// Every target in the document; the subset is built from all of them so a
    /// later page can reuse glyphs without rebuilding the font.
    texts: Vec<String>,
    /// Subset font id and remapper, built once for the whole document.
    built: Option<(ObjectId, subsetter::GlyphRemapper)>,
    /// Pages that already reference the subset through `/Font`.
    added_pages: BTreeSet<ObjectId>,
}

fn fallback_resource_name(fonts: &BTreeMap<Vec<u8>, Font>) -> Vec<u8> {
    let mut name = b"FTrans".to_vec();
    let mut suffix = 1;
    while fonts.contains_key(&name) {
        name = format!("FTrans{suffix}").into_bytes();
        suffix += 1;
    }
    name
}

struct PreparedReplacement {
    run: EncodedRun,
    show_name: Option<Vec<u8>>,
    restore_name: Option<Vec<u8>>,
}

fn prepare_replacement(
    font: &Font,
    state: &EditTextState,
    target: &str,
    fallback: Option<&mut InPlaceFallback<'_>>,
    fallback_name: Option<&[u8]>,
    document: &mut Document,
    page_id: ObjectId,
) -> Result<PreparedReplacement, WriteError> {
    match encode_source_run(font, state, target) {
        Ok(run) => {
            let name = state.font_name.clone();
            Ok(PreparedReplacement {
                run,
                show_name: name.clone(),
                restore_name: name,
            })
        }
        Err(error) => {
            if font.vertical {
                return Err(error);
            }
            let Some(fallback) = fallback else {
                return Err(error);
            };
            let name = fallback_name.ok_or_else(|| {
                WriteError::Edit("fallback font has no resource name".to_string())
            })?;
            if fallback.built.is_none() {
                let (font_id, remapper) = create_subset_font(
                    document,
                    fallback.font_data,
                    fallback.texts.iter().map(String::as_str),
                    &fallback.font,
                    "TorcularFallback",
                    0,
                )?;
                fallback.built = Some((font_id, remapper));
            }
            let built = fallback
                .built
                .as_ref()
                .ok_or_else(|| WriteError::Edit("fallback font was not built".to_string()))?;
            if !fallback.added_pages.contains(&page_id) {
                add_named_font_resource(document, page_id, name, built.0)?;
                fallback.added_pages.insert(page_id);
            }
            let run = encode_subset_run(&fallback.font, &built.1, state, target)?;
            let restore = state.font_name.clone().ok_or_else(|| {
                WriteError::Edit("text operator has no font resource".to_string())
            })?;
            Ok(PreparedReplacement {
                run,
                show_name: Some(name.to_vec()),
                restore_name: Some(restore),
            })
        }
    }
}

struct BytePlacement {
    code_len: usize,
    vertical: bool,
    target_width: f64,
    original_width: f64,
    h_scale: f64,
    size: f64,
}

fn replace_operation_with_bytes(
    operation: &mut Operation,
    encoded: &[u8],
    placement: BytePlacement,
) -> Result<(), WriteError> {
    let BytePlacement {
        code_len,
        vertical,
        target_width,
        original_width,
        h_scale,
        size,
    } = placement;
    if encoded.is_empty() {
        return Err(WriteError::Edit("replacement text is empty".to_string()));
    }
    // Only condense when the replacement is still wider after the optional
    // font-size fit.  Never stretch a short translation across the old line:
    // that produces large gaps and is not what the overlay mode does either.
    // In horizontal text a positive TJ number reduces the advance; in vertical
    // text it increases the downward advance, so the sign is reversed.
    let adjustment = if size.abs() > 1e-9 && target_width > original_width * 1.0001 {
        if vertical {
            -(target_width - original_width) * 1000.0 / size
        } else {
            (target_width - original_width) * 1000.0 / (size * h_scale)
        }
    } else {
        0.0
    };
    if !adjustment.is_finite() {
        return Err(WriteError::Edit(
            "text adjustment is not finite".to_string(),
        ));
    }

    let chunks = encoded.chunks(code_len.max(1)).collect::<Vec<_>>();
    let mut items = Vec::new();
    if chunks.len() > 1 {
        let per_gap = adjustment / (chunks.len() - 1) as f64;
        for (index, chunk) in chunks.iter().enumerate() {
            items.push(Object::String(
                chunk.to_vec().into(),
                StringFormat::Hexadecimal,
            ));
            if index + 1 < chunks.len() && per_gap.abs() > 1e-4 {
                items.push(Object::Real(per_gap as f32));
            }
        }
    } else {
        items.push(Object::String(
            chunks[0].to_vec().into(),
            StringFormat::Hexadecimal,
        ));
        if adjustment.abs() > 1e-4 {
            items.push(Object::Real(adjustment as f32));
        }
    }
    operation.operator = "TJ".into();
    operation.operands = vec![Object::Array(items)];
    Ok(())
}

pub(crate) fn create_subset_font<'a>(
    document: &mut Document,
    font_data: &[u8],
    texts: impl IntoIterator<Item = &'a str>,
    font: &FontRef<'_>,
    base_name: &str,
    face_index: u32,
) -> Result<(ObjectId, subsetter::GlyphRemapper), WriteError> {
    let mut glyphs = std::collections::BTreeMap::<u16, String>::new();
    for text in texts {
        for ch in text.chars() {
            if let Some(gid) = font.charmap().map(ch) {
                glyphs
                    .entry(gid.to_u32() as u16)
                    .or_insert_with(|| ch.to_string());
            }
        }
    }
    create_subset_font_with_glyphs(document, font_data, &glyphs, font, base_name, face_index)
}

/// Subsets `font_data` to `glyphs` and adds the Type0 font to `document`.
///
/// `glyphs` maps an original glyph id to the text its ToUnicode entry reports.
/// The values are not limited to a single character: a ligature glyph reports
/// the whole cluster (`0066 0069` for `fi`), which ISO 32000-1 §9.10.3 allows
/// as a multi-code-unit destination.  The subsetter itself already accepts
/// arbitrary original ids, so a shaped run only has to name the ids it paints.
pub(crate) fn create_subset_font_with_glyphs(
    document: &mut Document,
    font_data: &[u8],
    glyphs: &std::collections::BTreeMap<u16, String>,
    font: &FontRef<'_>,
    base_name: &str,
    face_index: u32,
) -> Result<(ObjectId, subsetter::GlyphRemapper), WriteError> {
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let mut remapper = subsetter::GlyphRemapper::new();
    for gid in glyphs.keys() {
        remapper.remap(*gid);
    }
    let subset_data = subsetter::subset(font_data, face_index, &remapper)
        .map_err(|error| WriteError::Edit(format!("font subset failed: {error}")))?;

    let mut widths = Vec::new();
    let mut remapped_glyphs = std::collections::BTreeMap::new();
    for (old_gid, text) in glyphs {
        let Some(new_gid) = remapper.get(*old_gid) else {
            continue;
        };
        let width = metrics
            .advance_width(skrifa::GlyphId::new(u32::from(*old_gid)))
            .unwrap_or(1000.0)
            .round();
        widths.push(Object::Integer(i64::from(new_gid)));
        widths.push(Object::Array(vec![Object::Real(width)]));
        remapped_glyphs.insert(new_gid, text.clone());
    }

    let font_file_id = document.add_object(Stream::new(
        dictionary! {
            "Length1" => subset_data.len() as i64,
        },
        subset_data,
    ));
    let descriptor_id = document.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => base_name.to_string(),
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
        "BaseFont" => base_name.to_string(),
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
        "BaseFont" => base_name.to_string(),
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![Object::Reference(cid_font_id)],
        "ToUnicode" => cmap_id,
    });
    Ok((type0_id, remapper))
}

/// ToUnicode CMap for the subset: one `bfchar` per glyph, whose destination is
/// every UTF-16 code unit of the glyph's text.  A one-to-one glyph carries one
/// character, so its entry is byte-identical to the pre-shaping output.
fn to_unicode_cmap(glyphs: &std::collections::BTreeMap<u16, String>) -> Vec<u8> {
    let mut text = String::from(
        "/CIDInit /ProcSet findresource begin\n         12 dict begin\n         begincmap\n         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n         /CMapName /Adobe-Identity-UCS def\n         /CMapType 2 def\n         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for chunk in glyphs.iter().collect::<Vec<_>>().chunks(100) {
        text.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (gid, value) in chunk {
            let units: Vec<u16> = value.encode_utf16().collect();
            let hex: String = units.iter().map(|unit| format!("{unit:04X}")).collect();
            text.push_str(&format!("<{gid:04X}> <{hex}>\n"));
        }
        text.push_str("endbfchar\n");
    }
    text.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    text.into_bytes()
}

/// Content for one overlay item.
///
/// `ligature` is the shaped run the body decided it could subset (see
/// [`shaping::shape_ligature_run`]): its glyph ids are painted instead of the
/// characters' own, and `None` keeps the previous bytes exactly.
pub fn is_compressed_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '》'
            | '】'
            | '」'
            | '』'
            | '〕'
            | '〉'
            | '”'
            | '’'
            | '…'
            | '‥'
    )
}

fn overlay_content_cjk(
    item: &OverlayText,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
    font_data: &[u8],
    ligature: Option<&crate::shaping::ShapedRun>,
) -> Result<Vec<u8>, WriteError> {
    let mut bytes = Vec::new();
    let mut gids = Vec::with_capacity(item.text.chars().count());
    let mut diffs = Vec::with_capacity(item.text.chars().count());
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    for ch in item.text.chars() {
        let old_gid = font.charmap().map(ch).unwrap_or(skrifa::GlyphId::NOTDEF);
        let gid = remapper.get(old_gid.to_u32() as u16).unwrap_or(0);
        bytes.extend_from_slice(&gid.to_be_bytes());
        gids.push(gid);
        let diff = if item.punctuation_compression && is_compressed_punctuation(ch) {
            f64::from(metrics.advance_width(old_gid).unwrap_or(1000.0).round()).min(500.0)
        } else {
            0.0
        };
        diffs.push(diff);
    }
    let compressed = diffs.iter().any(|diff| diff.round() != 0.0);
    let show = match (item.shaped, ligature) {
        (true, Some(run)) if !compressed => {
            shaped_ligature_show_operations(run, font, remapper, item)
        }
        (true, None) if !compressed => shaped_show(font_data, item, font, remapper).map(|op| vec![op]),
        _ if compressed => Some(vec![show_gids_adjusted(gids, diffs)]),
        _ => None,
    }
    .unwrap_or_else(|| {
        vec![Operation::new(
            "Tj",
            vec![Object::String(bytes.into(), StringFormat::Hexadecimal)],
        )]
    });
    let mut operations = cover_operations(item.cover);
    let mut body = vec![
        Operation::new("q", vec![]),
        Operation::new("BT", vec![]),
        Operation::new(
            "Tf",
            vec![
                Object::Name(b"FOverlay".to_vec().into()),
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
    ];
    body.extend(show);
    body.push(Operation::new("ET", vec![]));
    body.push(Operation::new("Q", vec![]));
    operations.extend(mcid_wrap(item, body));
    Content { operations }
        .encode()
        .map_err(|error| WriteError::Edit(error.to_string()))
}

/// TJ operator that paints `item.text` at its shaped advances, or `None` when
/// the run cannot be expressed glyph-by-glyph (a ligature or a joined script)
/// or when shaping leaves every glyph on its `hmtx` advance.
///
/// The subset font's `/W` carries each `hmtx` advance rounded to thousandths
/// of an em, so the adjustment is measured from that same rounded value: a
/// positive number tightens a glyph whose shaped advance is smaller, exactly
/// the kern the measurement applied.
fn shaped_show(
    font_data: &[u8],
    item: &OverlayText,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
) -> Option<Operation> {
    let (glyphs, units_per_em) = crate::shaping::shape_one_to_one(font_data, &item.text)?;
    let (gids, diffs) = shaped_gids_and_diffs(&glyphs, units_per_em, font, remapper)?;
    // Unkerned text keeps the plain Tj bytes: nothing to adjust means the
    // shaped run paints exactly what the unshaped writer paints.
    if diffs.iter().all(|diff| diff.round() == 0.0) {
        return None;
    }
    Some(show_gids_adjusted(gids, diffs))
}

/// Paints a substituted run from its shaped glyph ids: the ligature the face
/// chose, at the shaped advances.
///
/// A single substituted glyph is already at its `/W` advance, so it stays one
/// `Tj` with one glyph code; a multi-glyph run whose advances differ uses the
/// same TJ adjustments as the one-to-one path.  Runs whose glyphs carry
/// placement offsets paint each glyph at its positioned text matrix instead.
fn shaped_ligature_show_operations(
    run: &crate::shaping::ShapedRun,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
    item: &OverlayText,
) -> Option<Vec<Operation>> {
    if run
        .glyphs
        .iter()
        .any(|glyph| glyph.x_offset != 0 || glyph.y_offset != 0)
    {
        let mut gids = Vec::with_capacity(run.glyphs.len());
        for glyph in &run.glyphs {
            gids.push(remapper.get(u16::try_from(glyph.glyph_id).ok()?)?);
        }
        return Some(positioned_glyph_operations(
            &gids,
            &run.glyphs,
            run.units_per_em,
            f64::from(item.x),
            f64::from(item.y),
            f64::from(item.size.max(0.1)),
        ));
    }
    shaped_ligature_show(run, font, remapper).map(|operation| vec![operation])
}

/// Per-glyph `Tm` + `Tj` operations for a shaped run with placement offsets.
/// The pen advances by the shaper's `x_advance`; each glyph origin adds its
/// `x_offset`/`y_offset` converted from font units to points at `size`.
fn positioned_glyph_operations(
    gids: &[u16],
    glyphs: &[crate::shaping::ShapedGlyph],
    units_per_em: i32,
    x: f64,
    y: f64,
    size: f64,
) -> Vec<Operation> {
    let units_per_em = f64::from(units_per_em.max(1));
    let mut pen = 0.0f64;
    let mut operations = Vec::with_capacity(gids.len() * 2);
    for (gid, glyph) in gids.iter().zip(glyphs) {
        let origin_x = x + (pen + f64::from(glyph.x_offset)) / units_per_em * size;
        let origin_y = y + f64::from(glyph.y_offset) / units_per_em * size;
        operations.push(Operation::new(
            "Tm",
            vec![
                Object::Real(1.0),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(1.0),
                Object::Real(origin_x as f32),
                Object::Real(origin_y as f32),
            ],
        ));
        operations.push(Operation::new(
            "Tj",
            vec![Object::String(
                gid.to_be_bytes().to_vec().into(),
                StringFormat::Hexadecimal,
            )],
        ));
        pen += f64::from(glyph.x_advance);
    }
    operations
}

fn shaped_ligature_show(
    run: &crate::shaping::ShapedRun,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
) -> Option<Operation> {
    let (gids, diffs) = shaped_gids_and_diffs(&run.glyphs, run.units_per_em, font, remapper)?;
    if diffs.iter().all(|diff| diff.round() == 0.0) {
        return Some(show_gids(&gids));
    }
    Some(show_gids_adjusted(gids, diffs))
}

/// The subset ids of a shaped run, with the adjustment that moves each glyph
/// from the `/W` advance the subset declares onto its shaped advance (in
/// thousandths of an em).
fn shaped_gids_and_diffs(
    glyphs: &[crate::shaping::ShapedGlyph],
    units_per_em: i32,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
) -> Option<(Vec<u16>, Vec<f64>)> {
    let units_per_em = f64::from(units_per_em.max(1));
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let mut gids = Vec::with_capacity(glyphs.len());
    let mut diffs = Vec::with_capacity(glyphs.len());
    for glyph in glyphs {
        let gid = remapper.get(u16::try_from(glyph.glyph_id).ok()?)?;
        let advance = f64::from(
            metrics
                .advance_width(skrifa::GlyphId::new(glyph.glyph_id))
                .unwrap_or(1000.0)
                .round(),
        );
        let shaped = f64::from(glyph.x_advance) * 1000.0 / units_per_em;
        gids.push(gid);
        diffs.push(advance - shaped);
    }
    Some((gids, diffs))
}

/// `Tj` painting every glyph once: the shaped advances already equal the
/// declared `/W` advances, so no adjustment is needed.
fn show_gids(gids: &[u16]) -> Operation {
    let mut bytes = Vec::with_capacity(gids.len() * 2);
    for gid in gids {
        bytes.extend_from_slice(&gid.to_be_bytes());
    }
    Operation::new(
        "Tj",
        vec![Object::String(bytes.into(), StringFormat::Hexadecimal)],
    )
}

/// `TJ` array carrying the shaped adjustments.  The rounding remainder is
/// carried into the next glyph so the adjustments sum to the shaped width
/// rather than drifting by half a thousandth each.
fn show_gids_adjusted(gids: Vec<u16>, diffs: Vec<f64>) -> Operation {
    let mut items = Vec::with_capacity(gids.len() * 2);
    let mut carry = 0.0;
    for (gid, diff) in gids.into_iter().zip(diffs) {
        let want = diff + carry;
        let adjustment = want.round();
        carry = want - adjustment;
        items.push(Object::String(
            gid.to_be_bytes().to_vec().into(),
            StringFormat::Hexadecimal,
        ));
        if adjustment != 0.0 {
            items.push(Object::Integer(adjustment as i64));
        }
    }
    Operation::new("TJ", vec![Object::Array(items)])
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

pub(crate) fn win_ansi_code(ch: char) -> Option<u8> {
    match ch {
        '\u{20AC}' => Some(0x80),
        '\u{201A}' => Some(0x82),
        '\u{0192}' => Some(0x83),
        '\u{201E}' => Some(0x84),
        '\u{2026}' => Some(0x85),
        '\u{2020}' => Some(0x86),
        '\u{2021}' => Some(0x87),
        '\u{02C6}' => Some(0x88),
        '\u{2030}' => Some(0x89),
        '\u{0160}' => Some(0x8A),
        '\u{2039}' => Some(0x8B),
        '\u{0152}' => Some(0x8C),
        '\u{017D}' => Some(0x8E),
        '\u{2018}' => Some(0x91),
        '\u{2019}' => Some(0x92),
        '\u{201C}' => Some(0x93),
        '\u{201D}' => Some(0x94),
        '\u{2022}' => Some(0x95),
        '\u{2013}' => Some(0x96),
        '\u{2014}' => Some(0x97),
        '\u{02DC}' => Some(0x98),
        '\u{2122}' => Some(0x99),
        '\u{0161}' => Some(0x9A),
        '\u{203A}' => Some(0x9B),
        '\u{0153}' => Some(0x9C),
        '\u{017E}' => Some(0x9E),
        '\u{0178}' => Some(0x9F),
        _ => {
            let code = u32::from(ch);
            (code <= 0xFF).then_some(code as u8)
        }
    }
}

/// Wrap the painted text in a single tagged marked-content sequence.
///
/// ISO 32000-1 §14.8.4.4 keys each content sequence by an MCID that is unique
/// within the page's concatenated content streams.  The surgical strip has
/// already removed the source show operators; the caller removes the now
/// empty BDC/EMC pair for this MCID, so this wrapper becomes the one sequence
/// the parent tree resolves.  `None` changes no bytes at all.
fn mcid_wrap(item: &OverlayText, mut text_ops: Vec<Operation>) -> Vec<Operation> {
    let Some(mcid) = item.mcid else {
        return text_ops;
    };
    let mut wrapped = Vec::with_capacity(text_ops.len() + 2);
    wrapped.push(Operation::new(
        "BDC",
        vec![
            Object::Name(b"P".to_vec().into()),
            Object::Dictionary(dictionary! { "MCID" => Object::Integer(i64::from(mcid)) }),
        ],
    ));
    wrapped.append(&mut text_ops);
    wrapped.push(Operation::new("EMC", vec![]));
    wrapped
}

fn overlay_content(item: &OverlayText) -> Result<Vec<u8>, WriteError> {
    let mut encoded = Vec::with_capacity(item.text.len());
    for ch in item.text.chars() {
        let code = win_ansi_code(ch).ok_or_else(|| {
            WriteError::Edit(format!(
                "standard Helvetica cannot show {ch:?}; pass --font"
            ))
        })?;
        encoded.push(code);
    }
    let mut operations = cover_operations(item.cover);
    operations.extend(mcid_wrap(
        item,
        vec![
            Operation::new("q", vec![]),
            Operation::new("BT", vec![]),
            Operation::new(
                "Tf",
                vec![
                    Object::Name(b"FOverlay".to_vec().into()),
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
            Operation::new("Tj", vec![Object::string_literal(encoded)]),
            Operation::new("ET", vec![]),
            Operation::new("Q", vec![]),
        ],
    ));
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
    add_named_font_resource(document, page_id, b"FOverlay", font_id)
}

fn object_dict(document: &Document, id: ObjectId) -> Option<&Dictionary> {
    match document.get_object(id).ok()? {
        Object::Dictionary(dict) => Some(dict),
        Object::Stream(stream) => Some(&stream.dict),
        _ => None,
    }
}

fn object_dict_mut(document: &mut Document, id: ObjectId) -> Option<&mut Dictionary> {
    match document.objects.get_mut(&id)? {
        Object::Dictionary(dict) => Some(dict),
        Object::Stream(stream) => Some(&mut stream.dict),
        _ => None,
    }
}

pub(crate) fn add_named_font_resource(
    document: &mut Document,
    page_id: ObjectId,
    name: &[u8],
    font_id: ObjectId,
) -> Result<(), WriteError> {
    add_named_page_resource(document, page_id, b"Font", name, font_id)
}

/// Registers one object under a page's /Resources/<category> dictionary,
/// creating the page resource dictionaries when absent.  Category is /Font or
/// /XObject; the lookup follows the same reference-or-inline shapes.
pub(crate) fn add_named_page_resource(
    document: &mut Document,
    page_id: ObjectId,
    category: &[u8],
    name: &[u8],
    object_id: ObjectId,
) -> Result<(), WriteError> {
    let resources_id = object_dict(document, page_id)
        .and_then(|page| page.get(b"Resources").and_then(Object::as_reference).ok());

    if let Some(resources_id) = resources_id {
        let category_ref = document
            .get_dictionary(resources_id)
            .ok()
            .and_then(|resources| resources.get(category).and_then(Object::as_reference).ok());
        if let Some(category_ref) = category_ref {
            object_dict_mut(document, category_ref)
                .ok_or_else(|| WriteError::Edit("resource is not a dictionary".to_string()))?
                .set(name.to_vec(), object_id);
        } else {
            let resources = object_dict_mut(document, resources_id)
                .ok_or_else(|| WriteError::Edit("resources is not a dictionary".to_string()))?;
            if !resources.has(category) {
                resources.set(category.to_vec(), Dictionary::new());
            }
            resources
                .get_mut(category)
                .and_then(Object::as_dict_mut)
                .map_err(|error| WriteError::Edit(error.to_string()))?
                .set(name.to_vec(), object_id);
        }
        return Ok(());
    }

    let category_ref = object_dict(document, page_id)
        .and_then(|page| page.get(b"Resources").ok())
        .and_then(|object| object.as_dict().ok())
        .and_then(|resources| resources.get(category).and_then(Object::as_reference).ok());
    if let Some(category_ref) = category_ref {
        document
            .get_dictionary_mut(category_ref)
            .map_err(|error| WriteError::Edit(error.to_string()))?
            .set(name.to_vec(), object_id);
        return Ok(());
    }

    let page = object_dict_mut(document, page_id)
        .ok_or_else(|| WriteError::Edit("page is not a dictionary".to_string()))?;
    if !page.has(b"Resources") {
        page.set(b"Resources", Dictionary::new());
    }
    let resources = page
        .get_mut(b"Resources")
        .and_then(Object::as_dict_mut)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    if !resources.has(category) {
        resources.set(category.to_vec(), Dictionary::new());
    }
    resources
        .get_mut(category)
        .and_then(Object::as_dict_mut)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .set(name.to_vec(), object_id);
    Ok(())
}

fn write_overlay_body(
    document: &mut Document,
    items: &[OverlayText],
    font_data: Option<&[u8]>,
) -> Result<(), WriteError> {
    if let Some(font_data) = font_data {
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
        // Every character keeps its own ToUnicode entry: a run that falls back
        // to plain Tj still needs one, and the shaped entries only add to it.
        let mut glyph_texts = std::collections::BTreeMap::<u16, String>::new();
        for ch in items.iter().flat_map(|item| item.text.chars()) {
            if let Some(gid) = font.charmap().map(ch) {
                glyph_texts
                    .entry(gid.to_u32() as u16)
                    .or_insert_with(|| ch.to_string());
            }
        }
        // Resolve the shaped ligature runs before subsetting: each one adds the
        // cluster text of every glyph it paints.  A gid that two runs want for
        // different text cannot have one ToUnicode entry, so that run keeps the
        // unshaped Tj bytes instead of publishing an ambiguous CMap.
        let mut ligatures = Vec::with_capacity(items.len());
        for item in items {
            let mut run = if item.shaped {
                crate::shaping::shape_ligature_run(font_data, &item.text)
            } else {
                None
            };
            if let Some((shaped, texts)) = run.take() {
                let fits = shaped.glyphs.iter().zip(texts.iter()).all(|(glyph, text)| {
                    u16::try_from(glyph.glyph_id).is_ok_and(|gid| {
                        glyph_texts
                            .get(&gid)
                            .is_none_or(|existing| existing == text)
                    })
                });
                if fits {
                    for (glyph, text) in shaped.glyphs.iter().zip(texts.iter()) {
                        if let Ok(gid) = u16::try_from(glyph.glyph_id) {
                            glyph_texts.entry(gid).or_insert_with(|| text.clone());
                        }
                    }
                    run = Some((shaped, texts));
                }
            }
            ligatures.push(run);
        }
        let (font_id, remapper) = create_subset_font_with_glyphs(
            document,
            font_data,
            &glyph_texts,
            &font,
            "CJKOverlay",
            0,
        )?;
        let pages = document.get_pages();
        for (item, ligature) in items.iter().zip(ligatures.iter()) {
            let page_id = *pages
                .get(&item.page)
                .ok_or_else(|| WriteError::Edit(format!("page {} not found", item.page)))?;
            add_font_resource(document, page_id, font_id)?;
            let content = overlay_content_cjk(
                item,
                &font,
                &remapper,
                font_data,
                ligature.as_ref().map(|(run, _)| run),
            )?;
            let stream = document.add_object(Stream::new(dictionary! {}, content));
            append_page_content(document, page_id, stream)?;
        }
    } else {
        let pages = document.get_pages();
        for item in items {
            let page_id = *pages
                .get(&item.page)
                .ok_or_else(|| WriteError::Edit(format!("page {} not found", item.page)))?;
            ensure_overlay_font(document, page_id)?;
            let content = overlay_content(item)?;
            let stream = document.add_object(Stream::new(dictionary! {}, content));
            append_page_content(document, page_id, stream)?;
        }
    }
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

    fn sample_text_pdf() -> Vec<u8> {
        sample_text_pdf_with_content(b"BT /F1 12 Tf 100 200 Td (Hello) Tj ET")
    }

    fn sample_text_pdf_with_content(content: &[u8]) -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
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

    fn xobject_id(doc: &Document, owner_id: ObjectId, name: &[u8]) -> ObjectId {
        let owner = object_dict(doc, owner_id).unwrap();
        let resources = match owner.get(b"Resources").unwrap() {
            Object::Reference(id) => doc.get_dictionary(*id).unwrap(),
            Object::Dictionary(dict) => dict,
            _ => panic!("resources"),
        };
        let xobjects = match resources.get(b"XObject").unwrap() {
            Object::Reference(id) => doc.get_dictionary(*id).unwrap(),
            Object::Dictionary(dict) => dict,
            _ => panic!("xobjects"),
        };
        xobjects.get(name).unwrap().as_reference().unwrap()
    }

    fn form_content(doc: &Document, form_id: ObjectId) -> Vec<u8> {
        doc.get_object(form_id)
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap()
    }

    fn sample_form_text_pdf() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let form_resources = dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        };
        let form_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
                "Resources" => form_resources,
            },
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj ET".to_vec(),
        ));
        let page_resources = document.add_object(dictionary! {
            "XObject" => dictionary! { "Fm1" => form_id },
        });
        let content_id = document.add_object(Stream::new(dictionary! {}, b"q /Fm1 Do Q".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => page_resources,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn sample_nested_form_text_pdf() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let inner_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => font_id },
                },
            },
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj ET".to_vec(),
        ));
        let outer_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "Inner" => inner_id },
                },
            },
            b"q /Inner Do Q".to_vec(),
        ));
        let page_resources = document.add_object(dictionary! {
            "XObject" => dictionary! { "Outer" => outer_id },
        });
        let content_id =
            document.add_object(Stream::new(dictionary! {}, b"q /Outer Do Q".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => page_resources,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn sample_two_page_text_pdf() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = b"BT /F1 12 Tf 100 200 Td (Hello) Tj ET".to_vec();
        let content_one = document.add_object(Stream::new(dictionary! {}, content.clone()));
        let content_two = document.add_object(Stream::new(dictionary! {}, content));
        let page_one = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_one,
        });
        let page_two = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_two,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![
                Object::Reference(page_one),
                Object::Reference(page_two),
            ],
            "Count" => 2,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn sample_type0_pdf() -> Vec<u8> {
        let cmap = b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n2 beginbfchar\n<0001> <0041>\n<0002> <0042>\nendbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let cmap_id = document.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
        let descendant_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestType0",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "DW" => 500,
        });
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestType0",
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => cmap_id,
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 100 200 Td <00010002> Tj ET".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn sample_type0_vertical_pdf() -> Vec<u8> {
        sample_type0_vertical_pdf_with_content(b"BT /F1 12 Tf 100 200 Td <00010002> Tj ET")
    }

    fn sample_type0_vertical_pdf_with_content(content: &[u8]) -> Vec<u8> {
        let cmap = b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n2 beginbfchar\n<0001> <0041>\n<0002> <0042>\nendbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let cmap_id = document.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
        let descendant_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "CIDFontType2",
            "BaseFont" => "TestVertical",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal(b"Adobe".to_vec()),
                "Ordering" => Object::string_literal(b"Identity".to_vec()),
                "Supplement" => 0,
            },
            "DW" => 500,
        });
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestVertical",
            "Encoding" => "Identity-V",
            "DescendantFonts" => vec![Object::Reference(descendant_id)],
            "ToUnicode" => cmap_id,
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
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
    fn in_place_replacement_handles_a_vertical_composite_font() {
        let input = PdfFile::from_bytes(sample_type0_vertical_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "AB".to_string(),
                target: "BA".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<0002><0001>"));
    }

    #[test]
    fn in_place_vertical_group_joins_td_moves_along_the_baseline() {
        let input = PdfFile::from_bytes(sample_type0_vertical_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td <0001> Tj 0 -12 Td <0002> Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "AB".to_string(),
                target: "BA".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<0002><0001>"));
        let parsed = Content::decode(&content).unwrap();
        assert_eq!(
            parsed
                .operations
                .iter()
                .filter(|op| matches!(op.operator.as_ref(), "Tj" | "TJ"))
                .count(),
            1
        );
    }

    #[test]
    fn in_place_vertical_replacement_fits_by_shrinking() {
        let input = PdfFile::from_bytes(sample_type0_vertical_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "AB".to_string(),
                target: "BABA".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let parsed = Content::decode(&content).unwrap();
        // Four glyphs against a two-glyph source: the font shrinks to fit, so
        // no TJ gap is needed.
        let sizes = parsed
            .operations
            .iter()
            .filter(|op| op.operator == "Tf")
            .filter_map(|op| op.operands.get(1))
            .filter_map(|object| object.as_float().ok())
            .collect::<Vec<_>>();
        assert!(sizes.iter().any(|size| *size < 12.0 && *size > 4.0));
    }

    #[test]
    fn vertical_condensing_inserts_a_negative_tj_adjustment() {
        let mut operation = Operation::new(
            "Tj",
            vec![Object::String(vec![0, 1].into(), StringFormat::Hexadecimal)],
        );
        replace_operation_with_bytes(
            &mut operation,
            &[0, 1, 0, 2],
            BytePlacement {
                code_len: 2,
                vertical: true,
                target_width: 101.0,
                original_width: 100.0,
                h_scale: 1.0,
                size: 10.0,
            },
        )
        .unwrap();
        assert_eq!(operation.operator, "TJ");
        let items = operation.operands[0].as_array().unwrap();
        assert!(items
            .iter()
            .filter_map(|object| object.as_float().ok())
            .any(|value| value < 0.0));
    }

    #[test]
    fn in_place_replacement_edits_a_form_xobject() {
        let input = PdfFile::from_bytes(sample_form_text_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let form_id = xobject_id(&document, page_id, b"Fm1");
        let content = form_content(&document, form_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_recurses_into_nested_forms() {
        let input = PdfFile::from_bytes(sample_nested_form_text_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let outer_id = xobject_id(&document, page_id, b"Outer");
        let inner_id = xobject_id(&document, outer_id, b"Inner");
        let content = form_content(&document, inner_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_fallback_font_is_added_to_form_resources() {
        let input = PdfFile::from_bytes(sample_form_text_pdf());
        let output = PdfWriter::replace_text_in_place_with_font(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Ωmega".to_string(),
            }],
            bundled_fallback_font(),
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let form_id = xobject_id(&document, page_id, b"Fm1");
        let content = form_content(&document, form_id);
        assert!(String::from_utf8_lossy(&content).contains("FTrans"));
    }

    #[test]
    fn incremental_overlay_preserves_the_original_prefix() {
        let bytes = sample_pdf();
        let input = PdfFile::from_bytes(bytes.clone());
        let output = PdfWriter::append_text_overlay_with_options(
            &input,
            &[OverlayText {
                page: 1,
                x: 100.0,
                y: 200.0,
                size: 12.0,
                text: "Hallo".to_string(),
                cover: None,
                shaped: false,
                punctuation_compression: false,
                mcid: None,
            }],
            None,
            WriteMode::Incremental,
        )
        .unwrap();
        assert_eq!(&output[..bytes.len()], &bytes[..]);
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("FOverlay"));
    }

    #[test]
    fn incremental_in_place_edit_preserves_the_original_prefix() {
        let bytes = sample_text_pdf();
        let input = PdfFile::from_bytes(bytes.clone());
        let output = PdfWriter::replace_text_in_place_with_options(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
            &FontSearch::default(),
            None,
            WriteMode::Incremental,
        )
        .unwrap();
        assert_eq!(&output[..bytes.len()], &bytes[..]);
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn incremental_in_place_edit_adds_fallback_font_objects() {
        let bytes = sample_text_pdf();
        let input = PdfFile::from_bytes(bytes.clone());
        let output = PdfWriter::replace_text_in_place_with_options(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Ωmega".to_string(),
            }],
            &FontSearch::default(),
            Some(bundled_fallback_font()),
            WriteMode::Incremental,
        )
        .unwrap();
        assert_eq!(&output[..bytes.len()], &bytes[..]);
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("FTrans"));
    }

    #[test]
    fn in_place_replacement_reencodes_a_composite_font() {
        let input = PdfFile::from_bytes(sample_type0_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "AB".to_string(),
                target: "BA".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("<0002><0001>"));
    }

    #[test]
    fn in_place_replacement_rewrites_the_content_stream() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("<48><61><6C><6C><6F>"));
        assert!(!text.contains("Hello"));
        let parsed = Content::decode(&content).unwrap();
        assert!(parsed.operations.iter().any(|op| op.operator == "TJ"));
    }

    #[test]
    fn in_place_replacement_normalizes_source_whitespace() {
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello   world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_handles_the_quote_show_operator() {
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 14 TL 100 200 Td (Hello) ' ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let parsed = Content::decode(&content).unwrap();
        assert!(parsed.operations.iter().any(|op| op.operator == "T*"));
        assert!(!parsed.operations.iter().any(|op| op.operator == "'"));
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_handles_the_double_quote_show_operator() {
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 14 TL 100 200 Td 2 1 (Hello) \" ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let parsed = Content::decode(&content).unwrap();
        assert!(parsed.operations.iter().any(|op| op.operator == "Tw"));
        assert!(parsed.operations.iter().any(|op| op.operator == "Tc"));
        assert!(parsed.operations.iter().any(|op| op.operator == "T*"));
        assert!(!parsed.operations.iter().any(|op| op.operator == "\""));
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_synthesizes_spaces_from_tj_gaps() {
        // Layout extraction sees "Hello world"; the content stream has no
        // space glyph, only a -250 TJ gap between the words.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td [(Hello) -250 (world)] TJ ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_joins_a_line_split_across_show_operators() {
        // A producer split "Hello world" into two adjacent `Tj` operators.
        // The map is keyed by the line text from `layout dump`, so the writer
        // must match the whole run and drop the now-redundant second operator.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj ( world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("<48><61><6C><6C><6F>"));
        assert!(!text.contains("Hello"));
        let parsed = Content::decode(&content).unwrap();
        let shows = parsed
            .operations
            .iter()
            .filter(|op| matches!(op.operator.as_ref(), "Tj" | "TJ"))
            .count();
        assert_eq!(shows, 1, "the dropped operator must not paint an empty run");
    }

    #[test]
    fn in_place_replacement_joins_a_line_across_td_moves() {
        // Some producers position each fragment with `Td` instead of letting
        // the text matrix advance.  The fragments still share one baseline.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj 10 0 Td ( world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("<48><61><6C><6C><6F>"));
        assert!(!text.contains("world"));
        let parsed = Content::decode(&content).unwrap();
        let shows = parsed
            .operations
            .iter()
            .filter(|op| matches!(op.operator.as_ref(), "Tj" | "TJ"))
            .count();
        assert_eq!(shows, 1);
        // The positioning operator stays, so a following `Td` is still
        // relative to the same line matrix as before the edit.
        assert!(parsed
            .operations
            .iter()
            .any(|op| op.operator == "Td" && op.operands.len() == 2));
    }

    #[test]
    fn in_place_replacement_joins_rotated_text_along_its_baseline() {
        // `Td 10 0` moves along the rotated baseline; it must not be mistaken
        // for a new line just because the text-space `f` coordinate changes.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 0 1 -1 0 100 100 Tm (Hello) Tj 10 0 Td ( world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_joins_a_line_across_tm_moves() {
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj 1 0 0 1 110 200 Tm ( world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(String::from_utf8_lossy(&content).contains("<48><61><6C><6C><6F>"));
    }

    #[test]
    fn in_place_replacement_does_not_join_across_a_new_baseline() {
        // `Td 0 -14` starts a new line; merging it would corrupt the paragraph.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj 0 -14 Td ( world) Tj ET",
        ));
        let err = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello world".to_string(),
                target: "Hallo Welt".to_string(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::Edit(_)));
    }

    #[test]
    fn in_place_replacement_still_accepts_operator_level_maps() {
        // Both fragments are keys: the per-operator path must win over
        // joining, so existing fragment maps keep working unchanged.
        let input = PdfFile::from_bytes(sample_text_pdf_with_content(
            b"BT /F1 12 Tf 100 200 Td (Hello) Tj ( world) Tj ET",
        ));
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[
                TextReplacement {
                    page: 1,
                    source: "Hello".to_string(),
                    target: "Hallo".to_string(),
                },
                TextReplacement {
                    page: 1,
                    source: "world".to_string(),
                    target: "Welt".to_string(),
                },
            ],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("<48><61><6C><6C><6F>"));
        assert!(text.contains("<57><65><6C><74>"));
    }

    #[test]
    fn in_place_replacement_shrinks_a_longer_target() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let output = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "HelloHello".to_string(),
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let parsed = Content::decode(&content).unwrap();
        let sizes = parsed
            .operations
            .iter()
            .filter(|op| op.operator == "Tf")
            .filter_map(|op| op.operands.get(1))
            .filter_map(|object| object.as_float().ok())
            .collect::<Vec<_>>();
        assert!(sizes.iter().any(|size| *size < 12.0 && *size > 4.0));
        assert!(sizes.iter().any(|size| (*size - 12.0).abs() < 1e-4));
    }

    fn bundled_fallback_font() -> &'static [u8] {
        include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf")
    }

    #[test]
    fn in_place_replacement_embeds_a_fallback_for_a_missing_glyph() {
        // WinAnsi Helvetica has no Greek Omega; the supplied TrueType does.
        let input = PdfFile::from_bytes(sample_text_pdf());
        let output = PdfWriter::replace_text_in_place_with_font(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Ωmega".to_string(),
            }],
            bundled_fallback_font(),
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("FTrans"));
        // The fallback is a two-byte Identity-H font, and the original font is
        // restored after the run.
        assert!(text.contains("F1"));
        let parsed = Content::decode(&content).unwrap();
        assert!(parsed.operations.iter().any(|op| op.operator == "TJ"));
    }

    #[test]
    fn in_place_fallback_is_subset_once_and_shared_across_pages() {
        let input = PdfFile::from_bytes(sample_two_page_text_pdf());
        let output = PdfWriter::replace_text_in_place_with_font(
            &input,
            &[
                TextReplacement {
                    page: 1,
                    source: "Hello".to_string(),
                    target: "Ωmega".to_string(),
                },
                TextReplacement {
                    page: 2,
                    source: "Hello".to_string(),
                    target: "Ωmega".to_string(),
                },
            ],
            bundled_fallback_font(),
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        for page in [1_u32, 2] {
            let page_id = *document.get_pages().get(&page).unwrap();
            let content = document.get_page_content(page_id);
            assert!(String::from_utf8_lossy(&content).contains("FTrans"));
        }
        // Descriptor /FontName plus the two /BaseFont entries are written once
        // per subset.  A second page must reuse them, not embed another copy.
        let marker = b"TorcularFallback";
        let occurrences = output
            .windows(marker.len())
            .filter(|window| *window == marker)
            .count();
        assert_eq!(occurrences, 3);
    }

    #[test]
    fn in_place_replacement_keeps_the_source_font_when_it_can_encode() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let output = PdfWriter::replace_text_in_place_with_font(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "Hallo".to_string(),
            }],
            bundled_fallback_font(),
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(!String::from_utf8_lossy(&content).contains("FTrans"));
    }

    #[test]
    fn in_place_fallback_rejects_a_glyph_the_fallback_lacks() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let err = PdfWriter::replace_text_in_place_with_font(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "日本語".to_string(),
            }],
            bundled_fallback_font(),
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::Edit(_)));
    }

    #[test]
    fn in_place_replacement_rejects_unencodable_text() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let err = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Hello".to_string(),
                target: "日本語".to_string(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::Edit(_)));
    }

    #[test]
    fn in_place_replacement_reports_a_missing_source() {
        let input = PdfFile::from_bytes(sample_text_pdf());
        let err = PdfWriter::replace_text_in_place(
            &input,
            &[TextReplacement {
                page: 1,
                source: "Nope".to_string(),
                target: "Yes".to_string(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::Edit(_)));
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
    fn standard_width_uses_helvetica_metrics() {
        assert!(
            measure_standard_text_width("WWW", 12.0) > measure_standard_text_width("iii", 12.0)
        );
        assert!(measure_standard_text_width("€", 12.0) > 0.0);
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
                shaped: false,
                punctuation_compression: false,
                mcid: None,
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
    fn standard_overlay_encodes_win_ansi_and_rejects_cjk() {
        let input = PdfFile::from_bytes(sample_pdf());
        let output = PdfWriter::append_text_overlay(
            &input,
            &[OverlayText {
                page: 1,
                x: 100.0,
                y: 200.0,
                size: 12.0,
                text: "café €".to_string(),
                cover: None,
                shaped: false,
                punctuation_compression: false,
                mcid: None,
            }],
        )
        .unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        assert!(content.windows(2).any(|window| window == *b"ca"));
        assert!(content.contains(&0xE9));
        assert!(content.contains(&0x80));

        let err = PdfWriter::append_text_overlay(
            &input,
            &[OverlayText {
                page: 1,
                x: 100.0,
                y: 200.0,
                size: 12.0,
                text: "日本語".to_string(),
                cover: None,
                shaped: false,
                punctuation_compression: false,
                mcid: None,
            }],
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::Edit(_)));
    }

    /// Sum of the glyph count and the numeric adjustments in the last TJ array
    /// of a content stream.  The overlay appends its run last, so this reads
    /// back exactly the operator the writer produced.
    fn overlay_tj_sum(content: &[u8]) -> Option<(usize, f64)> {
        let text = String::from_utf8_lossy(content);
        let end = text.rfind("] TJ")?;
        let start = text[..end].rfind('[')?;
        let mut glyphs = 0;
        let mut adjustment = 0.0;
        // The encoder may glue an integer straight onto the next hex string
        // ("111<0005>"), so split on tokens rather than on whitespace.
        let mut rest = &text[start + 1..end];
        loop {
            let trimmed = rest.trim_start();
            if trimmed.is_empty() {
                break;
            }
            if let Some(hex) = trimmed.strip_prefix('<') {
                let close = hex.find('>')?;
                glyphs += 1;
                rest = &hex[close + 1..];
            } else {
                let len = trimmed
                    .find(|ch: char| ch.is_whitespace() || ch == '<')
                    .unwrap_or(trimmed.len());
                adjustment += trimmed[..len].parse::<f64>().ok()?;
                rest = &trimmed[len..];
            }
        }
        Some((glyphs, adjustment))
    }

    #[test]
    fn punctuation_compression_emits_a_half_em_tj_adjustment() {
        let font = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-content/data/fonts/ARPLUMingCN.ttf"
        ))
        .expect("CJK test font");
        let render = |compress: bool| {
            let input = PdfFile::from_bytes(sample_pdf());
            let output = PdfWriter::append_text_overlay_with_options(
                &input,
                &[OverlayText {
                    page: 1,
                    x: 100.0,
                    y: 200.0,
                    size: 12.0,
                    text: "一，二".to_string(),
                    cover: None,
                    shaped: false,
                    punctuation_compression: compress,
                    mcid: None,
                }],
                Some(&font),
                WriteMode::Full,
            )
            .unwrap();
            let document = Document::load_mem(&output).unwrap();
            let page_id = *document.get_pages().get(&1).unwrap();
            document.get_page_content(page_id)
        };
        assert!(overlay_tj_sum(&render(false)).is_none());
        assert_eq!(overlay_tj_sum(&render(true)), Some((3, 500.0)));
    }

    /// The `/W` advances the writer emits: `hmtx` rounded to thousandths.
    fn rounded_hmtx_sum(font_data: &[u8], text: &str) -> f64 {
        let font = FontRef::new(font_data).unwrap();
        let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
        text.chars()
            .map(|ch| {
                let gid = font.charmap().map(ch).expect("covered char");
                f64::from(metrics.advance_width(gid).unwrap_or(1000.0).round())
            })
            .sum()
    }

    fn overlay_with_font(text: &str, shaped: bool) -> Vec<u8> {
        overlay_with_font_data(text, shaped, bundled_fallback_font())
    }

    fn overlay_with_font_data(text: &str, shaped: bool, font_data: &[u8]) -> Vec<u8> {
        let input = PdfFile::from_bytes(sample_pdf());
        PdfWriter::append_text_overlay_with_options(
            &input,
            &[OverlayText {
                page: 1,
                x: 100.0,
                y: 200.0,
                size: 12.0,
                text: text.to_string(),
                cover: None,
                shaped,
                punctuation_compression: false,
                mcid: None,
            }],
            Some(font_data),
            WriteMode::Full,
        )
        .unwrap()
    }

    /// The text the reader extracts from page 1, in the same order and with the
    /// same ToUnicode decoding the `torcular text` command uses.
    fn extracted_text(bytes: &[u8]) -> String {
        let document = Document::load_mem(bytes).unwrap();
        let info = torcular_content::document_info(&document).unwrap();
        let page = info.pages.iter().find(|page| page.index == 1).unwrap();
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            &FontSearch::default(),
        );
        interpreter.run_page(&document, page.object_id).unwrap();
        let (layout, _) = interpreter.finish_page();
        layout
            .build_pdfium_text_page()
            .lines
            .iter()
            .map(|line| line.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn liga_font() -> &'static [u8] {
        include_bytes!("../tests/assets/fonts/noto-serif-fi-liga-subset.otf")
    }

    /// The appended overlay stream: everything after the last `Tm`.
    fn appended_show(bytes: &[u8]) -> String {
        let content = String::from_utf8_lossy(&page_content(bytes)).into_owned();
        content
            .rsplit("Tm\n")
            .next()
            .unwrap_or_default()
            .to_string()
    }

    fn page_content(bytes: &[u8]) -> Vec<u8> {
        let document = Document::load_mem(bytes).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        document.get_page_content(page_id)
    }

    #[test]
    fn a_shaped_overlay_pulls_the_kern_into_the_tj_array() {
        // "To AV" has two kern pairs; the shaped run is narrower than the
        // hmtx advances the subset font declares.
        let content = page_content(&overlay_with_font("To AV", true));
        let (glyphs, adjustment) = overlay_tj_sum(&content).expect("TJ array");
        assert_eq!(glyphs, 5, "one glyph per character");
        // A positive TJ number moves the pen left, tightening the run.
        assert!(
            adjustment > 0.5,
            "kerning must tighten the run, got {adjustment}"
        );
        // A positive TJ number shortens the advance, so the painted width is
        // the hmtx sum minus the adjustments.
        let painted =
            (rounded_hmtx_sum(bundled_fallback_font(), "To AV") - adjustment) / 1000.0 * 12.0;
        let shaped =
            crate::shaping::measure_shaped_text_width(bundled_fallback_font(), "To AV", 12.0)
                .unwrap();
        assert!(
            (painted - shaped).abs() < 0.01,
            "painted {painted} must match shaped {shaped}"
        );
    }

    #[test]
    fn an_unshaped_overlay_keeps_a_plain_tj_operator() {
        let content = page_content(&overlay_with_font("To AV", false));
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains(" Tj"), "uns shaped overlay must stay Tj");
        assert!(!text.contains("] TJ"));
    }

    #[test]
    fn a_run_without_kerning_is_byte_identical_either_way() {
        // "lll" has no GPOS pair, so shaping has nothing to adjust: the
        // writer must keep the plain Tj bytes instead of an all-zero TJ array.
        assert_eq!(
            overlay_with_font("lll", true),
            overlay_with_font("lll", false)
        );
        let content = page_content(&overlay_with_font("lll", true));
        assert!(!String::from_utf8_lossy(&content).contains("] TJ"));
    }

    #[test]
    fn a_shaped_ligature_paints_the_substituted_glyph() {
        // Noto Serif CJK subset to f/i and their liga glyph: "fi" shapes to
        // one glyph, so the overlay must paint that one code, not f then i.
        let output = overlay_with_font_data("fi", true, liga_font());
        let show = appended_show(&output);
        assert!(show.starts_with('<'), "one glyph code, got {show:?}");
        let close = show.find('>').expect("hex string");
        let code = &show[1..close];
        assert_eq!(code.len(), 4, "exactly one glyph code: {show:?}");
        assert!(show.ends_with("> Tj\nET\nQ\n"), "no TJ array: {show:?}");
        // The ligature gid is not the f or i the one-to-one path would paint.
        let font = FontRef::new(liga_font()).unwrap();
        let f = font.charmap().map('f').unwrap().to_u32();
        let i = font.charmap().map('i').unwrap().to_u32();
        let painted = u32::from_str_radix(code.trim(), 16).unwrap();
        assert!(
            painted != f && painted != i,
            "painted {painted} must be the liga glyph, not charmap {f}/{i}"
        );
    }

    #[test]
    fn a_shaped_ligature_publishes_the_cluster_in_to_unicode() {
        // The gid painted above is not in the font's cmap, so only the CMap can
        // tell a reader that it stands for both characters.
        let output = overlay_with_font_data("fi", true, liga_font());
        let show = appended_show(&output);
        let code = &show[1..show.find('>').unwrap()];
        let pdf = String::from_utf8_lossy(&output).into_owned();
        assert!(
            pdf.contains(&format!("<{code}> <00660069>")),
            "ToUnicode must map {code} to 0066 0069: {pdf}"
        );
        // f and i keep their own entries as the unshaped fallback.
        assert!(pdf.contains("<0066>") && pdf.contains("<0069>"), "{pdf}");
        assert_eq!(extracted_text(&output), "fi");
    }

    #[test]
    fn positioned_shaping_offsets_emit_per_glyph_text_matrices() {
        let glyphs = [
            crate::shaping::ShapedGlyph {
                glyph_id: 7,
                x_advance: 500,
                x_offset: 100,
                y_offset: 200,
                cluster: 0,
            },
            crate::shaping::ShapedGlyph {
                glyph_id: 8,
                x_advance: 400,
                x_offset: -50,
                y_offset: -100,
                cluster: 1,
            },
        ];
        let operations = positioned_glyph_operations(&[3, 4], &glyphs, 1000, 10.0, 20.0, 12.0);
        assert_eq!(operations.len(), 4);
        let encoded = Content { operations }
            .encode()
            .expect("encode positioned glyphs");
        let text = String::from_utf8(encoded).expect("utf8 content");
        assert!(text.contains("11.2 22.4 Tm"), "{text}");
        assert!(text.contains("15.4 18.8 Tm"), "{text}");
        assert!(text.contains("<0003> Tj"), "{text}");
        assert!(text.contains("<0004> Tj"), "{text}");
    }

    #[test]
    fn a_shaped_ligature_paints_its_measured_width() {
        // One liga glyph at 12 pt: the /W advance is the hmtx one and the
        // shaped advance is the same, so the painted width is the measured
        // width with no TJ adjustment.
        let output = overlay_with_font_data("fi", true, liga_font());
        assert!(!appended_show(&output).contains("] TJ"));
        let font = FontRef::new(liga_font()).unwrap();
        let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
        let glyph = crate::shaping::shape_ligature_run(liga_font(), "fi")
            .expect("ligature")
            .0
            .glyphs[0];
        let painted = f64::from(
            metrics
                .advance_width(skrifa::GlyphId::new(glyph.glyph_id))
                .unwrap()
                .round(),
        ) / 1000.0
            * 12.0;
        let shaped = crate::shaping::measure_shaped_text_width(liga_font(), "fi", 12.0).unwrap();
        assert!(
            (painted - shaped).abs() < 0.01,
            "painted {painted} must match shaped {shaped}"
        );
    }

    #[test]
    fn an_unshaped_ligature_keeps_the_old_bytes() {
        // Byte-for-byte the pre-shaping writer: f then i, one plain Tj.
        let output = overlay_with_font_data("fi", false, liga_font());
        assert_eq!(appended_show(&output), "<00010002> Tj\nET\nQ\n");
        // The unshaped run also keeps the one-to-one ToUnicode entries only.
        let pdf = String::from_utf8_lossy(&output).into_owned();
        assert!(pdf.contains("<0001> <0066>") && pdf.contains("<0002> <0069>"));
    }

    #[test]
    fn a_shaped_one_to_one_run_keeps_the_t_type_1b2_bytes() {
        // "To AV" has no substitution: the ligature path declines and the
        // kern TJ array must stay exactly what T-TYPE-1b2 wrote.
        let output = overlay_with_font("To AV", true);
        assert_eq!(
            appended_show(&output),
            "[<0003> 111<0005><0001> 55<0002> 74<0004>] TJ\nET\nQ\n"
        );
    }

    #[test]
    fn joined_arabic_paints_shaped_glyphs_in_visual_order() {
        let arabic = include_bytes!("../tests/assets/fonts/noto-arabic-subset.ttf");
        let shaped = overlay_with_font_data("السلام", true, arabic);
        let unshaped = overlay_with_font_data("السلام", false, arabic);
        assert_ne!(shaped, unshaped, "joined Arabic must paint shaped glyphs");
        let show = appended_show(&shaped);
        let close = show.find('>').expect("hex show");
        let code = &show[1..close];
        assert_eq!(
            code.len(),
            5 * 4,
            "one shaped glyph per cluster (lam-alef ligates): {show:?}"
        );
        // Extraction keeps six characters (the lam-alef ligature publishes
        // both code points); line-level bidi may still order the cluster
        // pair, so pin length and non-regression of the unshaped fallback.
        assert_eq!(extracted_text(&shaped).chars().count(), 6);
        assert_eq!(extracted_text(&unshaped).chars().count(), 6);
    }

    #[test]
    fn encrypted_input_is_never_rewritten() {
        use torcular_syntax::lopdf::{EncryptionState, EncryptionVersion, Permissions};

        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        document.trailer.set(
            "ID",
            vec![
                Object::string_literal(b"0123456789abcdef".to_vec()),
                Object::string_literal(b"0123456789abcdef".to_vec()),
            ],
        );
        let state = EncryptionState::try_from(EncryptionVersion::V2 {
            document: &document,
            owner_password: "owner",
            user_password: "secret",
            key_length: 128,
            permissions: Permissions::PRINTABLE,
        })
        .unwrap();
        document.encrypt(&state).unwrap();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();

        let input = PdfFile::from_bytes(bytes);
        let err = PdfWriter
            .write(&input, &WriteOptions::default())
            .unwrap_err();
        assert!(matches!(err, WriteError::EncryptedInput), "{err:?}");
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

    /// Mirrors `torcular-content/src/structure.rs::tagged_document()` (the
    /// fixture is test-private there): Document → Part → P(MCID 0, /Alt).
    fn tagged_document(content: &[u8]) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let struct_root_id = doc.new_object_id();
        let part_id = doc.new_object_id();
        let p_elem_id = doc.new_object_id();
        let parent_tree_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::default(), content.to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "StructParents" => Object::Integer(0),
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => Object::Reference(font_id) },
                },
            }),
        );
        doc.objects.insert(
            p_elem_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec().into()),
                "S" => Object::Name(b"P".to_vec().into()),
                "P" => Object::Reference(part_id),
                "Pg" => Object::Reference(page_id),
                "K" => vec![Object::Integer(0)],
                "A" => dictionary! {
                    "O" => Object::Name(b"Layout".to_vec().into()),
                    "Alt" => Object::String(b"a paragraph".to_vec().into(), StringFormat::Literal),
                },
            }),
        );
        doc.objects.insert(
            part_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructElem".to_vec().into()),
                "S" => Object::Name(b"Custom".to_vec().into()),
                "P" => Object::Reference(struct_root_id),
                "K" => vec![Object::Reference(p_elem_id)],
            }),
        );
        doc.objects.insert(
            struct_root_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"StructTreeRoot".to_vec().into()),
                "K" => vec![Object::Reference(part_id)],
                "RoleMap" => dictionary! { "Custom" => Object::Name(b"Section".to_vec().into()) },
                "ParentTree" => Object::Reference(parent_tree_id),
            }),
        );
        doc.objects.insert(
            parent_tree_id,
            Object::Dictionary(dictionary! {
                "Nums" => vec![
                    Object::Integer(0),
                    Object::Array(vec![Object::Reference(p_elem_id)]),
                ],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "StructTreeRoot" => Object::Reference(struct_root_id),
            "MarkInfo" => dictionary! { "Marked" => true },
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn overlay_without_mcid_keeps_the_unmarked_bytes() {
        let plain = overlay_content(&OverlayText {
            page: 1,
            x: 10.0,
            y: 100.0,
            size: 12.0,
            text: "hello".to_string(),
            cover: None,
            shaped: false,
            punctuation_compression: false,
            mcid: None,
        })
        .unwrap();
        let plain = String::from_utf8_lossy(&plain);
        assert!(!plain.contains("BDC") && !plain.contains("EMC"));

        let tagged = overlay_content(&OverlayText {
            mcid: Some(4),
            ..OverlayText {
                page: 1,
                x: 10.0,
                y: 100.0,
                size: 12.0,
                text: "hello".to_string(),
                cover: None,
                shaped: false,
                punctuation_compression: false,
                mcid: None,
            }
        })
        .unwrap();
        let tagged = String::from_utf8_lossy(&tagged);
        assert!(tagged.contains("/P <</MCID 4>> BDC"), "{tagged}");
        assert!(tagged.contains("EMC"), "{tagged}");
    }

    #[test]
    fn tagged_surgical_overlay_is_readable_in_structure_order() {
        let (mut doc, page_id) =
            tagged_document(b"BT /F1 12 Tf 10 100 Td /P <</MCID 0>> BDC (hello) Tj EMC ET");
        let unmark = BTreeSet::from([0u32]);
        crate::translate::strip_text_in_place_unmark(&mut doc, page_id, &unmark).unwrap();

        // Reusing MCID 0 must not leave a second, emptied sequence with the
        // same id in the page's concatenated content streams.
        let contents = doc
            .get_dictionary(page_id)
            .unwrap()
            .get(b"Contents")
            .unwrap()
            .clone();
        let ids: Vec<ObjectId> = match contents {
            Object::Array(items) => items
                .into_iter()
                .filter_map(|item| item.as_reference().ok())
                .collect(),
            other => vec![other.as_reference().unwrap()],
        };
        let mut source = Vec::new();
        for id in ids {
            if let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) {
                source.extend(stream.get_plain_content().unwrap());
            }
        }
        let source = String::from_utf8_lossy(&source);
        assert!(!source.contains("BDC"), "source tag survived: {source}");
        assert!(
            !source.contains("(hello)"),
            "source text survived: {source}"
        );

        write_overlay_body(
            &mut doc,
            &[OverlayText {
                page: 1,
                x: 10.0,
                y: 100.0,
                size: 12.0,
                text: "translated".to_string(),
                cover: None,
                shaped: false,
                punctuation_compression: false,
                mcid: Some(0),
            }],
            None,
        )
        .unwrap();

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let document = input.document().unwrap();
        let tree = torcular_content::structure::document_structure(&document).unwrap();
        let pid = *document.get_pages().get(&1).unwrap();
        let marked = torcular_content::structure::page_marked_content(&document, &tree, pid);
        assert_eq!(marked.len(), 1, "parent tree must still resolve MCID 0");
        assert_eq!(marked[0].0, 0);
        assert_eq!(marked[0].1.structure_type, "P");

        let info = torcular_content::document_info(&document).unwrap();
        let page = info.pages.iter().find(|page| page.index == 1).unwrap();
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            &FontSearch::default(),
        );
        interpreter.run_page(&document, page.object_id).unwrap();
        let (layout, _display_list) = interpreter.finish_page();
        assert!(!layout.glyphs.is_empty());
        assert!(layout
            .glyphs
            .iter()
            .all(|glyph| layout.styles[glyph.style as usize].mcid() == Some(0)));
        assert_eq!(layout.line_mcid(&layout.blocks[0].lines[0]), Some(0));

        let text_page =
            torcular_content::textpage::structure_text_page(&document, pid, &layout).unwrap();
        assert!(
            text_page
                .lines
                .iter()
                .any(|line| line.text.contains("translated")),
            "structure order lost the translation: {:?}",
            text_page.lines
        );
    }
}

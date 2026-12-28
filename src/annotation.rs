//! FreeText annotation creation with a generated appearance stream.
//!
//! The overlay pipeline paints translated text directly into the page content
//! streams; this module is the alternative: a real `/FreeText` annotation
//! whose `/AP /N` appearance stream is generated here, so viewers can select,
//! restyle or replace the text later.  Per ISO 32000-1 §12.5.5 (FreeText) and
//! §12.7.3.3 (default appearance /DA).

use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, MetadataProvider};
use torcular_content::appearance::{escape_literal, wrap_text, wrap_text_measured};
use torcular_content::interp::generate_text_field_appearance;
use torcular_content::metadata::decode_pdf_string;
use torcular_content::{Font, FontSearch};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, Object, PdfFile};

use crate::WriteError;

/// One FreeText annotation to create on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct FreeTextAnnotation {
    /// 1-based page number.
    pub page: u32,
    /// `/Rect` in PDF points: `[x0, y0, x1, y1]`.
    pub rect: [f32; 4],
    pub text: String,
    /// Font size in points (the /DA size).
    pub font_size: f32,
    /// Text colour as RGB 0..1; defaults to black.
    pub text_color: [f32; 3],
    /// Background colour (`/C`, mirrored in `/MK /BG`); `None` keeps the
    /// annotation transparent.
    pub background: Option<[f32; 3]>,
    /// Border colour (`/MK /BC`); `None` draws no border.
    pub border: Option<[f32; 3]>,
    /// Border width in points; only used when `border` is set.
    pub border_width: f32,
    /// Border style (`/BS /S`: S solid, D dashed, B beveled, I inset, U underline).
    pub border_style: Option<String>,
    /// Constant opacity (`/CA`) in 0..=1.
    pub opacity: f32,
    /// `/Q` text alignment: 0 left, 1 centre, 2 right.
    pub align: u8,
}

impl Default for FreeTextAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rect: [72.0, 72.0, 272.0, 122.0],
            text: String::new(),
            font_size: 12.0,
            text_color: [0.0, 0.0, 0.0],
            background: None,
            border: None,
            border_width: 1.0,
            border_style: None,
            opacity: 1.0,
            align: 0,
        }
    }
}

/// A created annotation: its object id and the page it was attached to.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct CreatedAnnotation {
    pub annotation: ObjectId,
    pub appearance: ObjectId,
    pub page: ObjectId,
}

/// Creates a `/FreeText` annotation with a generated appearance stream and
/// attaches it to the page's `/Annots` (creating `/Annots` when absent).
///
/// The appearance uses the standard-14 Helvetica under the resource name
/// `/Helv` — viewers substitute it, which keeps the annotation text
/// selectable and restyleable instead of baked into the page ink.
#[cfg(feature = "edit")]
pub fn create_free_text_annotation(
    document: &mut Document,
    spec: &FreeTextAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    let page_id = page_object_id(document, spec.page)?;

    // The standard Helvetica face for the default appearance; annotations
    // render with the viewer's Helvetica, matching pdfium's behaviour.
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
    });

    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, appearance_resources(font_id, spec.opacity)),
        generate_free_text_appearance(spec),
    ));

    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"FreeText".to_vec().into()),
        "Rect" => spec.rect.iter().map(|v| (*v as f64).into()).collect::<Vec<Object>>(),
        "F" => Object::Integer(4), // Print: the annotation paints on screen and paper.
        "CA" => Object::Real(spec.opacity.clamp(0.0, 1.0)),
        "Q" => Object::Integer(i64::from(spec.align.min(2))),
        "DA" => Object::String(
            format!(
                "/Helv {} Tf {} {} {} rg",
                spec.font_size,
                spec.text_color[0],
                spec.text_color[1],
                spec.text_color[2]
            )
            .into_bytes().into(),
            StringFormat::Literal,
        ),
        "AP" => dictionary! {
            "N" => Object::Reference(appearance_id),
        },
        "P" => Object::Reference(page_id),
    };
    if let Some(background) = spec.background {
        annot.set("C", colour_objects(&background));
    }
    if spec.background.is_some() || spec.border.is_some() {
        annot.set("MK", mark_dictionary(spec.background, spec.border));
    }
    if spec.border.is_some() || spec.border_style.is_some() {
        let mut bs = dictionary! {
            "W" => Object::Real(spec.border_width.max(0.0)),
        };
        if let Some(style) = &spec.border_style {
            bs.set("S", Object::Name(style.as_bytes().to_vec().into()));
            if style == "D" {
                bs.set("D", Object::Array(vec![Object::Integer(3)]));
            }
        }
        annot.set("BS", Object::Dictionary(bs));
    }
    if !spec.text.is_empty() {
        annot.set("Contents", pdf_text_string(&spec.text));
    }
    let annot_id = document.add_object(annot);

    attach_to_page(document, page_id, annot_id)?;
    Ok(CreatedAnnotation {
        annotation: annot_id,
        appearance: appearance_id,
        page: page_id,
    })
}

/// `/MK` needs both colours at once; keep any existing dictionary when the
/// annotation already carries one.
fn mark_dictionary(background: Option<[f32; 3]>, border: Option<[f32; 3]>) -> Object {
    let mut mk = Dictionary::default();
    if let Some(background) = background {
        mk.set(
            "BG",
            Object::Array(background.iter().map(|v| (*v as f64).into()).collect()),
        );
    }
    if let Some(border) = border {
        mk.set(
            "BC",
            Object::Array(border.iter().map(|v| (*v as f64).into()).collect()),
        );
    }
    Object::Dictionary(mk)
}

fn appearance_resources(font_id: ObjectId, opacity: f32) -> Dictionary {
    appearance_resources_named("Helv", font_id, opacity)
}

fn appearance_resources_named(name: &str, font_id: ObjectId, opacity: f32) -> Dictionary {
    let mut resources = dictionary! {
        "Font" => dictionary! {
            name => Object::Reference(font_id),
        },
    };
    if opacity < 1.0 {
        let gs = stroke_appearance_resources(opacity.clamp(0.0, 1.0));
        if let Ok(ext) = gs.get(b"ExtGState") {
            resources.set("ExtGState", ext.clone());
        }
    }
    resources
}

/// Builds the resources and content of a generated FreeText appearance.
pub(crate) fn free_text_appearance_parts(
    document: &mut Document,
    spec: &FreeTextAnnotation,
) -> (Dictionary, Vec<u8>) {
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
    });
    (
        appearance_resources(font_id, spec.opacity),
        generate_free_text_appearance(spec),
    )
}

/// Builds the resources and content of a generated caret appearance.
pub(crate) fn caret_appearance_parts(
    width: f32,
    height: f32,
    color: [f32; 3],
    opacity: f32,
    border_width: f32,
) -> (Dictionary, Vec<u8>) {
    (
        stroke_appearance_resources(opacity.clamp(0.0, 1.0)),
        caret_appearance_content(width, height, color, border_width),
    )
}

/// Builds the resources and content of a generated text-stamp appearance.
pub(crate) fn text_stamp_appearance_parts(
    document: &mut Document,
    width: f32,
    height: f32,
    text: &str,
    color: [f32; 3],
    border_width: f32,
    opacity: f32,
) -> (Dictionary, Vec<u8>) {
    let (mut resources, content) =
        text_stamp_appearance(width, height, text, color, border_width, opacity);
    add_text_stamp_font(document, &mut resources);
    (resources, content)
}

/// The form-XObject dictionary of an appearance stream: the `/BBox` spans the
/// annotation rectangle so viewers and Torcular's own annotation pass place
/// the content correctly.
pub(crate) fn appearance_dictionary(width: f32, height: f32, resources: Dictionary) -> Dictionary {
    dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Form".to_vec().into()),
        "BBox" => vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(width.round() as i64),
            Object::Integer(height.round() as i64),
        ],
        "Resources" => Object::Dictionary(resources),
    }
}

/// Generates the `/AP /N` form XObject content: background, border, then the
/// text wrapped into the annotation rectangle.
pub fn generate_free_text_appearance(spec: &FreeTextAnnotation) -> Vec<u8> {
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    // The form space is the /BBox space: run_annotations maps it onto the
    // /Rect, so the content draws directly in BBox units — no extra cm.
    let mut content = appearance_prefix(spec);
    content.push_str(&appearance_background(spec, width, height));
    content.push_str(&format!(
        "BT\n/Helv {:.2} Tf {} {} {} rg\n{:.2} TL\n",
        spec.font_size,
        spec.text_color[0],
        spec.text_color[1],
        spec.text_color[2],
        spec.font_size * 1.2
    ));

    let line_height = spec.font_size * 1.2;
    let usable = width - 4.0; // 2pt padding each side
    let mut baseline_y = height - spec.font_size - 2.0;
    for word_line in wrap_text(&spec.text, &mut |candidate| {
        // Measure with a conservative average advance: the viewer's Helvetica
        // is substituted at render time, so the wrap is best-effort.
        candidate.chars().count() as f32 * spec.font_size * 0.5 <= usable
    }) {
        if baseline_y < 0.0 {
            break; // The rectangle is full; keep the text that fit.
        }
        // /Q: left, centre, right.  Width is the same best-effort estimate
        // the wrap uses, since the viewer substitutes Helvetica.
        let line_width = word_line.chars().count() as f32 * spec.font_size * 0.5;
        let x = match spec.align {
            1 => ((width - line_width) / 2.0).max(2.0),
            2 => (width - line_width - 2.0).max(2.0),
            _ => 2.0,
        };
        content.push_str(&format!(
            "1 0 0 1 {x:.2} {:.2} Tm ({}) Tj\n",
            baseline_y,
            escape_literal(&word_line)
        ));
        baseline_y -= line_height;
    }
    content.push_str("ET\n");
    content.into_bytes()
}

/// Resource name of the embedded face in a FreeText appearance.
const FREE_TEXT_RESOURCE: &str = "FAnn";

/// The characters the standard Helvetica /WinAnsiEncoding can paint.  Newlines
/// are line breaks, not glyphs.
fn helvetica_covers(text: &str) -> bool {
    text.chars()
        .all(|ch| ch == '\n' || crate::win_ansi_code(ch).is_some())
}

/// Why a FreeText edit was skipped before touching the dictionary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreeTextSkip {
    /// Stable machine-readable reason (`font_coverage`).
    pub reason: &'static str,
    /// Characters the standard Helvetica and the supplied face cannot paint.
    pub missing_glyphs: Vec<char>,
}

/// Checks whether a FreeText `/Contents` target can be painted with the
/// standard Helvetica, or with `font_data` when Helvetica cannot encode it.
/// `None` means the edit can proceed; `Some` is the skip the caller reports
/// without rewriting `/Contents`.
pub fn preflight_free_text(text: &str, font_data: Option<&[u8]>) -> Option<FreeTextSkip> {
    if helvetica_covers(text) {
        return None;
    }
    let font = font_data.and_then(|data| FontRef::new(data).ok());
    let mut missing: Vec<char> = text
        .chars()
        .filter(|ch| {
            *ch != '\n'
                && match &font {
                    Some(font) => font.charmap().map(*ch).is_none(),
                    None => crate::win_ansi_code(*ch).is_none(),
                }
        })
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return None;
    }
    Some(FreeTextSkip {
        reason: "font_coverage",
        missing_glyphs: missing,
    })
}

/// A caller-supplied face that a FreeText appearance can embed when the
/// standard Helvetica cannot encode the target.
struct FreeTextFace<'a> {
    data: &'a [u8],
    font: FontRef<'a>,
    /// The subset font and its glyph remapper, built once so every FreeText
    /// annotation in the write shares one embedded font.
    built: Option<(ObjectId, subsetter::GlyphRemapper)>,
}

impl<'a> FreeTextFace<'a> {
    fn new(data: &'a [u8]) -> Result<Self, WriteError> {
        let font = FontRef::new(data)
            .map_err(|error| WriteError::Edit(format!("font parse failed: {error}")))?;
        Ok(Self {
            data,
            font,
            built: None,
        })
    }

    /// True when the face has a glyph for every character the appearance draws.
    fn covers(&self, text: &str) -> bool {
        text.chars()
            .all(|ch| ch == '\n' || self.font.charmap().map(ch).is_some())
    }

    fn ensure_subset(
        &mut self,
        document: &mut Document,
        texts: &[String],
    ) -> Result<(), WriteError> {
        if self.built.is_none() {
            let built = crate::create_subset_font(
                document,
                self.data,
                texts.iter().map(String::as_str),
                &self.font,
                "CJKAnnot",
                0,
            )?;
            self.built = Some(built);
        }
        Ok(())
    }
}

/// Generates a FreeText appearance that paints `spec.text` with a subset face:
/// Identity-H two-byte glyph codes selected through `remapper`, wrapped and
/// aligned with the face's real advances (ISO 32000-1 9.7.5, 12.5.5).
fn generate_free_text_appearance_with_face(
    spec: &FreeTextAnnotation,
    font: &FontRef<'_>,
    remapper: &subsetter::GlyphRemapper,
    resource: &str,
) -> Result<Vec<u8>, WriteError> {
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let metrics = font.glyph_metrics(Size::new(1000.0), LocationRef::default());
    let measure = |text: &str| -> f32 {
        text.chars()
            .map(|ch| {
                let gid = font.charmap().map(ch).unwrap_or(skrifa::GlyphId::NOTDEF);
                metrics.advance_width(gid).unwrap_or(0.0) * spec.font_size / 1000.0
            })
            .sum()
    };

    let mut content = appearance_prefix(spec);
    content.push_str(&appearance_background(spec, width, height));
    content.push_str(&format!(
        "BT\n/{resource} {:.2} Tf {} {} {} rg\n{:.2} TL\n",
        spec.font_size,
        spec.text_color[0],
        spec.text_color[1],
        spec.text_color[2],
        spec.font_size * 1.2
    ));

    let line_height = spec.font_size * 1.2;
    let usable = width - 4.0; // 2pt padding each side
    let mut baseline_y = height - spec.font_size - 2.0;
    for line in wrap_text_measured(&spec.text, &mut |candidate| measure(candidate) <= usable) {
        if baseline_y < 0.0 {
            break; // The rectangle is full; keep the text that fit.
        }
        let line_width = measure(&line);
        let x = match spec.align {
            1 => ((width - line_width) / 2.0).max(2.0),
            2 => (width - line_width - 2.0).max(2.0),
            _ => 2.0,
        };
        let mut hex = String::with_capacity(line.chars().count() * 4);
        for ch in line.chars() {
            let gid = font.charmap().map(ch).ok_or_else(|| {
                WriteError::Edit(format!("FreeText face has no glyph for {ch:?}"))
            })?;
            let subset_gid = remapper.get(gid.to_u32() as u16).ok_or_else(|| {
                WriteError::Edit(format!("FreeText face has no subset glyph for {ch:?}"))
            })?;
            hex.push_str(&format!("{subset_gid:04X}"));
        }
        content.push_str(&format!("1 0 0 1 {x:.2} {baseline_y:.2} Tm <{hex}> Tj\n"));
        baseline_y -= line_height;
    }
    content.push_str("ET\n");
    Ok(content.into_bytes())
}

/// Constant opacity prefix drawn before the background and text.
fn appearance_prefix(spec: &FreeTextAnnotation) -> String {
    if spec.opacity < 1.0 {
        "/GS gs\n".to_string()
    } else {
        String::new()
    }
}

/// Background and border of an appearance stream, shared by both text paths.
fn appearance_background(spec: &FreeTextAnnotation, width: f32, height: f32) -> String {
    let mut content = String::new();
    if let Some(background) = spec.background {
        content.push_str(&format!(
            "{} {} {} rg 0 0 {width:.2} {height:.2} re f
",
            background[0], background[1], background[2]
        ));
    }
    if let Some(border) = spec.border {
        let line = spec.border_width.max(0.0);
        if line > 0.0 {
            let half = line / 2.0;
            content.push_str(&format!(
                "{} {} {} RG {line:.2} w ",
                border[0], border[1], border[2]
            ));
            if let Some(style) = spec.border_style.as_deref() {
                match style {
                    "D" => content.push_str("[3] 0 d "),
                    _ => {}
                }
            }
            content.push_str(&format!(
                "{half:.2} {half:.2} {:.2} {:.2} re S
",
                (width - line).max(0.0),
                (height - line).max(0.0)
            ));
        }
    }
    content
}

/// One Ink annotation to create.  Stroke points are in page-space points;
/// the generated appearance translates them into the /BBox.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct InkAnnotation {
    pub page: u32,
    pub rect: [f32; 4],
    pub strokes: Vec<Vec<[f32; 2]>>,
    pub color: [f32; 3],
    pub border_width: f32,
    pub opacity: f32,
}

#[cfg(feature = "edit")]
impl Default for InkAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rect: [72.0, 72.0, 272.0, 172.0],
            strokes: Vec::new(),
            color: [0.0, 0.0, 0.0],
            border_width: 1.5,
            opacity: 1.0,
        }
    }
}

/// One Caret annotation to create.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct CaretAnnotation {
    pub page: u32,
    pub rect: [f32; 4],
    pub color: [f32; 3],
    pub opacity: f32,
    pub contents: Option<String>,
}

#[cfg(feature = "edit")]
impl Default for CaretAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rect: [72.0, 72.0, 84.0, 96.0],
            color: [0.0, 0.0, 0.0],
            opacity: 1.0,
            contents: None,
        }
    }
}

/// One Stamp annotation to create.  The caller supplies the appearance
/// content in /BBox space (0..width, 0..height); predefined Acrobat stamps
/// are artwork, not a generated shape.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct StampAnnotation {
    pub page: u32,
    pub rect: [f32; 4],
    /// Annotation /Name (for example Draft); spaces are rejected.
    pub name: String,
    pub appearance: Vec<u8>,
    pub contents: Option<String>,
}

/// One text stamp: a bordered label ("DRAFT", "APPROVED") drawn with a
/// standard Helvetica face inside the annotation appearance.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct TextStampAnnotation {
    pub page: u32,
    pub rect: [f32; 4],
    /// Annotation /Name (Draft, Approved, ...); spaces are rejected.
    pub name: String,
    pub text: String,
    pub color: [f32; 3],
    pub border_width: f32,
    /// Constant opacity (`/CA`) in 0..=1.
    pub opacity: f32,
    pub contents: Option<String>,
}

#[cfg(feature = "edit")]
impl Default for TextStampAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rect: [72.0, 72.0, 192.0, 112.0],
            name: "Draft".to_string(),
            text: "DRAFT".to_string(),
            color: [0.8, 0.1, 0.1],
            border_width: 2.0,
            opacity: 1.0,
            contents: None,
        }
    }
}

fn escape_show_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '(' | ')' | '\\' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Key carrying the generated text-stamp label so a later edit can rebuild
/// the appearance.  Standard `/Name` is the stamp name (Draft, Approved);
/// arbitrary raw stamp appearances keep their artwork and never get this key.
pub(crate) const TEXT_STAMP_TEXT_KEY: &str = "TorcularStampText";

fn text_stamp_appearance(
    width: f32,
    height: f32,
    text: &str,
    color: [f32; 3],
    border_width: f32,
    opacity: f32,
) -> (Dictionary, Vec<u8>) {
    let count = text.chars().count().max(1) as f32;
    let size = (height * 0.42)
        .min((width - 12.0).max(8.0) / (count * 0.62))
        .clamp(6.0, 96.0);
    let text_width = size * 0.62 * count;
    let text_x = ((width - text_width) / 2.0).max(4.0);
    let text_y = ((height - size) / 2.0 + size * 0.22).max(2.0);
    let border = border_width.max(0.5);
    let mut content = String::new();
    if opacity < 1.0 {
        content.push_str("/GS gs\n");
    }
    content.push_str(&format!(
        "q 1 1 1 rg 0 0 {width:.3} {height:.3} re f Q\n{r:.4} {g:.4} {b:.4} RG\n{border:.3} w\n{inset:.3} {inset:.3} {inner_w:.3} {inner_h:.3} re S\n{r:.4} {g:.4} {b:.4} rg\nBT /F1 {size:.2} Tf {text_x:.3} {text_y:.3} Td ({text}) Tj ET\n",
        r = color[0],
        g = color[1],
        b = color[2],
        border = border,
        inset = border / 2.0,
        inner_w = (width - border).max(1.0),
        inner_h = (height - border).max(1.0),
        text = escape_show_text(text),
    ));
    content.push_str("Q\n");
    let mut resources = Dictionary::new();
    resources.set("Font", Object::Dictionary(Dictionary::new()));
    if opacity < 1.0 {
        let gs = stroke_appearance_resources(opacity.clamp(0.0, 1.0));
        if let Ok(ext) = gs.get(b"ExtGState") {
            resources.set("ExtGState", ext.clone());
        }
    }
    (resources, content.into_bytes())
}

fn add_text_stamp_font(document: &mut Document, resources: &mut Dictionary) {
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
    });
    let mut fonts = Dictionary::new();
    fonts.set("F1", Object::Reference(font_id));
    resources.set("Font", Object::Dictionary(fonts));
}

/// Creates a /Stamp annotation whose appearance is a bordered label with the
/// given text, using /Helvetica as /F1.
#[cfg(feature = "edit")]
pub fn create_text_stamp_annotation(
    document: &mut Document,
    spec: &TextStampAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    if spec.name.is_empty() || spec.name.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err(format!("invalid stamp /Name {:?}", spec.name));
    }
    if spec.text.is_empty() || !spec.text.is_ascii() {
        return Err("text stamp needs printable ASCII text".to_string());
    }
    if !spec.opacity.is_finite() {
        return Err("stamp opacity must be finite".to_string());
    }
    let page_id = page_object_id(document, spec.page)?;
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let (mut resources, content) = text_stamp_appearance(
        width,
        height,
        &spec.text,
        spec.color,
        spec.border_width,
        spec.opacity.clamp(0.0, 1.0),
    );
    add_text_stamp_font(document, &mut resources);
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, resources),
        content,
    ));
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"Stamp".to_vec().into()),
        "Rect" => rect_objects(&spec.rect),
        "Name" => Object::Name(spec.name.as_bytes().to_vec().into()),
        "F" => Object::Integer(4),
        "C" => Object::Array(colour_objects(&spec.color)),
        "CA" => Object::Real(spec.opacity.clamp(0.0, 1.0)),
        "BS" => Object::Dictionary(dictionary! {
            "W" => Object::Real(spec.border_width.max(0.0)),
            "S" => Object::Name(b"S".to_vec().into()),
        }),
        TEXT_STAMP_TEXT_KEY => pdf_text_string(&spec.text),
        "AP" => Object::Dictionary(dictionary! { "N" => Object::Reference(appearance_id) }),
    };
    if let Some(contents) = &spec.contents {
        annot.set("Contents", Object::string_literal(contents.clone()));
    }
    annot.set("P", Object::Reference(page_id));
    let annotation = document.add_object(Object::Dictionary(annot));
    attach_to_page(document, page_id, annotation)?;
    Ok(CreatedAnnotation {
        annotation,
        appearance: appearance_id,
        page: page_id,
    })
}

fn stroke_appearance_resources(opacity: f32) -> Dictionary {
    let mut gs = Dictionary::new();
    gs.set("Type", Object::Name(b"ExtGState".to_vec().into()));
    gs.set("CA", Object::Real(opacity));
    gs.set("ca", Object::Real(opacity));
    let mut ext = Dictionary::new();
    ext.set("GS", Object::Dictionary(gs));
    let mut resources = Dictionary::new();
    resources.set("ExtGState", Object::Dictionary(ext));
    resources
}

fn rect_objects(rect: &[f32; 4]) -> Vec<Object> {
    rect.iter().map(|value| (*value as f64).into()).collect()
}

fn colour_objects(color: &[f32; 3]) -> Vec<Object> {
    color.iter().map(|value| (*value as f64).into()).collect()
}

/// Creates an /Ink annotation with a stroked polyline appearance.
#[cfg(feature = "edit")]
pub fn create_ink_annotation(
    document: &mut Document,
    spec: &InkAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    if spec.strokes.iter().all(|stroke| stroke.len() < 2) {
        return Err("ink needs at least one stroke with two points".to_string());
    }
    let page_id = page_object_id(document, spec.page)?;
    let (origin_x, origin_y) = (spec.rect[0], spec.rect[1]);
    let mut content = String::from("/GS gs ");
    content.push_str(&format!(
        "{:.4} {:.4} {:.4} RG
{:.3} w 1 J 1 j
",
        spec.color[0], spec.color[1], spec.color[2], spec.border_width
    ));
    for stroke in &spec.strokes {
        let mut points = stroke.iter();
        let Some(first) = points.next() else {
            continue;
        };
        content.push_str(&format!(
            "{:.3} {:.3} m
",
            first[0] - origin_x,
            first[1] - origin_y
        ));
        for point in points {
            content.push_str(&format!(
                "{:.3} {:.3} l
",
                point[0] - origin_x,
                point[1] - origin_y
            ));
        }
        content.push_str(
            "S
",
        );
    }
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, stroke_appearance_resources(spec.opacity)),
        content.into_bytes(),
    ));
    let ink_list = spec
        .strokes
        .iter()
        .map(|stroke| {
            Object::Array(
                stroke
                    .iter()
                    .flat_map(|point| [point[0], point[1]])
                    .map(|value| (value as f64).into())
                    .collect(),
            )
        })
        .collect();
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"Ink".to_vec().into()),
        "Rect" => rect_objects(&spec.rect),
        "C" => colour_objects(&spec.color),
        "BS" => Object::Dictionary(dictionary! { "W" => Object::Real(spec.border_width) }),
        "CA" => Object::Real(spec.opacity),
        "InkList" => Object::Array(ink_list),
        "F" => Object::Integer(4),
        "AP" => Object::Dictionary(dictionary! { "N" => Object::Reference(appearance_id) }),
    };
    annot.set("P", Object::Reference(page_id));
    let annotation = document.add_object(Object::Dictionary(annot));
    attach_to_page(document, page_id, annotation)?;
    Ok(CreatedAnnotation {
        annotation,
        appearance: appearance_id,
        page: page_id,
    })
}

/// One Highlight annotation to create.  Each rect is a selected line in
/// page-space points (x0, y0, x1, y1 with y up); the writer expands it into
/// the /QuadPoints quad the specification expects.
#[derive(Clone, Debug, PartialEq)]
#[cfg(feature = "edit")]
pub struct HighlightAnnotation {
    pub page: u32,
    pub rects: Vec<[f32; 4]>,
    pub color: [f32; 3],
    pub opacity: f32,
    pub contents: Option<String>,
}

#[cfg(feature = "edit")]
impl Default for HighlightAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rects: Vec::new(),
            color: [1.0, 1.0, 0.0],
            opacity: 0.4,
            contents: None,
        }
    }
}

fn highlight_appearance_resources(opacity: f32) -> Dictionary {
    let mut gs = Dictionary::new();
    gs.set("Type", Object::Name(b"ExtGState".to_vec().into()));
    gs.set("CA", Object::Real(opacity));
    gs.set("ca", Object::Real(opacity));
    gs.set("BM", Object::Name(b"Multiply".to_vec().into()));
    let mut ext = Dictionary::new();
    ext.set("GS", Object::Dictionary(gs));
    let mut resources = Dictionary::new();
    resources.set("ExtGState", Object::Dictionary(ext));
    resources
}

/// Creates a /Highlight annotation covering the given line rects.  The
/// appearance fills every rect with the highlight colour using Multiply so the
/// text underneath stays readable.
#[cfg(feature = "edit")]
pub fn create_highlight_annotation(
    document: &mut Document,
    spec: &HighlightAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rects.is_empty() {
        return Err("highlight needs at least one rect".to_string());
    }
    if spec
        .rects
        .iter()
        .any(|rect| rect[0] >= rect[2] || rect[1] >= rect[3])
    {
        return Err(format!("invalid highlight rects {:?}", spec.rects));
    }
    let page_id = page_object_id(document, spec.page)?;
    let (mut x0, mut y0, mut x1, mut y1) = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    for rect in &spec.rects {
        x0 = x0.min(rect[0]);
        y0 = y0.min(rect[1]);
        x1 = x1.max(rect[2]);
        y1 = y1.max(rect[3]);
    }
    let rect = [x0, y0, x1, y1];
    let mut content = String::from("/GS gs ");
    content.push_str(&format!(
        "{:.4} {:.4} {:.4} rg\n",
        spec.color[0], spec.color[1], spec.color[2]
    ));
    for line in &spec.rects {
        content.push_str(&format!(
            "{:.3} {:.3} {:.3} {:.3} re\nf\n",
            line[0] - x0,
            line[1] - y0,
            line[2] - line[0],
            line[3] - line[1]
        ));
    }
    let width = x1 - x0;
    let height = y1 - y0;
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, highlight_appearance_resources(spec.opacity)),
        content.into_bytes(),
    ));
    let mut quad_points = Vec::new();
    for line in &spec.rects {
        quad_points.extend([
            line[0], line[3], // upper left
            line[2], line[3], // upper right
            line[0], line[1], // lower left
            line[2], line[1], // lower right
        ]);
    }
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"Highlight".to_vec().into()),
        "Rect" => rect_objects(&rect),
        "C" => colour_objects(&spec.color),
        "CA" => Object::Real(spec.opacity),
        "QuadPoints" => Object::Array(
            quad_points
                .into_iter()
                .map(|value| (value as f64).into())
                .collect(),
        ),
        "F" => Object::Integer(4),
        "AP" => Object::Dictionary(dictionary! { "N" => Object::Reference(appearance_id) }),
    };
    if let Some(contents) = &spec.contents {
        annot.set(
            "Contents",
            Object::String(contents.as_bytes().to_vec().into(), StringFormat::Literal),
        );
    }
    annot.set("P", Object::Reference(page_id));
    let annotation = document.add_object(Object::Dictionary(annot));
    attach_to_page(document, page_id, annotation)?;
    Ok(CreatedAnnotation {
        annotation,
        appearance: appearance_id,
        page: page_id,
    })
}

/// Builds the two-bezier caret appearance content in `/BBox` space.
pub(crate) fn caret_appearance_content(
    width: f32,
    height: f32,
    color: [f32; 3],
    border_width: f32,
) -> Vec<u8> {
    let (left, bottom, right, top) = (0.0f32, 0.0f32, width, height);
    let mid = (left + right) / 2.0;
    let mut content = String::from("/GS gs ");
    content.push_str(&format!(
        "{:.4} {:.4} {:.4} RG
{:.4} {:.4} {:.4} rg
{:.3} w
",
        color[0],
        color[1],
        color[2],
        color[0],
        color[1],
        color[2],
        border_width.max(0.0),
    ));
    content.push_str(&format!(
        "{left:.3} {bottom:.3} m
"
    ));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c
",
        left + width * 0.27,
        bottom,
        mid,
        bottom + height * 0.44,
        mid,
        top
    ));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c
B*
",
        mid,
        bottom + height * 0.44,
        right - width * 0.27,
        bottom,
        right,
        bottom
    ));
    content.into_bytes()
}

/// Creates a /Caret annotation with pdfium's two-bezier caret appearance.
#[cfg(feature = "edit")]
pub fn create_caret_annotation(
    document: &mut Document,
    spec: &CaretAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    let page_id = page_object_id(document, spec.page)?;
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, stroke_appearance_resources(spec.opacity)),
        caret_appearance_content(width, height, spec.color, 0.5),
    ));
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"Caret".to_vec().into()),
        "Rect" => rect_objects(&spec.rect),
        "C" => colour_objects(&spec.color),
        "CA" => Object::Real(spec.opacity),
        "BS" => Object::Dictionary(dictionary! {
            "W" => Object::Real(0.5),
        }),
        "F" => Object::Integer(4),
        "AP" => Object::Dictionary(dictionary! { "N" => Object::Reference(appearance_id) }),
    };
    if let Some(contents) = &spec.contents {
        annot.set("Contents", pdf_text_string(contents));
    }
    annot.set("P", Object::Reference(page_id));
    let annotation = document.add_object(Object::Dictionary(annot));
    attach_to_page(document, page_id, annotation)?;
    Ok(CreatedAnnotation {
        annotation,
        appearance: appearance_id,
        page: page_id,
    })
}

/// Rewrites an existing `/Caret` annotation's geometry/style and rebuilds its
/// `/AP /N` appearance.  Omitted fields keep the current values.
#[cfg(feature = "edit")]
pub fn update_caret_annotation(
    document: &mut Document,
    annot_id: ObjectId,
    rect: Option<[f32; 4]>,
    color: Option<[f32; 3]>,
    opacity: Option<f32>,
    border_width: Option<f32>,
    contents: Option<&str>,
) -> Result<(), String> {
    let dict = document
        .get_dictionary(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))?
        .clone();
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    if subtype != "Caret" {
        return Err(format!("annotation {annot_id:?} is {subtype}, not Caret"));
    }
    let existing_rect = annotation_rect(document, annot_id)
        .ok_or_else(|| format!("Caret annotation {annot_id:?} has no usable /Rect"))?;
    let rect = rect.unwrap_or(existing_rect);
    if rect[0] >= rect[2] || rect[1] >= rect[3] || !rect.iter().all(|value| value.is_finite()) {
        return Err(format!("invalid Caret /Rect {rect:?}"));
    }
    let existing_color = annotation_colour(document, &dict, b"C").unwrap_or([0.0, 0.0, 0.0]);
    let color = color.map(clamp_rgb).unwrap_or(existing_color);
    let existing_opacity = dict
        .get_deref(b"CA", document)
        .ok()
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    let opacity = opacity
        .map(|value| {
            if value.is_finite() {
                Ok(value.clamp(0.0, 1.0))
            } else {
                Err("caret opacity must be finite".to_string())
            }
        })
        .transpose()?
        .unwrap_or(existing_opacity);
    let existing_width = dict
        .get_deref(b"BS", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|bs| bs.get_deref(b"W", document).ok())
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 100.0))
        .unwrap_or(0.5);
    let border_width = border_width
        .map(|value| {
            if value.is_finite() {
                Ok(value.clamp(0.0, 100.0))
            } else {
                Err("caret border width must be finite".to_string())
            }
        })
        .transpose()?
        .unwrap_or(existing_width);
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, stroke_appearance_resources(opacity)),
        caret_appearance_content(width, height, color, border_width),
    ));
    let mut dict = dict;
    dict.set("Rect", Object::Array(rect_objects(&rect)));
    dict.set("C", Object::Array(colour_objects(&color)));
    dict.set("CA", Object::Real(opacity));
    let mut bs = dict
        .get_deref(b"BS", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    bs.set("W", Object::Real(border_width));
    dict.set("BS", Object::Dictionary(bs));
    if let Some(contents) = contents {
        dict.set("Contents", pdf_text_string(contents));
    }
    let mut appearance = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    appearance.set("N", Object::Reference(appearance_id));
    dict.set("AP", Object::Dictionary(appearance));
    *document
        .get_dictionary_mut(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))? = dict;
    Ok(())
}

/// Result of a stamp edit: `appearance_regenerated` is true only for a
/// generated text stamp; arbitrary raw stamp artwork is preserved untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(feature = "edit")]
pub struct StampUpdateOutcome {
    pub appearance_regenerated: bool,
    pub text_stamp: bool,
}

fn stamp_label(document: &Document, dict: &Dictionary) -> Option<String> {
    if let Some(label) = dict
        .get_deref(TEXT_STAMP_TEXT_KEY.as_bytes(), document)
        .ok()
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string)
        .filter(|label| !label.is_empty() && label.is_ascii())
    {
        return Some(label);
    }
    // Backwards compatibility for text stamps written before the marker key:
    // only recognise our generated bordered-label appearance, never arbitrary
    // stamp artwork.
    let appearance_id = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|ap| ap.get_deref(b"N", document).ok())
        .and_then(|value| value.as_reference().ok())?;
    let stream = match document.get_object(appearance_id).ok()? {
        Object::Stream(stream) => stream,
        _ => return None,
    };
    let content = stream
        .decompressed_content()
        .ok()
        .or_else(|| stream.get_plain_content().ok())?;
    let text = String::from_utf8_lossy(&content);
    if !text.contains("q 1 1 1 rg") || !text.contains("BT /F1 ") || !text.contains(" Tj ET") {
        return None;
    }
    let start = text.find("BT /F1 ")?;
    let open = text[start..].find('(')? + start;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut end = None;
    for (offset, ch) in text[open..].char_indices() {
        match ch {
            '\\' if !escaped => escaped = true,
            '(' if !escaped => depth += 1,
            ')' if !escaped => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end = Some(open + offset);
                    break;
                }
            }
            _ => escaped = false,
        }
    }
    let end = end?;
    let raw = &text[open + 1..end];
    let mut label = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                label.push(next);
            }
        } else {
            label.push(ch);
        }
    }
    (!label.is_empty() && label.is_ascii()).then_some(label)
}

pub(crate) fn refresh_stamp_appearance(
    document: &mut Document,
    dict: &mut Dictionary,
) -> Result<bool, String> {
    let Some(label) = stamp_label(document, dict) else {
        return Ok(false);
    };
    let rect = annotation_rect_from_dict(document, dict)
        .ok_or_else(|| "Stamp annotation has no usable /Rect".to_string())?;
    if rect[0] >= rect[2] || rect[1] >= rect[3] {
        return Err(format!("invalid Stamp /Rect {rect:?}"));
    }
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    let color = annotation_colour(document, dict, b"C").unwrap_or([0.0, 0.0, 0.0]);
    let opacity = dict
        .get_deref(b"CA", document)
        .ok()
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    let border_width = dict
        .get_deref(b"BS", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|bs| bs.get_deref(b"W", document).ok())
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 100.0))
        .unwrap_or(2.0);
    let (resources, content) = text_stamp_appearance_parts(
        document,
        width,
        height,
        &label,
        color,
        border_width,
        opacity,
    );
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, resources),
        content,
    ));
    let mut appearance = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    appearance.set("N", Object::Reference(appearance_id));
    dict.set("AP", Object::Dictionary(appearance));
    Ok(true)
}

fn annotation_rect_from_dict(document: &Document, dict: &Dictionary) -> Option<[f32; 4]> {
    let array = dict.get_deref(b"Rect", document).ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    (values.len() >= 4).then(|| {
        [
            values[0].min(values[2]),
            values[1].min(values[3]),
            values[0].max(values[2]),
            values[1].max(values[3]),
        ]
    })
}

/// Rewrites a `/Stamp` annotation's rectangle, contents and style.  A generated
/// text stamp rebuilds `/AP /N`; a raw stamp preserves its supplied artwork
/// and only updates the annotation dictionary keys.
#[cfg(feature = "edit")]
pub fn update_stamp_annotation(
    document: &mut Document,
    annot_id: ObjectId,
    rect: Option<[f32; 4]>,
    color: Option<[f32; 3]>,
    opacity: Option<f32>,
    border_width: Option<f32>,
    contents: Option<&str>,
) -> Result<StampUpdateOutcome, String> {
    let dict = document
        .get_dictionary(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))?
        .clone();
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    if subtype != "Stamp" {
        return Err(format!("annotation {annot_id:?} is {subtype}, not Stamp"));
    }
    let mut dict = dict;
    if let Some(rect) = rect {
        if rect[0] >= rect[2] || rect[1] >= rect[3] || !rect.iter().all(|value| value.is_finite()) {
            return Err(format!("invalid Stamp /Rect {rect:?}"));
        }
        dict.set("Rect", Object::Array(rect_objects(&rect)));
    }
    if let Some(color) = color {
        let color = clamp_rgb(color);
        dict.set("C", Object::Array(colour_objects(&color)));
    }
    if let Some(opacity) = opacity {
        if !opacity.is_finite() {
            return Err("stamp opacity must be finite".to_string());
        }
        dict.set("CA", Object::Real(opacity.clamp(0.0, 1.0)));
    }
    if let Some(width) = border_width {
        if !width.is_finite() {
            return Err("stamp border width must be finite".to_string());
        }
        let mut bs = dict
            .get_deref(b"BS", document)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .cloned()
            .unwrap_or_default();
        bs.set("W", Object::Real(width.clamp(0.0, 100.0)));
        dict.set("BS", Object::Dictionary(bs));
    }
    if let Some(contents) = contents {
        dict.set("Contents", pdf_text_string(contents));
    }
    let appearance_regenerated = refresh_stamp_appearance(document, &mut dict)?;
    *document
        .get_dictionary_mut(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))? = dict;
    Ok(StampUpdateOutcome {
        appearance_regenerated,
        text_stamp: appearance_regenerated,
    })
}

/// Creates a /Stamp annotation from caller-supplied appearance content.
#[cfg(feature = "edit")]
pub fn create_stamp_annotation(
    document: &mut Document,
    spec: &StampAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    if spec.appearance.is_empty() {
        return Err("stamp needs appearance content".to_string());
    }
    if spec.name.is_empty() || spec.name.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err(format!("invalid stamp /Name {:?}", spec.name));
    }
    let page_id = page_object_id(document, spec.page)?;
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, Dictionary::new()),
        spec.appearance.clone(),
    ));
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"Stamp".to_vec().into()),
        "Rect" => rect_objects(&spec.rect),
        "Name" => Object::Name(spec.name.as_bytes().to_vec().into()),
        "F" => Object::Integer(4),
        "AP" => Object::Dictionary(dictionary! { "N" => Object::Reference(appearance_id) }),
    };
    if let Some(contents) = &spec.contents {
        annot.set("Contents", Object::string_literal(contents.clone()));
    }
    annot.set("P", Object::Reference(page_id));
    let annotation = document.add_object(Object::Dictionary(annot));
    attach_to_page(document, page_id, annotation)?;
    Ok(CreatedAnnotation {
        annotation,
        appearance: appearance_id,
        page: page_id,
    })
}

/// Regenerates /AP appearances for widgets that carry a rich-text /RV value.
///
/// Acrobat writes /RV for styled text fields and regenerates the appearance
/// when it opens the document.  This is the writer-side equivalent: the
/// standard Helvetica family is referenced (never embedded) and the field's
/// inherited /DA size and /Q alignment select the base style.
#[cfg(feature = "edit")]
pub fn refresh_rich_text_appearances(document: &mut Document) -> Result<usize, String> {
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    let mut refreshed = 0;
    for page_id in pages {
        let annots = match document.get_dictionary(page_id) {
            Ok(page) => match page.get(b"Annots") {
                Ok(Object::Array(array)) => array.clone(),
                Ok(Object::Reference(id)) => match document.get_object(*id) {
                    Ok(Object::Array(array)) => array.clone(),
                    _ => continue,
                },
                _ => continue,
            },
            _ => continue,
        };
        for annot in annots {
            let Object::Reference(annot_id) = annot else {
                continue;
            };
            let Some(rect) = annotation_rect(document, annot_id) else {
                continue;
            };
            let (width, height) = (rect[2] - rect[0], rect[3] - rect[1]);
            if width <= 1.0 || height <= 1.0 {
                continue;
            }
            let (rv, size, align) = match inherited_rich_text(document, annot_id) {
                Some(values) => values,
                None => continue,
            };
            let runs = torcular_content::rich_text::parse_rich_text(&rv, size, [0.0, 0.0, 0.0]);
            if runs.is_empty() {
                continue;
            }
            let content =
                torcular_content::rich_text::generate_content(&runs, width, height, align);
            let resources = rich_text_resources(document);
            let appearance = document.add_object(Stream::new(
                appearance_dictionary(width, height, resources),
                content,
            ));
            let Some(dict) = document.get_dictionary_mut(annot_id).ok() else {
                continue;
            };
            dict.set(
                "AP",
                Object::Dictionary(dictionary! { "N" => Object::Reference(appearance) }),
            );
            refreshed += 1;
        }
    }
    Ok(refreshed)
}

fn annotation_rect(document: &Document, annot_id: ObjectId) -> Option<[f32; 4]> {
    let dict = document.get_dictionary(annot_id).ok()?;
    let array = dict.get(b"Rect").ok()?.as_array().ok()?;
    if array.len() != 4 {
        return None;
    }
    let mut rect = [0.0f32; 4];
    for (slot, value) in rect.iter_mut().zip(array) {
        *slot = value.as_float().ok()?;
    }
    Some(rect)
}

/// Walks /Parent for /RV, /DA and /Q; returns the markup, base size and align.
fn inherited_rich_text(document: &Document, annot_id: ObjectId) -> Option<(String, f32, u8)> {
    let mut current = document.get_dictionary(annot_id).ok();
    let mut rv = None;
    let mut size = None;
    let mut align = 0u8;
    let mut depth = 0;
    while let Some(dict) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        if rv.is_none() {
            rv = dict
                .get_deref(b"RV", document)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string);
        }
        if size.is_none() {
            if let Ok(da) = dict.get_deref(b"DA", document) {
                if let Ok(da) = da.as_str() {
                    size = da_size(&decode_pdf_string(da));
                }
            }
        }
        if let Ok(value) = dict.get(b"Q") {
            if let Ok(value) = value.as_i64() {
                align = value.clamp(0, 2) as u8;
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|object| object.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok());
    }
    rv.map(|rv| (rv, size.unwrap_or(12.0), align))
}

fn da_size(da: &str) -> Option<f32> {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    let position = tokens.iter().position(|token| *token == "Tf")?;
    if position == 0 {
        return None;
    }
    tokens[position - 1]
        .parse::<f32>()
        .ok()
        .filter(|size| *size > 0.0)
}

fn rich_text_resources(document: &mut Document) -> Dictionary {
    let mut fonts = Dictionary::new();
    for (name, base) in [
        ("F1", "Helvetica"),
        ("F2", "Helvetica-Bold"),
        ("F3", "Helvetica-Oblique"),
        ("F4", "Helvetica-BoldOblique"),
    ] {
        let id = document.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(base.as_bytes().to_vec().into()),
            "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
        });
        fonts.set(name, Object::Reference(id));
    }
    let mut resources = Dictionary::new();
    resources.set("Font", Object::Dictionary(fonts));
    resources
}
pub(crate) fn page_object_id(document: &Document, page: u32) -> Result<ObjectId, String> {
    let info =
        torcular_content::document_info(document).map_err(|error| format!("page tree: {error}"))?;
    info.pages
        .iter()
        .find(|candidate| candidate.index == page)
        .map(|candidate| candidate.object_id)
        .ok_or_else(|| format!("page {page} not found (1..={})", info.pages.len()))
}

pub(crate) fn attach_to_page(
    document: &mut Document,
    page_id: ObjectId,
    annot_id: ObjectId,
) -> Result<(), String> {
    if !matches!(
        document.get_object(page_id),
        Ok(Object::Dictionary(_)) | Ok(Object::Stream(_))
    ) {
        return Err(format!("page object {page_id:?} is not a dictionary"));
    }
    // Resolve an indirect /Annots array before the mutable page borrow.
    let existing = match document.get_object(page_id) {
        Ok(Object::Dictionary(dict)) => match dict.get(b"Annots") {
            Ok(Object::Array(array)) => Some(array.clone()),
            Ok(Object::Reference(id)) => match document.get_object(*id) {
                Ok(Object::Array(array)) => Some(array.clone()),
                _ => None,
            },
            _ => None,
        },
        Ok(Object::Stream(stream)) => match stream.dict.get(b"Annots") {
            Ok(Object::Array(array)) => Some(array.clone()),
            Ok(Object::Reference(id)) => match document.get_object(*id) {
                Ok(Object::Array(array)) => Some(array.clone()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let mut annots = existing.unwrap_or_default();
    annots.push(Object::Reference(annot_id));
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page object: {error}"))?;
    page_dict.set("Annots", Object::Array(annots));
    Ok(())
}

/// Creates the FreeText annotations and writes the document.  The
/// `incremental` mode keeps the original bytes as a prefix (refusing
/// signature-bearing inputs, like the text overlay).
/// Applies an arbitrary document edit and writes the result through the same
/// save path as the FreeText writer (incremental mode preserves the prefix
/// and refuses signature-bearing inputs).
// The closure mutates the object graph directly; `EditTransaction::save_document`
// owns the save path (A3).
#[cfg(feature = "edit")]
pub fn write_with_edit(
    input: &PdfFile,
    incremental: bool,
    edit: impl FnOnce(&mut Document) -> Result<(), String>,
) -> Result<Vec<u8>, crate::WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = incremental.then(|| document.clone());
    edit(&mut document).map_err(WriteError::Edit)?;
    crate::edit::EditTransaction::save_document(document, input, original)
        .map_err(crate::WriteError::from)
}

#[cfg(feature = "edit")]
pub fn write_with_annotations(
    input: &PdfFile,
    specs: &[FreeTextAnnotation],
    incremental: bool,
) -> Result<Vec<u8>, crate::WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let base = incremental.then(|| document.clone());
    for spec in specs {
        create_free_text_annotation(&mut document, spec).map_err(crate::WriteError::Edit)?;
    }
    let mode = if incremental {
        crate::edit::SaveMode::Incremental
    } else {
        crate::edit::SaveMode::Full
    };
    let transaction = crate::edit::EditTransaction::from_file_with_base(&mut document, input, base);
    transaction.save(mode).map_err(crate::WriteError::from)
}

/// Where an annotation dictionary lives.
///
/// Most annotations are indirect objects (/Annots holds a reference); ISO
/// 32000-1 §12.5.2 also allows the dictionary itself to sit directly in the
/// /Annots array.  The inline variant addresses that entry by page object id
/// and zero-based array index so the writer can replace it in place without
/// touching the rest of the array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationTarget {
    /// An indirect object.
    Indirect(ObjectId),
    /// A direct dictionary at `page`'s /Annots[`index`].
    Inline { page: ObjectId, index: usize },
}

impl AnnotationTarget {
    /// The object id of an indirect annotation; inline targets have none.
    pub fn object_id(self) -> Option<ObjectId> {
        match self {
            Self::Indirect(id) => Some(id),
            Self::Inline { .. } => None,
        }
    }

    /// The zero-based /Annots index of an inline annotation.
    pub fn inline_index(self) -> Option<usize> {
        match self {
            Self::Indirect(_) => None,
            Self::Inline { index, .. } => Some(index),
        }
    }

    /// A stable report label: `obj 12 0 R` or `annots[3]`.
    pub fn label(self) -> String {
        match self {
            Self::Indirect(id) => format!("obj {} {} R", id.0, id.1),
            Self::Inline { index, .. } => format!("annots[{index}]"),
        }
    }
}

impl From<ObjectId> for AnnotationTarget {
    fn from(id: ObjectId) -> Self {
        Self::Indirect(id)
    }
}

/// One annotation found on a page, for text matching and reporting.
#[derive(Clone, Debug, PartialEq)]
pub struct PageAnnotation {
    /// 1-based page number.
    pub page: u32,
    /// Where the annotation dictionary lives (indirect object or inline
    /// /Annots entry).
    pub object: AnnotationTarget,
    /// /Subtype without the leading slash.
    pub subtype: String,
    /// Normalised /Rect in points: [left, bottom, right, top].
    pub rect: Option<[f64; 4]>,
    /// Decoded /Contents.
    pub contents: Option<String>,
    /// /NM unique name, when present.
    pub name: Option<String>,
}

/// Reads an annotation dictionary by target.
fn annotation_dictionary(document: &Document, target: AnnotationTarget) -> Option<Dictionary> {
    match target {
        AnnotationTarget::Indirect(id) => document.get_dictionary(id).ok().cloned(),
        AnnotationTarget::Inline { page, index } => {
            let page_dict = document.get_dictionary(page).ok()?;
            let annots = page_dict
                .get_deref(b"Annots", document)
                .ok()?
                .as_array()
                .ok()?;
            annots.get(index)?.as_dict().ok().cloned()
        }
    }
}

/// The /Annots array object id when a page keeps it in an indirect object.
fn page_annots_object(document: &Document, page: ObjectId) -> Result<Option<ObjectId>, WriteError> {
    let page_dict = document
        .get_dictionary(page)
        .map_err(|error| WriteError::Edit(format!("page {page:?}: {error}")))?;
    match page_dict.get(b"Annots") {
        Ok(Object::Reference(id)) => Ok(Some(*id)),
        Ok(Object::Array(_)) => Ok(None),
        Ok(_) => Err(WriteError::Edit(format!(
            "page {page:?} /Annots is not an array"
        ))),
        Err(_) => Err(WriteError::Edit(format!("page {page:?} has no /Annots"))),
    }
}

/// Replaces an annotation dictionary.  For an inline target only the
/// addressed /Annots entry changes; every other array item and the page
/// dictionary stay as they were.
fn replace_annotation_dictionary(
    document: &mut Document,
    target: AnnotationTarget,
    dict: Dictionary,
) -> Result<(), WriteError> {
    match target {
        AnnotationTarget::Indirect(id) => {
            *document
                .get_dictionary_mut(id)
                .map_err(|error| WriteError::Edit(format!("annotation {id:?}: {error}")))? = dict;
        }
        AnnotationTarget::Inline { page, index } => {
            let annots_id = page_annots_object(document, page)?;
            let array = match annots_id {
                Some(id) => match document
                    .get_object_mut(id)
                    .map_err(|error| WriteError::Edit(format!("page {page:?} /Annots: {error}")))?
                {
                    Object::Array(items) => items,
                    _ => {
                        return Err(WriteError::Edit(format!(
                            "page {page:?} /Annots is not an array"
                        )))
                    }
                },
                None => match document
                    .get_dictionary_mut(page)
                    .map_err(|error| WriteError::Edit(format!("page {page:?}: {error}")))?
                    .get_mut(b"Annots")
                    .map_err(|error| WriteError::Edit(format!("page {page:?}: {error}")))?
                {
                    Object::Array(items) => items,
                    _ => {
                        return Err(WriteError::Edit(format!(
                            "page {page:?} /Annots is not an array"
                        )))
                    }
                },
            };
            let slot = array.get_mut(index).ok_or_else(|| {
                WriteError::Edit(format!("page {page:?} /Annots[{index}] is missing"))
            })?;
            *slot = Object::Dictionary(dict);
        }
    }
    Ok(())
}

/// Sets one key on an annotation dictionary and writes it back.
fn set_annotation_key(
    document: &mut Document,
    target: AnnotationTarget,
    key: &str,
    value: Object,
) -> Result<(), WriteError> {
    let Some(mut dict) = annotation_dictionary(document, target) else {
        return Err(WriteError::Edit(format!(
            "annotation {} not found",
            target.label()
        )));
    };
    dict.set(key, value);
    replace_annotation_dictionary(document, target, dict)
}

/// Returns the annotations attached to a page, in /Annots order.
pub fn page_annotations(document: &Document, page: u32, page_id: ObjectId) -> Vec<PageAnnotation> {
    let Ok(page_dict) = document.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(annots) = page_dict
        .get_deref(b"Annots", document)
        .and_then(Object::as_array)
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (index, annot) in annots.iter().enumerate() {
        // /Annots may hold a reference or, per ISO 32000-1 §12.5.2, the
        // annotation dictionary itself.
        let (object, dict) = match annot {
            Object::Reference(id) => {
                let Ok(Object::Dictionary(dict)) = document.get_object(*id) else {
                    continue;
                };
                (AnnotationTarget::Indirect(*id), dict)
            }
            Object::Dictionary(dict) => (
                AnnotationTarget::Inline {
                    page: page_id,
                    index,
                },
                dict,
            ),
            _ => continue,
        };
        let subtype = dict
            .get_deref(b"Subtype", document)
            .ok()
            .and_then(|value| value.as_name().ok())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .unwrap_or_default();
        let rect = dict
            .get_deref(b"Rect", document)
            .ok()
            .and_then(|value| value.as_array().ok())
            .and_then(|array| {
                let values = array
                    .iter()
                    .filter_map(|value| {
                        document
                            .dereference(value)
                            .ok()
                            .and_then(|(_, value)| value.as_float().ok())
                    })
                    .collect::<Vec<_>>();
                (values.len() >= 4).then(|| {
                    let x0 = f64::from(values[0].min(values[2]));
                    let y0 = f64::from(values[1].min(values[3]));
                    let x1 = f64::from(values[0].max(values[2]));
                    let y1 = f64::from(values[1].max(values[3]));
                    [x0, y0, x1, y1]
                })
            });
        let contents = dict
            .get_deref(b"Contents", document)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
            .filter(|text| !text.is_empty());
        let name = dict
            .get_deref(b"NM", document)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
            .filter(|text| !text.is_empty());
        found.push(PageAnnotation {
            page,
            object,
            subtype,
            rect,
            contents,
            name,
        });
    }
    found
}

/// One annotation /Contents rewrite.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnotationTextEdit {
    /// 1-based page number (used for validation and reporting).
    pub page: u32,
    /// Annotation target from PageAnnotation::object.
    pub annotation: AnnotationTarget,
    /// New text.
    pub text: String,
}

/// An edit that update_annotation_texts actually applied.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedAnnotation {
    pub page: u32,
    pub annotation: AnnotationTarget,
    /// /Subtype of the edited annotation.
    pub subtype: String,
    /// True when /AP /N was regenerated (FreeText only).
    pub appearance_regenerated: bool,
}

/// Rewrites annotation text in place.
///
/// /FreeText gets a new /AP /N built from its own /DA, /C, /Q, /BS and /Rect;
/// /Text and the markup subtypes only get /Contents (and a mirrored /RC).
/// A /Widget whose field is a writable /FT /Tx text field gets a new /V and a
/// regenerated /AP /N from the renderer's widget layout; every other widget
/// and annotation subtype is ignored.  A widget whose /DA face cannot paint
/// the target, or that is read-only/hidden, is left untouched.
///
/// An inline (direct-dictionary) target is replaced at its /Annots index; the
/// other array entries and the page object itself are left alone.
pub fn update_annotation_texts(
    document: &mut Document,
    edits: &[AnnotationTextEdit],
) -> Result<Vec<AppliedAnnotation>, WriteError> {
    update_annotation_texts_with_search(document, edits, &FontSearch::default())
}

/// update_annotation_texts with an explicit substitute-font search for
/// regenerated widget appearances.
pub fn update_annotation_texts_with_search(
    document: &mut Document,
    edits: &[AnnotationTextEdit],
    search: &FontSearch,
) -> Result<Vec<AppliedAnnotation>, WriteError> {
    update_annotation_texts_impl(document, edits, search, None)
}

/// [`update_annotation_texts_with_search`] plus a caller-supplied face.
///
/// When a FreeText target cannot be painted with the standard Helvetica
/// (WinAnsi), the face is subset-embedded as Type0/Identity-H into the new
/// appearance and the text is drawn with the subset's glyphs.  Without a
/// covering face the annotation is left untouched (the `font_coverage` skip),
/// so `/Contents` never changes to a string no appearance can paint.
pub fn update_annotation_texts_with_search_and_font(
    document: &mut Document,
    edits: &[AnnotationTextEdit],
    search: &FontSearch,
    font_data: Option<&[u8]>,
) -> Result<Vec<AppliedAnnotation>, WriteError> {
    update_annotation_texts_impl(document, edits, search, font_data)
}

fn update_annotation_texts_impl(
    document: &mut Document,
    edits: &[AnnotationTextEdit],
    search: &FontSearch,
    font_data: Option<&[u8]>,
) -> Result<Vec<AppliedAnnotation>, WriteError> {
    let mut applied = Vec::new();
    // One subset serves every FreeText appearance in this write; it is built
    // lazily on the first target the standard Helvetica cannot encode.
    let mut face: Option<FreeTextFace<'_>> = None;
    let texts: Vec<String> = if font_data.is_some() {
        edits.iter().map(|edit| edit.text.clone()).collect()
    } else {
        Vec::new()
    };
    for edit in edits {
        let Some(mut dict) = annotation_dictionary(document, edit.annotation) else {
            return Err(WriteError::Edit(format!(
                "annotation {} not found on page {}",
                edit.annotation.label(),
                edit.page
            )));
        };
        let subtype = dict
            .get_deref(b"Subtype", document)
            .ok()
            .and_then(|value| value.as_name().ok())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .unwrap_or_default();
        if subtype == "Widget" {
            let Ok(plan) =
                plan_text_widget(document, edit.annotation, &edit.text, search, font_data)
            else {
                continue;
            };
            apply_text_widget(document, plan)?;
            applied.push(AppliedAnnotation {
                page: edit.page,
                annotation: edit.annotation,
                subtype,
                appearance_regenerated: true,
            });
            continue;
        }
        if !matches!(
            subtype.as_str(),
            "FreeText" | "Text" | "Highlight" | "Underline" | "Squiggly" | "StrikeOut"
        ) {
            continue;
        }

        let old_contents = dict
            .get_deref(b"Contents", document)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
            .unwrap_or_default();

        // A rich-text /RC that mirrors the plain /Contents would keep showing
        // the source text, so rewrite the mirror; an unrelated body is kept.
        if let Ok(value) = dict.get_deref(b"RC", document) {
            if let Some(rich) = value.as_str().ok().map(decode_pdf_string) {
                let mirrored = if rich.trim() == old_contents.trim() {
                    Some(edit.text.clone())
                } else if !old_contents.is_empty() && rich.contains(&old_contents) {
                    Some(rich.replacen(&old_contents, &edit.text, 1))
                } else {
                    None
                };
                if let Some(rich) = mirrored {
                    dict.set("RC", pdf_text_string(&rich));
                }
            }
        }
        dict.set("Contents", pdf_text_string(&edit.text));

        // Paint the FreeText appearance.  A target the standard Helvetica
        // cannot encode needs a covering face; without one the whole edit is
        // skipped so /Contents and /AP stay as they were (font_coverage).
        let mut free_text_painted: Option<(Dictionary, Vec<u8>)> = None;
        let mut embedded_da: Option<String> = None;
        if subtype == "FreeText" {
            let spec = free_text_spec(document, &dict, edit)?;
            let width = spec.rect[2] - spec.rect[0];
            let height = spec.rect[3] - spec.rect[1];
            if helvetica_covers(&spec.text) {
                let font_id = document.add_object(dictionary! {
                    "Type" => Object::Name(b"Font".to_vec().into()),
                    "Subtype" => Object::Name(b"Type1".to_vec().into()),
                    "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
                    "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
                });
                free_text_painted = Some((
                    appearance_dictionary(
                        width,
                        height,
                        appearance_resources(font_id, spec.opacity),
                    ),
                    generate_free_text_appearance(&spec),
                ));
            } else {
                let Some(data) = font_data else {
                    continue;
                };
                if face.is_none() {
                    face = Some(FreeTextFace::new(data)?);
                }
                let current = face.as_mut().expect("the face was just created");
                if !current.covers(&spec.text) {
                    continue;
                }
                current.ensure_subset(document, &texts)?;
                let (font_id, remapper) =
                    current.built.as_ref().expect("the subset was just built");
                let content = generate_free_text_appearance_with_face(
                    &spec,
                    &current.font,
                    remapper,
                    FREE_TEXT_RESOURCE,
                )?;
                let resources =
                    appearance_resources_named(FREE_TEXT_RESOURCE, *font_id, spec.opacity);
                free_text_painted =
                    Some((appearance_dictionary(width, height, resources), content));
                embedded_da = Some(format!(
                    "/{FREE_TEXT_RESOURCE} {:.2} Tf {} {} {} rg",
                    spec.font_size, spec.text_color[0], spec.text_color[1], spec.text_color[2]
                ));
            }
        }

        let mut appearance_regenerated = false;
        if let Some((appearance_dict, content)) = free_text_painted {
            let appearance_id = document.add_object(Stream::new(appearance_dict, content));
            let mut appearance = dict
                .get_deref(b"AP", document)
                .ok()
                .and_then(|value| value.as_dict().ok())
                .cloned()
                .unwrap_or_default();
            appearance.set("N", Object::Reference(appearance_id));
            dict.set("AP", Object::Dictionary(appearance));
            if let Some(da) = embedded_da {
                dict.set(
                    "DA",
                    Object::String(da.into_bytes().into(), StringFormat::Literal),
                );
            }
            appearance_regenerated = true;
        }

        replace_annotation_dictionary(document, edit.annotation, dict)?;
        applied.push(AppliedAnnotation {
            page: edit.page,
            annotation: edit.annotation,
            subtype,
            appearance_regenerated,
        });
    }
    Ok(applied)
}

/// The appearance spec rebuilt from a FreeText annotation's own style keys.
fn free_text_spec(
    document: &Document,
    dict: &Dictionary,
    edit: &AnnotationTextEdit,
) -> Result<FreeTextAnnotation, WriteError> {
    free_text_spec_for_text(
        document,
        dict,
        edit.page,
        &edit.annotation.label(),
        &edit.text,
    )
    .map_err(WriteError::Edit)
}

pub(crate) fn free_text_spec_for_text(
    document: &Document,
    dict: &Dictionary,
    page: u32,
    label: &str,
    text: &str,
) -> Result<FreeTextAnnotation, String> {
    let rect = dict
        .get_deref(b"Rect", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .and_then(|array| {
            let values = array
                .iter()
                .filter_map(|value| {
                    document
                        .dereference(value)
                        .ok()
                        .and_then(|(_, value)| value.as_float().ok())
                })
                .collect::<Vec<_>>();
            (values.len() >= 4).then(|| {
                [
                    values[0].min(values[2]),
                    values[1].min(values[3]),
                    values[0].max(values[2]),
                    values[1].max(values[3]),
                ]
            })
        })
        .ok_or_else(|| format!("FreeText annotation {label} has no usable /Rect"))?;
    if rect[0] >= rect[2] || rect[1] >= rect[3] {
        return Err(format!("FreeText annotation {label} has an empty /Rect"));
    }
    let da = dict
        .get_deref(b"DA", document)
        .ok()
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let style = parse_default_appearance(&da);
    let mk = dict
        .get_deref(b"MK", document)
        .ok()
        .and_then(|value| value.as_dict().ok());
    let background = annotation_colour(document, dict, b"C")
        .or_else(|| mk.and_then(|mk| annotation_colour(document, mk, b"BG")));
    let border_width = border_width(document, dict);
    let border_style = border_style(document, dict);
    let border = if border_width > 0.0 {
        mk.and_then(|mk| annotation_colour(document, mk, b"BC"))
            .or(style.colour)
    } else {
        None
    };
    let opacity = dict
        .get_deref(b"CA", document)
        .ok()
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 1.0))
        .unwrap_or(1.0);
    let align = dict
        .get_deref(b"Q", document)
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0)
        .clamp(0, 2) as u8;
    Ok(FreeTextAnnotation {
        page,
        rect,
        text: text.to_string(),
        font_size: if style.size > 0.0 { style.size } else { 12.0 },
        text_color: style.colour.unwrap_or([0.0, 0.0, 0.0]),
        background,
        border,
        border_width,
        border_style,
        opacity,
        align,
    })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DefaultAppearanceStyle {
    /// The font resource name before Tf, without the leading slash.
    pub(crate) font: Option<String>,
    pub(crate) size: f32,
    pub(crate) colour: Option<[f32; 3]>,
}

/// Minimal /DA reader: the font name and size from Tf and the last colour
/// operator (g, rg, k, sc/scn).  Names and other operators clear pending
/// operands so a DA like "/Invalid_font 9 Tf" still yields the size.
pub(crate) fn parse_default_appearance(da: &str) -> DefaultAppearanceStyle {
    let mut style = DefaultAppearanceStyle::default();
    let mut operands: Vec<f64> = Vec::new();
    let mut pending_font: Option<String> = None;
    for token in da.split_whitespace() {
        if token.starts_with('/') {
            pending_font = Some(token.trim_start_matches('/').to_string());
            operands.clear();
            continue;
        }
        if token.starts_with('<') || token.starts_with('(') {
            operands.clear();
            continue;
        }
        if let Ok(number) = token.parse::<f64>() {
            operands.push(number);
            continue;
        }
        if token == "Tf" {
            style.font = pending_font.take();
            if let Some(size) = operands.last() {
                style.size = *size as f32;
            }
            operands.clear();
            continue;
        }
        pending_font = None;
        match token {
            "g" | "G" => {
                if let Some(gray) = operands.last() {
                    let value = gray.clamp(0.0, 1.0) as f32;
                    style.colour = Some([value, value, value]);
                }
                operands.clear();
            }
            "rg" | "RG" => {
                if operands.len() >= 3 {
                    let at = operands.len() - 3;
                    style.colour = Some([
                        operands[at].clamp(0.0, 1.0) as f32,
                        operands[at + 1].clamp(0.0, 1.0) as f32,
                        operands[at + 2].clamp(0.0, 1.0) as f32,
                    ]);
                }
                operands.clear();
            }
            "k" | "K" => {
                if operands.len() >= 4 {
                    let at = operands.len() - 4;
                    style.colour = Some(cmyk_to_rgb(
                        operands[at] as f32,
                        operands[at + 1] as f32,
                        operands[at + 2] as f32,
                        operands[at + 3] as f32,
                    ));
                }
                operands.clear();
            }
            "sc" | "scn" | "SC" | "SCN" => {
                style.colour = match operands.len() {
                    1 => {
                        let value = operands[0].clamp(0.0, 1.0) as f32;
                        Some([value, value, value])
                    }
                    n if n >= 3 => {
                        let at = n - 3;
                        Some([
                            operands[at].clamp(0.0, 1.0) as f32,
                            operands[at + 1].clamp(0.0, 1.0) as f32,
                            operands[at + 2].clamp(0.0, 1.0) as f32,
                        ])
                    }
                    _ => style.colour,
                };
                operands.clear();
            }
            _ => operands.clear(),
        }
    }
    style
}

pub(crate) fn annotation_colour(
    document: &Document,
    dict: &Dictionary,
    key: &[u8],
) -> Option<[f32; 3]> {
    let array = dict.get_deref(key, document).ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    match values.len() {
        1 => {
            let value = values[0].clamp(0.0, 1.0);
            Some([value, value, value])
        }
        3 => Some([
            values[0].clamp(0.0, 1.0),
            values[1].clamp(0.0, 1.0),
            values[2].clamp(0.0, 1.0),
        ]),
        4 => Some(cmyk_to_rgb(values[0], values[1], values[2], values[3])),
        _ => None,
    }
}

fn cmyk_to_rgb(c: f32, m: f32, y: f32, k: f32) -> [f32; 3] {
    let c = c.clamp(0.0, 1.0);
    let m = m.clamp(0.0, 1.0);
    let y = y.clamp(0.0, 1.0);
    let k = k.clamp(0.0, 1.0);
    [
        (1.0 - c) * (1.0 - k),
        (1.0 - m) * (1.0 - k),
        (1.0 - y) * (1.0 - k),
    ]
}

fn clamp_rgb(colour: [f32; 3]) -> [f32; 3] {
    [
        colour[0].clamp(0.0, 1.0),
        colour[1].clamp(0.0, 1.0),
        colour[2].clamp(0.0, 1.0),
    ]
}

/// FreeText border width: /BS /W, falling back to /Border[2]; absent means no
/// border.
fn border_width(document: &Document, dict: &Dictionary) -> f32 {
    if let Ok(width) = dict
        .get_deref(b"BS", document)
        .and_then(Object::as_dict)
        .and_then(|bs| bs.get_deref(b"W", document))
        .and_then(Object::as_float)
    {
        return width.clamp(0.0, 100.0);
    }
    dict.get_deref(b"Border", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .and_then(|array| array.get(2))
        .and_then(|value| value.as_float().ok())
        .map(|width| width.clamp(0.0, 100.0))
        .unwrap_or(0.0)
}

/// FreeText border style: /BS /S, else "D" when /Border carries a non-empty
/// dash array (ISO 32000-1 Table 166).
fn border_style(document: &Document, dict: &Dictionary) -> Option<String> {
    if let Ok(style) = dict
        .get_deref(b"BS", document)
        .and_then(Object::as_dict)
        .and_then(|bs| bs.get_deref(b"S", document))
        .and_then(Object::as_name)
    {
        return Some(String::from_utf8_lossy(style).into_owned());
    }
    let dashed = dict
        .get_deref(b"Border", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .and_then(|array| array.get(3))
        .and_then(|value| value.as_array().ok())
        .is_some_and(|dash| !dash.is_empty());
    dashed.then(|| "D".to_string())
}

/// Encodes text as a PDF text string: ASCII stays literal, everything else
/// becomes UTF-16BE with a BOM (ISO 32000-1 7.9.2.2).
fn pdf_text_string(text: &str) -> Object {
    if text
        .bytes()
        .all(|byte| byte.is_ascii_graphic() || byte == b' ' || byte == b'\n' || byte == b'\r')
    {
        return Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal);
    }
    let mut bytes = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    Object::String(bytes.into(), StringFormat::Literal)
}

/// Optional style and content edits for one existing `/FreeText` annotation.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg(feature = "edit")]
pub struct FreeTextStyleEdit {
    pub text: Option<String>,
    pub rect: Option<[f32; 4]>,
    pub font_size: Option<f32>,
    pub text_color: Option<[f32; 3]>,
    /// `Some(None)` clears the background; `Some(Some(rgb))` sets `/C`.
    pub background: Option<Option<[f32; 3]>>,
    pub border_color: Option<Option<[f32; 3]>>,
    pub border_width: Option<f32>,
    pub border_style: Option<Option<String>>,
    pub opacity: Option<f32>,
    pub align: Option<u8>,
}

/// Rewrites an existing FreeText annotation's text, rectangle, font size or
/// text colour and rebuilds its `/AP /N` appearance in place.
///
/// `rect` is PDF user space `[x0, y0, x1, y1]`.  Omitted fields keep the
/// annotation's current values from `/Rect`, `/Contents`, `/DA`, `/C`, `/BS`
/// and `/MK`; `/Contents` is kept in sync with the generated appearance so a
/// viewer can re-open and edit the annotation later.
#[cfg(feature = "edit")]
pub fn update_free_text_annotation(
    document: &mut Document,
    annot_id: ObjectId,
    text: Option<&str>,
    rect: Option<[f32; 4]>,
    font_size: Option<f32>,
    text_color: Option<[f32; 3]>,
) -> Result<(), String> {
    update_free_text_annotation_with_style(
        document,
        annot_id,
        &FreeTextStyleEdit {
            text: text.map(str::to_owned),
            rect,
            font_size,
            text_color,
            ..FreeTextStyleEdit::default()
        },
    )
}

/// Rewrites a FreeText annotation with any combination of content and style
/// changes, rebuilding `/AP /N` from the merged style (ISO 32000-1 §12.5.5).
#[cfg(feature = "edit")]
pub fn update_free_text_annotation_with_style(
    document: &mut Document,
    annot_id: ObjectId,
    edit: &FreeTextStyleEdit,
) -> Result<(), String> {
    let dict = document
        .get_dictionary(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))?
        .clone();
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    if subtype != "FreeText" {
        return Err(format!(
            "annotation {annot_id:?} is {subtype}, not FreeText"
        ));
    }
    let existing_text = dict
        .get_deref(b"Contents", document)
        .ok()
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let mut spec =
        free_text_spec_for_text(document, &dict, 1, &format!("{annot_id:?}"), &existing_text)?;
    if let Some(text) = &edit.text {
        spec.text = text.clone();
    }
    if let Some(rect) = edit.rect {
        if rect[0] >= rect[2] || rect[1] >= rect[3] {
            return Err(format!("invalid FreeText /Rect {rect:?}"));
        }
        if !rect.iter().all(|value| value.is_finite()) {
            return Err("FreeText /Rect must be finite".to_string());
        }
        spec.rect = rect;
    }
    if let Some(font_size) = edit.font_size {
        if !font_size.is_finite() || font_size <= 0.0 {
            return Err("FontSize must be a positive finite number".to_string());
        }
        spec.font_size = font_size;
    }
    if let Some(text_color) = edit.text_color {
        spec.text_color = clamp_rgb(text_color);
    }
    if let Some(background) = edit.background {
        spec.background = background.map(clamp_rgb);
    }
    if let Some(border_color) = edit.border_color {
        spec.border = border_color.map(clamp_rgb);
    }
    if let Some(width) = edit.border_width {
        if !width.is_finite() {
            return Err("border width must be finite".to_string());
        }
        spec.border_width = width.clamp(0.0, 100.0);
    }
    if let Some(style) = &edit.border_style {
        spec.border_style = style.clone();
    }
    if let Some(opacity) = edit.opacity {
        if !opacity.is_finite() {
            return Err("opacity must be finite".to_string());
        }
        spec.opacity = opacity.clamp(0.0, 1.0);
    }
    if let Some(align) = edit.align {
        spec.align = align.min(2);
    }
    if edit.border_width.is_some() && spec.border_width > 0.0 && spec.border.is_none() {
        spec.border = Some(spec.text_color);
    }
    if edit.border_color.as_ref().is_some_and(Option::is_some)
        && edit.border_width.is_none()
        && spec.border_width <= 0.0
    {
        spec.border_width = 1.0;
    }
    // A border style alone still needs a stroke colour to be visible.
    if edit.border_style.as_ref().is_some_and(Option::is_some) {
        if edit.border_width.is_none() && spec.border_width <= 0.0 {
            spec.border_width = 1.0;
        }
        if spec.border.is_none() {
            spec.border = Some(spec.text_color);
        }
    }

    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
    });
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, appearance_resources(font_id, spec.opacity)),
        generate_free_text_appearance(&spec),
    ));

    let mut dict = dict;
    dict.set("Rect", Object::Array(rect_objects(&spec.rect)));
    dict.set("Contents", pdf_text_string(&spec.text));
    dict.set(
        "DA",
        Object::String(
            format!(
                "/Helv {} Tf {} {} {} rg",
                spec.font_size, spec.text_color[0], spec.text_color[1], spec.text_color[2]
            )
            .into_bytes()
            .into(),
            StringFormat::Literal,
        ),
    );
    dict.set("CA", Object::Real(spec.opacity));
    dict.set("Q", Object::Integer(i64::from(spec.align)));
    if let Some(background) = spec.background {
        dict.set("C", Object::Array(colour_objects(&background)));
    } else {
        dict.remove(b"C");
    }
    let mut mk = dict
        .get_deref(b"MK", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    if let Some(background) = spec.background {
        mk.set("BG", Object::Array(colour_objects(&background)));
    } else {
        mk.remove(b"BG");
    }
    if let Some(border) = spec.border {
        if spec.border_width > 0.0 {
            mk.set("BC", Object::Array(colour_objects(&border)));
        } else {
            mk.remove(b"BC");
        }
    } else {
        mk.remove(b"BC");
    }
    if mk.is_empty() {
        dict.remove(b"MK");
    } else {
        dict.set("MK", Object::Dictionary(mk));
    }
    if spec.border.is_some() || spec.border_style.is_some() || dict.has(b"BS") {
        let mut bs = dict
            .get_deref(b"BS", document)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .cloned()
            .unwrap_or_default();
        bs.set("W", Object::Real(spec.border_width));
        if let Some(style) = &spec.border_style {
            bs.set("S", Object::Name(style.as_bytes().to_vec().into()));
            if style == "D" {
                if !bs.has(b"D") {
                    bs.set("D", Object::Array(vec![Object::Integer(3)]));
                }
            } else {
                bs.remove(b"D");
            }
        } else {
            bs.remove(b"S");
            bs.remove(b"D");
        }
        dict.set("BS", Object::Dictionary(bs));
    }
    if let Some(Object::Array(mut array)) = dict.get_deref(b"Border", document).ok().cloned() {
        if array.len() >= 3 {
            array[2] = Object::Real(spec.border_width);
            dict.set("Border", Object::Array(array));
        }
    }
    let mut appearance = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    appearance.set("N", Object::Reference(appearance_id));
    dict.set("AP", Object::Dictionary(appearance));
    *document
        .get_dictionary_mut(annot_id)
        .map_err(|error| format!("annotation {annot_id:?}: {error}"))? = dict;
    Ok(())
}

/// Alias for [`update_free_text_annotation_with_style`].
#[cfg(feature = "edit")]
pub fn update_free_text_annotation_styled(
    document: &mut Document,
    annot_id: ObjectId,
    edit: &FreeTextStyleEdit,
) -> Result<(), String> {
    update_free_text_annotation_with_style(document, annot_id, edit)
}

/// One annotation /Subtype /Widget with the form properties the
/// translation pass needs to classify it.  Field attributes follow the
/// /Parent chain (ISO 32000-1 12.7.3.1).
#[derive(Clone, Debug, PartialEq)]
pub struct PageWidget {
    pub page: u32,
    pub widget: AnnotationTarget,
    /// The dictionary that owns /FT, where /V is written.
    pub field: Option<AnnotationTarget>,
    /// Inherited /FT name without the slash.
    pub field_type: Option<String>,
    /// Inherited /V and how it decoded.
    pub value: FieldValueKind,
    /// Normalised /Rect in points.
    pub rect: Option<[f64; 4]>,
    /// /NM, else the field /T.
    pub name: Option<String>,
    /// Inherited /Ff bit 1 (ReadOnly).
    pub read_only: bool,
    /// Annotation /F Invisible or Hidden.
    pub hidden: bool,
    /// Raw inherited /Ff flags, for button kind (push/radio) tests.
    pub flags: i64,
    /// Widget /AS appearance state name, decoded (Yes, Off, ...).
    pub state: Option<String>,
}

/// How a widget's inherited /V decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValueKind {
    Missing,
    Empty,
    Text(String),
    Other,
}

#[derive(Clone, Debug)]
struct WidgetFacts {
    field: Option<AnnotationTarget>,
    field_type: Option<String>,
    value: FieldValueKind,
    /// The dictionary that supplied the inherited /V, so the write shadows
    /// nothing: a widget-level /V must be rewritten on the widget.
    value_owner: Option<AnnotationTarget>,
    rect: Option<[f64; 4]>,
    name: Option<String>,
    flags: Option<i64>,
    da: Option<String>,
    hidden: bool,
    state: Option<String>,
}

/// Returns the widgets attached to a page, in /Annots order.  Inline
/// (direct-dictionary) widgets are addressed by their /Annots index.
pub fn page_widgets(document: &Document, page: u32, page_id: ObjectId) -> Vec<PageWidget> {
    let Ok(page_dict) = document.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(annots) = page_dict
        .get_deref(b"Annots", document)
        .and_then(Object::as_array)
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (index, annot) in annots.iter().enumerate() {
        let target = match annot {
            Object::Reference(id) => AnnotationTarget::Indirect(*id),
            Object::Dictionary(_) => AnnotationTarget::Inline {
                page: page_id,
                index,
            },
            _ => continue,
        };
        let Some(facts) = widget_facts(document, target) else {
            continue;
        };
        found.push(PageWidget {
            page,
            widget: target,
            field: facts.field,
            field_type: facts.field_type,
            value: facts.value,
            rect: facts.rect,
            name: facts.name,
            read_only: facts.flags.unwrap_or(0) & 1 != 0,
            hidden: facts.hidden,
            flags: facts.flags.unwrap_or(0),
            state: facts.state,
        });
    }
    found
}

fn widget_facts(document: &Document, widget: AnnotationTarget) -> Option<WidgetFacts> {
    let dict = annotation_dictionary(document, widget)?;
    if dict
        .get(b"Subtype")
        .ok()
        .and_then(|object| object.as_name().ok())
        != Some(b"Widget")
    {
        return None;
    }
    let hidden = dict
        .get(b"F")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .is_some_and(|flags| flags & 0x03 != 0);
    let name = dict
        .get_deref(b"NM", document)
        .ok()
        .and_then(|object| object.as_str().ok())
        .map(decode_pdf_string)
        .filter(|text| !text.is_empty());
    let mut facts = WidgetFacts {
        field: None,
        field_type: None,
        value: FieldValueKind::Missing,
        value_owner: None,
        rect: widget_rect(document, &dict),
        name,
        flags: None,
        da: None,
        hidden,
        state: None,
    };
    let mut current = Some(widget);
    let mut depth = 0;
    while let Some(target) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        let Some(dict) = annotation_dictionary(document, target) else {
            break;
        };
        if facts.field_type.is_none() {
            if let Ok(field_type) = dict.get(b"FT").and_then(Object::as_name) {
                facts.field_type = Some(String::from_utf8_lossy(field_type).into_owned());
                facts.field = Some(target);
            }
        }
        if facts.flags.is_none() {
            facts.flags = dict.get(b"Ff").ok().and_then(|object| object.as_i64().ok());
        }
        if facts.value == FieldValueKind::Missing {
            facts.value = match dict.get_deref(b"V", document) {
                Ok(Object::String(bytes, _)) => {
                    let text = decode_pdf_string(bytes);
                    if text.is_empty() {
                        FieldValueKind::Empty
                    } else {
                        FieldValueKind::Text(text)
                    }
                }
                Ok(_) => FieldValueKind::Other,
                Err(_) => FieldValueKind::Missing,
            };
            if facts.value != FieldValueKind::Missing {
                facts.value_owner = Some(target);
            }
        }
        if facts.da.is_none() {
            facts.da = dict
                .get_deref(b"DA", document)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string);
        }
        if facts.name.is_none() {
            facts.name = dict
                .get_deref(b"T", document)
                .ok()
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string)
                .filter(|text| !text.is_empty());
        }
        if facts.state.is_none() {
            facts.state = dict
                .get_deref(b"AS", document)
                .ok()
                .and_then(|object| object.as_name().ok())
                .map(|name| String::from_utf8_lossy(name).into_owned());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|object| object.as_reference().ok())
            .map(AnnotationTarget::Indirect);
    }
    Some(facts)
}

fn widget_rect(document: &Document, dict: &Dictionary) -> Option<[f64; 4]> {
    let array = dict.get_deref(b"Rect", document).ok()?.as_array().ok()?;
    let values = array
        .iter()
        .filter_map(|value| {
            document
                .dereference(value)
                .ok()
                .and_then(|(_, value)| value.as_float().ok())
        })
        .collect::<Vec<_>>();
    (values.len() >= 4).then(|| {
        [
            f64::from(values[0].min(values[2])),
            f64::from(values[1].min(values[3])),
            f64::from(values[0].max(values[2])),
            f64::from(values[1].max(values[3])),
        ]
    })
}

fn acroform_dictionary(document: &Document) -> Option<Dictionary> {
    let catalog = document.catalog().ok()?;
    match catalog.get(b"AcroForm").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
        Object::Dictionary(dict) => Some(dict.clone()),
        _ => None,
    }
}

/// One selected option of a /FT /Ch choice field.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceSelection {
    /// Zero-based index into /Opt.
    pub index: i64,
    /// The option's export value: a string entry, or an [export, display]
    /// pair's first element.
    pub export: String,
    /// The option's display text: a string entry, or the pair's second
    /// element (falling back to the export value).
    pub display: String,
}

/// Reads one /Opt entry as (export, display).
fn opt_entry(document: &Document, item: &Object) -> Option<(String, String)> {
    let (_, item) = document.dereference(item).ok()?;
    match item {
        Object::String(bytes, _) => {
            let text = decode_pdf_string(bytes);
            Some((text.clone(), text))
        }
        Object::Array(values) => {
            let get = |index: usize| -> Option<String> {
                values
                    .get(index)
                    .and_then(|value| document.dereference(value).ok())
                    .and_then(|(_, value)| value.as_str().ok())
                    .map(decode_pdf_string)
            };
            let export = get(0)?;
            let display = get(1).unwrap_or_else(|| export.clone());
            Some((export, display))
        }
        _ => None,
    }
}

/// Finds the dictionary that actually holds /Opt, walking the /Parent chain.
/// Writing the rebuilt array back here shadows a shared indirect /Opt for one
/// field instead of mutating an object another field also references.
fn opt_owner(document: &Document, widget: AnnotationTarget) -> Option<AnnotationTarget> {
    let mut current = Some(widget);
    let mut depth = 0;
    while let Some(target) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        let dict = annotation_dictionary(document, target)?;
        if dict.get(b"Opt").is_ok() {
            return Some(target);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .map(AnnotationTarget::Indirect);
    }
    None
}

/// Rebuilds an /Opt array with the display text of translated options.
///
/// A string entry is both export and display, so it is promoted to an
/// `[export, display]` pair that keeps the source text as the export.  An
/// existing pair replaces only its second element.  Entries not in `updates`,
/// and entries whose display is already the requested text, are left
/// byte-for-byte unchanged.
fn rewrite_opt_displays(
    document: &Document,
    array: &[Object],
    updates: &[(usize, &str)],
) -> (Vec<Object>, bool) {
    let mut entries = array.to_vec();
    let mut changed = false;
    for (index, display) in updates {
        let Some(current) = entries.get(*index).cloned() else {
            continue;
        };
        let replacement = match document.dereference(&current).ok().map(|(_, value)| value) {
            Some(Object::String(bytes, _)) => {
                // A plain string is both export and display.  Keep the source
                // text as the export by promoting the entry to an
                // [export, display] pair, so only the visible label changes.
                (decode_pdf_string(bytes) != *display)
                    .then(|| Object::Array(vec![current.clone(), pdf_text_string(display)]))
            }
            Some(Object::Array(values)) => {
                let existing = values
                    .get(1)
                    .and_then(|value| document.dereference(value).ok())
                    .and_then(|(_, value)| value.as_str().ok())
                    .map(decode_pdf_string);
                if existing.as_deref() == Some(*display) {
                    None
                } else {
                    let mut pair = values.clone();
                    if pair.len() >= 2 {
                        pair[1] = pdf_text_string(display);
                    } else {
                        pair.push(pdf_text_string(display));
                    }
                    Some(Object::Array(pair))
                }
            }
            _ => None,
        };
        if let Some(replacement) = replacement {
            entries[*index] = replacement;
            changed = true;
        }
    }
    (entries, changed)
}

/// Reads key from widget or the nearest /Parent that defines it,
/// dereferencing a reference so the caller sees the array/dictionary itself.
fn inherited_deref(document: &Document, widget: AnnotationTarget, key: &[u8]) -> Option<Object> {
    let mut current = Some(widget);
    let mut depth = 0;
    while let Some(target) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        let dict = annotation_dictionary(document, target)?;
        if let Ok(value) = dict.get_deref(key, document) {
            return Some(value.clone());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .map(AnnotationTarget::Indirect);
    }
    None
}

/// One `/Opt` entry of a /FT /Ch field, whether or not it is selected.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceOptionEntry {
    /// Zero-based index into /Opt.
    pub index: i64,
    /// The entry's export value (a string entry, or a pair's first element).
    pub export: String,
    /// The entry's display text (a pair's second element, or the string).
    pub display: String,
}

/// Reads every option of a /FT /Ch field in /Opt order, so a translation
/// layer can rewrite unselected rows as well as the selected ones.  Invalid
/// entries are skipped but keep their original indexes, matching
/// `choice_selections`; an absent /Opt yields no entries.
pub fn choice_options(
    document: &Document,
    widget: impl Into<AnnotationTarget>,
) -> Vec<ChoiceOptionEntry> {
    let widget = widget.into();
    let Some(opt) = inherited_deref(document, widget, b"Opt") else {
        return Vec::new();
    };
    let Ok(array) = opt.as_array() else {
        return Vec::new();
    };
    array
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (export, display) = opt_entry(document, item)?;
            Some(ChoiceOptionEntry {
                index: index as i64,
                export,
                display,
            })
        })
        .collect()
}

/// Returns the selected options of a /FT /Ch field, in /I order.  When /I is
/// absent the selection is resolved from /V (the export value or display text
/// of each option), matching pdfium's CPDF_FormField::GetSelectedItems.
pub fn choice_selections(
    document: &Document,
    widget: impl Into<AnnotationTarget>,
) -> Vec<ChoiceSelection> {
    let widget = widget.into();
    let options = match inherited_deref(document, widget, b"Opt")
        .as_ref()
        .and_then(|object| object.as_array().ok())
    {
        Some(array) => array
            .iter()
            .filter_map(|item| opt_entry(document, item))
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    if options.is_empty() {
        return Vec::new();
    }
    let mut indices: Vec<i64> = match inherited_deref(document, widget, b"I")
        .as_ref()
        .and_then(|object| object.as_array().ok())
    {
        Some(array) => array.iter().filter_map(|item| item.as_i64().ok()).collect(),
        None => Vec::new(),
    };
    let values: Vec<String> = match inherited_deref(document, widget, b"V") {
        Some(Object::String(bytes, _)) => vec![decode_pdf_string(&bytes)],
        Some(Object::Array(array)) => array
            .iter()
            .filter_map(|item| document.dereference(item).ok())
            .filter_map(|(_, item)| item.as_str().ok().map(decode_pdf_string))
            .collect(),
        _ => Vec::new(),
    };
    if indices.is_empty() {
        for value in &values {
            if let Some(index) = options
                .iter()
                .position(|(export, display)| export == value || display == value)
            {
                indices.push(index as i64);
            }
        }
    }
    indices.retain(|index| *index >= 0 && (*index as usize) < options.len());
    indices
        .into_iter()
        .map(|index| {
            let (export, display) = options[index as usize].clone();
            ChoiceSelection {
                index,
                export,
                display,
            }
        })
        .collect()
}

/// One translated value in a choice-field write: the /V string plus the new
/// display text for the same option, when the option was translated.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceValue {
    /// The /V string written for this selected option.
    pub value: String,
    /// Replacement display text for the matching /Opt entry.  `None` leaves
    /// /Opt untouched (an unmatched option keeps its original label).
    pub display: Option<String>,
}

/// One `/Opt` entry whose display text a choice write rewrites.
///
/// An option is addressed by its zero-based index, so an unselected row can
/// be translated without touching the selection or /V.  A string entry keeps
/// its source text as the export value when it is promoted to an
/// `[export, display]` pair; a pair only replaces its second element.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceOption {
    /// Zero-based index into /Opt.
    pub index: usize,
    /// Replacement display text.
    pub display: String,
}

/// How one widget's value should be rewritten.
#[derive(Clone, Debug, PartialEq)]
pub enum WidgetValueTarget {
    /// A /FT /Ch field write: replacement /V values for the selected options
    /// (one entry per selection, in /I order) plus display rewrites for any
    /// `/Opt` entries, selected or not.
    Choice {
        /// One entry per selected option, in /I order.  A single-element list
        /// writes a string /V; a multi-select keeps an array.
        values: Vec<ChoiceValue>,
        /// Display rewrites for arbitrary /Opt entries.  Indexes outside the
        /// array are ignored; unlisted entries stay byte-for-byte unchanged.
        options: Vec<ChoiceOption>,
    },
    /// Check/radio state: Off or an on-state name that exists in /AP /N.
    ButtonState(String),
}

/// One choice or button write-back edit.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetValueEdit {
    /// 1-based page number (validation and reporting only).
    pub page: u32,
    /// Widget annotation target.
    pub widget: AnnotationTarget,
    pub target: WidgetValueTarget,
}

/// Why a choice/button edit did not apply before the document was touched.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetValueSkip {
    /// Stable machine reason: not_a_widget, not_a_field, not_choice_field,
    /// not_button_field, read_only, hidden, no_rect, empty_value,
    /// value_count, push_button, unmatched_state, missing_font,
    /// font_coverage or layout.
    pub reason: &'static str,
    /// Extra context, e.g. the /FT value, /DA font name or state name.
    pub detail: Option<String>,
    /// Characters the /DA face cannot encode (font_coverage only).
    pub missing_glyphs: Vec<char>,
}

fn widget_value_skip(reason: &'static str) -> WidgetValueSkip {
    WidgetValueSkip {
        reason,
        detail: None,
        missing_glyphs: Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppliedWidgetValue {
    pub page: u32,
    pub widget: AnnotationTarget,
    /// The widget's /FT (Ch or Btn).
    pub field_type: String,
    /// True when /AP /N was regenerated (choice only).
    pub appearance_regenerated: bool,
}

struct ChoicePlan {
    widget: AnnotationTarget,
    value_owner: AnnotationTarget,
    values: Vec<ChoiceValue>,
    selected: Vec<i64>,
    multi: bool,
    font_name: String,
    font_id: ObjectId,
    content: Vec<u8>,
    bbox: [f64; 4],
    opacity: f64,
    blend: Vec<u8>,
    /// The /Opt owner and its rewritten array, when a translated display
    /// changed an option label.  Applied after the appearance is generated.
    opt_update: Option<(AnnotationTarget, Object)>,
}

fn widget_opacity_blend(document: &Document, widget: AnnotationTarget) -> (f64, Vec<u8>) {
    let dict = annotation_dictionary(document, widget);
    let opacity = dict
        .as_ref()
        .and_then(|dict| dict.get(b"CA").ok())
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let blend = dict
        .as_ref()
        .and_then(|dict| dict.get(b"BM").ok())
        .and_then(|object| object.as_name().ok())
        .map(|name| name.to_vec())
        .unwrap_or_else(|| b"Normal".to_vec());
    (opacity, blend)
}

/// Resolves the /DA font for an annotation target.  Inline widgets have no
/// /P object, so the page they were found on is the resource fallback.
fn da_font_resource_annot(
    document: &mut Document,
    field: AnnotationTarget,
    widget: AnnotationTarget,
    font_name: &str,
) -> Option<ObjectId> {
    let widget_dict = annotation_dictionary(document, widget);
    let mut field_chain = Vec::new();
    let mut current = Some(field);
    for _ in 0..32 {
        let Some(target) = current else {
            break;
        };
        let Some(dict) = annotation_dictionary(document, target) else {
            break;
        };
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .map(AnnotationTarget::Indirect);
        field_chain.push(dict);
    }
    let page_hint = match widget {
        AnnotationTarget::Inline { page, .. } => Some(page),
        AnnotationTarget::Indirect(_) => widget_dict
            .as_ref()
            .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
            .or_else(|| {
                field_chain
                    .first()
                    .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
            }),
    };
    crate::formfill::da_font_resource_from_parts(
        document,
        widget_dict.as_ref(),
        &field_chain,
        page_hint,
        font_name,
    )
}

fn plan_choice(
    document: &mut Document,
    widget: AnnotationTarget,
    values: &[ChoiceValue],
    options: &[ChoiceOption],
    search: &FontSearch,
) -> Result<ChoicePlan, WidgetValueSkip> {
    let Some(facts) = widget_facts(document, widget) else {
        return Err(widget_value_skip("not_a_widget"));
    };
    let Some(field) = facts.field else {
        return Err(widget_value_skip("not_a_field"));
    };
    match facts.field_type.as_deref() {
        Some("Ch") => {}
        other => {
            let mut skip = widget_value_skip("not_choice_field");
            skip.detail = other.map(str::to_string);
            return Err(skip);
        }
    }
    if facts.flags.unwrap_or(0) & 1 != 0 {
        return Err(widget_value_skip("read_only"));
    }
    if facts.hidden {
        return Err(widget_value_skip("hidden"));
    }
    let Some(rect) = facts.rect else {
        return Err(widget_value_skip("no_rect"));
    };
    if rect[2] <= rect[0] || rect[3] <= rect[1] {
        return Err(widget_value_skip("no_rect"));
    }
    let selections = choice_selections(document, widget);
    if selections.is_empty() {
        return Err(widget_value_skip("empty_value"));
    }
    if values.len() != selections.len() {
        let mut skip = widget_value_skip("value_count");
        skip.detail = Some(format!(
            "{} value(s) for {} selected option(s)",
            values.len(),
            selections.len()
        ));
        return Err(skip);
    }
    // The written /V is an array when the field is multi-select: originally
    // an array, or more than one option selected.
    let multi = matches!(
        inherited_deref(document, widget, b"V"),
        Some(Object::Array(_))
    ) || selections.len() > 1;
    let selected: Vec<i64> = selections.iter().map(|selection| selection.index).collect();
    let widget_dict =
        annotation_dictionary(document, widget).ok_or_else(|| widget_value_skip("not_a_widget"))?;
    // A translated option's display text is written back into /Opt as well as
    // /V, so the list box rows and the stored option labels read as the
    // translation.  Build the rewritten array first; the regenerated
    // appearance then reads the same entries the field will keep.
    let mut opt_updates: Vec<(usize, &str)> = Vec::new();
    for (selection, choice) in selections.iter().zip(values) {
        if let Some(display) = choice.display.as_deref() {
            if selection.index >= 0 {
                opt_updates.push((selection.index as usize, display));
            }
        }
    }
    // Option-level rewrites cover every matched /Opt row, including rows that
    // are not selected.  They follow the selected entries so an explicit row
    // update wins if both address the same index.
    opt_updates.extend(
        options
            .iter()
            .map(|option| (option.index, option.display.as_str())),
    );
    let opt_update: Option<(AnnotationTarget, Object)> =
        opt_owner(document, widget).and_then(|owner| {
            let opt = inherited_deref(document, widget, b"Opt")?;
            let array = opt.as_array().ok()?;
            let (entries, changed) = rewrite_opt_displays(document, array, &opt_updates);
            changed.then(|| (owner, Object::Array(entries)))
        });
    // The renderer reads /Opt, /I and /TI from the widget dictionary; copy an
    // inherited /Opt down so a regenerated appearance sees the same options,
    // and pin /I to the selection we validated.
    let mut render_dict = widget_dict.clone();
    if let Some((_, opt)) = &opt_update {
        render_dict.set("Opt", opt.clone());
    } else if render_dict.get(b"Opt").is_err() {
        if let Some(opt) = inherited_deref(document, widget, b"Opt") {
            render_dict.set("Opt", opt.clone());
        }
    }
    render_dict.set(
        "I",
        Object::Array(
            selected
                .iter()
                .map(|index| Object::Integer(*index))
                .collect(),
        ),
    );
    let acroform = acroform_dictionary(document);
    let da_text = facts
        .da
        .or_else(|| {
            acroform
                .as_ref()
                .and_then(|acroform| acroform.get_deref(b"DA", document).ok())
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string)
        })
        .unwrap_or_else(|| "/Helv 0 Tf 0 0 0 rg".to_string());
    let style = parse_default_appearance(&da_text);
    let font_name = style.font.unwrap_or_else(|| "Helv".to_string());
    let Some(font_id) = da_font_resource_annot(document, field, widget, &font_name) else {
        let mut skip = widget_value_skip("missing_font");
        skip.detail = Some(font_name);
        return Err(skip);
    };
    let Ok(font_dict) = document.get_dictionary(font_id).cloned() else {
        let mut skip = widget_value_skip("missing_font");
        skip.detail = Some(font_name);
        return Err(skip);
    };
    let font = Font::from_dict_with_search(document, &font_dict, search);
    let display_value = values
        .first()
        .map(|value| value.value.clone())
        .unwrap_or_default();
    let generated = generate_text_field_appearance(
        document,
        &render_dict,
        rect,
        &display_value,
        &font,
        acroform.as_ref(),
    )
    .ok_or_else(|| widget_value_skip("layout"))?;
    if !generated.missing_glyphs.is_empty() {
        return Err(WidgetValueSkip {
            reason: "font_coverage",
            detail: Some(font_name),
            missing_glyphs: generated.missing_glyphs,
        });
    }
    let (opacity, blend) = widget_opacity_blend(document, widget);
    Ok(ChoicePlan {
        widget,
        value_owner: facts.value_owner.unwrap_or(field),
        values: values.to_vec(),
        selected,
        multi,
        font_name,
        font_id,
        content: generated.content,
        bbox: generated.bbox,
        opacity,
        blend,
        opt_update,
    })
}

fn apply_choice(document: &mut Document, plan: ChoicePlan) -> Result<(), WriteError> {
    let value = if plan.multi {
        Object::Array(
            plan.values
                .iter()
                .map(|value| pdf_text_string(&value.value))
                .collect(),
        )
    } else {
        pdf_text_string(
            plan.values
                .first()
                .map(|value| value.value.as_str())
                .unwrap_or(""),
        )
    };
    set_annotation_key(document, plan.value_owner, "V", value)?;
    let mut font_map = Dictionary::default();
    font_map.set(plan.font_name.clone(), Object::Reference(plan.font_id));
    let mut extgstates = Dictionary::default();
    extgstates.set(
        "GS",
        Object::Dictionary(dictionary! {
            "Type" => Object::Name(b"ExtGState".to_vec().into()),
            "CA" => plan.opacity,
            "ca" => plan.opacity,
            "BM" => Object::Name(plan.blend.clone().into()),
        }),
    );
    let mut resources = Dictionary::default();
    resources.set("Font", Object::Dictionary(font_map));
    resources.set("ExtGState", Object::Dictionary(extgstates));
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
            "FormType" => Object::Integer(1),
            "BBox" => plan.bbox.iter().map(|value| (*value).into()).collect::<Vec<Object>>(),
            "Resources" => Object::Dictionary(resources),
        },
        plan.content,
    ));
    let mut widget = annotation_dictionary(document, plan.widget)
        .ok_or_else(|| WriteError::Edit(format!("widget {} not found", plan.widget.label())))?;
    let mut appearance = widget
        .get_deref(b"AP", document)
        .ok()
        .and_then(|object| object.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    appearance.set("N", Object::Reference(appearance_id));
    widget.set("AP", Object::Dictionary(appearance));
    widget.set(
        "I",
        Object::Array(
            plan.selected
                .iter()
                .map(|index| Object::Integer(*index))
                .collect(),
        ),
    );
    replace_annotation_dictionary(document, plan.widget, widget)?;
    if let Some((owner, opt)) = plan.opt_update {
        set_annotation_key(document, owner, "Opt", opt)?;
    }
    Ok(())
}

struct ButtonPlan {
    widget: AnnotationTarget,
    value_owner: AnnotationTarget,
    state: String,
}

/// On-state names a widget's /AP /N dictionary defines (Off excluded).
fn button_on_states(document: &Document, widget: AnnotationTarget) -> Vec<String> {
    let Some(dict) = annotation_dictionary(document, widget) else {
        return Vec::new();
    };
    let Ok(ap) = dict.get_deref(b"AP", document).and_then(Object::as_dict) else {
        return Vec::new();
    };
    let Ok(normal) = ap.get_deref(b"N", document).and_then(Object::as_dict) else {
        return Vec::new();
    };
    normal
        .iter()
        .filter_map(|(name, _)| {
            let name = String::from_utf8_lossy(name).into_owned();
            (name != "Off").then_some(name)
        })
        .collect()
}

fn plan_button(
    document: &Document,
    widget: AnnotationTarget,
    state: &str,
) -> Result<ButtonPlan, WidgetValueSkip> {
    let Some(facts) = widget_facts(document, widget) else {
        return Err(widget_value_skip("not_a_widget"));
    };
    let Some(field) = facts.field else {
        return Err(widget_value_skip("not_a_field"));
    };
    match facts.field_type.as_deref() {
        Some("Btn") => {}
        other => {
            let mut skip = widget_value_skip("not_button_field");
            skip.detail = other.map(str::to_string);
            return Err(skip);
        }
    }
    // /Ff bit 17 is Pushbutton: push buttons are never value targets.
    if facts.flags.unwrap_or(0) & 65536 != 0 {
        return Err(widget_value_skip("push_button"));
    }
    if facts.flags.unwrap_or(0) & 1 != 0 {
        return Err(widget_value_skip("read_only"));
    }
    if facts.hidden {
        return Err(widget_value_skip("hidden"));
    }
    if state != "Off"
        && !button_on_states(document, widget)
            .iter()
            .any(|name| name == state)
    {
        let mut skip = widget_value_skip("unmatched_state");
        skip.detail = Some(state.to_string());
        return Err(skip);
    }
    Ok(ButtonPlan {
        widget,
        value_owner: facts.value_owner.unwrap_or(field),
        state: state.to_string(),
    })
}

fn apply_button(document: &mut Document, plan: ButtonPlan) -> Result<(), WriteError> {
    let name = Object::Name(plan.state.clone().into_bytes().into());
    set_annotation_key(document, plan.value_owner, "V", name.clone())?;
    set_annotation_key(document, plan.widget, "AS", name)?;
    Ok(())
}

/// Checks that a choice/button edit can apply, without writing anything.
pub fn preflight_widget_value(
    document: &mut Document,
    edit: &WidgetValueEdit,
    search: &FontSearch,
) -> Result<(), WidgetValueSkip> {
    match &edit.target {
        WidgetValueTarget::Choice { values, options } => {
            plan_choice(document, edit.widget, values, options, search).map(|_| ())
        }
        WidgetValueTarget::ButtonState(state) => {
            plan_button(document, edit.widget, state).map(|_| ())
        }
    }
}

/// Applies choice and check/radio edits.
///
/// A choice field gets a new /V (string or array), its /I selection kept, and
/// a regenerated /AP /N from the renderer's own /Ch layout.  A check/radio
/// gets /V and /AS set to the requested state; its stored appearance streams
/// are left untouched.  Push buttons and edits whose preflight reasons fail
/// are skipped.
pub fn update_widget_values(
    document: &mut Document,
    edits: &[WidgetValueEdit],
    search: &FontSearch,
) -> Result<Vec<AppliedWidgetValue>, WriteError> {
    let mut applied = Vec::new();
    for edit in edits {
        match &edit.target {
            WidgetValueTarget::Choice { values, options } => {
                let Ok(plan) = plan_choice(document, edit.widget, values, options, search) else {
                    continue;
                };
                apply_choice(document, plan)?;
                applied.push(AppliedWidgetValue {
                    page: edit.page,
                    widget: edit.widget,
                    field_type: "Ch".to_string(),
                    appearance_regenerated: true,
                });
            }
            WidgetValueTarget::ButtonState(state) => {
                let Ok(plan) = plan_button(document, edit.widget, state) else {
                    continue;
                };
                apply_button(document, plan)?;
                applied.push(AppliedWidgetValue {
                    page: edit.page,
                    widget: edit.widget,
                    field_type: "Btn".to_string(),
                    appearance_regenerated: false,
                });
            }
        }
    }
    Ok(applied)
}

/// Applies choice/button edits and serialises the result with the same
/// mode/signature rules as the other write paths.
// The mutation owns its walk; `EditTransaction::save_document` owns the save path (A3).
pub fn write_with_widget_values(
    input: &PdfFile,
    edits: &[WidgetValueEdit],
    search: &FontSearch,
    mode: crate::WriteMode,
) -> Result<Vec<u8>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = (mode == crate::WriteMode::Incremental).then(|| document.clone());
    update_widget_values(&mut document, edits, search)?;
    crate::edit::EditTransaction::save_document(document, input, original)
        .map_err(crate::WriteError::from)
}

/// Why a text widget cannot be edited: the field is not a writable text
/// field, or its /DA face cannot paint the target.
#[derive(Clone, Debug, PartialEq)]
pub struct WidgetTextSkip {
    /// Stable machine reason: not_a_widget, not_a_field, not_text_field,
    /// read_only, hidden, no_rect, missing_font, font_coverage or layout.
    pub reason: &'static str,
    /// Extra context, e.g. the /FT value or the /DA font name.
    pub detail: Option<String>,
    /// Characters the /DA face cannot encode (font_coverage only).
    pub missing_glyphs: Vec<char>,
}

fn widget_skip(reason: &'static str) -> WidgetTextSkip {
    WidgetTextSkip {
        reason,
        detail: None,
        missing_glyphs: Vec::new(),
    }
}

/// Checks whether a text widget can be rewritten without touching the
/// document, so the CLI can report the same outcome the write will produce.
pub fn preflight_text_widget(
    document: &mut Document,
    widget: impl Into<AnnotationTarget>,
    value: &str,
    search: &FontSearch,
    font_data: Option<&[u8]>,
) -> Result<(), WidgetTextSkip> {
    plan_text_widget(document, widget.into(), value, search, font_data).map(|_| ())
}

struct TextWidgetPlan {
    field: AnnotationTarget,
    widget: AnnotationTarget,
    value: String,
    font_name: String,
    font_id: ObjectId,
    content: Vec<u8>,
    bbox: [f64; 4],
    opacity: f64,
    blend: Vec<u8>,
}

/// Resolves everything a text-widget rewrite needs: the /FT owner, the
/// inherited /DA face from /DR, and the appearance content generated by the
/// renderer's own widget layout.
fn plan_text_widget(
    document: &mut Document,
    widget: AnnotationTarget,
    value: &str,
    search: &FontSearch,
    font_data: Option<&[u8]>,
) -> Result<TextWidgetPlan, WidgetTextSkip> {
    let Some(facts) = widget_facts(document, widget) else {
        return Err(widget_skip("not_a_widget"));
    };
    let Some(field) = facts.field else {
        return Err(widget_skip("not_a_field"));
    };
    match facts.field_type.as_deref() {
        Some("Tx") => {}
        other => {
            let mut skip = widget_skip("not_text_field");
            skip.detail = other.map(str::to_string);
            return Err(skip);
        }
    }
    if facts.flags.unwrap_or(0) & 1 != 0 {
        return Err(widget_skip("read_only"));
    }
    if facts.hidden {
        return Err(widget_skip("hidden"));
    }
    let Some(rect) = facts.rect else {
        return Err(widget_skip("no_rect"));
    };
    if rect[2] <= rect[0] || rect[3] <= rect[1] {
        return Err(widget_skip("no_rect"));
    }
    let acroform = acroform_dictionary(document);
    let da_text = facts
        .da
        .or_else(|| {
            acroform
                .as_ref()
                .and_then(|acroform| acroform.get_deref(b"DA", document).ok())
                .and_then(|object| object.as_str().ok())
                .map(decode_pdf_string)
        })
        .unwrap_or_else(|| "/Helv 0 Tf 0 0 0 rg".to_string());
    let style = parse_default_appearance(&da_text);
    let font_name = style.font.unwrap_or_else(|| "Helv".to_string());
    let widget_dict =
        annotation_dictionary(document, widget).ok_or_else(|| widget_skip("not_a_widget"))?;
    let Some(font_id) = da_font_resource_annot(document, field, widget, &font_name) else {
        let mut skip = widget_skip("missing_font");
        skip.detail = Some(font_name);
        return Err(skip);
    };
    let Ok(font_dict) = document.get_dictionary(font_id).cloned() else {
        let mut skip = widget_skip("missing_font");
        skip.detail = Some(font_name);
        return Err(skip);
    };
    let font = Font::from_dict_with_search(document, &font_dict, search);
    let generated = generate_text_field_appearance(
        document,
        &widget_dict,
        rect,
        value,
        &font,
        acroform.as_ref(),
    )
    .ok_or_else(|| widget_skip("layout"))?;
    let opacity = widget_dict
        .get(b"CA")
        .ok()
        .and_then(|object| object.as_float().ok())
        .map(f64::from)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let blend = widget_dict
        .get(b"BM")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| name.to_vec())
        .unwrap_or_else(|| b"Normal".to_vec());
    if !generated.missing_glyphs.is_empty() {
        // The /DA face cannot paint the target.  With a caller-supplied face,
        // rebuild the appearance through the same embedded-subset path the
        // FreeText writer uses; without one, keep the old skip.
        if let Some(data) = font_data {
            if let Ok(mut face) = FreeTextFace::new(data) {
                if face.covers(value) {
                    let texts = vec![value.to_string()];
                    if face.ensure_subset(document, &texts).is_ok() {
                        let (embedded_id, remapper) =
                            face.built.as_ref().expect("subset was just built");
                        let spec = FreeTextAnnotation {
                            page: 1,
                            rect: [
                                rect[0] as f32,
                                rect[1] as f32,
                                rect[2] as f32,
                                rect[3] as f32,
                            ],
                            text: value.to_string(),
                            font_size: if style.size > 0.0 { style.size } else { 12.0 },
                            text_color: style.colour.unwrap_or([0.0, 0.0, 0.0]),
                            ..FreeTextAnnotation::default()
                        };
                        if let Ok(content) = generate_free_text_appearance_with_face(
                            &spec,
                            &face.font,
                            remapper,
                            FREE_TEXT_RESOURCE,
                        ) {
                            return Ok(TextWidgetPlan {
                                field: facts.value_owner.unwrap_or(field),
                                widget,
                                value: value.to_string(),
                                font_name: FREE_TEXT_RESOURCE.to_string(),
                                font_id: *embedded_id,
                                content,
                                bbox: rect,
                                opacity,
                                blend,
                            });
                        }
                    }
                }
            }
        }
        return Err(WidgetTextSkip {
            reason: "font_coverage",
            detail: Some(font_name),
            missing_glyphs: generated.missing_glyphs,
        });
    }
    Ok(TextWidgetPlan {
        field: facts.value_owner.unwrap_or(field),
        widget,
        value: value.to_string(),
        font_name,
        font_id,
        content: generated.content,
        bbox: generated.bbox,
        opacity,
        blend,
    })
}

fn apply_text_widget(document: &mut Document, plan: TextWidgetPlan) -> Result<(), WriteError> {
    set_annotation_key(document, plan.field, "V", pdf_text_string(&plan.value))?;
    let mut font_map = Dictionary::default();
    font_map.set(plan.font_name.clone(), Object::Reference(plan.font_id));
    let mut extgstates = Dictionary::default();
    extgstates.set(
        "GS",
        Object::Dictionary(dictionary! {
            "Type" => Object::Name(b"ExtGState".to_vec().into()),
            "CA" => plan.opacity,
            "ca" => plan.opacity,
            "BM" => Object::Name(plan.blend.clone().into()),
        }),
    );
    let mut resources = Dictionary::default();
    resources.set("Font", Object::Dictionary(font_map));
    resources.set("ExtGState", Object::Dictionary(extgstates));
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
            "FormType" => Object::Integer(1),
            "BBox" => plan.bbox.iter().map(|value| (*value).into()).collect::<Vec<Object>>(),
            "Resources" => Object::Dictionary(resources),
        },
        plan.content,
    ));
    let mut widget = annotation_dictionary(document, plan.widget)
        .ok_or_else(|| WriteError::Edit(format!("widget {} not found", plan.widget.label())))?;
    let mut appearance = widget
        .get_deref(b"AP", document)
        .ok()
        .and_then(|object| object.as_dict().ok())
        .cloned()
        .unwrap_or_default();
    appearance.set("N", Object::Reference(appearance_id));
    widget.set("AP", Object::Dictionary(appearance));
    replace_annotation_dictionary(document, plan.widget, widget)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::Object;

    fn sample_pdf() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec().into()),
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn spec() -> FreeTextAnnotation {
        FreeTextAnnotation {
            page: 1,
            rect: [72.0, 600.0, 300.0, 660.0],
            text: "translated text".to_string(),
            ..FreeTextAnnotation::default()
        }
    }

    /// The pre-A3 implementation, kept for one commit to prove byte identity.
    #[cfg(feature = "edit")]
    fn legacy_write_with_annotations(
        input: &PdfFile,
        specs: &[FreeTextAnnotation],
        incremental: bool,
    ) -> Result<Vec<u8>, crate::WriteError> {
        if input.version.is_none() {
            return Err(WriteError::NotPdf);
        }
        let mut document = input
            .document()
            .map_err(|error| WriteError::Parse(error.to_string()))?;
        let original = incremental.then(|| document.clone());
        for spec in specs {
            create_free_text_annotation(&mut document, spec).map_err(crate::WriteError::Edit)?;
        }
        crate::edit::EditTransaction::save_document(document, input, original)
            .map_err(crate::WriteError::from)
    }

    #[cfg(feature = "edit")]
    #[test]
    fn transaction_output_matches_the_legacy_annotation_writer() {
        let input = sample_pdf();
        for incremental in [false, true] {
            let legacy = legacy_write_with_annotations(&input, &[spec()], incremental).unwrap();
            let migrated = write_with_annotations(&input, &[spec()], incremental).unwrap();
            assert_eq!(legacy, migrated, "incremental = {incremental}");
        }
    }

    #[cfg(feature = "edit")]
    #[test]
    fn regenerates_rich_text_appearances_from_rv() {
        let mut document = sample_pdf().document().unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let widget = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Rect" => Object::Array(vec![10.into(), 10.into(), 210.into(), 80.into()]),
            "FT" => "Tx",
            "T" => Object::string_literal("r"),
            "RV" => Object::string_literal("<body><p><b>Bold</b> plain</p></body>"),
            "DA" => Object::string_literal("/Helv 14 Tf 0 g"),
        });
        attach_to_page(&mut document, page_id, widget).unwrap();
        assert_eq!(refresh_rich_text_appearances(&mut document).unwrap(), 1);
        let dict = document.get_dictionary(widget).unwrap();
        let ap = dict.get(b"AP").unwrap().as_dict().unwrap();
        let appearance = ap.get(b"N").unwrap().as_reference().unwrap();
        let stream = document
            .get_object(appearance)
            .unwrap()
            .as_stream()
            .unwrap();
        let content = String::from_utf8_lossy(&stream.content);
        assert!(content.contains("/F2 14.00 Tf"), "{content}");
        assert!(content.contains("(Bold) Tj"), "{content}");
    }

    #[cfg(feature = "edit")]
    #[test]
    fn creates_ink_caret_and_stamp_annotations() {
        let mut document = sample_pdf().document().unwrap();

        let ink = create_ink_annotation(
            &mut document,
            &InkAnnotation {
                rect: [72.0, 72.0, 300.0, 200.0],
                strokes: vec![vec![[100.0, 100.0], [150.0, 120.0], [200.0, 100.0]]],
                ..InkAnnotation::default()
            },
        )
        .unwrap();
        let annot = document
            .get_object(ink.annotation)
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(annot.get(b"Subtype").unwrap().as_name().unwrap(), b"Ink");
        assert!(matches!(annot.get(b"InkList"), Ok(Object::Array(_))));
        let stream = document
            .get_object(ink.appearance)
            .unwrap()
            .as_stream()
            .unwrap();
        let content = String::from_utf8_lossy(&stream.content);
        assert!(content.contains("0.0000 0.0000 0.0000 RG"), "{content}");
        assert!(content.contains(" l\n"), "{content}");
        assert!(content.contains("S\n"), "{content}");

        let caret = create_caret_annotation(
            &mut document,
            &CaretAnnotation {
                rect: [72.0, 300.0, 84.0, 324.0],
                ..CaretAnnotation::default()
            },
        )
        .unwrap();
        let stream = document
            .get_object(caret.appearance)
            .unwrap()
            .as_stream()
            .unwrap();
        let content = String::from_utf8_lossy(&stream.content);
        assert!(content.contains(" c\n"), "{content}");
        assert!(content.contains("B*"), "{content}");

        let stamp = create_stamp_annotation(
            &mut document,
            &StampAnnotation {
                page: 1,
                rect: [400.0, 400.0, 500.0, 450.0],
                name: "Draft".to_string(),
                appearance: b"q 1 0 0 rg 0 0 500 50 re f Q".to_vec(),
                contents: None,
            },
        )
        .unwrap();
        let annot = document
            .get_object(stamp.annotation)
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(annot.get(b"Subtype").unwrap().as_name().unwrap(), b"Stamp");
        assert_eq!(annot.get(b"Name").unwrap().as_name().unwrap(), b"Draft");
    }

    #[cfg(feature = "edit")]
    #[test]
    fn creates_the_annot_appearance_and_annots_entry() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_free_text_annotation(&mut document, &spec()).unwrap();

        let annot = document.get_object(created.annotation).unwrap();
        let Object::Dictionary(annot) = annot else {
            panic!("annot is a dict");
        };
        assert_eq!(
            annot.get(b"Subtype").ok().and_then(|v| v.as_name().ok()),
            Some(b"FreeText".as_slice())
        );
        // The appearance stream carries the text and the /DA default.
        let ap = annot.get(b"AP").ok().unwrap();
        let Object::Dictionary(ap) = ap else {
            panic!("AP dict")
        };
        let Object::Reference(nid) = ap.get(b"N").ok().unwrap() else {
            panic!("N ref");
        };
        let stream = document.get_object(*nid).unwrap();
        let Object::Stream(stream) = stream else {
            panic!("N stream")
        };
        let content = stream.get_plain_content().unwrap();
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("translated text"), "{text}");
        assert!(text.contains("/Helv 12.00 Tf"), "{text}");

        // The page's /Annots references the annotation.
        let page = document.get_object(created.page).unwrap();
        let Object::Dictionary(page) = page else {
            panic!("page dict")
        };
        let annots = page.get(b"Annots").ok().unwrap();
        let Object::Array(annots) = annots else {
            panic!("annots array")
        };
        assert_eq!(annots.len(), 1);
    }

    #[cfg(feature = "edit")]
    #[test]
    fn free_text_creation_stores_contents_and_da_text_colour() {
        let mut document = sample_pdf().document().unwrap();
        let mut spec = spec();
        spec.text_color = [0.0, 0.5, 1.0];
        let created = create_free_text_annotation(&mut document, &spec).unwrap();
        let annot = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            annot
                .get_deref(b"Contents", &document)
                .unwrap()
                .as_str()
                .map(decode_pdf_string)
                .unwrap(),
            "translated text"
        );
        let da = annot
            .get_deref(b"DA", &document)
            .unwrap()
            .as_str()
            .map(decode_pdf_string)
            .unwrap();
        assert!(da.contains("0 0.5 1 rg"), "{da}");
    }

    #[cfg(feature = "edit")]
    #[test]
    fn update_free_text_rewrites_contents_rect_colour_and_appearance() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_free_text_annotation(&mut document, &spec()).unwrap();
        update_free_text_annotation(
            &mut document,
            created.annotation,
            Some("Bonjour"),
            Some([100.0, 500.0, 360.0, 560.0]),
            Some(14.0),
            Some([0.0, 1.0, 0.0]),
        )
        .unwrap();
        let annot = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            annot
                .get_deref(b"Contents", &document)
                .unwrap()
                .as_str()
                .map(decode_pdf_string)
                .unwrap(),
            "Bonjour"
        );
        let rect = annot
            .get_deref(b"Rect", &document)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_float().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rect, vec![100.0, 500.0, 360.0, 560.0]);
        let da = annot
            .get_deref(b"DA", &document)
            .unwrap()
            .as_str()
            .map(decode_pdf_string)
            .unwrap();
        assert!(da.contains("/Helv 14 "), "{da}");
        assert!(da.contains("0 1 0 rg"), "{da}");
        let ap = annot
            .get_deref(b"AP", &document)
            .unwrap()
            .as_dict()
            .unwrap();
        let Object::Reference(stream_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N is a reference");
        };
        let Object::Stream(stream) = document.get_object(*stream_id).unwrap() else {
            panic!("AP /N is a stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("(Bonjour)"), "{content}");
        assert!(content.contains("/Helv 14.00 Tf"), "{content}");
    }

    #[cfg(feature = "edit")]
    #[test]
    fn the_written_document_round_trips_the_annotation() {
        let input = sample_pdf();
        let output = write_with_annotations(&input, &[spec()], false).unwrap();
        let reparsed = PdfFile::from_bytes(output).document().unwrap();
        let info = torcular_content::document_info(&reparsed).unwrap();
        let page_id = info.pages[0].object_id;
        let annots = reparsed.get_object(page_id).ok().and_then(|o| {
            o.as_dict()
                .ok()
                .and_then(|d| d.get(b"Annots").ok().cloned())
        });
        assert!(annots.is_some(), "written doc lost /Annots");
    }

    #[cfg(feature = "edit")]
    #[test]
    fn incremental_annotation_keeps_the_original_prefix() {
        let input = sample_pdf();
        let output = write_with_annotations(&input, &[spec()], true).unwrap();
        let prefix_len = input.bytes.len();
        assert!(output.len() > prefix_len);
        assert_eq!(&output[..prefix_len], input.bytes.as_slice());
    }

    #[cfg(feature = "edit")]
    #[test]
    fn invalid_rects_are_rejected() {
        let mut document = sample_pdf().document().unwrap();
        let mut spec = spec();
        spec.rect = [300.0, 600.0, 72.0, 660.0];
        assert!(create_free_text_annotation(&mut document, &spec).is_err());
    }

    fn document_with_annotations(annotations: &[Dictionary]) -> (Document, Vec<ObjectId>) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let mut ids = Vec::new();
        let mut refs = Vec::new();
        for annotation in annotations {
            let id = doc.add_object(annotation.clone());
            ids.push(id);
            refs.push(Object::Reference(id));
        }
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
                "Annots" => Object::Array(refs),
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec().into()),
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);
        (doc, ids)
    }

    fn contents_of(doc: &Document, id: ObjectId) -> String {
        doc.get_dictionary(id)
            .unwrap()
            .get_deref(b"Contents", doc)
            .unwrap()
            .as_str()
            .map(decode_pdf_string)
            .unwrap()
    }

    #[test]
    fn freetext_edit_regenerates_the_appearance() {
        let (mut doc, ids) = document_with_annotations(&[dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"FreeText".to_vec().into()),
            "Rect" => vec![72.into(), 600.into(), 300.into(), 660.into()],
            "Contents" => Object::String(b"Hello".to_vec().into(), StringFormat::Literal),
            "DA" => Object::String(b"/Helv 9 Tf".to_vec().into(), StringFormat::Literal),
            "C" => vec![1.into(), 1.into(), 0.into()],
            "Q" => Object::Integer(1),
        }]);
        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "Bonjour".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);
        assert_eq!(contents_of(&doc, ids[0]), "Bonjour");

        let dict = doc.get_dictionary(ids[0]).unwrap();
        let appearance = dict.get_deref(b"AP", &doc).unwrap().as_dict().unwrap();
        let Object::Reference(stream_id) = appearance.get(b"N").unwrap() else {
            panic!("AP /N is a reference");
        };
        let Object::Stream(stream) = doc.get_object(*stream_id).unwrap() else {
            panic!("AP /N is a stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("(Bonjour)"), "{content}");
        assert!(content.contains("/Helv 9.00 Tf"), "{content}");
        // /C is the FreeText background colour.
        assert!(content.contains("1 1 0 rg"), "{content}");
    }

    #[test]
    fn text_and_markup_only_touch_contents_and_mirror_rc() {
        let (mut doc, ids) = document_with_annotations(&[
            dictionary! {
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Text".to_vec().into()),
                "Rect" => vec![10.into(), 20.into(), 30.into(), 40.into()],
                "Contents" => Object::String(b"note".to_vec().into(), StringFormat::Literal),
                "RC" => Object::String(b"note".to_vec().into(), StringFormat::Literal),
            },
            dictionary! {
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Highlight".to_vec().into()),
                "Rect" => vec![10.into(), 20.into(), 90.into(), 40.into()],
                "Contents" => Object::String(b"mark".to_vec().into(), StringFormat::Literal),
            },
        ]);
        update_annotation_texts(
            &mut doc,
            &[
                AnnotationTextEdit {
                    page: 1,
                    annotation: ids[0].into(),
                    text: "note fr".to_string(),
                },
                AnnotationTextEdit {
                    page: 1,
                    annotation: ids[1].into(),
                    text: "mark fr".to_string(),
                },
            ],
        )
        .unwrap();
        assert_eq!(contents_of(&doc, ids[0]), "note fr");
        let text = doc.get_dictionary(ids[0]).unwrap();
        let rc = text
            .get_deref(b"RC", &doc)
            .unwrap()
            .as_str()
            .map(decode_pdf_string)
            .unwrap();
        assert_eq!(rc, "note fr", "mirrored /RC must follow /Contents");
        assert!(text.get(b"AP").is_err(), "Text needs no appearance");

        assert_eq!(contents_of(&doc, ids[1]), "mark fr");
        let markup = doc.get_dictionary(ids[1]).unwrap();
        assert!(
            markup.get(b"AP").is_err(),
            "markup must not gain an appearance"
        );
    }

    #[test]
    fn empty_annotation_edits_keep_the_output_byte_identical() {
        let input = sample_pdf();
        let plain = crate::PdfWriter::append_text_overlay_with_options(
            &input,
            &[],
            None,
            crate::WriteMode::Full,
        )
        .unwrap();
        let annotated = crate::PdfWriter::append_text_overlay_with_options_and_annotations(
            &input,
            &[],
            None,
            crate::WriteMode::Full,
            &[],
        )
        .unwrap();
        assert_eq!(plain, annotated);
    }

    #[test]
    fn widget_edits_are_ignored() {
        let (mut doc, ids) = document_with_annotations(&[dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Tx".to_vec().into()),
            "Rect" => vec![10.into(), 20.into(), 90.into(), 40.into()],
            "Contents" => Object::String(b"field".to_vec().into(), StringFormat::Literal),
        }]);
        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "field fr".to_string(),
            }],
        )
        .unwrap();
        assert!(applied.is_empty());
        assert_eq!(contents_of(&doc, ids[0]), "field");
    }

    #[test]
    fn page_annotations_exposes_matching_keys() {
        let input = {
            let (mut doc, _) = document_with_annotations(&[dictionary! {
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Text".to_vec().into()),
                "Rect" => vec![30.into(), 40.into(), 10.into(), 20.into()],
                "Contents" => Object::String(b"note body".to_vec().into(), StringFormat::Literal),
                "NM" => Object::String(b"a1".to_vec().into(), StringFormat::Literal),
            }]);
            let mut bytes = Vec::new();
            doc.save_to(&mut bytes).unwrap();
            PdfFile::from_bytes(bytes)
        };
        let doc = input.document().unwrap();
        let info = torcular_content::document_info(&doc).unwrap();
        let page = &info.pages[0];
        let annotations = page_annotations(&doc, page.index, page.object_id);
        assert_eq!(annotations.len(), 1);
        let annotation = &annotations[0];
        assert_eq!(annotation.subtype, "Text");
        assert_eq!(annotation.contents.as_deref(), Some("note body"));
        assert_eq!(annotation.name.as_deref(), Some("a1"));
        // /Rect is normalised bottom-left/top-right.
        assert_eq!(annotation.rect, Some([10.0, 20.0, 30.0, 40.0]));
    }
    /// A 2-glyph CJK face (U+65E5, U+672C) from the renderer's test fixtures;
    /// using it keeps the unit test independent of installed system fonts.
    const TEST_CJK_FONT: &[u8] = include_bytes!("../tests/assets/fonts/droid-fallback-subset.ttf");

    fn free_text_dict(contents: &str) -> Dictionary {
        dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"FreeText".to_vec().into()),
            "Rect" => vec![72.into(), 600.into(), 300.into(), 660.into()],
            "Contents" => Object::String(contents.as_bytes().to_vec().into(), StringFormat::Literal),
            "DA" => Object::String(b"/Helv 9 Tf".to_vec().into(), StringFormat::Literal),
        }
    }

    fn appearance_stream(doc: &Document, annot: ObjectId) -> (Dictionary, Vec<u8>) {
        let dict = doc.get_dictionary(annot).unwrap();
        let appearance = dict.get_deref(b"AP", doc).unwrap().as_dict().unwrap();
        let Object::Reference(stream_id) = appearance.get(b"N").unwrap() else {
            panic!("AP /N is a reference");
        };
        let Object::Stream(stream) = doc.get_object(*stream_id).unwrap() else {
            panic!("AP /N is a stream");
        };
        (stream.dict.clone(), stream.get_plain_content().unwrap())
    }

    fn type0_font_id(doc: &Document, resources: &Dictionary) -> ObjectId {
        let fonts = resources
            .get_deref(b"Font", doc)
            .unwrap()
            .as_dict()
            .unwrap();
        let Object::Reference(font_id) = fonts.get(b"FAnn").unwrap() else {
            panic!("FAnn is a reference");
        };
        *font_id
    }

    #[test]
    fn freetext_cjk_target_embeds_the_supplied_face() {
        let (mut doc, ids) = document_with_annotations(&[free_text_dict("Hello")]);
        let applied = update_annotation_texts_with_search_and_font(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "\u{65E5}\u{672C}".to_string(),
            }],
            &FontSearch::default(),
            Some(TEST_CJK_FONT),
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);

        // /Contents is UTF-16BE so viewers show the CJK text, not mojibake.
        let dict = doc.get_dictionary(ids[0]).unwrap();
        let Object::String(contents, _) = dict.get_deref(b"Contents", &doc).unwrap() else {
            panic!("/Contents is a string");
        };
        assert_eq!(contents.as_slice(), [0xFE, 0xFF, 0x65, 0xE5, 0x67, 0x2C]);
        // /DA now names the embedded face so a viewer editing the annotation
        // resolves a real font, not the old /Helv.
        let da = dict
            .get_deref(b"DA", &doc)
            .unwrap()
            .as_str()
            .map(decode_pdf_string)
            .unwrap();
        assert!(da.starts_with("/FAnn 9.00 Tf"), "{da}");

        let (stream_dict, content) = appearance_stream(&doc, ids[0]);
        let text = String::from_utf8_lossy(&content).into_owned();
        assert!(text.contains("/FAnn 9.00 Tf"), "{text}");
        // Identity-H glyph codes, not the literal characters.
        assert!(text.contains(" Tm <"), "{text}");
        assert!(!text.contains('\u{65E5}'), "{text}");

        let resources = stream_dict.get(b"Resources").unwrap().as_dict().unwrap();
        let font_id = type0_font_id(&doc, resources);
        let font = doc.get_dictionary(font_id).unwrap();
        assert_eq!(font.get(b"Subtype").unwrap().as_name().unwrap(), b"Type0");
        assert_eq!(
            font.get(b"Encoding").unwrap().as_name().unwrap(),
            b"Identity-H"
        );
        assert!(font.get(b"ToUnicode").is_ok());
        let Object::Array(descendants) = font.get(b"DescendantFonts").unwrap() else {
            panic!("DescendantFonts array");
        };
        let Object::Reference(cid_id) = &descendants[0] else {
            panic!("CIDFont reference");
        };
        let cid = doc.get_dictionary(*cid_id).unwrap();
        assert_eq!(
            cid.get(b"Subtype").unwrap().as_name().unwrap(),
            b"CIDFontType2"
        );
        let descriptor = cid
            .get_deref(b"FontDescriptor", &doc)
            .unwrap()
            .as_dict()
            .unwrap();
        let Object::Reference(font_file) = descriptor.get(b"FontFile2").unwrap() else {
            panic!("FontFile2 reference");
        };
        let Object::Stream(font_file) = doc.get_object(*font_file).unwrap() else {
            panic!("FontFile2 stream");
        };
        assert!(!font_file.get_plain_content().unwrap().is_empty());
    }

    #[test]
    fn freetext_cjk_without_a_face_is_skipped_without_touching_contents() {
        let (mut doc, ids) = document_with_annotations(&[free_text_dict("Hello")]);
        let before = doc.objects.len();
        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "\u{65E5}\u{672C}".to_string(),
            }],
        )
        .unwrap();
        assert!(applied.is_empty(), "no face: the edit is skipped");
        assert_eq!(contents_of(&doc, ids[0]), "Hello");
        assert_eq!(doc.objects.len(), before, "a skip adds no objects");
        assert!(doc.get_dictionary(ids[0]).unwrap().get(b"AP").is_err());
    }

    #[test]
    fn freetext_cjk_with_a_non_covering_face_is_skipped() {
        let (mut doc, ids) = document_with_annotations(&[free_text_dict("Hello")]);
        let applied = update_annotation_texts_with_search_and_font(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "\u{65E5}\u{672C}".to_string(),
            }],
            &FontSearch::default(),
            Some(include_bytes!(
                "../tests/assets/fonts/LiberationSans-Regular.ttf"
            )),
        )
        .unwrap();
        assert!(applied.is_empty());
        assert_eq!(contents_of(&doc, ids[0]), "Hello");
    }

    #[test]
    fn freetext_latin_targets_keep_the_helvetica_path() {
        let (mut doc, ids) = document_with_annotations(&[free_text_dict("Hello")]);
        let applied = update_annotation_texts_with_search_and_font(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: ids[0].into(),
                text: "Bonjour".to_string(),
            }],
            &FontSearch::default(),
            Some(TEST_CJK_FONT),
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        let (_, content) = appearance_stream(&doc, ids[0]);
        let text = String::from_utf8_lossy(&content).into_owned();
        assert!(text.contains("(Bonjour)"), "{text}");
        assert!(text.contains("/Helv 9.00 Tf"), "{text}");
    }

    #[test]
    fn preflight_free_text_reports_font_coverage() {
        assert!(preflight_free_text("Bonjour", None).is_none());
        let skip = preflight_free_text("\u{65E5}\u{672C}", None).unwrap();
        assert_eq!(skip.reason, "font_coverage");
        assert_eq!(skip.missing_glyphs.len(), 2);
        assert!(preflight_free_text("\u{65E5}\u{672C}", Some(TEST_CJK_FONT)).is_none());
        let skip = preflight_free_text("\u{4F60}\u{597D}", Some(TEST_CJK_FONT)).unwrap();
        assert_eq!(skip.missing_glyphs.len(), 2);
    }

    #[test]
    fn freetext_annotations_share_one_embedded_subset() {
        let (mut doc, ids) =
            document_with_annotations(&[free_text_dict("Hello"), free_text_dict("Hello")]);
        let applied = update_annotation_texts_with_search_and_font(
            &mut doc,
            &[
                AnnotationTextEdit {
                    page: 1,
                    annotation: ids[0].into(),
                    text: "\u{65E5}".to_string(),
                },
                AnnotationTextEdit {
                    page: 1,
                    annotation: ids[1].into(),
                    text: "\u{672C}".to_string(),
                },
            ],
            &FontSearch::default(),
            Some(TEST_CJK_FONT),
        )
        .unwrap();
        assert_eq!(applied.len(), 2);
        let (first, _) = appearance_stream(&doc, ids[0]);
        let (second, _) = appearance_stream(&doc, ids[1]);
        let first_resources = first.get(b"Resources").unwrap().as_dict().unwrap();
        let second_resources = second.get(b"Resources").unwrap().as_dict().unwrap();
        assert_eq!(
            type0_font_id(&doc, first_resources),
            type0_font_id(&doc, second_resources),
            "one subset font serves both appearances"
        );
    }

    #[cfg(feature = "edit")]
    #[test]
    fn caret_update_rebuilds_the_appearance_and_style() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_caret_annotation(
            &mut document,
            &CaretAnnotation {
                rect: [72.0, 300.0, 84.0, 324.0],
                color: [0.0, 0.0, 1.0],
                opacity: 0.5,
                contents: Some("before".to_string()),
                ..CaretAnnotation::default()
            },
        )
        .unwrap();
        update_caret_annotation(
            &mut document,
            created.annotation,
            Some([100.0, 310.0, 112.0, 340.0]),
            Some([1.0, 0.0, 0.0]),
            Some(0.25),
            Some(2.0),
            Some("moved"),
        )
        .unwrap();
        let dict = document.get_dictionary(created.annotation).unwrap();
        let rect = dict
            .get(b"Rect")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_float().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rect, vec![100.0, 310.0, 112.0, 340.0]);
        assert_eq!(
            dict.get(b"C").unwrap().as_array().unwrap()[0]
                .as_float()
                .unwrap(),
            1.0
        );
        assert_eq!(dict.get(b"CA").unwrap().as_float().unwrap(), 0.25);
        assert_eq!(contents_of(&document, created.annotation), "moved");
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 2.0);
        let ap = dict.get_deref(b"AP", &document).unwrap().as_dict().unwrap();
        let Object::Reference(appearance_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N reference");
        };
        let Object::Stream(stream) = document.get_object(*appearance_id).unwrap() else {
            panic!("AP /N stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("1.0000 0.0000 0.0000 RG"), "{content}");
        assert!(content.contains("2.000 w"), "{content}");
        let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
        assert_eq!(bbox[2].as_i64().unwrap(), 12);
        assert_eq!(bbox[3].as_i64().unwrap(), 30);
        let resources = stream.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let gs = resources.get(b"ExtGState").unwrap().as_dict().unwrap();
        let gs = gs.get(b"GS").unwrap().as_dict().unwrap();
        assert_eq!(gs.get(b"CA").unwrap().as_float().unwrap(), 0.25);
    }

    #[cfg(feature = "edit")]
    #[test]
    fn text_stamp_update_regenerates_its_label_appearance() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_text_stamp_annotation(
            &mut document,
            &TextStampAnnotation {
                rect: [72.0, 300.0, 192.0, 340.0],
                name: "Approved".to_string(),
                text: "APPROVED".to_string(),
                color: [0.8, 0.1, 0.1],
                border_width: 2.0,
                opacity: 0.5,
                contents: Some("note".to_string()),
                ..TextStampAnnotation::default()
            },
        )
        .unwrap();
        let outcome = update_stamp_annotation(
            &mut document,
            created.annotation,
            Some([100.0, 320.0, 220.0, 370.0]),
            Some([0.0, 0.0, 1.0]),
            Some(0.4),
            Some(3.0),
            Some("updated note"),
        )
        .unwrap();
        assert!(outcome.appearance_regenerated, "text stamp regenerates /AP");
        assert!(outcome.text_stamp);
        let dict = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(contents_of(&document, created.annotation), "updated note");
        assert_eq!(dict.get(b"CA").unwrap().as_float().unwrap(), 0.4);
        assert_eq!(
            dict.get(b"BS")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"W")
                .unwrap()
                .as_float()
                .unwrap(),
            3.0
        );
        let ap = dict.get_deref(b"AP", &document).unwrap().as_dict().unwrap();
        let Object::Reference(appearance_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N reference");
        };
        let Object::Stream(stream) = document.get_object(*appearance_id).unwrap() else {
            panic!("AP /N stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("/GS gs"), "{content}");
        assert!(content.contains("0.0000 0.0000 1.0000 RG"), "{content}");
        assert!(content.contains("3.000 w"), "{content}");
        assert!(content.contains("(APPROVED) Tj"), "{content}");
        assert!(content.contains("120.000 50.000"), "{content}");
        let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
        assert_eq!(bbox[2].as_i64().unwrap(), 120);
        assert_eq!(bbox[3].as_i64().unwrap(), 50);
    }

    #[cfg(feature = "edit")]
    #[test]
    fn raw_stamp_update_preserves_supplied_appearance() {
        let mut document = sample_pdf().document().unwrap();
        let raw_appearance = b"q 0 0 1 rg 0 0 100 50 re f Q".to_vec();
        let created = create_stamp_annotation(
            &mut document,
            &StampAnnotation {
                page: 1,
                rect: [72.0, 300.0, 172.0, 350.0],
                name: "Raw".to_string(),
                appearance: raw_appearance.clone(),
                contents: Some("old".to_string()),
            },
        )
        .unwrap();
        let outcome = update_stamp_annotation(
            &mut document,
            created.annotation,
            Some([100.0, 200.0, 260.0, 280.0]),
            Some([1.0, 0.0, 0.0]),
            Some(0.5),
            Some(4.0),
            Some("new"),
        )
        .unwrap();
        assert!(!outcome.appearance_regenerated);
        assert!(!outcome.text_stamp);
        let dict = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(contents_of(&document, created.annotation), "new");
        let ap = dict.get_deref(b"AP", &document).unwrap().as_dict().unwrap();
        let Object::Reference(appearance_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N reference");
        };
        assert_eq!(*appearance_id, created.appearance, "raw /AP is preserved");
        let Object::Stream(stream) = document.get_object(*appearance_id).unwrap() else {
            panic!("AP /N stream");
        };
        assert_eq!(stream.get_plain_content().unwrap(), raw_appearance);
        assert_eq!(dict.get(b"CA").unwrap().as_float().unwrap(), 0.5);
        assert_eq!(
            dict.get(b"BS")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"W")
                .unwrap()
                .as_float()
                .unwrap(),
            4.0
        );
    }

    #[cfg(feature = "edit")]
    #[test]
    fn freetext_creation_and_edit_honor_every_style() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_free_text_annotation(
            &mut document,
            &FreeTextAnnotation {
                rect: [72.0, 600.0, 300.0, 660.0],
                text: "Styled".to_string(),
                font_size: 12.0,
                text_color: [0.1, 0.2, 0.3],
                background: Some([1.0, 0.0, 0.0]),
                border: Some([0.0, 1.0, 0.0]),
                border_width: 2.0,
                border_style: Some("D".to_string()),
                opacity: 0.5,
                align: 1,
                ..FreeTextAnnotation::default()
            },
        )
        .unwrap();
        let dict = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            dict.get(b"C").unwrap().as_array().unwrap()[0]
                .as_float()
                .unwrap(),
            1.0
        );
        assert_eq!(dict.get(b"CA").unwrap().as_float().unwrap(), 0.5);
        assert_eq!(dict.get(b"Q").unwrap().as_i64().unwrap(), 1);
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 2.0);
        assert_eq!(bs.get(b"S").unwrap().as_name().unwrap(), b"D");
        let (_, content) = appearance_stream(&document, created.annotation);
        let content = String::from_utf8_lossy(&content).into_owned();
        assert!(content.contains("/GS gs"), "{content}");
        assert!(
            content.contains("1 0 0 rg 0 0 228.00 60.00 re f"),
            "{content}"
        );
        assert!(content.contains("0 1 0 RG 2.00 w [3] 0 d"), "{content}");
        assert!(content.contains("0.1 0.2 0.3 rg"), "{content}");

        update_free_text_annotation_with_style(
            &mut document,
            created.annotation,
            &FreeTextStyleEdit {
                text: Some("Changed".to_string()),
                rect: None,
                font_size: Some(14.0),
                text_color: Some([0.0, 0.0, 1.0]),
                background: Some(Some([0.0, 1.0, 0.0])),
                border_color: Some(Some([1.0, 0.0, 0.0])),
                border_width: Some(3.0),
                border_style: Some(Some("S".to_string())),
                opacity: Some(0.75),
                align: Some(2),
            },
        )
        .unwrap();
        let dict = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            dict.get(b"C").unwrap().as_array().unwrap()[0]
                .as_float()
                .unwrap(),
            0.0
        );
        assert_eq!(
            dict.get(b"C").unwrap().as_array().unwrap()[1]
                .as_float()
                .unwrap(),
            1.0
        );
        assert_eq!(dict.get(b"CA").unwrap().as_float().unwrap(), 0.75);
        assert_eq!(dict.get(b"Q").unwrap().as_i64().unwrap(), 2);
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 3.0);
        assert_eq!(bs.get(b"S").unwrap().as_name().unwrap(), b"S");
        let mk = dict.get(b"MK").unwrap().as_dict().unwrap();
        assert_eq!(
            mk.get(b"BC").unwrap().as_array().unwrap()[0]
                .as_float()
                .unwrap(),
            1.0
        );
        let (_, content) = appearance_stream(&document, created.annotation);
        let content = String::from_utf8_lossy(&content).into_owned();
        assert!(content.contains("(Changed)"), "{content}");
        assert!(content.contains("0 1 0 rg"), "{content}");
        assert!(content.contains("1 0 0 RG 3.00 w"), "{content}");
        assert!(!content.contains("[3] 0 d"), "{content}");
        assert!(content.contains("0 0 1 rg"), "{content}");
        assert!(content.contains("14.00 Tf"), "{content}");
    }

    #[test]
    fn freetext_style_reader_uses_border_fallback_and_da_colour() {
        let (doc, ids) = document_with_annotations(&[dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"FreeText".to_vec().into()),
            "Rect" => vec![72.into(), 600.into(), 300.into(), 660.into()],
            "Contents" => Object::String(b"Hello".to_vec().into(), StringFormat::Literal),
            "DA" => Object::String(b"/Helv 10 Tf 0.5 0.25 0.75 rg".to_vec().into(), StringFormat::Literal),
            "Border" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(2),
                Object::Array(vec![Object::Integer(3), Object::Integer(1)]),
            ],
            "Q" => Object::Integer(1),
            "CA" => Object::Real(0.4),
            "C" => vec![1.into(), 1.into(), 0.into()],
        }]);
        let dict = doc.get_dictionary(ids[0]).unwrap();
        let spec = free_text_spec_for_text(&doc, dict, 1, "test", "Hello").unwrap();
        assert_eq!(spec.text_color, [0.5, 0.25, 0.75]);
        assert_eq!(spec.font_size, 10.0);
        assert_eq!(spec.background, Some([1.0, 1.0, 0.0]));
        assert_eq!(spec.border, Some([0.5, 0.25, 0.75]));
        assert_eq!(spec.border_width, 2.0);
        assert_eq!(spec.border_style.as_deref(), Some("D"));
        assert_eq!(spec.opacity, 0.4);
        assert_eq!(spec.align, 1);
    }
}

#[cfg(test)]
mod widget_tests {
    const TEST_CJK_FONT: &[u8] = include_bytes!("../tests/assets/fonts/droid-fallback-subset.ttf");
    use super::*;

    fn literal(text: &str) -> Object {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    }

    fn base_document(acro_da: &str) -> (Document, ObjectId, ObjectId, ObjectId) {
        let mut doc = Document::new();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let mut fonts = Dictionary::default();
        fonts.set("Helv", Object::Reference(font_id));
        let dr = dictionary! { "Font" => Object::Dictionary(fonts) };
        let acroform_id = doc.add_object(dictionary! {
            "DA" => literal(acro_da),
            "DR" => Object::Dictionary(dr),
            "Fields" => Vec::<Object>::new(),
        });
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let field_id = doc.new_object_id();
        let widget_id = doc.new_object_id();
        doc.objects.insert(
            field_id,
            Object::Dictionary(dictionary! {
                "FT" => "Tx",
                "T" => literal("Field"),
                "Kids" => vec![Object::Reference(widget_id)],
            }),
        );
        doc.objects.insert(
            widget_id,
            Object::Dictionary(dictionary! {
                "Type" => "Annot",
                "Subtype" => "Widget",
                "Rect" => vec![72.0.into(), 400.0.into(), 300.0.into(), 440.0.into()],
                "Parent" => Object::Reference(field_id),
                "P" => Object::Reference(page_id),
            }),
        );
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "MediaBox" => vec![0.0.into(), 0.0.into(), 612.0.into(), 792.0.into()],
                "Annots" => vec![Object::Reference(widget_id)],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id, field_id, widget_id)
    }

    fn set(doc: &mut Document, id: ObjectId, key: &str, value: Object) {
        doc.get_dictionary_mut(id).unwrap().set(key, value);
    }

    fn text_of(doc: &Document, id: ObjectId, key: &[u8]) -> Option<String> {
        doc.get_dictionary(id)
            .ok()?
            .get_deref(key, doc)
            .ok()?
            .as_str()
            .ok()
            .map(decode_pdf_string)
    }

    fn appearance_content(doc: &Document, widget: ObjectId) -> String {
        let dict = doc.get_dictionary(widget).expect("widget");
        let ap = dict.get(b"AP").expect("AP").as_dict().expect("AP dict");
        let Object::Reference(id) = ap.get(b"N").expect("N") else {
            panic!("N is a reference");
        };
        let Object::Stream(stream) = doc.get_object(*id).expect("stream") else {
            panic!("N is a stream");
        };
        String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned()
    }

    #[test]
    fn inherits_value_and_da_through_parent() {
        let (mut doc, page, field, widget) = base_document("/Helv 12 Tf 0 g");
        set(&mut doc, field, "DA", literal("/Helv 12 Tf 0 g"));
        set(&mut doc, field, "V", literal("test"));

        let widgets = page_widgets(&doc, 1, page);
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0].widget, widget.into());
        assert_eq!(widgets[0].field, Some(field.into()));
        assert_eq!(widgets[0].field_type.as_deref(), Some("Tx"));
        assert_eq!(widgets[0].value, FieldValueKind::Text("test".to_string()));

        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: widget.into(),
                text: "essai".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);
        assert_eq!(text_of(&doc, field, b"V").as_deref(), Some("essai"));
        let content = appearance_content(&doc, widget);
        assert!(content.contains("(essai) Tj"), "{content}");
    }

    #[test]
    fn widget_da_overrides_the_acroform_da() {
        let (mut doc, _, _, widget) = base_document("/Missing 9 Tf 0 g");
        set(&mut doc, widget, "FT", Object::Name(b"Tx".to_vec().into()));
        set(&mut doc, widget, "DA", literal("/Helv 20 Tf 0 g"));
        set(&mut doc, widget, "V", literal("test"));

        preflight_text_widget(&mut doc, widget, "essai", &FontSearch::default(), None)
            .expect("the widget /DA face covers the target");
        update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: widget.into(),
                text: "essai".to_string(),
            }],
        )
        .unwrap();
        let content = appearance_content(&doc, widget);
        assert!(content.contains("/Helv 20 Tf"), "{content}");
        assert!(content.contains("(essai) Tj"), "{content}");
    }

    #[test]
    fn font_coverage_skip_leaves_the_value_untouched() {
        let (mut doc, _, _, widget) = base_document("/Helv 12 Tf 0 g");
        set(&mut doc, widget, "FT", Object::Name(b"Tx".to_vec().into()));
        set(&mut doc, widget, "V", literal("test"));

        let problem = preflight_text_widget(&mut doc, widget, "测试", &FontSearch::default(), None)
            .unwrap_err();
        assert_eq!(problem.reason, "font_coverage");
        assert_eq!(problem.missing_glyphs, vec!['测', '试']);
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("test"));

        let before = doc.objects.len();
        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: widget.into(),
                text: "测试".to_string(),
            }],
        )
        .unwrap();
        assert!(applied.is_empty());
        assert_eq!(doc.objects.len(), before, "a skip adds no objects");
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("test"));
        assert!(doc.get_dictionary(widget).unwrap().get(b"AP").is_err());
    }

    #[test]
    fn cjk_text_widget_uses_the_supplied_face() {
        let (mut doc, _, _, widget) = base_document("/Helv 12 Tf 0 g");
        set(&mut doc, widget, "FT", Object::Name(b"Tx".to_vec().into()));
        set(&mut doc, widget, "V", literal("test"));

        preflight_text_widget(
            &mut doc,
            widget,
            "日本",
            &FontSearch::default(),
            Some(TEST_CJK_FONT),
        )
        .expect("the supplied face covers the target");
        let applied = update_annotation_texts_with_search_and_font(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: widget.into(),
                text: "日本".to_string(),
            }],
            &FontSearch::default(),
            Some(TEST_CJK_FONT),
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("日本"));
        let content = appearance_content(&doc, widget);
        assert!(content.contains("/FAnn"), "{content}");
        assert!(content.contains("Tj"), "{content}");
        assert!(!content.contains("(日本)"), "the value must be GID-encoded");
    }

    #[test]
    fn read_only_hidden_and_non_text_widgets_are_skipped() {
        let (mut doc, _, field, widget) = base_document("/Helv 12 Tf 0 g");
        set(&mut doc, field, "V", literal("test"));
        set(&mut doc, field, "Ff", Object::Integer(1));
        let problem =
            preflight_text_widget(&mut doc, widget, "essai", &FontSearch::default(), None)
                .unwrap_err();
        assert_eq!(problem.reason, "read_only");

        set(&mut doc, field, "Ff", Object::Integer(0));
        set(&mut doc, widget, "F", Object::Integer(2));
        let problem =
            preflight_text_widget(&mut doc, widget, "essai", &FontSearch::default(), None)
                .unwrap_err();
        assert_eq!(problem.reason, "hidden");

        set(&mut doc, widget, "F", Object::Integer(4));
        set(&mut doc, field, "FT", Object::Name(b"Btn".to_vec().into()));
        let problem =
            preflight_text_widget(&mut doc, widget, "essai", &FontSearch::default(), None)
                .unwrap_err();
        assert_eq!(problem.reason, "not_text_field");
        assert_eq!(problem.detail.as_deref(), Some("Btn"));
    }

    #[test]
    fn a_document_without_widget_edits_is_unchanged() {
        let (mut doc, _, field, widget) = base_document("/Helv 12 Tf 0 g");
        let before = doc.objects.len();

        update_annotation_texts(&mut doc, &[]).unwrap();
        assert_eq!(doc.objects.len(), before, "no edits add no objects");
        assert!(doc.get_dictionary(field).unwrap().get(b"V").is_err());
        assert!(doc.get_dictionary(widget).unwrap().get(b"AP").is_err());
    }

    fn choice_value(value: &str, display: Option<&str>) -> ChoiceValue {
        ChoiceValue {
            value: value.to_string(),
            display: display.map(str::to_string),
        }
    }

    fn integer_array(values: &[i64]) -> Object {
        Object::Array(values.iter().map(|value| Object::Integer(*value)).collect())
    }

    fn array_ints(doc: &Document, id: ObjectId, key: &[u8]) -> Option<Vec<i64>> {
        doc.get_dictionary(id)
            .ok()?
            .get_deref(key, doc)
            .ok()?
            .as_array()
            .ok()
            .map(|array| array.iter().filter_map(|item| item.as_i64().ok()).collect())
    }

    fn array_texts(doc: &Document, id: ObjectId, key: &[u8]) -> Option<Vec<String>> {
        doc.get_dictionary(id)
            .ok()?
            .get_deref(key, doc)
            .ok()?
            .as_array()
            .ok()
            .map(|array| {
                array
                    .iter()
                    .filter_map(|item| item.as_str().ok().map(decode_pdf_string))
                    .collect()
            })
    }

    fn name_of(doc: &Document, id: ObjectId, key: &[u8]) -> Option<String> {
        doc.get_dictionary(id)
            .ok()?
            .get_deref(key, doc)
            .ok()?
            .as_name()
            .ok()
            .map(|name| String::from_utf8_lossy(name).into_owned())
    }

    fn choice_document(
        opt: Object,
        value: Object,
        index: Object,
        flags: i64,
    ) -> (Document, ObjectId, ObjectId) {
        let (mut doc, _, field, widget) = base_document("/Helv 12 Tf 0 g");
        set(&mut doc, field, "FT", Object::Name(b"Ch".to_vec().into()));
        set(&mut doc, field, "Ff", Object::Integer(flags));
        set(&mut doc, widget, "Opt", opt);
        set(&mut doc, widget, "V", value);
        set(&mut doc, widget, "I", index);
        (doc, field, widget)
    }

    fn button_document(flags: i64, states: &[&str]) -> (Document, ObjectId, ObjectId) {
        let (mut doc, _, field, widget) = base_document("/ZaDb 0 Tf 0 g");
        set(&mut doc, field, "FT", Object::Name(b"Btn".to_vec().into()));
        set(&mut doc, field, "Ff", Object::Integer(flags));
        let mut normal = Dictionary::default();
        for state in states {
            let id = doc.add_object(Stream::new(Dictionary::default(), Vec::new()));
            normal.set(state.as_bytes().to_vec(), Object::Reference(id));
        }
        set(
            &mut doc,
            widget,
            "AP",
            Object::Dictionary(dictionary! { "N" => Object::Dictionary(normal) }),
        );
        set(&mut doc, widget, "AS", Object::Name(b"Off".to_vec().into()));
        (doc, field, widget)
    }

    #[test]
    fn choice_option_string_is_written_with_its_index_and_appearance() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("alpha"), literal("beta")]),
            literal("beta"),
            integer_array(&[1]),
            131072,
        );
        let selections = choice_selections(&doc, widget);
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].index, 1);
        assert_eq!(selections[0].display, "beta");

        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("gamma", None)],
                options: Vec::new(),
            },
        };
        let applied = update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("gamma"));
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![1]));
        let content = appearance_content(&doc, widget);
        assert!(content.contains("(gamma) Tj"), "{content}");
    }

    #[test]
    fn choice_option_pair_uses_the_display_text() {
        let pair =
            |export: &str, display: &str| Object::Array(vec![literal(export), literal(display)]);
        let (doc, _, widget) = choice_document(
            Object::Array(vec![pair("e1", "Alpha"), pair("e2", "Beta")]),
            literal("e2"),
            integer_array(&[1]),
            0,
        );
        let selections = choice_selections(&doc, widget);
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].export, "e2");
        assert_eq!(selections[0].display, "Beta");
    }

    #[test]
    fn multi_select_keeps_an_array_and_the_index_list() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("a"), literal("b"), literal("c")]),
            Object::Array(vec![literal("a"), literal("c")]),
            integer_array(&[0, 2]),
            2097152,
        );
        let selections = choice_selections(&doc, widget);
        assert_eq!(
            selections
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("A", None), choice_value("C", None)],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            array_texts(&doc, widget, b"V"),
            Some(vec!["A".to_string(), "C".to_string()])
        );
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![0, 2]));
    }

    #[test]
    fn list_box_appearance_highlights_the_selected_row() {
        let (mut doc, _, widget) = choice_document(
            Object::Array(vec![literal("one"), literal("two"), literal("three")]),
            literal("two"),
            integer_array(&[1]),
            0,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("deux", None)],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        let content = appearance_content(&doc, widget);
        // The dark blue selection bar and the option rows come from the same
        // /Ch layout the renderer uses.
        assert!(content.contains("0.2 0.443"), "{content}");
        assert!(content.contains("(one) Tj"), "{content}");
    }

    #[test]
    fn selection_falls_back_to_value_when_index_is_missing() {
        let (doc, _, widget) = choice_document(
            Object::Array(vec![literal("one"), literal("two")]),
            literal("two"),
            Object::Array(Vec::new()),
            0,
        );
        let selections = choice_selections(&doc, widget);
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].index, 1);
        assert_eq!(selections[0].display, "two");
    }

    #[test]
    fn check_box_state_writes_value_and_as_without_touching_ap() {
        let (mut doc, field, widget) = button_document(0, &["Yes"]);
        let before = doc
            .get_dictionary(widget)
            .unwrap()
            .get(b"AP")
            .unwrap()
            .clone();
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::ButtonState("Yes".to_string()),
        };
        let applied = update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(applied.len(), 1);
        assert!(!applied[0].appearance_regenerated);
        assert_eq!(name_of(&doc, field, b"V").as_deref(), Some("Yes"));
        assert_eq!(name_of(&doc, widget, b"AS").as_deref(), Some("Yes"));
        assert_eq!(
            doc.get_dictionary(widget).unwrap().get(b"AP").unwrap(),
            &before
        );
    }

    #[test]
    fn off_state_clears_the_selection() {
        let (mut doc, field, widget) = button_document(0, &["Yes"]);
        set(&mut doc, widget, "AS", Object::Name(b"Yes".to_vec().into()));
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::ButtonState("Off".to_string()),
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(name_of(&doc, field, b"V").as_deref(), Some("Off"));
        assert_eq!(name_of(&doc, widget, b"AS").as_deref(), Some("Off"));
    }

    #[test]
    fn push_button_and_unknown_state_are_skipped() {
        let (mut doc, _, widget) = button_document(65536, &["Yes"]);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::ButtonState("Yes".to_string()),
        };
        let problem = preflight_widget_value(&mut doc, &edit, &FontSearch::default()).unwrap_err();
        assert_eq!(problem.reason, "push_button");

        let (mut doc, _, widget) = button_document(0, &["Yes"]);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::ButtonState("Nope".to_string()),
        };
        let problem = preflight_widget_value(&mut doc, &edit, &FontSearch::default()).unwrap_err();
        assert_eq!(problem.reason, "unmatched_state");
        assert_eq!(problem.detail.as_deref(), Some("Nope"));
    }

    fn opt_array(doc: &Document, id: ObjectId) -> Vec<Object> {
        doc.get_dictionary(id)
            .unwrap()
            .get(b"Opt")
            .unwrap()
            .as_array()
            .unwrap()
            .to_vec()
    }

    /// Every /Opt entry as (export, display), resolving references.
    fn opt_pairs(doc: &Document, id: ObjectId) -> Vec<(String, String)> {
        opt_array(doc, id)
            .iter()
            .filter_map(|item| {
                let (_, item) = doc.dereference(item).ok()?;
                match item {
                    Object::String(bytes, _) => {
                        let text = decode_pdf_string(bytes);
                        Some((text.clone(), text))
                    }
                    Object::Array(values) => {
                        let get = |index: usize| {
                            values
                                .get(index)
                                .and_then(|value| doc.dereference(value).ok())
                                .and_then(|(_, value)| value.as_str().ok())
                                .map(decode_pdf_string)
                        };
                        let export = get(0)?;
                        Some((export.clone(), get(1).unwrap_or(export)))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    #[test]
    fn translated_display_rewrites_a_string_opt_entry() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("alpha"), literal("beta")]),
            literal("beta"),
            integer_array(&[1]),
            131072,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("Gamma", Some("Gamma"))],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("Gamma"));
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![1]));
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("alpha".to_string(), "alpha".to_string()),
                ("beta".to_string(), "Gamma".to_string())
            ],
            "the source text stays as export; only the label changes"
        );
        let content = appearance_content(&doc, widget);
        assert!(content.contains("(Gamma) Tj"), "{content}");
    }

    #[test]
    fn translated_display_keeps_a_pair_export_and_other_entries() {
        let pair =
            |export: &str, display: &str| Object::Array(vec![literal(export), literal(display)]);
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![pair("e1", "Alpha"), pair("e2", "Beta")]),
            literal("e2"),
            integer_array(&[1]),
            0,
        );
        let before = opt_array(&doc, widget);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("Beta2", Some("Beta2"))],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("Beta2"));
        let after = opt_array(&doc, widget);
        assert_eq!(after[0], before[0], "an unselected option keeps its pair");
        let translated = after[1].as_array().unwrap();
        assert_eq!(
            translated[0],
            literal("e2"),
            "the export value is preserved"
        );
        assert_eq!(translated[1], literal("Beta2"));
        let content = appearance_content(&doc, widget);
        // A list box paints every row from /Opt, so the new label is the row
        // text while the export stays in the dictionary.
        assert!(content.contains("(Beta2) Tj"), "{content}");
        assert!(!content.contains("(Beta) Tj"), "{content}");
    }

    #[test]
    fn multi_select_translates_every_matched_display() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("a"), literal("b"), literal("c")]),
            Object::Array(vec![literal("a"), literal("c")]),
            integer_array(&[0, 2]),
            2097152,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("A", Some("A")), choice_value("C", Some("C"))],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("a".to_string(), "A".to_string()),
                ("b".to_string(), "b".to_string()),
                ("c".to_string(), "C".to_string())
            ]
        );
        assert_eq!(
            array_texts(&doc, widget, b"V"),
            Some(vec!["A".to_string(), "C".to_string()])
        );
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![0, 2]));
        let content = appearance_content(&doc, widget);
        // The fixture box is two rows tall, so only the first two labels are
        // painted; /Opt above proves both translations were applied.
        assert!(content.contains("(A) Tj"), "{content}");
        assert!(content.contains("(b) Tj"), "{content}");
    }

    #[test]
    fn unmatched_option_in_a_multi_select_keeps_its_label() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("a"), literal("b"), literal("c")]),
            Object::Array(vec![literal("a"), literal("b")]),
            integer_array(&[0, 1]),
            2097152,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("AA", Some("AA")), choice_value("b", None)],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("a".to_string(), "AA".to_string()),
                ("b".to_string(), "b".to_string()),
                ("c".to_string(), "c".to_string())
            ]
        );
        assert_eq!(
            array_texts(&doc, widget, b"V"),
            Some(vec!["AA".to_string(), "b".to_string()])
        );
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![0, 1]));
    }

    #[test]
    fn unmatched_option_leaves_opt_untouched() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("one"), literal("two")]),
            literal("two"),
            integer_array(&[1]),
            0,
        );
        let before = opt_array(&doc, widget);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("deux", None)],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            opt_array(&doc, widget),
            before,
            "/Opt keeps the source label"
        );
        let content = appearance_content(&doc, widget);
        assert!(content.contains("(two) Tj"), "{content}");
    }

    #[test]
    fn list_box_rows_show_the_translated_display() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("one"), literal("two"), literal("three")]),
            literal("two"),
            integer_array(&[1]),
            0,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("deux", Some("deux"))],
                options: Vec::new(),
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        let content = appearance_content(&doc, widget);
        assert!(content.contains("0.2 0.443"), "{content}");
        assert!(content.contains("(deux) Tj"), "{content}");
        assert!(!content.contains("(two) Tj"), "{content}");
    }

    #[test]
    fn no_widget_value_edits_add_no_objects() {
        let (mut doc, _, widget) = choice_document(
            Object::Array(vec![literal("alpha")]),
            literal("alpha"),
            integer_array(&[0]),
            131072,
        );
        let before = doc.objects.len();
        update_widget_values(&mut doc, &[], &FontSearch::default()).unwrap();
        assert_eq!(doc.objects.len(), before, "no edits add no objects");
        assert!(doc.get_dictionary(widget).unwrap().get(b"AP").is_err());
    }

    #[test]
    fn choice_options_reads_every_entry_with_its_index() {
        let pair =
            |export: &str, display: &str| Object::Array(vec![literal(export), literal(display)]);
        let (doc, _, widget) = choice_document(
            Object::Array(vec![literal("one"), pair("e2", "Two"), literal("three")]),
            literal("one"),
            integer_array(&[0]),
            0,
        );
        let options = choice_options(&doc, widget);
        assert_eq!(
            options
                .iter()
                .map(|option| (
                    option.index,
                    option.export.as_str(),
                    option.display.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![(0, "one", "one"), (1, "e2", "Two"), (2, "three", "three")]
        );
    }

    #[test]
    fn unselected_option_translation_rewrites_opt_but_keeps_v() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("one"), literal("two"), literal("three")]),
            literal("two"),
            integer_array(&[1]),
            0,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("two", None)],
                options: vec![
                    ChoiceOption {
                        index: 0,
                        display: "ONE".to_string(),
                    },
                    ChoiceOption {
                        index: 2,
                        display: "THREE".to_string(),
                    },
                ],
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("two"));
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![1]));
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("one".to_string(), "ONE".to_string()),
                ("two".to_string(), "two".to_string()),
                ("three".to_string(), "THREE".to_string())
            ],
            "only the addressed rows change; the selected row keeps its label"
        );
        let content = appearance_content(&doc, widget);
        assert!(content.contains("(ONE) Tj"), "{content}");
        assert!(content.contains("(two) Tj"), "{content}");
    }

    #[test]
    fn option_translation_keeps_a_pair_export() {
        let pair =
            |export: &str, display: &str| Object::Array(vec![literal(export), literal(display)]);
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![pair("e1", "Alpha"), pair("e2", "Beta")]),
            literal("e2"),
            integer_array(&[1]),
            0,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("e2", None)],
                options: vec![ChoiceOption {
                    index: 0,
                    display: "Premier".to_string(),
                }],
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(text_of(&doc, widget, b"V").as_deref(), Some("e2"));
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("e1".to_string(), "Premier".to_string()),
                ("e2".to_string(), "Beta".to_string())
            ]
        );
    }

    #[test]
    fn selected_and_unselected_options_rebuild_one_opt_array() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("a"), literal("b"), literal("c")]),
            Object::Array(vec![literal("a"), literal("c")]),
            integer_array(&[0, 2]),
            2097152,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("A", Some("A")), choice_value("C", Some("C"))],
                options: vec![
                    ChoiceOption {
                        index: 0,
                        display: "A".to_string(),
                    },
                    ChoiceOption {
                        index: 1,
                        display: "B".to_string(),
                    },
                    ChoiceOption {
                        index: 2,
                        display: "C".to_string(),
                    },
                ],
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("a".to_string(), "A".to_string()),
                ("b".to_string(), "B".to_string()),
                ("c".to_string(), "C".to_string())
            ]
        );
        assert_eq!(
            array_texts(&doc, widget, b"V"),
            Some(vec!["A".to_string(), "C".to_string()])
        );
        assert_eq!(array_ints(&doc, widget, b"I"), Some(vec![0, 2]));
    }

    #[test]
    fn option_index_outside_opt_is_ignored() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("one")]),
            literal("one"),
            integer_array(&[0]),
            0,
        );
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("one", None)],
                options: vec![ChoiceOption {
                    index: 9,
                    display: "NOPE".to_string(),
                }],
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![("one".to_string(), "one".to_string())]
        );
    }

    #[test]
    fn a_shared_opt_is_shadowed_without_mutating_the_shared_object() {
        let (mut doc, _field, widget) = choice_document(
            Object::Array(vec![literal("alpha")]),
            literal("alpha"),
            integer_array(&[0]),
            0,
        );
        let shared = doc.add_object(Object::Array(vec![literal("alpha"), literal("beta")]));
        set(&mut doc, widget, "Opt", Object::Reference(shared));
        let before = doc.get_object(shared).unwrap().clone();
        let edit = WidgetValueEdit {
            page: 1,
            widget: widget.into(),
            target: WidgetValueTarget::Choice {
                values: vec![choice_value("alpha", None)],
                options: vec![ChoiceOption {
                    index: 1,
                    display: "BETA".to_string(),
                }],
            },
        };
        update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(
            doc.get_object(shared).unwrap(),
            &before,
            "the shared object keeps its original labels"
        );
        let shadow = doc.get_dictionary(widget).unwrap().get(b"Opt").unwrap();
        assert!(
            matches!(shadow, Object::Array(_)),
            "the field gets its own array"
        );
        assert_eq!(
            opt_pairs(&doc, widget),
            vec![
                ("alpha".to_string(), "alpha".to_string()),
                ("beta".to_string(), "BETA".to_string())
            ]
        );
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;

    fn literal(text: &str) -> Object {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    }

    fn page_document(annots: Vec<Object>, resources: Option<Dictionary>) -> (Document, ObjectId) {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Annots" => Object::Array(annots),
        };
        if let Some(resources) = resources {
            page.set("Resources", Object::Dictionary(resources));
        }
        doc.objects.insert(page_id, Object::Dictionary(page));
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    fn helvetica_resources(doc: &mut Document) -> Dictionary {
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let mut fonts = Dictionary::default();
        fonts.set("Helv", Object::Reference(font_id));
        dictionary! { "Font" => Object::Dictionary(fonts) }
    }

    fn page_annots(doc: &Document, page: ObjectId) -> Vec<Object> {
        doc.get_dictionary(page)
            .unwrap()
            .get(b"Annots")
            .unwrap()
            .as_array()
            .unwrap()
            .to_vec()
    }

    fn inline_dict(doc: &Document, page: ObjectId, index: usize) -> Dictionary {
        page_annots(doc, page)[index].as_dict().unwrap().clone()
    }

    fn ap_content(doc: &Document, dict: &Dictionary) -> String {
        let ap = dict.get_deref(b"AP", doc).unwrap().as_dict().unwrap();
        let Object::Reference(stream_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N is a reference");
        };
        let Object::Stream(stream) = doc.get_object(*stream_id).unwrap() else {
            panic!("AP /N is a stream");
        };
        String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned()
    }

    fn contents_of(dict: &Dictionary, doc: &Document) -> Option<String> {
        dict.get_deref(b"Contents", doc)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
    }

    #[test]
    fn inline_freetext_regenerates_the_appearance_in_place() {
        let indirect_id: ObjectId = (99, 0);
        let free_text = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![72.into(), 600.into(), 300.into(), 660.into()],
            "Contents" => literal("Hello"),
            "DA" => literal("/Helv 9 Tf"),
            "C" => vec![1.into(), 1.into(), 0.into()],
            "Q" => Object::Integer(1),
        };
        let indirect = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 10.into(), 20.into(), 20.into()],
            "Contents" => literal("keep me"),
        };
        let (mut doc, page) = page_document(
            vec![
                Object::Dictionary(free_text),
                Object::Reference(indirect_id),
            ],
            None,
        );
        // The second entry is an indirect annotation; register it so the
        // reference resolves and stays untouched.
        doc.objects
            .insert(indirect_id, Object::Dictionary(indirect.clone()));

        let page_before = doc.get_dictionary(page).unwrap().clone();
        let found = page_annotations(&doc, 1, page);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].object, AnnotationTarget::Inline { page, index: 0 });
        assert_eq!(found[0].object.label(), "annots[0]");
        assert!(matches!(found[1].object, AnnotationTarget::Indirect(_)));

        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: found[0].object,
                text: "Bonjour".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);

        let annots = page_annots(&doc, page);
        assert_eq!(annots.len(), 2, "the /Annots array keeps its length");
        assert!(matches!(annots[0], Object::Dictionary(_)), "still inline");
        assert_eq!(annots[1], Object::Reference(indirect_id));
        assert_eq!(
            doc.get_object(indirect_id).unwrap(),
            &Object::Dictionary(indirect),
            "the indirect entry is untouched"
        );

        let dict = inline_dict(&doc, page, 0);
        assert_eq!(contents_of(&dict, &doc).as_deref(), Some("Bonjour"));
        let content = ap_content(&doc, &dict);
        assert!(content.contains("(Bonjour)"), "{content}");
        assert!(content.contains("/Helv 9.00 Tf"), "{content}");

        let page_after = doc.get_dictionary(page).unwrap();
        assert_eq!(
            page_after.get(b"MediaBox").unwrap(),
            page_before.get(b"MediaBox").unwrap()
        );
        assert_eq!(
            page_after.get(b"Type").unwrap(),
            page_before.get(b"Type").unwrap()
        );
    }

    #[test]
    fn inline_text_only_rewrites_contents_and_mirrors_rc() {
        let text = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 20.into(), 30.into(), 40.into()],
            "Contents" => literal("note"),
            "RC" => literal("note"),
        };
        let (mut doc, page) = page_document(vec![Object::Dictionary(text)], None);
        let found = page_annotations(&doc, 1, page);
        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: found[0].object,
                text: "remarque".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(!applied[0].appearance_regenerated);
        let dict = inline_dict(&doc, page, 0);
        assert_eq!(contents_of(&dict, &doc).as_deref(), Some("remarque"));
        assert_eq!(
            dict.get_deref(b"RC", &doc)
                .ok()
                .and_then(|value| value.as_str().ok())
                .map(decode_pdf_string)
                .as_deref(),
            Some("remarque")
        );
        assert!(dict.get(b"AP").is_err(), "a Text annot gets no appearance");
        assert_eq!(page_annots(&doc, page).len(), 1);
    }

    #[test]
    fn inline_text_widget_writes_v_and_rebuilds_the_appearance() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let resources = helvetica_resources(&mut doc);
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => literal("Name"),
            "Rect" => vec![72.into(), 400.into(), 300.into(), 440.into()],
            "DA" => literal("/Helv 12 Tf 0 g"),
            "V" => literal("old"),
        };
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Resources" => Object::Dictionary(resources),
                "Annots" => vec![Object::Dictionary(widget)],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);

        let widgets = page_widgets(&doc, 1, page_id);
        assert_eq!(widgets.len(), 1);
        assert_eq!(
            widgets[0].widget,
            AnnotationTarget::Inline {
                page: page_id,
                index: 0
            }
        );
        assert_eq!(widgets[0].field_type.as_deref(), Some("Tx"));

        let applied = update_annotation_texts(
            &mut doc,
            &[AnnotationTextEdit {
                page: 1,
                annotation: widgets[0].widget,
                text: "Alice".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);
        let dict = inline_dict(&doc, page_id, 0);
        assert_eq!(
            contents_of_field(&dict, &doc, b"V").as_deref(),
            Some("Alice")
        );
        let content = ap_content(&doc, &dict);
        assert!(content.contains("(Alice) Tj"), "{content}");
        assert!(matches!(
            page_annots(&doc, page_id)[0],
            Object::Dictionary(_)
        ));
    }

    fn contents_of_field(dict: &Dictionary, doc: &Document, key: &[u8]) -> Option<String> {
        dict.get_deref(key, doc)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
    }

    #[test]
    fn inline_choice_writes_value_index_and_appearance() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let resources = helvetica_resources(&mut doc);
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Ch",
            "T" => literal("Choice"),
            "Ff" => Object::Integer(131072),
            "Rect" => vec![72.into(), 300.into(), 300.into(), 340.into()],
            "DA" => literal("/Helv 12 Tf 0 g"),
            "Opt" => vec![literal("alpha"), literal("beta")],
            "I" => vec![Object::Integer(1)],
            "V" => literal("beta"),
        };
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Resources" => Object::Dictionary(resources),
                "Annots" => vec![Object::Dictionary(widget)],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);

        let widgets = page_widgets(&doc, 1, page_id);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widgets[0].widget,
            target: WidgetValueTarget::Choice {
                values: vec![ChoiceValue {
                    value: "gamma".to_string(),
                    display: None,
                }],
                options: Vec::new(),
            },
        };
        let applied = update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(applied.len(), 1);
        assert!(applied[0].appearance_regenerated);
        let dict = inline_dict(&doc, page_id, 0);
        assert_eq!(
            contents_of_field(&dict, &doc, b"V").as_deref(),
            Some("gamma")
        );
        let indices = dict
            .get(b"I")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_i64().ok())
            .collect::<Vec<_>>();
        assert_eq!(indices, vec![1]);
        let content = ap_content(&doc, &dict);
        assert!(content.contains("(gamma) Tj"), "{content}");
        assert_eq!(page_annots(&doc, page_id).len(), 1);
    }

    #[test]
    fn inline_button_writes_value_and_as_without_touching_ap() {
        let ap = dictionary! {
            "N" => Object::Dictionary(dictionary! {
                "Yes" => Object::Null,
                "Off" => Object::Null,
            }),
        };
        let widget = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "T" => literal("Check"),
            "Rect" => vec![72.into(), 200.into(), 90.into(), 218.into()],
            "V" => Object::Name(b"Off".to_vec().into()),
            "AS" => Object::Name(b"Off".to_vec().into()),
            "AP" => Object::Dictionary(ap.clone()),
        };
        let (mut doc, page) = page_document(vec![Object::Dictionary(widget)], None);
        let widgets = page_widgets(&doc, 1, page);
        let edit = WidgetValueEdit {
            page: 1,
            widget: widgets[0].widget,
            target: WidgetValueTarget::ButtonState("Yes".to_string()),
        };
        let applied = update_widget_values(&mut doc, &[edit], &FontSearch::default()).unwrap();
        assert_eq!(applied.len(), 1);
        assert!(!applied[0].appearance_regenerated);
        let dict = inline_dict(&doc, page, 0);
        assert_eq!(
            dict.get(b"V").unwrap().as_name().unwrap(),
            b"Yes".as_slice()
        );
        assert_eq!(
            dict.get(b"AS").unwrap().as_name().unwrap(),
            b"Yes".as_slice()
        );
        assert_eq!(
            dict.get(b"AP").unwrap().as_dict().unwrap(),
            &ap,
            "/AP is not rebuilt for a button"
        );
    }

    #[test]
    fn mixed_array_edits_both_kinds_in_place() {
        let indirect_id: ObjectId = (120, 0);
        let free_text = dictionary! {
            "Type" => "Annot",
            "Subtype" => "FreeText",
            "Rect" => vec![72.into(), 600.into(), 300.into(), 660.into()],
            "Contents" => literal("first"),
            "DA" => literal("/Helv 9 Tf"),
        };
        let indirect = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 10.into(), 20.into(), 20.into()],
            "Contents" => literal("second"),
        };
        let (mut doc, page) = page_document(
            vec![
                Object::Reference(indirect_id),
                Object::Dictionary(free_text),
            ],
            None,
        );
        doc.objects
            .insert(indirect_id, Object::Dictionary(indirect));
        let found = page_annotations(&doc, 1, page);
        assert_eq!(found.len(), 2);
        let applied = update_annotation_texts(
            &mut doc,
            &[
                AnnotationTextEdit {
                    page: 1,
                    annotation: found[0].object,
                    text: "premier".to_string(),
                },
                AnnotationTextEdit {
                    page: 1,
                    annotation: found[1].object,
                    text: "deuxieme".to_string(),
                },
            ],
        )
        .unwrap();
        assert_eq!(applied.len(), 2);
        let annots = page_annots(&doc, page);
        assert_eq!(annots.len(), 2);
        assert_eq!(annots[0], Object::Reference(indirect_id));
        assert!(matches!(annots[1], Object::Dictionary(_)));
        let indirect_dict = doc.get_dictionary(indirect_id).unwrap().clone();
        assert_eq!(
            contents_of(&indirect_dict, &doc).as_deref(),
            Some("premier")
        );
        let inline = inline_dict(&doc, page, 1);
        assert_eq!(contents_of(&inline, &doc).as_deref(), Some("deuxieme"));
    }

    #[test]
    fn empty_inline_edits_are_a_no_op() {
        let text = dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![10.into(), 20.into(), 30.into(), 40.into()],
            "Contents" => literal("note"),
        };
        let (mut doc, page) = page_document(vec![Object::Dictionary(text)], None);
        let before = page_annots(&doc, page);
        let applied = update_annotation_texts(&mut doc, &[]).unwrap();
        assert!(applied.is_empty());
        assert_eq!(page_annots(&doc, page), before);
    }
}

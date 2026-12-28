//! Unified annotation model (A5).
//!
//! One representation for an annotation dictionary: parse it, edit only the
//! keys that changed, and serialise it back.  New subtypes are built through
//! the same model instead of a constructor per subtype.
//!
//! Conventions follow ISO 32000-1 §12.5.4 (text markup), §12.5.5 (shapes and
//! FreeText) and pdfium's annotation defaults: a shape/markup annotation has
//! `/BS /W` 1 unless set (`fpdfsdk/cpdfsdk_annot.cpp`) and markup red
//! `/C [1 0 0]` (`CPDF_Annot::GetColor` falls back to `0xFFFF0000`).

use torcular_content::metadata::decode_pdf_string;
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, Object};

use crate::annotation::{CreatedAnnotation, FreeTextAnnotation};

/// Everything that can go wrong while reading or editing an annotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotError {
    /// The object id is not an annotation dictionary.
    NotFound(ObjectId),
    /// The annotation has no `/Subtype` name.
    MissingSubtype(ObjectId),
    /// `/Rect` is missing or not four numbers.
    InvalidRect,
    /// A subtype-specific key is missing or malformed.
    InvalidGeometry(&'static str),
    /// The subtype has no appearance generator in this model.
    Unsupported(String),
    /// The /Annots walk could not resolve a page.
    Page(String),
}

impl std::fmt::Display for AnnotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(formatter, "annotation {} {} R not found", id.0, id.1),
            Self::MissingSubtype(id) => {
                write!(formatter, "annotation {} {} R has no /Subtype", id.0, id.1)
            }
            Self::InvalidRect => formatter.write_str("annotation /Rect is not four numbers"),
            Self::InvalidGeometry(what) => write!(formatter, "annotation geometry: {what}"),
            Self::Unsupported(subtype) => {
                write!(formatter, "unsupported annotation subtype {subtype}")
            }
            Self::Page(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for AnnotError {}

/// The annotation subtypes this model can parse and (re)build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotSubtype {
    Text,
    Link,
    Underline,
    StrikeOut,
    Squiggly,
    Square,
    Circle,
    Line,
    Polygon,
    PolyLine,
    Highlight,
    Ink,
    Caret,
    Stamp,
    FreeText,
}

impl AnnotSubtype {
    /// The `/Subtype` name without the leading slash.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Link => "Link",
            Self::Underline => "Underline",
            Self::StrikeOut => "StrikeOut",
            Self::Squiggly => "Squiggly",
            Self::Square => "Square",
            Self::Circle => "Circle",
            Self::Line => "Line",
            Self::Polygon => "Polygon",
            Self::PolyLine => "PolyLine",
            Self::Highlight => "Highlight",
            Self::Ink => "Ink",
            Self::Caret => "Caret",
            Self::Stamp => "Stamp",
            Self::FreeText => "FreeText",
        }
    }

    /// Parses a `/Subtype` name (with or without the leading slash).
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim_start_matches('/') {
            "Text" => Self::Text,
            "Link" => Self::Link,
            "Underline" => Self::Underline,
            "StrikeOut" => Self::StrikeOut,
            "Squiggly" => Self::Squiggly,
            "Square" => Self::Square,
            "Circle" => Self::Circle,
            "Line" => Self::Line,
            "Polygon" => Self::Polygon,
            "PolyLine" => Self::PolyLine,
            "Highlight" => Self::Highlight,
            "Ink" => Self::Ink,
            "Caret" => Self::Caret,
            "Stamp" => Self::Stamp,
            "FreeText" => Self::FreeText,
            _ => return None,
        })
    }

    /// True when the subtype carries `/QuadPoints`.
    pub fn is_markup(self) -> bool {
        matches!(
            self,
            Self::Highlight | Self::Underline | Self::StrikeOut | Self::Squiggly
        )
    }
}

impl std::str::FromStr for AnnotSubtype {
    type Err = ();

    /// Parse the `/Subtype` name (case-insensitive, with or without the
    /// leading slash).  Drives the host-facing APIs that take a name.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let name = name.trim_start_matches('/').to_ascii_lowercase();
        Ok(match name.as_str() {
            "text" => Self::Text,
            "underline" => Self::Underline,
            "strikeout" => Self::StrikeOut,
            "squiggly" => Self::Squiggly,
            "square" => Self::Square,
            "circle" => Self::Circle,
            "line" => Self::Line,
            "polygon" => Self::Polygon,
            "polyline" => Self::PolyLine,
            "highlight" => Self::Highlight,
            "ink" => Self::Ink,
            "caret" => Self::Caret,
            "stamp" => Self::Stamp,
            "freetext" => Self::FreeText,
            _ => return Err(()),
        })
    }
}
/// `/BS` border width and style (ISO 32000-1 Table 166).
#[derive(Clone, Debug, PartialEq)]
pub struct Border {
    /// `/BS /W` in points; pdfium's default is 1.
    pub width: f32,
    /// `/BS /S` (S, D, B, I, U) when present.
    pub style: Option<String>,
}

impl Default for Border {
    fn default() -> Self {
        Self {
            width: 1.0,
            style: None,
        }
    }
}

/// One parsed annotation.  Absent optional keys stay `None` so a serialise
/// writes back only what the caller changed.
#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    pub subtype: String,
    pub rect: [f32; 4],
    /// One quad per markup line, each as `[x0, y0, x1, y1]`.
    pub quad_points: Vec<[f32; 4]>,
    /// Raw `/QuadPoints` corner pairs in PDF user space.
    pub raw_quad_points: Vec<[f32; 2]>,
    pub flags: u32,
    pub colour: Option<[f32; 3]>,
    /// `/IC` interior/fill colour.
    pub fill_colour: Option<[f32; 3]>,
    pub opacity: Option<f32>,
    pub border: Border,
    pub contents: Option<String>,
    /// `/NM` unique name.
    pub name: Option<String>,
    pub author: Option<String>,
    /// `/Subj` subject.
    pub subject: Option<String>,
    /// `/Name` icon for Text/Stamp.
    pub icon: Option<String>,
    pub uri: Option<String>,
    /// `/AP /N` when it is a single form stream.
    pub appearance: Option<ObjectId>,
    /// `/InkList` strokes in page space, kept so appearance regeneration
    /// repaints an Ink annotation from its original geometry.
    pub strokes: Vec<Vec<[f32; 2]>>,
    /// `/L` line endpoints for Line annotations.
    pub line: Option<[f32; 4]>,
    /// `/Vertices` for Polygon/PolyLine annotations.
    pub vertices: Vec<[f32; 2]>,
    /// `/LE` line endings for Line/PolyLine annotations.
    pub line_endings: Option<[String; 2]>,
    /// `/DA` text colour when the annotation carries a default appearance.
    pub text_color: Option<[f32; 3]>,
    /// `/DA` font size when present.
    pub font_size: Option<f32>,
    /// `/Q` alignment for FreeText.
    pub align: Option<u8>,
    /// `/MK /BC` border colour when present.
    pub border_colour: Option<[f32; 3]>,
}

impl Default for Annotation {
    fn default() -> Self {
        Self {
            subtype: String::new(),
            rect: [0.0; 4],
            quad_points: Vec::new(),
            raw_quad_points: Vec::new(),
            flags: 0,
            colour: None,
            fill_colour: None,
            opacity: None,
            border: Border::default(),
            contents: None,
            name: None,
            author: None,
            subject: None,
            icon: None,
            uri: None,
            appearance: None,
            strokes: Vec::new(),
            line: None,
            vertices: Vec::new(),
            line_endings: None,
            text_color: None,
            font_size: None,
            align: None,
            border_colour: None,
        }
    }
}

/// The keys an edit may touch.  `None` leaves the existing key untouched.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnnotEdit {
    pub colour: Option<[f32; 3]>,
    /// Replacement `/IC` interior/fill colour.
    pub fill_colour: Option<[f32; 3]>,
    pub opacity: Option<f32>,
    pub border_width: Option<f32>,
    pub border_style: Option<String>,
    pub flags: Option<u32>,
    pub contents: Option<String>,
    /// Replacement `/T` author.
    pub author: Option<String>,
    /// Replacement `/NM` unique name.
    pub name: Option<String>,
    /// Replacement `/Subj` subject.
    pub subject: Option<String>,
    pub rect: Option<[f32; 4]>,
    /// Replacement `/InkList` strokes in PDF page space (Ink only).
    pub strokes: Option<Vec<Vec<[f32; 2]>>>,
    /// Replacement raw `/QuadPoints` corner pairs in PDF user space.
    pub quad_points: Option<Vec<[f32; 2]>>,
    /// Replacement `/L` line endpoints (Line only).
    pub line: Option<[f32; 4]>,
    /// Replacement `/Vertices` points (Polygon/PolyLine only).
    pub vertices: Option<Vec<[f32; 2]>>,
    /// Replacement `/LE` line endings.
    pub line_endings: Option<[String; 2]>,
    /// Replacement `/A /URI` link target.
    pub uri: Option<String>,
    /// Replacement `/Name` icon (Text/Stamp only).
    pub icon: Option<String>,
    /// Rebuild `/AP /N` from the (edited) model.
    pub regenerate_appearance: bool,
}

fn float_array(document: &Document, value: &Object) -> Vec<f32> {
    let Ok(array) = value.as_array() else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|item| {
            document
                .dereference(item)
                .ok()
                .and_then(|(_, item)| item.as_float().ok())
        })
        .collect()
}

fn rect_from_values(values: &[f32]) -> Option<[f32; 4]> {
    (values.len() >= 4).then(|| {
        [
            values[0].min(values[2]),
            values[1].min(values[3]),
            values[0].max(values[2]),
            values[1].max(values[3]),
        ]
    })
}

fn colour_from_values(values: &[f32]) -> Option<[f32; 3]> {
    let clamp = |value: f32| value.clamp(0.0, 1.0);
    match values.len() {
        1 => Some([clamp(values[0]); 3]),
        3 => Some([clamp(values[0]), clamp(values[1]), clamp(values[2])]),
        4 => {
            let (c, m, y, k) = (
                clamp(values[0]),
                clamp(values[1]),
                clamp(values[2]),
                clamp(values[3]),
            );
            Some([
                (1.0 - c) * (1.0 - k),
                (1.0 - m) * (1.0 - k),
                (1.0 - y) * (1.0 - k),
            ])
        }
        _ => None,
    }
}

fn colour_of(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<[f32; 3]> {
    let value = dict.get_deref(key, document).ok()?;
    colour_from_values(&float_array(document, value))
}

fn text_of(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get_deref(key, document)
        .ok()
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string)
        .filter(|text| !text.is_empty())
}

fn annotation_from_dict(document: &Document, dict: &Dictionary) -> Result<Annotation, AnnotError> {
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .ok_or(AnnotError::MissingSubtype((0, 0)))?;
    let rect = dict
        .get_deref(b"Rect", document)
        .ok()
        .map(|value| float_array(document, value))
        .and_then(|values| rect_from_values(&values))
        .ok_or(AnnotError::InvalidRect)?;
    let raw_quad_points = dict
        .get_deref(b"QuadPoints", document)
        .ok()
        .map(|value| float_array(document, value))
        .map(|values| {
            values
                .chunks_exact(2)
                .map(|pair| [pair[0], pair[1]])
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let quad_points = raw_quad_points
        .chunks_exact(4)
        .map(|quad| {
            let xs = [quad[0][0], quad[1][0], quad[2][0], quad[3][0]];
            let ys = [quad[0][1], quad[1][1], quad[2][1], quad[3][1]];
            [
                xs.iter().copied().fold(f32::INFINITY, f32::min),
                ys.iter().copied().fold(f32::INFINITY, f32::min),
                xs.iter().copied().fold(f32::NEG_INFINITY, f32::max),
                ys.iter().copied().fold(f32::NEG_INFINITY, f32::max),
            ]
        })
        .collect();
    let flags = dict
        .get_deref(b"F", document)
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0)
        .clamp(0, u32::MAX as i64) as u32;
    let colour = dict
        .get_deref(b"C", document)
        .ok()
        .map(|value| float_array(document, value))
        .and_then(|values| colour_from_values(&values));
    let opacity = dict
        .get_deref(b"CA", document)
        .ok()
        .and_then(|value| value.as_float().ok())
        .map(|value| value.clamp(0.0, 1.0));
    let mut border = Border::default();
    if let Ok(bs) = dict.get_deref(b"BS", document).and_then(Object::as_dict) {
        if let Ok(width) = bs.get_deref(b"W", document).and_then(Object::as_float) {
            border.width = width.clamp(0.0, 100.0);
        }
        if let Ok(style) = bs.get_deref(b"S", document).and_then(Object::as_name) {
            border.style = Some(String::from_utf8_lossy(style).into_owned());
        }
    } else if let Ok(array) = dict
        .get_deref(b"Border", document)
        .and_then(Object::as_array)
    {
        if let Some(width) = array.get(2).and_then(|value| value.as_float().ok()) {
            border.width = width.clamp(0.0, 100.0);
        }
    }
    let uri = dict
        .get_deref(b"A", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|action| text_of(document, action, b"URI"));
    let appearance = dict
        .get_deref(b"AP", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|ap| ap.get_deref(b"N", document).ok())
        .and_then(|value| value.as_reference().ok());
    let strokes = dict
        .get_deref(b"InkList", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .map(|list| {
            list.iter()
                .filter_map(|stroke| {
                    let values = float_array(document, stroke);
                    let points: Vec<[f32; 2]> = values
                        .chunks_exact(2)
                        .map(|point| [point[0], point[1]])
                        .collect();
                    (!points.is_empty()).then_some(points)
                })
                .collect()
        })
        .unwrap_or_default();
    let default_appearance = dict
        .get_deref(b"DA", document)
        .ok()
        .and_then(|value| value.as_str().ok())
        .map(decode_pdf_string)
        .unwrap_or_default();
    let appearance_style = crate::annotation::parse_default_appearance(&default_appearance);
    let align = dict
        .get_deref(b"Q", document)
        .ok()
        .and_then(|value| value.as_i64().ok())
        .map(|value| value.clamp(0, 2) as u8);
    let border_colour = dict
        .get_deref(b"MK", document)
        .ok()
        .and_then(|value| value.as_dict().ok())
        .and_then(|mk| colour_of(document, mk, b"BC"));
    let fill_colour = colour_of(document, dict, b"IC");
    let line = dict
        .get_deref(b"L", document)
        .ok()
        .map(|value| float_array(document, value))
        .filter(|values| values.len() >= 4)
        .map(|values| [values[0], values[1], values[2], values[3]]);
    let vertices = dict
        .get_deref(b"Vertices", document)
        .ok()
        .map(|value| float_array(document, value))
        .map(|values| {
            values
                .chunks_exact(2)
                .map(|point| [point[0], point[1]])
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let line_endings = dict
        .get_deref(b"LE", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .and_then(|array| {
            if array.len() < 2 {
                return None;
            }
            let read = |item: &Object| {
                document
                    .dereference(item)
                    .ok()
                    .and_then(|(_, value)| value.as_name().ok())
                    .map(|name| String::from_utf8_lossy(name).into_owned())
            };
            read(&array[0]).zip(read(&array[1])).map(|(head, tail)| [head, tail])
        });
    let icon = dict
        .get_deref(b"Name", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .filter(|name| !name.is_empty());
    Ok(Annotation {
        subtype,
        rect,
        quad_points,
        raw_quad_points,
        flags,
        colour,
        fill_colour,
        opacity,
        border,
        contents: text_of(document, dict, b"Contents"),
        name: text_of(document, dict, b"NM"),
        author: text_of(document, dict, b"T"),
        subject: text_of(document, dict, b"Subj"),
        icon,
        uri,
        appearance,
        strokes,
        line,
        vertices,
        line_endings,
        text_color: appearance_style.colour,
        font_size: (appearance_style.size > 0.0).then_some(appearance_style.size),
        align,
        border_colour,
    })
}

/// Reads an existing annotation by object id.
///
/// `page` is carried through for callers that report a page number; the
/// dictionary itself is reached by `annot_id` (`/Annots` may hold an indirect
/// reference, ISO 32000-1 §12.5.2).
pub fn read_annotation(
    document: &Document,
    _page: u32,
    annot_id: ObjectId,
) -> Result<Annotation, AnnotError> {
    let dict = document
        .get_dictionary(annot_id)
        .map_err(|_| AnnotError::NotFound(annot_id))?;
    annotation_from_dict(document, dict).map_err(|error| match error {
        AnnotError::MissingSubtype(_) => AnnotError::MissingSubtype(annot_id),
        other => other,
    })
}

fn numbers(values: &[f32]) -> Object {
    Object::Array(values.iter().map(|value| Object::Real(*value)).collect())
}

fn rect_object(rect: &[f32; 4]) -> Object {
    numbers(rect)
}

fn colour_object(colour: &[f32; 3]) -> Object {
    numbers(colour)
}

/// Encodes text as a PDF text string (ISO 32000-1 §7.9.2.2).
fn text_string(text: &str) -> Object {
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

fn validate_rect(rect: &[f32; 4]) -> Result<(), AnnotError> {
    if rect[0] >= rect[2] || rect[1] >= rect[3] {
        return Err(AnnotError::InvalidRect);
    }
    Ok(())
}

/// Applies `edit` to an existing annotation dictionary.
///
/// Only keys named by `edit` are written; every other entry, and its order,
/// stays exactly as parsed.
pub fn update_annotation(
    document: &mut Document,
    annot_id: ObjectId,
    edit: AnnotEdit,
) -> Result<(), AnnotError> {
    let mut dict = document
        .get_dictionary(annot_id)
        .map_err(|_| AnnotError::NotFound(annot_id))?
        .clone();
    let subtype = dict
        .get_deref(b"Subtype", document)
        .ok()
        .and_then(|value| value.as_name().ok())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    if let Some(colour) = edit.colour {
        dict.set("C", colour_object(&colour));
    }
    if let Some(colour) = edit.fill_colour {
        dict.set("IC", colour_object(&colour));
    }
    if let Some(opacity) = edit.opacity {
        dict.set("CA", Object::Real(opacity.clamp(0.0, 1.0)));
    }
    if edit.border_width.is_some() || edit.border_style.is_some() {
        let mut border = dict
            .get_deref(b"BS", document)
            .ok()
            .and_then(|value| value.as_dict().ok())
            .cloned()
            .unwrap_or_default();
        if let Some(width) = edit.border_width {
            border.set("W", Object::Real(width.clamp(0.0, 100.0)));
        }
        if let Some(style) = &edit.border_style {
            border.set("S", Object::Name(style.as_bytes().to_vec().into()));
        }
        dict.set("BS", Object::Dictionary(border));
    }
    if let Some(flags) = edit.flags {
        dict.set("F", Object::Integer(flags as i64));
    }
    if let Some(contents) = &edit.contents {
        dict.set("Contents", text_string(contents));
    }
    if let Some(author) = &edit.author {
        dict.set("T", text_string(author));
    }
    if let Some(name) = &edit.name {
        dict.set("NM", text_string(name));
    }
    if let Some(subject) = &edit.subject {
        dict.set("Subj", text_string(subject));
    }
    if let Some(strokes) = &edit.strokes {
        if subtype != "Ink" {
            return Err(AnnotError::InvalidGeometry("/InkList"));
        }
        let strokes: Vec<Vec<[f32; 2]>> = strokes
            .iter()
            .filter(|stroke| stroke.len() >= 2)
            .cloned()
            .collect();
        if strokes.is_empty()
            || !strokes
                .iter()
                .flatten()
                .all(|point| point.iter().all(|value| value.is_finite()))
        {
            return Err(AnnotError::InvalidGeometry("/InkList"));
        }
        let ink_list = strokes
            .iter()
            .map(|stroke| {
                Object::Array(
                    stroke
                        .iter()
                        .flat_map(|point| [Object::Real(point[0]), Object::Real(point[1])])
                        .collect(),
                )
            })
            .collect::<Vec<_>>();
        dict.set("InkList", Object::Array(ink_list));
        if edit.rect.is_none() {
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for stroke in &strokes {
                for point in stroke {
                    min_x = min_x.min(point[0]);
                    min_y = min_y.min(point[1]);
                    max_x = max_x.max(point[0]);
                    max_y = max_y.max(point[1]);
                }
            }
            let border_width = dict
                .get_deref(b"BS", document)
                .ok()
                .and_then(|value| value.as_dict().ok())
                .and_then(|bs| bs.get_deref(b"W", document).ok())
                .and_then(|value| value.as_float().ok())
                .map(|width| width.clamp(0.0, 100.0))
                .unwrap_or(1.0);
            let pad = if max_x <= min_x || max_y <= min_y {
                (border_width / 2.0).max(0.5)
            } else {
                0.0
            };
            let rect = [
                min_x - if max_x <= min_x { pad } else { 0.0 },
                min_y - if max_y <= min_y { pad } else { 0.0 },
                max_x + if max_x <= min_x { pad } else { 0.0 },
                max_y + if max_y <= min_y { pad } else { 0.0 },
            ];
            dict.set("Rect", rect_object(&rect));
        }
    }
    if let Some(quad_points) = &edit.quad_points {
        if quad_points.is_empty()
            || quad_points.len() % 2 != 0
            || !quad_points
                .iter()
                .flatten()
                .all(|value| value.is_finite())
        {
            return Err(AnnotError::InvalidGeometry("/QuadPoints"));
        }
        let flat: Vec<f32> = quad_points
            .iter()
            .flat_map(|point| [point[0], point[1]])
            .collect();
        dict.set("QuadPoints", numbers(&flat));
    }
    if let Some(line) = edit.line {
        if !line.iter().all(|value| value.is_finite()) {
            return Err(AnnotError::InvalidGeometry("/L"));
        }
        dict.set("L", numbers(&line));
    }
    if let Some(vertices) = &edit.vertices {
        if vertices.len() < 2
            || !vertices
                .iter()
                .flatten()
                .all(|value| value.is_finite())
        {
            return Err(AnnotError::InvalidGeometry("/Vertices"));
        }
        let flat: Vec<f32> = vertices
            .iter()
            .flat_map(|point| [point[0], point[1]])
            .collect();
        dict.set("Vertices", numbers(&flat));
    }
    if let Some(endings) = &edit.line_endings {
        dict.set("LE", endings_object(endings));
    }
    if let Some(uri) = &edit.uri {
        dict.set(
            "A",
            Object::Dictionary(dictionary! {
                "S" => Object::Name(b"URI".to_vec().into()),
                "URI" => text_string(uri),
            }),
        );
    }
    if let Some(icon) = &edit.icon {
        if icon.is_empty() {
            return Err(AnnotError::InvalidGeometry("/Name"));
        }
        dict.set("Name", Object::Name(icon.as_bytes().to_vec().into()));
    }
    if let Some(rect) = edit.rect {
        validate_rect(&rect)?;
        dict.set("Rect", rect_object(&rect));
    }
    if edit.regenerate_appearance {
        match subtype.as_str() {
            "FreeText" => {
                let text = text_of(document, &dict, b"Contents").unwrap_or_default();
                let spec = crate::annotation::free_text_spec_for_text(
                    document, &dict, 1, "FreeText", &text,
                )
                .map_err(AnnotError::Page)?;
                let width = spec.rect[2] - spec.rect[0];
                let height = spec.rect[3] - spec.rect[1];
                let (resources, content) =
                    crate::annotation::free_text_appearance_parts(document, &spec);
                let appearance = document.add_object(Stream::new(
                    crate::annotation::appearance_dictionary(width, height, resources),
                    content,
                ));
                let mut ap = dict
                    .get_deref(b"AP", document)
                    .ok()
                    .and_then(|value| value.as_dict().ok())
                    .cloned()
                    .unwrap_or_default();
                ap.set("N", Object::Reference(appearance));
                dict.set("AP", Object::Dictionary(ap));
            }
            "Caret" => {
                let model = annotation_from_dict(document, &dict)?;
                let width = model.rect[2] - model.rect[0];
                let height = model.rect[3] - model.rect[1];
                let border_width = dict
                    .get_deref(b"BS", document)
                    .ok()
                    .and_then(|value| value.as_dict().ok())
                    .and_then(|bs| bs.get_deref(b"W", document).ok())
                    .and_then(|value| value.as_float().ok())
                    .unwrap_or(0.5);
                let (resources, content) = crate::annotation::caret_appearance_parts(
                    width,
                    height,
                    model.colour.unwrap_or([0.0, 0.0, 0.0]),
                    model.opacity.unwrap_or(1.0),
                    border_width,
                );
                let appearance = document.add_object(Stream::new(
                    crate::annotation::appearance_dictionary(width, height, resources),
                    content,
                ));
                let mut ap = dict
                    .get_deref(b"AP", document)
                    .ok()
                    .and_then(|value| value.as_dict().ok())
                    .cloned()
                    .unwrap_or_default();
                ap.set("N", Object::Reference(appearance));
                dict.set("AP", Object::Dictionary(ap));
            }
            "Stamp" => {
                crate::annotation::refresh_stamp_appearance(document, &mut dict)
                    .map_err(AnnotError::Page)?;
            }
            _ => {
                let model = annotation_from_dict(document, &dict)?;
                if let Some(appearance) = build_appearance(document, &model)? {
                    let mut ap = dict
                        .get_deref(b"AP", document)
                        .ok()
                        .and_then(|value| value.as_dict().ok())
                        .cloned()
                        .unwrap_or_default();
                    ap.set("N", Object::Reference(appearance));
                    dict.set("AP", Object::Dictionary(ap));
                }
            }
        }
    }
    *document
        .get_dictionary_mut(annot_id)
        .map_err(|_| AnnotError::NotFound(annot_id))? = dict;
    Ok(())
}

/// Removes an annotation from its page's `/Annots` and drops the object.
///
/// Widget annotations are form fields: removing one has to detach it from the
/// `/AcroForm` field tree as well, so that path stays with the form writer.
pub fn delete_annotation(document: &mut Document, annot_id: ObjectId) -> Result<(), String> {
    if let Ok(Object::Dictionary(dict)) = document.get_object(annot_id) {
        let subtype = dict
            .get(b"Subtype")
            .ok()
            .and_then(|object| object.as_name().ok());
        if subtype == Some(b"Widget".as_slice()) {
            return Err("widget annotations are edited through the form path".to_string());
        }
    }
    let page_ids: Vec<ObjectId> = document.get_pages().values().copied().collect();
    let mut removed = false;
    for page_id in page_ids {
        let annots = match document.get_dictionary(page_id) {
            Ok(page) => page.get(b"Annots").ok().cloned(),
            Err(_) => None,
        };
        let Some(annots) = annots else {
            continue;
        };
        let keep = |item: &Object| {
            item.as_reference()
                .map(|reference| reference != annot_id)
                .unwrap_or(true)
        };
        match annots {
            Object::Reference(array_id) => {
                let mut array = match document.get_object(array_id) {
                    Ok(Object::Array(array)) => array.clone(),
                    _ => continue,
                };
                let before = array.len();
                array.retain(keep);
                if array.len() != before {
                    document.objects.insert(array_id, Object::Array(array));
                    removed = true;
                }
            }
            Object::Array(mut array) => {
                let before = array.len();
                array.retain(keep);
                if array.len() != before {
                    let page = document
                        .get_dictionary_mut(page_id)
                        .map_err(|error| format!("page object: {error}"))?;
                    page.set("Annots", Object::Array(array));
                    removed = true;
                }
            }
            _ => {}
        }
    }
    if !removed {
        return Err(format!(
            "annotation {annot_id:?} is not in any /Annots array"
        ));
    }
    document.objects.remove(&annot_id);
    Ok(())
}

/// One new annotation, built through the shared model.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAnnotation {
    pub page: u32,
    pub subtype: AnnotSubtype,
    pub rect: [f32; 4],
    /// Markup line rects; each becomes one `/QuadPoints` quad.
    pub rects: Vec<[f32; 4]>,
    /// `/InkList` strokes in page space.
    pub strokes: Vec<Vec<[f32; 2]>>,
    /// `/Vertices` for Polygon/PolyLine in page space.
    pub vertices: Vec<[f32; 2]>,
    /// `/L` for Line: `[x0, y0, x1, y1]` in page space.
    pub line: Option<[f32; 4]>,
    /// `/LE` line endings (`None`/`Square`/...).
    pub line_endings: Option<[String; 2]>,
    pub colour: [f32; 3],
    pub opacity: f32,
    pub border_width: f32,
    pub border_style: Option<String>,
    pub flags: u32,
    pub contents: Option<String>,
    pub author: Option<String>,
    /// `/NM` annotation name.
    pub nm: Option<String>,
    /// `/Subj` subject.
    pub subject: Option<String>,
    pub uri: Option<String>,
    /// 1-based destination page for Link (`/Dest [page /Fit]`).
    pub dest_page: Option<u32>,
    /// `/Name` icon for Text (Comment, Note, ...).
    pub name: Option<String>,
}

impl Default for NewAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            subtype: AnnotSubtype::Text,
            rect: [72.0, 72.0, 96.0, 96.0],
            rects: Vec::new(),
            strokes: Vec::new(),
            vertices: Vec::new(),
            line: None,
            line_endings: None,
            colour: [1.0, 0.0, 0.0],
            opacity: 1.0,
            border_width: 1.0,
            border_style: None,
            flags: 4,
            contents: None,
            author: None,
            nm: None,
            subject: None,
            uri: None,
            dest_page: None,
            name: None,
        }
    }
}

/// Creates an annotation and attaches it to its page.
pub fn create_annotation(
    document: &mut Document,
    spec: &NewAnnotation,
) -> Result<CreatedAnnotation, AnnotError> {
    validate_rect(&spec.rect)?;
    let page_id =
        crate::annotation::page_object_id(document, spec.page).map_err(AnnotError::Page)?;
    let mut model = Annotation {
        subtype: spec.subtype.as_str().to_string(),
        rect: spec.rect,
        quad_points: if spec.rects.is_empty() {
            Vec::new()
        } else {
            spec.rects.clone()
        },
        raw_quad_points: Vec::new(),
        flags: spec.flags,
        colour: Some(spec.colour),
        fill_colour: None,
        opacity: Some(spec.opacity),
        border: Border {
            width: spec.border_width,
            style: spec.border_style.clone(),
        },
        contents: spec.contents.clone(),
        name: spec.nm.clone(),
        author: spec.author.clone(),
        subject: spec.subject.clone(),
        icon: spec.name.clone(),
        uri: spec.uri.clone(),
        appearance: None,
        strokes: spec.strokes.clone(),
        line: spec.line,
        vertices: spec.vertices.clone(),
        line_endings: spec.line_endings.clone(),
        text_color: None,
        font_size: None,
        align: None,
        border_colour: None,
    };
    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(spec.subtype.as_str().as_bytes().to_vec().into()),
        "Rect" => rect_object(&model.rect),
        "F" => Object::Integer(model.flags as i64),
        "P" => Object::Reference(page_id),
    };
    match spec.subtype {
        AnnotSubtype::Link => {}
        AnnotSubtype::Text => {
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            if let Some(name) = &spec.name {
                annot.set("Name", Object::Name(name.as_bytes().to_vec().into()));
            }
        }
        AnnotSubtype::Underline
        | AnnotSubtype::StrikeOut
        | AnnotSubtype::Squiggly
        | AnnotSubtype::Highlight => {
            let quads = if spec.rects.is_empty() {
                vec![spec.rect]
            } else {
                spec.rects.clone()
            };
            let mut quad_points = Vec::new();
            for line in &quads {
                quad_points.extend([
                    line[0], line[3], line[2], line[3], line[0], line[1], line[2], line[1],
                ]);
            }
            annot.set(
                "QuadPoints",
                Object::Array(
                    quad_points
                        .iter()
                        .map(|value| Object::Real(*value))
                        .collect(),
                ),
            );
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            model.quad_points = quads;
        }
        AnnotSubtype::Square | AnnotSubtype::Circle => {
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
        }
        AnnotSubtype::Line => {
            let line = spec.line.ok_or(AnnotError::InvalidGeometry("/L"))?;
            annot.set(
                "L",
                Object::Array(line.iter().map(|value| Object::Real(*value)).collect()),
            );
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
            if let Some(endings) = &spec.line_endings {
                annot.set("LE", endings_object(endings));
            }
        }
        AnnotSubtype::Polygon | AnnotSubtype::PolyLine => {
            if spec.vertices.len() < 2 {
                return Err(AnnotError::InvalidGeometry("/Vertices"));
            }
            let mut vertices = Vec::new();
            for point in &spec.vertices {
                vertices.push(Object::Real(point[0]));
                vertices.push(Object::Real(point[1]));
            }
            annot.set("Vertices", Object::Array(vertices));
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
            if spec.subtype == AnnotSubtype::PolyLine {
                annot.set(
                    "LE",
                    endings_object(
                        &spec
                            .line_endings
                            .clone()
                            .unwrap_or_else(|| ["None".to_string(), "None".to_string()]),
                    ),
                );
            }
        }
        AnnotSubtype::Ink => {
            let ink = spec
                .strokes
                .iter()
                .map(|stroke| {
                    Object::Array(
                        stroke
                            .iter()
                            .flat_map(|point| [Object::Real(point[0]), Object::Real(point[1])])
                            .collect(),
                    )
                })
                .collect::<Vec<_>>();
            annot.set("InkList", Object::Array(ink));
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
        }
        AnnotSubtype::Caret => {
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
        }
        AnnotSubtype::Stamp => {
            if spec.name.as_deref().map_or(true, str::is_empty) {
                return Err(AnnotError::InvalidGeometry("/Name"));
            }
            annot.set(
                "Name",
                Object::Name(
                    spec.name
                        .as_deref()
                        .unwrap_or("Draft")
                        .as_bytes()
                        .to_vec()
                        .into(),
                ),
            );
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
            annot.set(
                crate::annotation::TEXT_STAMP_TEXT_KEY,
                text_string(spec.name.as_deref().unwrap_or("Draft")),
            );
        }
        AnnotSubtype::FreeText => {
            annot.set("C", colour_object(&spec.colour));
            annot.set("CA", Object::Real(spec.opacity));
            annot.set("BS", border_dictionary(spec));
            annot.set(
                "DA",
                Object::String(
                    format!(
                        "/Helv 12 Tf {} {} {} rg",
                        spec.colour[0], spec.colour[1], spec.colour[2]
                    )
                    .into_bytes()
                    .into(),
                    StringFormat::Literal,
                ),
            );
        }
    }
    if let Some(contents) = &spec.contents {
        annot.set("Contents", text_string(contents));
    }
    if let Some(author) = &spec.author {
        annot.set("T", text_string(author));
    }
    if let Some(name) = &spec.nm {
        annot.set("NM", text_string(name));
    }
    if let Some(subject) = &spec.subject {
        annot.set("Subj", text_string(subject));
    }
    if spec.uri.is_some() && spec.dest_page.is_some() {
        return Err(AnnotError::InvalidGeometry("link /A or /Dest"));
    }
    if let Some(uri) = &spec.uri {
        annot.set(
            "A",
            Object::Dictionary(dictionary! {
                "S" => Object::Name(b"URI".to_vec().into()),
                "URI" => text_string(uri),
            }),
        );
    }
    if let Some(target) = spec.dest_page {
        if spec.subtype != AnnotSubtype::Link {
            return Err(AnnotError::InvalidGeometry("/Dest"));
        }
        let target_id = crate::annotation::page_object_id(document, target)
            .map_err(AnnotError::Page)?;
        annot.set(
            "Dest",
            Object::Array(vec![
                Object::Reference(target_id),
                Object::Name(b"Fit".to_vec().into()),
            ]),
        );
    }
    let appearance = build_appearance_from_spec(document, spec, &model)?;
    if let Some(appearance) = appearance {
        annot.set(
            "AP",
            Object::Dictionary(dictionary! { "N" => Object::Reference(appearance) }),
        );
        model.appearance = Some(appearance);
    }
    let annot_id = document.add_object(annot);
    crate::annotation::attach_to_page(document, page_id, annot_id).map_err(AnnotError::Page)?;
    Ok(CreatedAnnotation {
        annotation: annot_id,
        appearance: model.appearance.unwrap_or(annot_id),
        page: page_id,
    })
}

fn border_dictionary(spec: &NewAnnotation) -> Object {
    let mut border = dictionary! {
        "W" => Object::Real(spec.border_width.clamp(0.0, 100.0)),
    };
    if let Some(style) = &spec.border_style {
        border.set("S", Object::Name(style.as_bytes().to_vec().into()));
    }
    Object::Dictionary(border)
}

fn endings_object(endings: &[String; 2]) -> Object {
    Object::Array(
        endings
            .iter()
            .map(|name| Object::Name(name.as_bytes().to_vec().into()))
            .collect(),
    )
}

fn appearance_form(width: f32, height: f32, resources: Dictionary, content: String) -> Stream {
    Stream::new(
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
        },
        content.into_bytes(),
    )
}

fn opacity_resources(opacity: f32) -> Dictionary {
    let mut gs = Dictionary::new();
    gs.set("Type", Object::Name(b"ExtGState".to_vec().into()));
    gs.set("CA", Object::Real(opacity.clamp(0.0, 1.0)));
    gs.set("ca", Object::Real(opacity.clamp(0.0, 1.0)));
    let mut ext = Dictionary::new();
    ext.set("GS", Object::Dictionary(gs));
    dictionary! { "ExtGState" => Object::Dictionary(ext) }
}

fn build_appearance(
    document: &mut Document,
    model: &Annotation,
) -> Result<Option<ObjectId>, AnnotError> {
    let spec = NewAnnotation {
        subtype: AnnotSubtype::parse(&model.subtype).unwrap_or(AnnotSubtype::Square),
        rect: model.rect,
        rects: model.quad_points.clone(),
        strokes: model.strokes.clone(),
        line: model.line,
        vertices: model.vertices.clone(),
        line_endings: model.line_endings.clone(),
        colour: model.colour.unwrap_or([1.0, 0.0, 0.0]),
        opacity: model.opacity.unwrap_or(1.0),
        border_width: model.border.width,
        border_style: model.border.style.clone(),
        flags: model.flags,
        contents: model.contents.clone(),
        author: model.author.clone(),
        name: model.icon.clone(),
        subject: model.subject.clone(),
        nm: model.name.clone(),
        uri: model.uri.clone(),
        ..NewAnnotation::default()
    };
    build_appearance_from_spec(document, &spec, model)
}

fn build_appearance_from_spec(
    document: &mut Document,
    spec: &NewAnnotation,
    model: &Annotation,
) -> Result<Option<ObjectId>, AnnotError> {
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let origin = (spec.rect[0], spec.rect[1]);
    match spec.subtype {
        AnnotSubtype::Link => Ok(None),
        AnnotSubtype::Text => {
            let content = text_note_content(width, height, spec.colour, spec.opacity);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Underline
        | AnnotSubtype::StrikeOut
        | AnnotSubtype::Squiggly
        | AnnotSubtype::Highlight => {
            let quads = if spec.rects.is_empty() {
                vec![spec.rect]
            } else {
                spec.rects.clone()
            };
            let content = markup_ap(
                spec.subtype,
                &quads,
                origin,
                spec.colour,
                spec.opacity,
                spec.border_width,
            );
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Square | AnnotSubtype::Circle => {
            let content = shape_ap(spec, width, height, origin, model);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Line => {
            let content = line_ap(spec, origin);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Polygon => {
            let content = polygon_ap(spec, origin, true);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::PolyLine => {
            let content = polygon_ap(spec, origin, false);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Ink => {
            let content = ink_ap(spec, origin);
            let stream = appearance_form(width, height, opacity_resources(spec.opacity), content);
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Caret => {
            let content = crate::annotation::caret_appearance_content(
                width,
                height,
                spec.colour,
                spec.border_width,
            );
            let stream = appearance_form(
                width,
                height,
                opacity_resources(spec.opacity),
                String::from_utf8_lossy(&content).into_owned(),
            );
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::Stamp => {
            let label = spec.name.as_deref().unwrap_or("");
            if label.is_empty() {
                return Err(AnnotError::InvalidGeometry("/Name"));
            }
            let (resources, content) = crate::annotation::text_stamp_appearance_parts(
                document,
                width,
                height,
                label,
                spec.colour,
                spec.border_width,
                spec.opacity,
            );
            let stream = Stream::new(
                crate::annotation::appearance_dictionary(width, height, resources),
                content,
            );
            Ok(Some(document.add_object(stream)))
        }
        AnnotSubtype::FreeText => {
            let text_color = model.text_color.unwrap_or(spec.colour);
            let border = model
                .border_colour
                .or_else(|| (spec.border_width > 0.0).then_some(text_color));
            let free = FreeTextAnnotation {
                page: 1,
                rect: spec.rect,
                text: model.contents.clone().unwrap_or_default(),
                font_size: model.font_size.unwrap_or(12.0),
                text_color,
                background: model.colour,
                border,
                border_width: spec.border_width,
                border_style: model.border.style.clone(),
                opacity: spec.opacity,
                align: model.align.unwrap_or(0),
            };
            let (resources, content) =
                crate::annotation::free_text_appearance_parts(document, &free);
            let stream = Stream::new(
                crate::annotation::appearance_dictionary(width, height, resources),
                content,
            );
            Ok(Some(document.add_object(stream)))
        }
    }
}

fn text_note_content(width: f32, height: f32, colour: [f32; 3], opacity: f32) -> String {
    let mut content = String::from("/GS gs\n");
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} rg\n0 0 {width:.2} {height:.2} re f\n",
        colour[0], colour[1], colour[2]
    ));
    content.push_str(&format!(
        "0 0 0 RG 0.5 w {:.2} {:.2} {:.2} {:.2} re S\n",
        0.25,
        0.25,
        (width - 0.5).max(0.0),
        (height - 0.5).max(0.0)
    ));
    let _ = opacity;
    content
}

fn markup_ap(
    subtype: AnnotSubtype,
    quads: &[[f32; 4]],
    origin: (f32, f32),
    colour: [f32; 3],
    opacity: f32,
    border: f32,
) -> String {
    let mut content = String::from("/GS gs\n");
    let thickness = border.max(0.5).min(6.0);
    match subtype {
        AnnotSubtype::Underline | AnnotSubtype::StrikeOut => {
            content.push_str(&format!(
                "{:.3} {:.3} {:.3} rg\n",
                colour[0], colour[1], colour[2]
            ));
            for quad in quads {
                let x = quad[0] - origin.0;
                let y = quad[1] - origin.1;
                let w = (quad[2] - quad[0]).max(0.0);
                let h = (quad[3] - quad[1]).max(0.0);
                if subtype == AnnotSubtype::Underline {
                    // Two thin rects at the foot of the quad (ISO 32000-1
                    // §12.5.4: the mark follows the quad, not a solid block).
                    content.push_str(&format!(
                        "{x:.3} {:.3} {w:.3} {thickness:.3} re\n{x:.3} {:.3} {w:.3} {thickness:.3} re\nf\n",
                        y + thickness * 0.5,
                        y + thickness * 1.8
                    ));
                } else {
                    content.push_str(&format!(
                        "{x:.3} {:.3} {w:.3} {thickness:.3} re\nf\n",
                        y + (h - thickness) / 2.0
                    ));
                }
            }
        }
        AnnotSubtype::Squiggly => {
            content.push_str(&format!(
                "{:.3} {:.3} {:.3} RG\n{thickness:.3} w\n1 J 1 j\n",
                colour[0], colour[1], colour[2]
            ));
            for quad in quads {
                let x0 = quad[0] - origin.0;
                let x1 = quad[2] - origin.0;
                let mid = (quad[1] - origin.1) + (quad[3] - quad[1]) * 0.5;
                let step = thickness * 2.0;
                let mut x = x0;
                let mut up = true;
                content.push_str(&format!("{x:.3} {mid:.3} m\n"));
                while x < x1 {
                    x = (x + step).min(x1);
                    let y = if up { mid + thickness } else { mid - thickness };
                    content.push_str(&format!("{x:.3} {y:.3} l\n"));
                    up = !up;
                }
                content.push_str("S\n");
            }
        }
        AnnotSubtype::Highlight => {
            content.push_str(&format!(
                "{:.3} {:.3} {:.3} rg\n",
                colour[0], colour[1], colour[2]
            ));
            for quad in quads {
                content.push_str(&format!(
                    "{:.3} {:.3} {:.3} {:.3} re\nf\n",
                    quad[0] - origin.0,
                    quad[1] - origin.1,
                    quad[2] - quad[0],
                    quad[3] - quad[1]
                ));
            }
        }
        _ => {}
    }
    let _ = opacity;
    content.push_str("Q\n");
    content
}

fn shape_ap(
    spec: &NewAnnotation,
    width: f32,
    height: f32,
    origin: (f32, f32),
    _model: &Annotation,
) -> String {
    let border = spec.border_width.max(0.0);
    let half = border / 2.0;
    let mut content = String::from("/GS gs\n");
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} RG\n{border:.3} w\n",
        spec.colour[0], spec.colour[1], spec.colour[2]
    ));
    let _ = origin;
    match spec.subtype {
        AnnotSubtype::Square => {
            content.push_str(&format!(
                "{half:.3} {half:.3} {:.3} {:.3} re S\n",
                (width - border).max(0.0),
                (height - border).max(0.0)
            ));
        }
        AnnotSubtype::Circle => {
            ellipse_path(
                &mut content,
                width / 2.0,
                height / 2.0,
                (width - border) / 2.0,
                (height - border) / 2.0,
            );
            content.push_str("S\n");
        }
        _ => {}
    }
    content.push_str("Q\n");
    content
}

fn ellipse_path(content: &mut String, cx: f32, cy: f32, rx: f32, ry: f32) {
    const KAPPA: f32 = 0.5523;
    let dx = KAPPA * rx;
    let dy = KAPPA * ry;
    content.push_str(&format!("{:.3} {:.3} m\n", cx, cy + ry));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n",
        cx + dx,
        cy + ry,
        cx + rx,
        cy + dy,
        cx + rx,
        cy
    ));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n",
        cx + rx,
        cy - dy,
        cx + dx,
        cy - ry,
        cx,
        cy - ry
    ));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n",
        cx - dx,
        cy - ry,
        cx - rx,
        cy - dy,
        cx - rx,
        cy
    ));
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\nh\n",
        cx - rx,
        cy + dy,
        cx - dx,
        cy + ry,
        cx,
        cy + ry
    ));
}

fn line_ap(spec: &NewAnnotation, origin: (f32, f32)) -> String {
    let line = spec.line.unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let mut content = String::from("/GS gs\n");
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} RG\n{:.3} w\n{:.3} {:.3} m {:.3} {:.3} l S\nQ\n",
        spec.colour[0],
        spec.colour[1],
        spec.colour[2],
        spec.border_width.max(0.0),
        line[0] - origin.0,
        line[1] - origin.1,
        line[2] - origin.0,
        line[3] - origin.1
    ));
    content
}

fn polygon_ap(spec: &NewAnnotation, origin: (f32, f32), closed: bool) -> String {
    let mut content = String::from("/GS gs\n");
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} RG\n{:.3} w\n",
        spec.colour[0],
        spec.colour[1],
        spec.colour[2],
        spec.border_width.max(0.0)
    ));
    if closed {
        content.push_str(&format!(
            "{:.3} {:.3} {:.3} rg\n",
            spec.colour[0], spec.colour[1], spec.colour[2]
        ));
    }
    let mut points = spec.vertices.iter();
    if let Some(first) = points.next() {
        content.push_str(&format!(
            "{:.3} {:.3} m\n",
            first[0] - origin.0,
            first[1] - origin.1
        ));
    }
    for point in points {
        content.push_str(&format!(
            "{:.3} {:.3} l\n",
            point[0] - origin.0,
            point[1] - origin.1
        ));
    }
    content.push_str(if closed { "B\nQ\n" } else { "S\nQ\n" });
    content
}

fn ink_ap(spec: &NewAnnotation, origin: (f32, f32)) -> String {
    let mut content = String::from("/GS gs\n");
    content.push_str(&format!(
        "{:.3} {:.3} {:.3} RG\n{:.3} w\n1 J 1 j\n",
        spec.colour[0],
        spec.colour[1],
        spec.colour[2],
        spec.border_width.max(0.0)
    ));
    for stroke in &spec.strokes {
        let mut points = stroke.iter();
        if let Some(first) = points.next() {
            content.push_str(&format!(
                "{:.3} {:.3} m\n",
                first[0] - origin.0,
                first[1] - origin.1
            ));
        }
        for point in points {
            content.push_str(&format!(
                "{:.3} {:.3} l\n",
                point[0] - origin.0,
                point[1] - origin.1
            ));
        }
        content.push_str("S\n");
    }
    content.push_str("Q\n");
    content
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::PdfFile;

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

    fn ap_content(document: &Document, id: ObjectId) -> String {
        let dict = document.get_dictionary(id).unwrap();
        let ap = dict.get(b"AP").unwrap().as_dict().unwrap();
        let appearance = ap.get(b"N").unwrap().as_reference().unwrap();
        let stream = document
            .get_object(appearance)
            .unwrap()
            .as_stream()
            .unwrap();
        String::from_utf8_lossy(&stream.content).into_owned()
    }

    #[test]
    fn round_trip_of_an_untouched_annotation_is_byte_identical() {
        let make = || {
            let mut document = sample_pdf().document().unwrap();
            let created = create_annotation(
                &mut document,
                &NewAnnotation {
                    subtype: AnnotSubtype::Square,
                    rect: [10.0, 10.0, 60.0, 60.0],
                    ..NewAnnotation::default()
                },
            )
            .unwrap();
            (document, created.annotation)
        };
        let (mut before_document, _) = make();
        let mut before = Vec::new();
        before_document.save_to(&mut before).unwrap();
        let (mut document, annotation) = make();
        update_annotation(&mut document, annotation, AnnotEdit::default()).unwrap();
        let mut after = Vec::new();
        document.save_to(&mut after).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn edit_changes_only_the_named_keys() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Square,
                rect: [10.0, 10.0, 60.0, 60.0],
                contents: Some("before".to_string()),
                author: Some("me".to_string()),
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        let before = document.get_dictionary(created.annotation).unwrap().clone();
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                colour: Some([0.0, 1.0, 0.0]),
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let after = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            after.get(b"Contents").unwrap(),
            before.get(b"Contents").unwrap()
        );
        assert_eq!(after.get(b"T").unwrap(), before.get(b"T").unwrap());
        assert_eq!(after.get(b"Rect").unwrap(), before.get(b"Rect").unwrap());
        assert_eq!(
            after.get(b"Subtype").unwrap(),
            before.get(b"Subtype").unwrap()
        );
        assert_ne!(after.get(b"C").unwrap(), before.get(b"C").unwrap());
        assert_eq!(
            after.get(b"C").unwrap().as_array().unwrap()[1]
                .as_float()
                .unwrap(),
            1.0
        );
    }

    #[test]
    fn creates_every_new_subtype_with_required_geometry() {
        let mut document = sample_pdf().document().unwrap();
        let cases = [
            AnnotSubtype::Text,
            AnnotSubtype::Underline,
            AnnotSubtype::StrikeOut,
            AnnotSubtype::Squiggly,
            AnnotSubtype::Square,
            AnnotSubtype::Circle,
            AnnotSubtype::Line,
            AnnotSubtype::Polygon,
            AnnotSubtype::PolyLine,
        ];
        for subtype in cases {
            let created = create_annotation(
                &mut document,
                &NewAnnotation {
                    subtype,
                    rect: [100.0, 100.0, 200.0, 120.0],
                    rects: vec![[100.0, 100.0, 200.0, 110.0]],
                    vertices: vec![[100.0, 100.0], [150.0, 120.0], [200.0, 100.0]],
                    line: Some([100.0, 100.0, 200.0, 120.0]),
                    name: Some("Comment".to_string()),
                    contents: Some("note".to_string()),
                    ..NewAnnotation::default()
                },
            )
            .unwrap();
            let dict = document.get_dictionary(created.annotation).unwrap();
            assert_eq!(
                dict.get(b"Subtype").unwrap().as_name().unwrap(),
                subtype.as_str().as_bytes()
            );
            assert!(dict.has(b"Rect"));
            match subtype {
                AnnotSubtype::Underline | AnnotSubtype::StrikeOut | AnnotSubtype::Squiggly => {
                    assert!(dict.has(b"QuadPoints"), "{subtype:?}");
                }
                AnnotSubtype::Line => assert!(dict.has(b"L"), "{subtype:?}"),
                AnnotSubtype::Polygon | AnnotSubtype::PolyLine => {
                    assert!(dict.has(b"Vertices"), "{subtype:?}")
                }
                _ => {}
            }
            assert!(dict.has(b"AP"), "{subtype:?} has no /AP");
            let content = ap_content(&document, created.annotation);
            assert!(!content.is_empty(), "{subtype:?} AP is empty");
            match subtype {
                AnnotSubtype::Underline => {
                    assert_eq!(content.matches(" re\n").count(), 2, "{content}")
                }
                AnnotSubtype::StrikeOut => {
                    assert_eq!(content.matches(" re\n").count(), 1, "{content}")
                }
                AnnotSubtype::Squiggly => assert!(content.contains(" l\n"), "{content}"),
                AnnotSubtype::Square => assert!(content.contains(" re S"), "{content}"),
                AnnotSubtype::Circle => assert!(content.contains(" c\n"), "{content}"),
                AnnotSubtype::Line => assert!(content.contains(" l S"), "{content}"),
                AnnotSubtype::Polygon => assert!(content.contains("B\n"), "{content}"),
                AnnotSubtype::PolyLine => assert!(content.contains(" l\n"), "{content}"),
                AnnotSubtype::Text => assert!(content.contains(" re f"), "{content}"),
                _ => {}
            }
        }
    }

    #[test]
    fn regenerate_appearance_keeps_the_rest_of_the_dictionary() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Square,
                rect: [10.0, 10.0, 60.0, 60.0],
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        let before = document.get_dictionary(created.annotation).unwrap().clone();
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                rect: Some([20.0, 20.0, 80.0, 80.0]),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let after = document.get_dictionary(created.annotation).unwrap();
        assert_eq!(
            after.get(b"Subtype").unwrap(),
            before.get(b"Subtype").unwrap()
        );
        assert_eq!(after.get(b"BS").unwrap(), before.get(b"BS").unwrap());
        assert_eq!(after.get(b"C").unwrap(), before.get(b"C").unwrap());
        assert_ne!(after.get(b"Rect").unwrap(), before.get(b"Rect").unwrap());
        assert!(after.has(b"AP"));
    }

    #[test]
    fn free_text_appearance_bytes_are_unchanged() {
        let spec = FreeTextAnnotation {
            page: 1,
            rect: [72.0, 600.0, 300.0, 660.0],
            text: "translated text".to_string(),
            ..FreeTextAnnotation::default()
        };
        let bytes = crate::annotation::generate_free_text_appearance(&spec);
        let expected = "BT\n/Helv 12.00 Tf 0 0 0 rg\n14.40 TL\n1 0 0 1 2.00 46.00 Tm (translated text) Tj\nET\n";
        assert_eq!(String::from_utf8_lossy(&bytes), expected);
    }

    #[test]
    fn text_widget_appearance_bytes_are_unchanged() {
        let mut document = sample_pdf().document().unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let font_id = document.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
            "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
        });
        document.get_dictionary_mut(page_id).unwrap().set(
            "Resources",
            Object::Dictionary(dictionary! {
                "Font" => Object::Dictionary(dictionary! {
                    "Helv" => Object::Reference(font_id),
                }),
            }),
        );
        let widget = dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "Rect" => Object::Array(vec![0.into(), 0.into(), 200.into(), 40.into()]),
            "FT" => Object::Name(b"Tx".to_vec().into()),
            "DA" => Object::string_literal("/Helv 12 Tf 0 g"),
        };
        let appearance = torcular_content::interp::generate_text_field_appearance(
            &document,
            &widget,
            [0.0, 0.0, 200.0, 40.0],
            "hello",
            &torcular_content::Font::helvetica(),
            None,
        )
        .expect("widget appearance");
        let expected = concat!(
            "/GS gs\nq\n",
            "0.949 0.949 0.949 rg 0 0 m 0 40 l 200 40 l 199.5 39.5 l 0.5 39.5 l 0.5 0.5 l f\n",
            "0.6824 0.6824 0.6824 rg 200 40 m 200 0 l 0 0 l 0.5 0.5 l 199.5 0.5 l 199.5 39.5 l f\n",
            "0.6824 0.6824 0.6824 rg -0.5 -0.5 201 41 re\n",
            "0 0 200 40 re f*\nQ\nBT\n/Helv 12 Tf\n",
            "0 g 1 0 0 1 1 16.4 Tm\n(hello) Tj\nET\n",
        );
        assert_eq!(String::from_utf8_lossy(&appearance.content), expected);
    }

    #[test]
    fn read_annotation_exposes_the_model_fields() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Line,
                rect: [10.0, 10.0, 60.0, 60.0],
                line: Some([10.0, 10.0, 60.0, 60.0]),
                colour: [0.0, 0.0, 1.0],
                opacity: 0.5,
                border_width: 2.0,
                contents: Some("line".to_string()),
                author: Some("writer".to_string()),
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(model.subtype, "Line");
        assert_eq!(model.rect, [10.0, 10.0, 60.0, 60.0]);
        assert_eq!(model.colour, Some([0.0, 0.0, 1.0]));
        assert_eq!(model.opacity, Some(0.5));
        assert_eq!(model.border.width, 2.0);
        assert_eq!(model.contents.as_deref(), Some("line"));
        assert_eq!(model.author.as_deref(), Some("writer"));
        assert_eq!(model.flags, 4);
    }

    #[test]
    fn ink_appearance_regenerates_from_its_stored_strokes() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Ink,
                rect: [50.0, 50.0, 150.0, 100.0],
                strokes: vec![vec![[60.0, 60.0], [140.0, 90.0]]],
                colour: [0.0, 0.0, 0.0],
                border_width: 1.0,
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(model.strokes, vec![vec![[60.0, 60.0], [140.0, 90.0]]]);
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                colour: Some([1.0, 0.0, 0.0]),
                opacity: Some(0.5),
                border_width: Some(3.0),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("1.000 0.000 0.000 RG"), "{content}");
        assert!(content.contains("3.000 w"), "{content}");
        assert!(content.contains("10.000 10.000 m"), "{content}");
        assert!(content.contains("90.000 40.000 l"), "{content}");
    }
    #[test]
    fn ink_strokes_edit_updates_ink_list_rect_and_appearance() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Ink,
                rect: [50.0, 50.0, 150.0, 100.0],
                strokes: vec![vec![[60.0, 60.0], [140.0, 90.0]]],
                colour: [0.0, 0.0, 0.0],
                border_width: 2.0,
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                strokes: Some(vec![
                    vec![[20.0, 30.0], [80.0, 40.0]],
                    vec![[90.0, 10.0], [120.0, 60.0]],
                ]),
                colour: Some([1.0, 0.0, 0.0]),
                opacity: Some(0.5),
                border_width: Some(2.0),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(
            model.strokes,
            vec![
                vec![[20.0, 30.0], [80.0, 40.0]],
                vec![[90.0, 10.0], [120.0, 60.0]]
            ]
        );
        assert_eq!(model.rect, [20.0, 10.0, 120.0, 60.0]);
        assert_eq!(model.colour, Some([1.0, 0.0, 0.0]));
        assert_eq!(model.opacity, Some(0.5));
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("1.000 0.000 0.000 RG"), "{content}");
        assert!(content.contains("2.000 w"), "{content}");
        assert!(content.contains("0.000 20.000 m"), "{content}");
        assert!(content.contains("70.000 0.000 m"), "{content}");

        // A rectangle-only edit keeps the stored strokes and moves the origin.
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                rect: Some([0.0, 0.0, 200.0, 100.0]),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(model.rect, [0.0, 0.0, 200.0, 100.0]);
        assert_eq!(model.strokes.len(), 2);
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("20.000 30.000 m"), "{content}");
    }

    #[test]
    fn caret_edit_rebuilds_the_appearance_from_the_model() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_annotation(
            &mut document,
            &NewAnnotation {
                subtype: AnnotSubtype::Caret,
                rect: [10.0, 10.0, 22.0, 34.0],
                colour: [0.0, 0.0, 1.0],
                opacity: 1.0,
                border_width: 1.0,
                ..NewAnnotation::default()
            },
        )
        .unwrap();
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                colour: Some([1.0, 0.0, 0.0]),
                opacity: Some(0.5),
                border_width: Some(3.0),
                contents: Some("caret edit".to_string()),
                rect: Some([20.0, 40.0, 32.0, 70.0]),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(model.rect, [20.0, 40.0, 32.0, 70.0]);
        assert_eq!(model.colour, Some([1.0, 0.0, 0.0]));
        assert_eq!(model.opacity, Some(0.5));
        assert_eq!(model.border.width, 3.0);
        assert_eq!(model.contents.as_deref(), Some("caret edit"));
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("1.0000 0.0000 0.0000 RG"), "{content}");
        assert!(content.contains("3.000 w"), "{content}");
        let dict = document.get_dictionary(created.annotation).unwrap();
        let ap = dict.get(b"AP").unwrap().as_dict().unwrap();
        let Object::Reference(stream_id) = ap.get(b"N").unwrap() else {
            panic!("AP /N reference");
        };
        let Object::Stream(stream) = document.get_object(*stream_id).unwrap() else {
            panic!("AP /N stream");
        };
        let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
        assert_eq!(bbox[2].as_i64().unwrap(), 12);
        assert_eq!(bbox[3].as_i64().unwrap(), 30);
    }

    #[test]
    fn text_stamp_edit_rebuilds_and_keeps_its_label() {
        let mut document = sample_pdf().document().unwrap();
        let created = crate::annotation::create_text_stamp_annotation(
            &mut document,
            &crate::annotation::TextStampAnnotation {
                rect: [72.0, 300.0, 192.0, 340.0],
                name: "Approved".to_string(),
                text: "APPROVED".to_string(),
                color: [0.8, 0.1, 0.1],
                border_width: 2.0,
                ..Default::default()
            },
        )
        .unwrap();
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                colour: Some([0.0, 1.0, 0.0]),
                opacity: Some(0.4),
                border_width: Some(2.5),
                contents: Some("stamp note".to_string()),
                rect: Some([100.0, 200.0, 260.0, 250.0]),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("(APPROVED) Tj"), "{content}");
        assert!(content.contains("0.0000 1.0000 0.0000 RG"), "{content}");
        assert!(content.contains("2.500 w"), "{content}");
        assert!(content.contains("/GS gs"), "{content}");
        assert!(content.contains("160.000 50.000"), "{content}");
        let model = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(model.contents.as_deref(), Some("stamp note"));
        assert_eq!(model.rect, [100.0, 200.0, 260.0, 250.0]);
        assert_eq!(model.opacity, Some(0.4));
    }

    #[test]
    fn freetext_update_annotation_honors_styles_and_reads_da() {
        let mut document = sample_pdf().document().unwrap();
        let created = crate::annotation::create_free_text_annotation(
            &mut document,
            &FreeTextAnnotation {
                rect: [72.0, 600.0, 300.0, 660.0],
                text: "Hello".to_string(),
                font_size: 10.0,
                text_color: [0.0, 0.0, 1.0],
                background: Some([1.0, 0.0, 0.0]),
                border: Some([0.0, 1.0, 0.0]),
                border_width: 2.0,
                border_style: None,
                opacity: 0.5,
                align: 1,
                ..FreeTextAnnotation::default()
            },
        )
        .unwrap();
        let before = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(before.text_color, Some([0.0, 0.0, 1.0]));
        assert_eq!(before.font_size, Some(10.0));
        assert_eq!(before.align, Some(1));
        assert_eq!(before.border_colour, Some([0.0, 1.0, 0.0]));
        update_annotation(
            &mut document,
            created.annotation,
            AnnotEdit {
                colour: Some([1.0, 1.0, 0.0]),
                opacity: Some(0.25),
                border_width: Some(3.0),
                border_style: Some("D".to_string()),
                contents: Some("Updated".to_string()),
                rect: Some([80.0, 580.0, 320.0, 650.0]),
                regenerate_appearance: true,
                ..AnnotEdit::default()
            },
        )
        .unwrap();
        let after = read_annotation(&document, 1, created.annotation).unwrap();
        assert_eq!(after.contents.as_deref(), Some("Updated"));
        assert_eq!(after.rect, [80.0, 580.0, 320.0, 650.0]);
        assert_eq!(after.colour, Some([1.0, 1.0, 0.0]));
        assert_eq!(after.opacity, Some(0.25));
        assert_eq!(after.border.width, 3.0);
        assert_eq!(after.border.style.as_deref(), Some("D"));
        assert_eq!(after.text_color, Some([0.0, 0.0, 1.0]));
        assert_eq!(after.align, Some(1));
        let content = ap_content(&document, created.annotation);
        assert!(content.contains("/GS gs"), "{content}");
        assert!(content.contains("1 1 0 rg"), "{content}");
        assert!(content.contains("0 1 0 RG 3.00 w [3] 0 d"), "{content}");
        assert!(content.contains("(Updated)"), "{content}");
        assert!(content.contains("0 0 1 rg"), "{content}");
        assert!(content.contains("10.00 Tf"), "{content}");
    }
}

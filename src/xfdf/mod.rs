//! XFDF form-data and annotation import/export.
//!
//! XFDF is Adobe's XML form of an AcroForm value set and annotation list
//! (ISO 19444-1).  The writer exports AcroForm fields (the original
//! [`export`]/[`parse`] API, still available for field-only callers) and the
//! common annotation subtypes in [`crate::annot_model::AnnotSubtype`]:
//! `Text`, `Link`, `Highlight`, `Underline`, `StrikeOut`, `Squiggly`,
//! `Square`, `Circle`, `Line`, `Polygon`, `PolyLine`, `Ink`, `Caret`,
//! `Stamp` and `FreeText`.  Other subtypes (widgets, popups, redaction) are
//! ignored.
//!
//! # Schema subset
//!
//! The document-level API ([`export_document`], [`parse_document`]) emits
//! the standard XFDF lower-case annotation element names inside `<annots>`
//! and a deterministic attribute subset:
//!
//! - `page` (0-based, per XFDF), `rect` (`x0,y0,x1,y1`, PDF user-space
//!   points), `name` (`/NM`), `title` (`/T` author), `subject` (`/Subj`),
//!   `date` (`/M`), `icon` (`/Name`), `flags` (decimal, though names such as
//!   `print,locked` and hex/boolean forms are accepted on input), `color`
//!   (`#rrggbb`), `interior-color` (`/IC`), `opacity` (`/CA`), `width`
//!   (`/BS /W`), `style` (`solid`, `dashed`, `beveled`, `inset`,
//!   `underline`), `text-color`, `border-color` (`/MK /BC`).
//! - `contents` is written as both the attribute and the standard
//!   `<contents>` child element; both forms are accepted on input.
//! - Markup geometry is written as `coords` and its `quadpoints` alias (raw
//!   `/QuadPoints` numbers, PDF user-space points).  `Line` writes `line`
//!   plus `start`/`end`; `Polygon`/`PolyLine` write `vertices` and a
//!   `<vertices>` child; `Ink` writes an `<inklist>` child with one
//!   `<gesture>` per stroke and an `inklist` attribute.  `Link` writes `url`.
//!   `FreeText` writes `da` (and a `<defaultappearance>` child),
//!   `font-size` and `alignment` (0 left, 1 centre, 2 right).
//! - Geometry in `torcular_content::Annotation` is converted from the read
//!   model's micro-point `/Rect` and `/QuadPoints` to PDF points; the writer
//!   model already stores PDF points.  All XFDF geometry is in PDF user-space
//!   points.
//!
//! Import matches an existing indirect annotation on the same page by its
//! `/NM` name (and subtype) and updates only the changed keys through the
//! shared annotation model, regenerating the appearance when style, geometry
//! or content changed.  An annotation without a `/NM` is exported without a
//! `name` attribute, so importing it creates a new annotation (no stable
//! identity exists to match); exporting and re-importing the same document
//! otherwise updates in place instead of duplicating.
//!
//! Fields and annotations are applied in one transaction by
//! [`write_with_xfdf`]: the source bytes are kept as a prefix when
//! `incremental` is true and the writer can append a revision.  Unknown field
//! names are ignored.

use std::collections::HashSet;

use quick_xml::events::Event;
use quick_xml::Reader;
use torcular_content::forms::{FieldType, FormField};
use torcular_syntax::lopdf::ObjectId;
use torcular_syntax::{Document, Object, PdfFile};

use crate::annot_model::{
    create_annotation, read_annotation, update_annotation, AnnotEdit, AnnotSubtype, AnnotError,
    NewAnnotation,
};
use crate::formfill::FieldValue;

/// Parsed XFDF document: field values plus supported annotations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct XfdfDocument {
    pub fields: Vec<FieldValue>,
    pub annotations: Vec<torcular_content::Annotation>,
}

/// Public annotation type accepted and returned by the document-level XFDF
/// API; it is the shared content read model.
pub type XfdfAnnotation = torcular_content::Annotation;

/// One annotation from XFDF, in PDF user-space points.
///
/// `page` is the 1-based document page (the XML `page` attribute is 0-based).
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedAnnotation {
    pub page: u32,
    pub subtype: AnnotSubtype,
    pub rect: [f32; 4],
    /// `/NM` unique name.  `None` means the annotation cannot be matched on
    /// import and creates a new annotation.
    pub name: Option<String>,
    /// `/T` author (`title` attribute).
    pub author: Option<String>,
    pub subject: Option<String>,
    /// `/M` modification date.
    pub date: Option<String>,
    /// `/Name` icon for `Text` and `Stamp`.
    pub icon: Option<String>,
    pub contents: Option<String>,
    pub color: Option<[f32; 3]>,
    pub fill_color: Option<[f32; 3]>,
    pub opacity: Option<f32>,
    pub flags: Option<u32>,
    /// Raw `/QuadPoints` corner pairs in PDF user-space points.
    pub quad_points: Vec<[f32; 2]>,
    /// `/L` for `Line`: `[x0, y0, x1, y1]`.
    pub line: Option<[f32; 4]>,
    /// `/Vertices` for `Polygon`/`PolyLine`.
    pub vertices: Vec<[f32; 2]>,
    /// `/LE` line endings.
    pub line_endings: Option<[String; 2]>,
    /// `/InkList` strokes.
    pub strokes: Vec<Vec<[f32; 2]>>,
    /// `/A /URI` target for `Link`.
    pub uri: Option<String>,
    /// Raw `/DA` default appearance string for `FreeText`.
    pub default_appearance: Option<String>,
    /// Text colour parsed from `/DA` / `text-color`.
    pub text_color: Option<[f32; 3]>,
    /// `/DA` font size in points.
    pub font_size: Option<f32>,
    /// `/Q` alignment for `FreeText`.
    pub alignment: Option<u8>,
    pub border_width: Option<f32>,
    /// Canonical border style (`solid`, `dashed`, `beveled`, `inset`,
    /// `underline`).
    pub border_style: Option<String>,
    pub border_dash: Vec<f32>,
    /// `/MK /BC` border colour for `FreeText`.
    pub border_color: Option<[f32; 3]>,
}

impl Default for ParsedAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            subtype: AnnotSubtype::Text,
            rect: [0.0; 4],
            name: None,
            author: None,
            subject: None,
            date: None,
            icon: None,
            contents: None,
            color: None,
            fill_color: None,
            opacity: None,
            flags: None,
            quad_points: Vec::new(),
            line: None,
            vertices: Vec::new(),
            line_endings: None,
            strokes: Vec::new(),
            uri: None,
            default_appearance: None,
            text_color: None,
            font_size: None,
            alignment: None,
            border_width: None,
            border_style: None,
            border_dash: Vec::new(),
            border_color: None,
        }
    }
}

impl ParsedAnnotation {
    fn from_content(annotation: &torcular_content::Annotation) -> Option<ParsedAnnotation> {
        let subtype = AnnotSubtype::parse(&annotation.subtype)?;
        let rect = annotation.rect?;
        Some(ParsedAnnotation {
            page: annotation.page,
            subtype,
            rect: [
                micro_to_points(rect.left),
                micro_to_points(rect.bottom),
                micro_to_points(rect.right),
                micro_to_points(rect.top),
            ],
            name: annotation.name.clone(),
            author: annotation.author.clone(),
            subject: annotation.subject.clone(),
            date: annotation.modification_date.clone(),
            icon: annotation.icon.clone(),
            contents: annotation.contents.clone(),
            color: annotation.color,
            fill_color: annotation.fill_color,
            opacity: annotation.opacity,
            flags: Some(annotation.flags),
            quad_points: annotation
                .quad_points
                .iter()
                .map(|[x, y]| [micro_to_points(*x), micro_to_points(*y)])
                .collect(),
            line: annotation.line,
            vertices: annotation.vertices.clone(),
            line_endings: annotation.line_endings.clone(),
            strokes: annotation.strokes.clone(),
            uri: annotation.uri.clone(),
            default_appearance: annotation.default_appearance.clone(),
            text_color: annotation.text_color,
            font_size: annotation.font_size,
            alignment: annotation.alignment,
            border_width: annotation.border_width,
            border_style: annotation
                .border_style
                .as_deref()
                .and_then(canonical_border_style),
            border_dash: annotation.border_dash.clone(),
            border_color: annotation.border_color,
        })
    }

    fn to_content(self) -> torcular_content::Annotation {
        let to_micro = |value: f32| (f64::from(value) * 1_000_000.0).round() as i64;
        let rect = normalize_rect(self.rect).map(|rect| {
            torcular_layout::Rect::new(
                to_micro(rect[0]),
                to_micro(rect[1]),
                to_micro(rect[2]),
                to_micro(rect[3]),
            )
        });
        torcular_content::Annotation {
            id: None,
            page: self.page,
            subtype: self.subtype.as_str().to_string(),
            rect,
            contents: self.contents,
            author: self.author,
            subject: self.subject,
            name: self.name,
            flags: self.flags.unwrap_or(0),
            opacity: self.opacity,
            has_appearance: false,
            color: self.color,
            fill_color: self.fill_color,
            uri: self.uri,
            border_width: self.border_width,
            border_style: self
                .border_style
                .as_deref()
                .and_then(canonical_border_style),
            border_dash: self.border_dash,
            border_radii: None,
            quad_points: self
                .quad_points
                .iter()
                .map(|[x, y]| [to_micro(*x), to_micro(*y)])
                .collect(),
            line: self.line,
            vertices: self.vertices,
            line_endings: self.line_endings,
            strokes: self.strokes,
            icon: self.icon,
            default_appearance: self.default_appearance,
            text_color: self.text_color,
            font_size: self.font_size,
            alignment: self.alignment,
            border_color: self.border_color,
            modification_date: self.date,
        }
    }
}

fn micro_to_points(value: i64) -> f32 {
    (value as f64 / 1_000_000.0) as f32
}

/// Serialises only the field values as XFDF.  Fields without a value (and
/// buttons with no current appearance state) are omitted; read-only fields are
/// kept because the value is still part of the document state.
pub fn export(fields: &[FormField]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">\n<fields>\n",
    );
    write_fields(&mut out, fields);
    out.push_str("</fields>\n</xfdf>\n");
    out
}

fn write_fields(out: &mut String, fields: &[FormField]) {
    for field in fields {
        let values = field_values(field);
        if values.is_empty() {
            continue;
        }
        out.push_str("<field name=\"");
        escape_attr(out, &field.name);
        out.push_str("\">");
        for value in values {
            out.push_str("<value>");
            escape_text(out, value);
            out.push_str("</value>");
        }
        out.push_str("</field>\n");
    }
}

/// Serialises AcroForm fields plus supported annotations as XFDF.  When
/// `annotations` contains no supported subtype, the output is byte-identical
/// to [`export`] (no `<annots>` element).
pub fn export_document(
    fields: &[FormField],
    annotations: &[torcular_content::Annotation],
) -> String {
    let annotations: Vec<ParsedAnnotation> = annotations
        .iter()
        .filter_map(ParsedAnnotation::from_content)
        .collect();
    if annotations.is_empty() {
        return export(fields);
    }
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">\n<fields>\n",
    );
    write_fields(&mut out, fields);
    out.push_str("</fields>\n<annots>\n");
    for annotation in &annotations {
        write_annotation(&mut out, annotation);
    }
    out.push_str("</annots>\n</xfdf>\n");
    out
}

fn write_annotation(out: &mut String, annotation: &ParsedAnnotation) {
    let tag = annotation.subtype.as_str().to_ascii_lowercase();
    out.push('<');
    out.push_str(&tag);
    push_attr_str(out, "page", &annotation.page.saturating_sub(1).to_string());
    let rect = normalize_rect(annotation.rect).unwrap_or(annotation.rect);
    push_attr_str(out, "rect", &format_rect(&rect));
    if let Some(name) = &annotation.name {
        push_attr_str(out, "name", name);
    }
    if let Some(author) = &annotation.author {
        push_attr_str(out, "title", author);
    }
    if let Some(subject) = &annotation.subject {
        push_attr_str(out, "subject", subject);
    }
    if let Some(date) = &annotation.date {
        push_attr_str(out, "date", date);
    }
    if let Some(icon) = &annotation.icon {
        push_attr_str(out, "icon", icon);
    }
    if let Some(flags) = annotation.flags {
        push_attr_str(out, "flags", &flags.to_string());
    }
    if let Some(color) = annotation.color {
        push_attr_str(out, "color", &format_colour(color));
    }
    if let Some(color) = annotation.fill_color {
        push_attr_str(out, "interior-color", &format_colour(color));
    }
    if let Some(opacity) = annotation.opacity {
        push_attr_str(out, "opacity", &fmt_num(opacity.clamp(0.0, 1.0)));
    }
    if let Some(width) = annotation.border_width {
        push_attr_str(out, "width", &fmt_num(width.max(0.0)));
    }
    if let Some(style) = &annotation.border_style {
        let canonical =
            canonical_border_style(style).unwrap_or_else(|| style.to_ascii_lowercase());
        push_attr_str(out, "style", &canonical);
    }
    if !annotation.border_dash.is_empty() {
        push_attr_str(out, "dash", &format_numbers(annotation.border_dash.iter().copied()));
    }
    if let Some(color) = annotation.border_color {
        push_attr_str(out, "border-color", &format_colour(color));
    }
    if let Some(color) = annotation.text_color {
        push_attr_str(out, "text-color", &format_colour(color));
    }
    if let Some(size) = annotation.font_size {
        push_attr_str(out, "font-size", &fmt_num(size));
    }
    if let Some(alignment) = annotation.alignment {
        push_attr_str(out, "alignment", &alignment.min(2).to_string());
    }
    if let Some(da) = &annotation.default_appearance {
        push_attr_str(out, "da", da);
        push_attr_str(out, "defaultappearance", da);
    }
    if let Some(contents) = &annotation.contents {
        push_attr_str(out, "contents", contents);
    }

    let mut children = String::new();
    match annotation.subtype {
        AnnotSubtype::Highlight
        | AnnotSubtype::Underline
        | AnnotSubtype::StrikeOut
        | AnnotSubtype::Squiggly => {
            let quads = if annotation.quad_points.is_empty() {
                rect_quad_points(&rect)
            } else {
                annotation.quad_points.clone()
            };
            let coords = format_points_flat(&quads);
            push_attr_str(out, "coords", &coords);
            push_attr_str(out, "quadpoints", &coords);
        }
        AnnotSubtype::Line => {
            let line = annotation
                .line
                .unwrap_or([rect[0], rect[1], rect[2], rect[3]]);
            push_attr_str(out, "line", &format_numbers(line));
            push_attr_str(out, "start", &format_numbers([line[0], line[1]]));
            push_attr_str(out, "end", &format_numbers([line[2], line[3]]));
        }
        AnnotSubtype::Polygon | AnnotSubtype::PolyLine => {
            if !annotation.vertices.is_empty() {
                let vertices = format_points_semicolon(&annotation.vertices);
                push_attr_str(out, "vertices", &vertices);
                children.push_str("<vertices>");
                escape_text(&mut children, &vertices);
                children.push_str("</vertices>");
            }
        }
        AnnotSubtype::Ink => {
            if !annotation.strokes.is_empty() {
                let attribute = annotation
                    .strokes
                    .iter()
                    .map(|stroke| format_points_space(stroke))
                    .collect::<Vec<_>>()
                    .join(";");
                push_attr_str(out, "inklist", &attribute);
                children.push_str("<inklist>");
                for stroke in &annotation.strokes {
                    children.push_str("<gesture>");
                    escape_text(&mut children, &format_points_semicolon(stroke));
                    children.push_str("</gesture>");
                }
                children.push_str("</inklist>");
            }
        }
        AnnotSubtype::Link => {
            if let Some(uri) = &annotation.uri {
                push_attr_str(out, "url", uri);
            }
        }
        AnnotSubtype::FreeText => {
            if let Some(da) = &annotation.default_appearance {
                children.push_str("<defaultappearance>");
                escape_text(&mut children, da);
                children.push_str("</defaultappearance>");
            }
        }
        _ => {}
    }
    if let Some(endings) = &annotation.line_endings {
        push_attr_str(out, "head", &endings[0]);
        push_attr_str(out, "tail", &endings[1]);
    }
    if let Some(contents) = &annotation.contents {
        children.push_str("<contents>");
        escape_text(&mut children, contents);
        children.push_str("</contents>");
    }
    if children.is_empty() {
        out.push_str("/>\n");
    } else {
        out.push('>');
        out.push_str(&children);
        out.push_str("</");
        out.push_str(&tag);
        out.push_str(">\n");
    }
}

fn push_attr_str(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    escape_attr(out, value);
    out.push('"');
}

fn format_rect(rect: &[f32; 4]) -> String {
    format_numbers(rect.iter().copied())
}

fn format_numbers(values: impl IntoIterator<Item = f32>) -> String {
    values
        .into_iter()
        .map(fmt_num)
        .collect::<Vec<_>>()
        .join(",")
}

fn format_points_flat(points: &[[f32; 2]]) -> String {
    format_numbers(points.iter().flat_map(|point| [point[0], point[1]]))
}

fn format_points_semicolon(points: &[[f32; 2]]) -> String {
    points
        .iter()
        .map(|point| format!("{},{}", fmt_num(point[0]), fmt_num(point[1])))
        .collect::<Vec<_>>()
        .join(";")
}

fn format_points_space(points: &[[f32; 2]]) -> String {
    points
        .iter()
        .map(|point| format!("{},{}", fmt_num(point[0]), fmt_num(point[1])))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_colour(colour: [f32; 3]) -> String {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        channel(colour[0]),
        channel(colour[1]),
        channel(colour[2])
    )
}

fn fmt_num(value: f32) -> String {
    if !value.is_finite() {
        return "0".to_string();
    }
    let value = if value == 0.0 { 0.0 } else { value };
    format!("{value}")
}

fn field_values(field: &FormField) -> Vec<&str> {
    if field.field_type == FieldType::Choice && field.choice_is_multi {
        let selected: Vec<&str> = field
            .selected_indices
            .iter()
            .filter_map(|index| field.options.get(*index).map(String::as_str))
            .collect();
        if !selected.is_empty() {
            return selected;
        }
    }
    if let Some(value) = field.value.as_deref() {
        return vec![value];
    }
    if field.field_type == FieldType::Button {
        // A radio group has one widget per choice: prefer the checked one,
        // not whichever widget happens to be first.
        let checked = field.widgets.iter().find_map(|widget| {
            widget
                .current_state
                .as_deref()
                .filter(|state| *state != "Off")
        });
        if let Some(state) = checked {
            return vec![state];
        }
        return field
            .widgets
            .iter()
            .find_map(|widget| widget.current_state.as_deref())
            .into_iter()
            .collect();
    }
    Vec::new()
}

/// Parses an XFDF field set.  Nested field names use the XFDF `name`
/// attribute verbatim; the first value of a multi-valued field wins because
/// the writer's choice fill takes one export value.
pub fn parse(xml: &str) -> Result<Vec<FieldValue>, String> {
    parse_document(xml).map(|document| document.fields)
}

/// Parses an XFDF document into field values and supported annotations.
/// Malformed XML is an error; unsupported annotation elements are ignored.
pub fn parse_document(xml: &str) -> Result<XfdfDocument, String> {
    let root = parse_xml_tree(xml)?;
    let mut fields = Vec::new();
    collect_fields(&root, &mut fields);
    let mut annotations = Vec::new();
    for child in &root.children {
        if child.name == "annots" {
            for node in &child.children {
                if let Some(annotation) = parse_annotation(node) {
                    annotations.push(annotation.to_content());
                }
            }
        }
    }
    Ok(XfdfDocument {
        fields,
        annotations,
    })
}

struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn attr(&self, names: &[&str]) -> Option<&str> {
        names.iter().find_map(|wanted| {
            self.attrs
                .iter()
                .find(|(key, _)| key == wanted)
                .map(|(_, value)| value.as_str())
        })
    }

    fn child(&self, names: &[&str]) -> Option<&XmlNode> {
        self.children
            .iter()
            .find(|child| names.contains(&child.name.as_str()))
    }
}

fn parse_xml_tree(xml: &str) -> Result<XmlNode, String> {
    const MAX_DEPTH: usize = 512;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut roots = Vec::new();
    let mut stack: Vec<XmlNode> = Vec::new();
    loop {
        match reader.read_event().map_err(|error| error.to_string())? {
            Event::Start(event) => {
                let node = node_from_start(&event)?;
                if stack.len() >= MAX_DEPTH {
                    return Err("XFDF nests XML elements too deep".to_string());
                }
                stack.push(node);
            }
            Event::Empty(event) => {
                let node = node_from_start(&event)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => roots.push(node),
                }
            }
            Event::End(event) => {
                let name = event.local_name().as_ref().to_ascii_lowercase();
                let Some(node) = stack.pop() else {
                    return Err(format!("unexpected closing tag </{name}>"));
                };
                if node.name != name {
                    return Err(format!("mismatched closing tag </{name}> for <{}>", node.name));
                }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => roots.push(node),
                }
            }
            Event::Text(event) => {
                if let Some(node) = stack.last_mut() {
                    let raw = event.into_inner();
                    let text =
                        quick_xml::escape::unescape(&raw).map_err(|error| error.to_string())?;
                    node.text.push_str(&text);
                }
            }
            Event::CData(event) => {
                if let Some(node) = stack.last_mut() {
                    let text = event.into_inner();
                    node.text.push_str(&text);
                }
            }
            Event::GeneralRef(event) => {
                if let Some(node) = stack.last_mut() {
                    let reference = event.into_inner();
                    if let Some(text) = resolve_reference(&reference) {
                        node.text.push_str(&text);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("unexpected end of XML".to_string());
    }
    roots
        .into_iter()
        .next()
        .ok_or_else(|| "empty XML document".to_string())
}

fn node_from_start(event: &quick_xml::events::BytesStart<'_>) -> Result<XmlNode, String> {
    let name = event.local_name().as_ref().to_ascii_lowercase();
    let mut attrs = Vec::new();
    for attribute in event.attributes() {
        let attribute = attribute.map_err(|error| error.to_string())?;
        let key = attribute.key.local_name().as_ref().to_ascii_lowercase();
        let value = attribute
            .unescape_value()
            .map_err(|error| error.to_string())?
            .into_owned();
        attrs.push((key, value));
    }
    Ok(XmlNode {
        name,
        attrs,
        text: String::new(),
        children: Vec::new(),
    })
}

fn collect_fields(node: &XmlNode, out: &mut Vec<FieldValue>) {
    for child in &node.children {
        if child.name == "field" {
            parse_field(child, out);
        } else if child.name != "annots" {
            collect_fields(child, out);
        }
    }
}

fn parse_field(node: &XmlNode, out: &mut Vec<FieldValue>) {
    let name = node.attr(&["name"]).unwrap_or("").to_string();
    let mut value: Option<String> = None;
    for child in &node.children {
        if child.name == "value" {
            let target = value.get_or_insert_with(String::new);
            target.push_str(&child.text);
        }
    }
    if let Some(text) = value {
        if !name.is_empty() {
            out.push(FieldValue { name, value: text });
        }
    }
    for child in &node.children {
        if child.name == "field" {
            parse_field(child, out);
        }
    }
}

fn parse_subtype_tag(tag: &str) -> Option<AnnotSubtype> {
    Some(match tag {
        "text" => AnnotSubtype::Text,
        "link" => AnnotSubtype::Link,
        "highlight" => AnnotSubtype::Highlight,
        "underline" => AnnotSubtype::Underline,
        "strikeout" | "strike-out" | "strike_out" => AnnotSubtype::StrikeOut,
        "squiggly" => AnnotSubtype::Squiggly,
        "square" => AnnotSubtype::Square,
        "circle" => AnnotSubtype::Circle,
        "line" => AnnotSubtype::Line,
        "polygon" => AnnotSubtype::Polygon,
        "polyline" | "poly-line" | "poly_line" => AnnotSubtype::PolyLine,
        "ink" => AnnotSubtype::Ink,
        "caret" => AnnotSubtype::Caret,
        "stamp" => AnnotSubtype::Stamp,
        "freetext" | "free-text" | "free_text" => AnnotSubtype::FreeText,
        _ => return None,
    })
}

fn parse_annotation(node: &XmlNode) -> Option<ParsedAnnotation> {
    let subtype = parse_subtype_tag(&node.name)?;
    let page = node
        .attr(&["page"])
        .and_then(parse_u32)
        .unwrap_or(0)
        .checked_add(1)?;
    let rect_attr = node
        .attr(&["rect"])
        .map(parse_number_list)
        .filter(|values| values.len() >= 4)
        .map(|values| normalize_rect([values[0], values[1], values[2], values[3]]))
        .flatten();
    let mut quad_points = node
        .attr(&["coords", "quadpoints", "quad-points"])
        .map(parse_number_list)
        .or_else(|| {
            node.child(&["quadpoints", "coords", "quad-points"])
                .map(|child| parse_number_list(&child.text))
        })
        .map(|values| points_from_numbers(&values))
        .unwrap_or_default();
    let mut line = parse_line_attr(node);
    let mut vertices = node
        .attr(&["vertices", "points"])
        .map(parse_points)
        .filter(|points| !points.is_empty())
        .or_else(|| {
            node.child(&["vertices", "points"])
                .map(|child| parse_points(&child.text))
                .filter(|points| !points.is_empty())
        })
        .unwrap_or_default();
    if radio_markup(subtype) && quad_points.is_empty() {
        if let Some(rect) = rect_attr {
            quad_points = rect_quad_points(&rect);
        }
    }
    if subtype == AnnotSubtype::Line && line.is_none() {
        if let Some(rect) = rect_attr {
            line = Some([rect[0], rect[1], rect[2], rect[3]]);
        }
    }
    if matches!(subtype, AnnotSubtype::Polygon | AnnotSubtype::PolyLine) && vertices.len() < 2 {
        if let Some(rect) = rect_attr {
            vertices = if subtype == AnnotSubtype::Polygon {
                vec![
                    [rect[0], rect[1]],
                    [rect[2], rect[1]],
                    [rect[2], rect[3]],
                    [rect[0], rect[3]],
                ]
            } else {
                vec![[rect[0], rect[1]], [rect[2], rect[3]]]
            };
        }
    }
    let rect = rect_attr
        .or_else(|| bbox_of_geometry(&quad_points, line, &vertices))
        .and_then(normalize_rect)?;
    let contents = node
        .child(&["contents"])
        .map(|child| child.text.clone())
        .or_else(|| node.attr(&["contents"]).map(str::to_string));
    let default_appearance = node
        .child(&["defaultappearance", "default-appearance", "da"])
        .map(|child| child.text.clone())
        .or_else(|| {
            node.attr(&["da", "defaultappearance", "default-appearance"])
                .map(str::to_string)
        })
        .filter(|da| !da.is_empty());
    let mut text_color = node
        .attr(&["text-color", "textcolor", "font-color", "fontcolor"])
        .and_then(parse_colour);
    let mut font_size = node
        .attr(&["font-size", "fontsize", "size"])
        .and_then(parse_number)
        .map(|value| value as f32)
        .filter(|value| *value > 0.0);
    if let Some(da) = &default_appearance {
        let style = crate::annotation::parse_default_appearance(da);
        if text_color.is_none() {
            text_color = style.colour;
        }
        if font_size.is_none() && style.size > 0.0 {
            font_size = Some(style.size);
        }
    }
    let line_endings = parse_line_endings(node);
    let strokes = parse_strokes(node);
    let uri = node
        .attr(&["url", "uri"])
        .map(str::to_string)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            node.child(&["url", "uri"])
                .map(|child| child.text.trim().to_string())
                .filter(|value| !value.is_empty())
        });
    Some(ParsedAnnotation {
        page,
        subtype,
        rect,
        name: node
            .attr(&["name", "nm"])
            .map(str::to_string)
            .filter(|name| !name.is_empty()),
        author: node
            .attr(&["title", "author"])
            .or_else(|| node.child(&["title", "author"]).map(|child| child.text.as_str()))
            .map(str::to_string),
        subject: node
            .attr(&["subject"])
            .or_else(|| node.child(&["subject"]).map(|child| child.text.as_str()))
            .map(str::to_string),
        date: node
            .attr(&["date", "moddate"])
            .map(str::to_string)
            .filter(|date| !date.is_empty()),
        icon: node
            .attr(&["icon"])
            .map(str::to_string)
            .filter(|icon| !icon.is_empty()),
        contents,
        color: node
            .attr(&["color", "stroke-color", "c"])
            .and_then(parse_colour),
        fill_color: node
            .attr(&["interior-color", "fill-color", "fillcolor", "fill", "ic"])
            .and_then(parse_colour),
        opacity: node.attr(&["opacity", "ca"]).and_then(parse_opacity),
        flags: node.attr(&["flags", "f"]).and_then(parse_flags),
        quad_points,
        line,
        vertices,
        line_endings,
        strokes,
        uri,
        default_appearance,
        text_color,
        font_size,
        alignment: node
            .attr(&["alignment", "align", "q"])
            .and_then(parse_u32)
            .map(|value| value.min(2) as u8),
        border_width: node
            .attr(&["width", "border-width", "line-width", "bw"])
            .and_then(parse_number)
            .filter(|value| value.is_finite())
            .map(|value| (value as f32).clamp(0.0, 100.0)),
        border_style: node
            .attr(&["style", "border-style"])
            .and_then(canonical_border_style),
        border_dash: node
            .attr(&["dash", "border-dash", "dashes"])
            .map(parse_number_list)
            .unwrap_or_default(),
        border_color: node
            .attr(&["border-color", "bordercolor"])
            .and_then(parse_colour),
    })
}

fn radio_markup(subtype: AnnotSubtype) -> bool {
    matches!(
        subtype,
        AnnotSubtype::Highlight
            | AnnotSubtype::Underline
            | AnnotSubtype::StrikeOut
            | AnnotSubtype::Squiggly
    )
}

fn parse_line_attr(node: &XmlNode) -> Option<[f32; 4]> {
    if let Some(values) = node.attr(&["line"]).map(parse_number_list) {
        if values.len() >= 4 {
            return Some([values[0], values[1], values[2], values[3]]);
        }
    }
    if let (Some(start), Some(end)) = (node.attr(&["start"]), node.attr(&["end"])) {
        let start = parse_number_list(start);
        let end = parse_number_list(end);
        if start.len() >= 2 && end.len() >= 2 {
            return Some([start[0], start[1], end[0], end[1]]);
        }
    }
    node.child(&["line"])
        .map(|child| parse_number_list(&child.text))
        .filter(|values| values.len() >= 4)
        .map(|values| [values[0], values[1], values[2], values[3]])
}

fn parse_line_endings(node: &XmlNode) -> Option<[String; 2]> {
    let head = node.attr(&["head"]).map(str::to_string);
    let tail = node.attr(&["tail"]).map(str::to_string);
    if head.is_some() || tail.is_some() {
        return Some([
            head.unwrap_or_else(|| "None".to_string()),
            tail.unwrap_or_else(|| "None".to_string()),
        ]);
    }
    let raw = node
        .attr(&["line-endings", "lineendings"])
        .map(str::to_string)
        .or_else(|| node.child(&["lineendings"]).map(|child| child.text.clone()))?;
    let mut parts = raw
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|part| !part.is_empty());
    let first = parts.next().unwrap_or("None").to_string();
    let second = parts.next().unwrap_or("None").to_string();
    Some([first, second])
}

fn parse_strokes(node: &XmlNode) -> Vec<Vec<[f32; 2]>> {
    let mut strokes = Vec::new();
    if let Some(attr) = node.attr(&["inklist", "strokes", "ink-list"]) {
        if attr.contains(';') {
            for gesture in attr.split(';') {
                let points = parse_points(gesture);
                if !points.is_empty() {
                    strokes.push(points);
                }
            }
        } else {
            let points = parse_points(attr);
            if !points.is_empty() {
                strokes.push(points);
            }
        }
    }
    if let Some(list) = node.child(&["inklist", "ink-list"]) {
        let mut gestures = Vec::new();
        for child in &list.children {
            if matches!(child.name.as_str(), "gesture" | "stroke") {
                let points = parse_points(&child.text);
                if !points.is_empty() {
                    gestures.push(points);
                }
            }
        }
        if gestures.is_empty() && !list.text.trim().is_empty() {
            let points = parse_points(&list.text);
            if !points.is_empty() {
                gestures.push(points);
            }
        }
        if !gestures.is_empty() {
            strokes = gestures;
        }
    }
    strokes
}

fn parse_u32(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(hex) = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .or_else(|| text.strip_prefix('#'))
    {
        return u32::from_str_radix(hex, 16).ok();
    }
    text.parse::<u32>()
        .ok()
        .or_else(|| text.parse::<i64>().ok().filter(|v| *v >= 0).map(|v| v as u32))
}

fn parse_number(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(hex) = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .or_else(|| text.strip_prefix('#'))
    {
        let value = u64::from_str_radix(hex, 16).ok()?;
        return Some(value as f64);
    }
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn parse_number_list(text: &str) -> Vec<f32> {
    text.split(|ch: char| ch == ',' || ch == ';' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
        .filter_map(|token| parse_number(token).map(|value| value as f32))
        .filter(|value| value.is_finite())
        .collect()
}

fn points_from_numbers(values: &[f32]) -> Vec<[f32; 2]> {
    values
        .chunks_exact(2)
        .map(|pair| [pair[0], pair[1]])
        .collect()
}

fn parse_points(text: &str) -> Vec<[f32; 2]> {
    let mut points = Vec::new();
    if text.contains(';') {
        for segment in text.split(';') {
            points.extend(points_from_numbers(&parse_number_list(segment)));
        }
    } else {
        points.extend(points_from_numbers(&parse_number_list(text)));
    }
    points
}

fn parse_colour(text: &str) -> Option<[f32; 3]> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(hex) = text
        .strip_prefix('#')
        .or_else(|| text.strip_prefix("0x"))
        .or_else(|| text.strip_prefix("0X"))
    {
        if hex.len() == 3 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let channel = |index: usize| {
                let digit = hex.as_bytes().get(index).copied()? as char;
                let value = digit.to_digit(16)? as f32;
                Some(value * 17.0 / 255.0)
            };
            return Some([channel(0)?, channel(1)?, channel(2)?]);
        }
        if matches!(hex.len(), 6 | 8) && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let channel = |index: usize| {
                let slice = hex.get(index..index + 2)?;
                u8::from_str_radix(slice, 16).ok().map(|value| value as f32 / 255.0)
            };
            return Some([channel(0)?, channel(2)?, channel(4)?]);
        }
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .or_else(|| lower.strip_prefix("rgba("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
        if parts.len() < 3 {
            return None;
        }
        let channel = |part: &str| -> Option<f32> {
            if let Some(percent) = part.strip_suffix('%') {
                let value = parse_number(percent)? as f32 / 100.0;
                Some(value.clamp(0.0, 1.0))
            } else {
                let value = parse_number(part)? as f32;
                Some(if value > 1.0 {
                    (value / 255.0).clamp(0.0, 1.0)
                } else {
                    value.clamp(0.0, 1.0)
                })
            }
        };
        return Some([channel(parts[0])?, channel(parts[1])?, channel(parts[2])?]);
    }
    let values = parse_number_list(text);
    let channel = |value: f32| -> f32 {
        if value > 1.0 {
            (value / 255.0).clamp(0.0, 1.0)
        } else {
            value.clamp(0.0, 1.0)
        }
    };
    match values.len() {
        1 => Some([channel(values[0]); 3]),
        3 => Some([channel(values[0]), channel(values[1]), channel(values[2])]),
        4 => {
            let (c, m, y, k) = (
                channel(values[0]),
                channel(values[1]),
                channel(values[2]),
                channel(values[3]),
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

fn parse_opacity(text: &str) -> Option<f32> {
    let text = text.trim();
    match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Some(1.0),
        "false" | "no" | "off" => return Some(0.0),
        _ => {}
    }
    let value = if let Some(percent) = text.strip_suffix('%') {
        parse_number(percent)? / 100.0
    } else {
        parse_number(text)?
    };
    Some((value as f32).clamp(0.0, 1.0))
}

fn parse_flags(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Some(4),
        "false" | "no" | "off" => return Some(0),
        _ => {}
    }
    if let Some(value) = parse_u32(text) {
        return Some(value);
    }
    let mut flags = 0u32;
    let mut recognized = false;
    for token in text.split(|ch: char| ch == ',' || ch == ';' || ch == '|' || ch.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(value) = parse_u32(token) {
            flags |= value;
            recognized = true;
            continue;
        }
        let normalized = token.to_ascii_lowercase().replace(['_', '-'], "");
        let bit = match normalized.as_str() {
            "invisible" => 1,
            "hidden" => 2,
            "print" => 4,
            "nozoom" => 8,
            "norotate" => 16,
            "noview" => 32,
            "readonly" => 64,
            "locked" => 128,
            "togglenoview" => 256,
            "none" | "default" => 0,
            _ => continue,
        };
        flags |= bit;
        recognized = true;
    }
    recognized.then_some(flags)
}

fn normalize_rect(rect: [f32; 4]) -> Option<[f32; 4]> {
    if !rect.iter().all(|value| value.is_finite()) {
        return None;
    }
    let normalized = [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ];
    (normalized[2] > normalized[0] && normalized[3] > normalized[1]).then_some(normalized)
}

fn bbox_of_geometry(
    quads: &[[f32; 2]],
    line: Option<[f32; 4]>,
    vertices: &[[f32; 2]],
) -> Option<[f32; 4]> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut point = |x: f32, y: f32| {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    };
    for [x, y] in quads {
        point(*x, *y);
    }
    for [x, y] in vertices {
        point(*x, *y);
    }
    if let Some(line) = line {
        point(line[0], line[1]);
        point(line[2], line[3]);
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    if max_x <= min_x {
        min_x -= 0.5;
        max_x += 0.5;
    }
    if max_y <= min_y {
        min_y -= 0.5;
        max_y += 0.5;
    }
    Some([min_x, min_y, max_x, max_y])
}

fn rect_quad_points(rect: &[f32; 4]) -> Vec<[f32; 2]> {
    vec![
        [rect[0], rect[3]],
        [rect[2], rect[3]],
        [rect[0], rect[1]],
        [rect[2], rect[1]],
    ]
}

fn canonical_border_style(style: &str) -> Option<String> {
    let style = style.trim().to_ascii_lowercase();
    let canonical = match style.as_str() {
        "s" | "solid" => "solid",
        "d" | "dashed" => "dashed",
        "b" | "beveled" => "beveled",
        "i" | "inset" => "inset",
        "u" | "underline" => "underline",
        _ => return None,
    };
    Some(canonical.to_string())
}

fn border_style_letter(style: &str) -> String {
    match canonical_border_style(style).as_deref() {
        Some("dashed") => "D".to_string(),
        Some("beveled") => "B".to_string(),
        Some("inset") => "I".to_string(),
        Some("underline") => "U".to_string(),
        _ => "S".to_string(),
    }
}

/// Applies parsed annotations to a document in memory.  Existing indirect
/// annotations on the same page with the same `/NM` name and subtype are
/// updated in place; others are created and attached to their page.
pub fn apply_annotations(
    document: &mut Document,
    annotations: &[torcular_content::Annotation],
) -> Result<(), String> {
    for annotation in annotations {
        if let Some(annotation) = ParsedAnnotation::from_content(annotation) {
            apply_annotation(document, &annotation)?;
        }
    }
    Ok(())
}

fn apply_annotation(document: &mut Document, annotation: &ParsedAnnotation) -> Result<(), String> {
    if annotation.page == 0 || !document.get_pages().contains_key(&annotation.page) {
        return Ok(());
    }
    let rect = match normalize_rect(annotation.rect) {
        Some(rect) => rect,
        None => return Ok(()),
    };
    let existing = annotation
        .name
        .as_deref()
        .and_then(|name| find_existing_annotation(document, annotation.page, name, annotation.subtype));
    if let Some(id) = existing {
        if annotation.subtype == AnnotSubtype::FreeText {
            update_free_text_annotation(document, id, annotation, rect)?;
        } else {
            update_generic_annotation(document, id, annotation, rect)?;
        }
        Ok(())
    } else {
        create_xfdf_annotation(document, annotation, rect)
    }
}

fn find_existing_annotation(
    document: &Document,
    page: u32,
    name: &str,
    subtype: AnnotSubtype,
) -> Option<ObjectId> {
    let page_id = *document.get_pages().get(&page)?;
    let page_dict = document.get_dictionary(page_id).ok()?;
    let annots = page_dict
        .get_deref(b"Annots", document)
        .ok()?
        .as_array()
        .ok()?
        .clone();
    for entry in annots {
        let Object::Reference(id) = entry else {
            continue;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            continue;
        };
        let entry_subtype = dict
            .get_deref(b"Subtype", document)
            .ok()
            .and_then(|value| value.as_name().ok())
            .map(|value| String::from_utf8_lossy(value).into_owned());
        if entry_subtype.as_deref() != Some(subtype.as_str()) {
            continue;
        }
        let entry_name = dict
            .get_deref(b"NM", document)
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(torcular_content::metadata::decode_pdf_string);
        if entry_name.as_deref() == Some(name) {
            return Some(id);
        }
    }
    None
}

fn create_xfdf_annotation(
    document: &mut Document,
    annotation: &ParsedAnnotation,
    rect: [f32; 4],
) -> Result<(), String> {
    if annotation.subtype == AnnotSubtype::FreeText {
        let text = annotation.contents.clone().unwrap_or_default();
        let spec = NewAnnotation {
            page: annotation.page,
            subtype: AnnotSubtype::FreeText,
            rect,
            colour: annotation.color.unwrap_or([0.0, 0.0, 0.0]),
            opacity: annotation.opacity.unwrap_or(1.0),
            border_width: annotation.border_width.unwrap_or(1.0),
            flags: annotation.flags.unwrap_or(4),
            contents: Some(text),
            author: annotation.author.clone(),
            nm: annotation.name.clone(),
            subject: annotation.subject.clone(),
            ..NewAnnotation::default()
        };
        let created = create_annotation(document, &spec).map_err(|error| error.to_string())?;
        let (da_colour, da_size) = annotation
            .default_appearance
            .as_deref()
            .map(crate::annotation::parse_default_appearance)
            .map(|style| (style.colour, (style.size > 0.0).then_some(style.size)))
            .unwrap_or((None, None));
        let style = crate::annotation::FreeTextStyleEdit {
            text: Some(annotation.contents.clone().unwrap_or_default()),
            rect: Some(rect),
            font_size: Some(
                annotation
                    .font_size
                    .or(da_size)
                    .unwrap_or(12.0)
                    .max(0.01),
            ),
            text_color: Some(annotation.text_color.or(da_colour).unwrap_or([0.0, 0.0, 0.0])),
            background: Some(annotation.color),
            border_color: annotation.border_color.map(Some),
            border_width: annotation.border_width,
            border_style: annotation
                .border_style
                .as_deref()
                .map(|style| Some(border_style_letter(style))),
            opacity: annotation.opacity,
            align: annotation.alignment.map(|align| align.min(2)),
        };
        crate::annotation::update_free_text_annotation_with_style(
            document,
            created.annotation,
            &style,
        )?;
        return Ok(());
    }

    let raw_quad_points = annotation.quad_points.clone();
    let rects: Vec<[f32; 4]> = if annotation.quad_points.is_empty() {
        Vec::new()
    } else {
        let quads = quad_line_rects(&annotation.quad_points);
        if quads.is_empty() {
            vec![rect]
        } else {
            quads
        }
    };
    let mut vertices = annotation.vertices.clone();
    if matches!(annotation.subtype, AnnotSubtype::Polygon | AnnotSubtype::PolyLine)
        && vertices.len() < 2
    {
        vertices = if annotation.subtype == AnnotSubtype::Polygon {
            vec![
                [rect[0], rect[1]],
                [rect[2], rect[1]],
                [rect[2], rect[3]],
                [rect[0], rect[3]],
            ]
        } else {
            vec![[rect[0], rect[1]], [rect[2], rect[3]]]
        };
    }
    let line = annotation.line.or_else(|| {
        (annotation.subtype == AnnotSubtype::Line)
            .then_some([rect[0], rect[1], rect[2], rect[3]])
    });
    let strokes = annotation.strokes.clone();
    if annotation.subtype == AnnotSubtype::Ink && strokes.is_empty() {
        return Ok(());
    }
    let icon = if annotation.subtype == AnnotSubtype::Stamp {
        Some(
            annotation
                .icon
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Draft".to_string()),
        )
    } else {
        annotation.icon.clone()
    };
    let spec = NewAnnotation {
        page: annotation.page,
        subtype: annotation.subtype,
        rect,
        rects,
        strokes,
        vertices,
        line,
        line_endings: annotation.line_endings.clone(),
        colour: annotation.color.unwrap_or([1.0, 0.0, 0.0]),
        opacity: annotation.opacity.unwrap_or(1.0),
        border_width: annotation.border_width.unwrap_or(1.0),
        border_style: annotation.border_style.as_deref().map(border_style_letter),
        flags: annotation.flags.unwrap_or(4),
        contents: annotation.contents.clone(),
        author: annotation.author.clone(),
        nm: annotation.name.clone(),
        subject: annotation.subject.clone(),
        uri: annotation.uri.clone(),
        name: icon,
        ..NewAnnotation::default()
    };
    let created = match create_annotation(document, &spec) {
        Ok(created) => created,
        Err(AnnotError::InvalidGeometry(_)) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let mut post_edit = AnnotEdit::default();
    let mut changed = false;
    if let Some(colour) = annotation.color {
        post_edit.colour = Some(colour);
        changed = true;
    }
    if let Some(fill_colour) = annotation.fill_color {
        post_edit.fill_colour = Some(fill_colour);
        changed = true;
    }
    if let Some(opacity) = annotation.opacity {
        post_edit.opacity = Some(opacity);
        changed = true;
    }
    if let Some(width) = annotation.border_width {
        post_edit.border_width = Some(width);
        changed = true;
    }
    if let Some(style) = &annotation.border_style {
        post_edit.border_style = Some(border_style_letter(style));
        changed = true;
    }
    if radio_markup(annotation.subtype) && !raw_quad_points.is_empty() {
        post_edit.quad_points = Some(raw_quad_points);
        changed = true;
    }
    if changed {
        update_annotation(document, created.annotation, post_edit)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn quad_line_rects(points: &[[f32; 2]]) -> Vec<[f32; 4]> {
    points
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
        .collect()
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-3_f32 * (1.0 + a.abs().max(b.abs()))
}

fn rect_approx_eq(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| approx(*x, *y))
}

fn points_approx_eq(a: &[[f32; 2]], b: &[[f32; 2]]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(p, q)| approx(p[0], q[0]) && approx(p[1], q[1]))
}

fn strokes_approx_eq(a: &[Vec<[f32; 2]>], b: &[Vec<[f32; 2]>]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(stroke, other)| points_approx_eq(stroke, other))
}

fn colour_bytes(colour: [f32; 3]) -> [u8; 3] {
    colour.map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn colour_changed(existing: Option<[f32; 3]>, desired: &Option<[f32; 3]>) -> bool {
    desired.is_some_and(|desired| {
        existing.map_or(true, |existing| colour_bytes(existing) != colour_bytes(desired))
    })
}

fn text_changed(existing: Option<&str>, desired: &Option<String>) -> bool {
    desired
        .as_deref()
        .is_some_and(|desired| existing != Some(desired))
}

fn option_text_changed(existing: Option<&str>, desired: &Option<String>) -> bool {
    desired
        .as_deref()
        .is_some_and(|desired| existing != Some(desired))
}

fn update_generic_annotation(
    document: &mut Document,
    id: ObjectId,
    annotation: &ParsedAnnotation,
    rect: [f32; 4],
) -> Result<(), String> {
    let existing = read_annotation(document, annotation.page, id).map_err(|error| error.to_string())?;
    let mut edit = AnnotEdit::default();
    let mut changed = false;
    let mut appearance_changed = false;

    if colour_changed(existing.colour, &annotation.color) {
        edit.colour = annotation.color;
        changed = true;
        appearance_changed = true;
    }
    if colour_changed(existing.fill_colour, &annotation.fill_color) {
        edit.fill_colour = annotation.fill_color;
        changed = true;
        appearance_changed = true;
    }
    if annotation
        .opacity
        .is_some_and(|opacity| existing.opacity.map_or(true, |old| !approx(old, opacity)))
    {
        edit.opacity = annotation.opacity;
        changed = true;
        appearance_changed = true;
    }
    if annotation
        .border_width
        .is_some_and(|width| !approx(existing.border.width, width))
    {
        edit.border_width = annotation.border_width;
        changed = true;
        appearance_changed = true;
    }
    if let Some(style) = &annotation.border_style {
        let existing_style = existing
            .border
            .style
            .as_deref()
            .and_then(canonical_border_style)
            .unwrap_or_else(|| "solid".to_string());
        if canonical_border_style(style).as_deref() != Some(existing_style.as_str()) {
            edit.border_style = Some(border_style_letter(style));
            changed = true;
            appearance_changed = true;
        }
    }
    if annotation.flags.is_some_and(|flags| flags != existing.flags) {
        edit.flags = annotation.flags;
        changed = true;
    }
    if text_changed(existing.contents.as_deref(), &annotation.contents) {
        edit.contents = annotation.contents.clone();
        changed = true;
        appearance_changed = true;
    }
    if option_text_changed(existing.author.as_deref(), &annotation.author) {
        edit.author = annotation.author.clone();
        changed = true;
    }
    if option_text_changed(existing.name.as_deref(), &annotation.name) {
        edit.name = annotation.name.clone();
        changed = true;
    }
    if option_text_changed(existing.subject.as_deref(), &annotation.subject) {
        edit.subject = annotation.subject.clone();
        changed = true;
    }
    if !rect_approx_eq(existing.rect, rect) {
        edit.rect = Some(rect);
        changed = true;
        appearance_changed = true;
    }
    if !annotation.strokes.is_empty() && !strokes_approx_eq(&existing.strokes, &annotation.strokes) {
        if annotation.subtype != AnnotSubtype::Ink {
            return Err(format!(
                "annotation {id:?} is {}, not Ink",
                annotation.subtype.as_str()
            ));
        }
        edit.strokes = Some(annotation.strokes.clone());
        changed = true;
        appearance_changed = true;
    }
    if !annotation.quad_points.is_empty()
        && !points_approx_eq(&existing.raw_quad_points, &annotation.quad_points)
    {
        edit.quad_points = Some(annotation.quad_points.clone());
        changed = true;
        appearance_changed = true;
    }
    if let Some(line) = annotation.line {
        if existing
            .line
            .map_or(true, |old| !rect_approx_eq(old, line))
        {
            edit.line = Some(line);
            changed = true;
            appearance_changed = true;
        }
    }
    if !annotation.vertices.is_empty()
        && !points_approx_eq(&existing.vertices, &annotation.vertices)
    {
        edit.vertices = Some(annotation.vertices.clone());
        changed = true;
        appearance_changed = true;
    }
    if let Some(endings) = &annotation.line_endings {
        let same = existing.line_endings.as_ref().is_some_and(|old| {
            old[0].eq_ignore_ascii_case(&endings[0]) && old[1].eq_ignore_ascii_case(&endings[1])
        });
        if !same {
            edit.line_endings = Some(endings.clone());
            changed = true;
            appearance_changed = true;
        }
    }
    if option_text_changed(existing.uri.as_deref(), &annotation.uri) {
        edit.uri = annotation.uri.clone();
        changed = true;
    }
    if option_text_changed(existing.icon.as_deref(), &annotation.icon) {
        edit.icon = annotation.icon.clone();
        changed = true;
        appearance_changed = true;
    }
    if appearance_changed && annotation.subtype != AnnotSubtype::Link {
        edit.regenerate_appearance = true;
    }
    if changed {
        update_annotation(document, id, edit).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn update_free_text_annotation(
    document: &mut Document,
    id: ObjectId,
    annotation: &ParsedAnnotation,
    rect: [f32; 4],
) -> Result<(), String> {
    let existing = read_annotation(document, annotation.page, id).map_err(|error| error.to_string())?;
    let (da_colour, da_size) = annotation
        .default_appearance
        .as_deref()
        .map(crate::annotation::parse_default_appearance)
        .map(|style| (style.colour, (style.size > 0.0).then_some(style.size)))
        .unwrap_or((None, None));
    let desired_text_color = annotation.text_color.or(da_colour);
    let desired_font_size = annotation.font_size.or(da_size);
    let mut style = crate::annotation::FreeTextStyleEdit::default();
    let mut style_changed = false;
    if text_changed(existing.contents.as_deref(), &annotation.contents) {
        style.text = annotation.contents.clone();
        style_changed = true;
    }
    if !rect_approx_eq(existing.rect, rect) {
        style.rect = Some(rect);
        style_changed = true;
    }
    if desired_font_size.is_some_and(|size| {
        existing
            .font_size
            .map_or(true, |old| !approx(old, size))
    }) {
        style.font_size = desired_font_size;
        style_changed = true;
    }
    if desired_text_color.is_some_and(|colour| {
        existing.text_color.map_or(colour_bytes(colour) != [0, 0, 0], |old| {
            colour_bytes(old) != colour_bytes(colour)
        })
    }) {
        style.text_color = desired_text_color;
        style_changed = true;
    }
    if colour_changed(existing.colour, &annotation.color) {
        style.background = Some(annotation.color);
        style_changed = true;
    }
    if colour_changed(existing.border_colour, &annotation.border_color) {
        style.border_color = Some(annotation.border_color);
        style_changed = true;
    }
    if annotation
        .border_width
        .is_some_and(|width| !approx(existing.border.width, width))
    {
        style.border_width = annotation.border_width;
        style_changed = true;
    }
    if let Some(style_name) = &annotation.border_style {
        let existing_style = existing
            .border
            .style
            .as_deref()
            .and_then(canonical_border_style)
            .unwrap_or_else(|| "solid".to_string());
        if canonical_border_style(style_name).as_deref() != Some(existing_style.as_str()) {
            style.border_style = Some(Some(border_style_letter(style_name)));
            style_changed = true;
        }
    }
    if annotation
        .opacity
        .is_some_and(|opacity| existing.opacity.map_or(true, |old| !approx(old, opacity)))
    {
        style.opacity = annotation.opacity;
        style_changed = true;
    }
    if annotation
        .alignment
        .is_some_and(|align| existing.align.map_or(align != 0, |old| old != align.min(2)))
    {
        style.align = annotation.alignment.map(|align| align.min(2));
        style_changed = true;
    }
    if style_changed {
        crate::annotation::update_free_text_annotation_with_style(document, id, &style)?;
    }
    let mut meta = AnnotEdit::default();
    let mut meta_changed = false;
    if annotation.flags.is_some_and(|flags| flags != existing.flags) {
        meta.flags = annotation.flags;
        meta_changed = true;
    }
    if option_text_changed(existing.author.as_deref(), &annotation.author) {
        meta.author = annotation.author.clone();
        meta_changed = true;
    }
    if option_text_changed(existing.name.as_deref(), &annotation.name) {
        meta.name = annotation.name.clone();
        meta_changed = true;
    }
    if option_text_changed(existing.subject.as_deref(), &annotation.subject) {
        meta.subject = annotation.subject.clone();
        meta_changed = true;
    }
    if meta_changed {
        update_annotation(document, id, meta).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Fills known AcroForm fields and applies annotations from an XFDF document
/// in one transaction, returning the saved bytes and the number of field
/// values applied.  Unknown field names are ignored.
#[cfg(feature = "edit")]
pub fn write_with_xfdf(
    input: &PdfFile,
    xfdf: &XfdfDocument,
    flatten: bool,
    incremental: bool,
) -> Result<(Vec<u8>, usize), crate::WriteError> {
    let document = input
        .document()
        .map_err(|error| crate::WriteError::Parse(error.to_string()))?;
    let known: HashSet<String> = torcular_content::document_form_fields(&document)
        .into_iter()
        .map(|field| field.name)
        .collect();
    let assignments: Vec<FieldValue> = xfdf
        .fields
        .iter()
        .filter(|value| known.contains(&value.name))
        .cloned()
        .collect();
    let bytes = crate::form_mutate::write_with_document_state_info_and_annotations(
        input,
        &assignments,
        &[],
        &[],
        &crate::metadata::InfoEdits::default(),
        &[],
        &[],
        &xfdf.annotations,
        flatten,
        incremental,
    )?;
    Ok((bytes, assignments.len()))
}

fn resolve_reference(reference: &str) -> Option<String> {
    match reference {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        _ => {
            let digits = reference.strip_prefix('#')?;
            let code = if let Some(hex) = digits.strip_prefix('x') {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse().ok()?
            };
            char::from_u32(code).map(|ch| ch.to_string())
        }
    }
}

fn escape_text(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{FFFE}' | '\u{FFFF}' => {}
            ch if (ch as u32) < 0x20 && !matches!(ch, '\t' | '\n' | '\r') => {}
            _ => out.push(ch),
        }
    }
}

fn escape_attr(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\u{FFFE}' | '\u{FFFF}' => {}
            ch if (ch as u32) < 0x20 => {}
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests;

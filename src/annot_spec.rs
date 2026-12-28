//! The JSON annotation spec the CLI, the engine and the wasm SDK share.
//!
//! Schema (all arrays in PDF user space, points):
//!
//! ```json
//! {
//!   "annotations": [ { "type": "highlight", "page": 1, "rects": [[..]] } ],
//!   "edits":  [ { "id": [12, 0], "contents": "note", "color": [1,0,0],
//!                 "opacity": 0.5, "width": 1.5, "style": "S",
//!                 "strokes": [[[72,72],[120,100]]],
//!                 "flags": 4, "regenerateAppearance": true } ],
//!   "deletes": [ [14, 0] ]
//! }
//! ```

use torcular_syntax::lopdf::{Document, ObjectId};
use torcular_syntax::Object;

use crate::annot_model::{
    create_annotation, delete_annotation, update_annotation, AnnotEdit, AnnotSubtype, NewAnnotation,
};
fn json_rect(value: &serde_json::Value) -> Result<[f32; 4], String> {
    let array = value.as_array().ok_or("rect must be an array")?;
    if array.len() != 4 {
        return Err("rect must have four numbers".to_string());
    }
    let mut rect = [0.0f32; 4];
    for (slot, item) in rect.iter_mut().zip(array) {
        *slot = item.as_f64().ok_or("rect values must be numbers")? as f32;
    }
    Ok(rect)
}

fn json_colour(value: Option<&serde_json::Value>) -> [f32; 3] {
    let mut colour = [0.0f32; 3];
    if let Some(array) = value.and_then(|value| value.as_array()) {
        for (slot, item) in colour.iter_mut().zip(array) {
            *slot = item.as_f64().unwrap_or(0.0) as f32;
        }
    }
    colour
}

fn json_optional_colour(value: Option<&serde_json::Value>) -> Option<[f32; 3]> {
    value
        .filter(|value| !value.is_null())
        .map(|value| json_colour(Some(value)))
}

fn json_optional_f32(value: Option<&serde_json::Value>, context: &str) -> Result<Option<f32>, String> {
    match value.filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| Some(value as f32))
            .ok_or_else(|| format!("{context} must be a finite number")),
    }
}

pub fn apply_annotation_spec(
    document: &mut torcular_syntax::Document,
    spec: &serde_json::Value,
) -> Result<(), String> {
    let entries = spec
        .get("annotations")
        .and_then(|value| value.as_array())
        .or_else(|| spec.as_array().filter(|_| spec.get("edits").is_none()))
        .cloned()
        .unwrap_or_default();
    for entry in &entries {
        let kind = entry
            .get("type")
            .and_then(|value| value.as_str())
            .ok_or("annotation needs a type")?;
        let page = entry
            .get("page")
            .and_then(|value| value.as_u64())
            .unwrap_or(1) as u32;
        let rect = match entry.get("rect") {
            Some(value) => Some(json_rect(value)?),
            None => None,
        };
        match kind {
            "freetext" | "free_text" => {
                let rect = rect.ok_or("freetext needs a rect")?;
                let text = entry
                    .get("text")
                    .or_else(|| entry.get("contents"))
                    .and_then(|value| value.as_str())
                    .ok_or("freetext needs text")?
                    .to_string();
                let font_size = match json_optional_f32(
                    entry.get("fontSize").or_else(|| entry.get("font_size")),
                    "fontSize",
                )? {
                    Some(size) if size > 0.0 => size,
                    Some(_) => return Err("fontSize must be positive".to_string()),
                    None => 12.0,
                };
                let align = entry
                    .get("align")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                if align > 2 {
                    return Err("align must be 0, 1 or 2".to_string());
                }
                let background = json_optional_colour(
                    entry
                        .get("background")
                        .or_else(|| entry.get("fillColor")),
                );
                let border = json_optional_colour(
                    entry
                        .get("borderColor")
                        .or_else(|| entry.get("border_color")),
                );
                let spec = crate::annotation::FreeTextAnnotation {
                    page,
                    rect,
                    text,
                    font_size,
                    text_color: json_colour(entry.get("color")),
                    background,
                    border,
                    border_width: entry
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                    border_style: entry
                        .get("style")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    opacity: json_optional_f32(entry.get("opacity"), "opacity")?.unwrap_or(1.0),
                    align: align as u8,
                };
                let created = crate::annotation::create_free_text_annotation(document, &spec)?;
                let flags = entry.get("flags").and_then(|value| value.as_u64());
                let author = entry.get("author").and_then(|value| value.as_str());
                let name = entry.get("name").and_then(|value| value.as_str());
                let subject = entry.get("subject").and_then(|value| value.as_str());
                if flags.is_some() || author.is_some() || name.is_some() || subject.is_some() {
                    crate::annot_model::update_annotation(
                        document,
                        created.annotation,
                        crate::annot_model::AnnotEdit {
                            flags: flags.map(|value| value as u32),
                            author: author.map(str::to_string),
                            name: name.map(str::to_string),
                            subject: subject.map(str::to_string),
                            ..crate::annot_model::AnnotEdit::default()
                        },
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            "ink" => {
                let rect = rect.ok_or("ink needs a rect")?;
                let strokes = entry
                    .get("strokes")
                    .and_then(|value| value.as_array())
                    .ok_or("ink needs strokes")?
                    .iter()
                    .map(|stroke| {
                        stroke
                            .as_array()
                            .ok_or("stroke must be an array")?
                            .iter()
                            .map(|point| {
                                let point = point.as_array().ok_or("point must be an array")?;
                                if point.len() != 2 {
                                    return Err("point needs x and y".to_string());
                                }
                                Ok([
                                    point[0].as_f64().unwrap_or(0.0) as f32,
                                    point[1].as_f64().unwrap_or(0.0) as f32,
                                ])
                            })
                            .collect::<Result<Vec<_>, String>>()
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let spec = crate::annotation::InkAnnotation {
                    page,
                    rect,
                    strokes,
                    color: json_colour(entry.get("color")),
                    border_width: entry
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.5) as f32,
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                };
                crate::annotation::create_ink_annotation(document, &spec)?;
            }
            "caret" => {
                let rect = rect.ok_or("caret needs a rect")?;
                let spec = crate::annotation::CaretAnnotation {
                    page,
                    rect,
                    color: json_colour(entry.get("color")),
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                    contents: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                };
                crate::annotation::create_caret_annotation(document, &spec)?;
            }
            "stamp" => {
                let rect = rect.ok_or("stamp needs a rect")?;
                let name = entry
                    .get("name")
                    .and_then(|value| value.as_str())
                    .ok_or("stamp needs a name")?;
                let appearance = entry
                    .get("appearance")
                    .and_then(|value| value.as_str())
                    .ok_or("stamp needs appearance content")?;
                let spec = crate::annotation::StampAnnotation {
                    page,
                    rect,
                    name: name.to_string(),
                    appearance: appearance.as_bytes().to_vec(),
                    contents: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                };
                crate::annotation::create_stamp_annotation(document, &spec)?;
            }
            "textstamp" => {
                let rect = rect.ok_or("textstamp needs a rect")?;
                let spec = crate::annotation::TextStampAnnotation {
                    page,
                    rect,
                    name: entry
                        .get("name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("Draft")
                        .to_string(),
                    text: entry
                        .get("text")
                        .and_then(|value| value.as_str())
                        .ok_or("textstamp needs text")?
                        .to_string(),
                    color: json_colour(entry.get("color")),
                    border_width: entry
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(2.0) as f32,
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                    contents: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                };
                crate::annotation::create_text_stamp_annotation(document, &spec)?;
            }
            "highlight" => {
                let rects = entry
                    .get("rects")
                    .and_then(|value| value.as_array())
                    .ok_or("highlight needs rects")?
                    .iter()
                    .map(json_rect)
                    .collect::<Result<Vec<_>, String>>()?;
                let spec = crate::annotation::HighlightAnnotation {
                    page,
                    rects,
                    color: json_colour(entry.get("color")),
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.4) as f32,
                    contents: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                };
                crate::annotation::create_highlight_annotation(document, &spec)?;
            }
            "text" | "note" | "link" | "underline" | "strikeout" | "squiggly" | "square"
            | "circle" | "line" | "polygon" | "polyline" => {
                let subtype = match kind {
                    "text" | "note" => crate::annot_model::AnnotSubtype::Text,
                    "link" => crate::annot_model::AnnotSubtype::Link,
                    "underline" => crate::annot_model::AnnotSubtype::Underline,
                    "strikeout" => crate::annot_model::AnnotSubtype::StrikeOut,
                    "squiggly" => crate::annot_model::AnnotSubtype::Squiggly,
                    "square" => crate::annot_model::AnnotSubtype::Square,
                    "circle" => crate::annot_model::AnnotSubtype::Circle,
                    "line" => crate::annot_model::AnnotSubtype::Line,
                    "polygon" => crate::annot_model::AnnotSubtype::Polygon,
                    _ => crate::annot_model::AnnotSubtype::PolyLine,
                };
                let rect = rect.ok_or("annotation needs a rect")?;
                let rects = entry
                    .get("rects")
                    .and_then(|value| value.as_array())
                    .map(|array| {
                        array
                            .iter()
                            .map(json_rect)
                            .collect::<Result<Vec<_>, String>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                let points = entry
                    .get("points")
                    .or_else(|| entry.get("vertices"))
                    .and_then(|value| value.as_array())
                    .map(|array| {
                        array
                            .iter()
                            .map(|point| {
                                let point = point.as_array().ok_or("point must be an array")?;
                                if point.len() != 2 {
                                    return Err("point needs x and y".to_string());
                                }
                                Ok([
                                    point[0].as_f64().unwrap_or(0.0) as f32,
                                    point[1].as_f64().unwrap_or(0.0) as f32,
                                ])
                            })
                            .collect::<Result<Vec<_>, String>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                let line = entry.get("line").and_then(|value| {
                    value
                        .as_array()
                        .filter(|array| array.len() == 4)
                        .map(|array| {
                            let mut line = [0.0f32; 4];
                            for (slot, item) in line.iter_mut().zip(array) {
                                *slot = item.as_f64().unwrap_or(0.0) as f32;
                            }
                            line
                        })
                });
                let line = line.or_else(|| {
                    (points.len() >= 2)
                        .then(|| [points[0][0], points[0][1], points[1][0], points[1][1]])
                });
                let line_endings = entry.get("lineEndings").and_then(|value| {
                    let array = value.as_array()?;
                    (array.len() == 2).then(|| {
                        [
                            array[0].as_str().unwrap_or("None").to_string(),
                            array[1].as_str().unwrap_or("None").to_string(),
                        ]
                    })
                });
                let dest_page = entry
                    .get("destPage")
                    .or_else(|| entry.get("dest_page"))
                    .and_then(|value| value.as_u64());
                if dest_page == Some(0) {
                    return Err("destPage must be a 1-based page".to_string());
                }
                if kind == "link"
                    && entry.get("uri").and_then(|value| value.as_str()).is_none()
                    && dest_page.is_none()
                {
                    return Err("link needs uri or destPage".to_string());
                }
                let spec = crate::annot_model::NewAnnotation {
                    page,
                    subtype,
                    rect,
                    rects,
                    vertices: points,
                    strokes: Vec::new(),
                    line,
                    line_endings,
                    colour: json_colour(entry.get("color")),
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                    border_width: entry
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(1.0) as f32,
                    border_style: entry
                        .get("style")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    flags: entry
                        .get("flags")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(4) as u32,
                    contents: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    author: entry
                        .get("author")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    nm: entry
                        .get("name")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    subject: entry
                        .get("subject")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    uri: entry
                        .get("uri")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    dest_page: dest_page.map(|page| page as u32),
                    name: entry
                        .get("name")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                };
                crate::annot_model::create_annotation(document, &spec)
                    .map_err(|error| error.to_string())?;
            }
            other => return Err(format!("unknown annotation type {other}")),
        }
    }
    // `--edit` applies AnnotEdit to existing annotations.  The schema is
    // additive: an `edits` array addresses each annotation by object id.
    if let Some(edits) = spec.get("edits").and_then(|value| value.as_array()) {
        for entry in edits {
            let id = entry
                .get("id")
                .and_then(|value| value.as_array())
                .ok_or("edit needs an id [object, generation]")?;
            if id.len() != 2 {
                return Err("edit id needs object and generation".to_string());
            }
            let annot_id = (
                id[0].as_u64().ok_or("id object must be a number")? as u32,
                id[1].as_u64().ok_or("id generation must be a number")? as u16,
            );
            let subtype = document
                .get_dictionary(annot_id)
                .ok()
                .and_then(|dict| dict.get(b"Subtype").ok())
                .and_then(|value| value.as_name().ok())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .unwrap_or_default();
            let user_rect = entry.get("rect").map(json_rect).transpose()?;
            let flags = entry
                .get("flags")
                .and_then(|value| value.as_u64())
                .map(|value| value as u32);
            let author = entry
                .get("author")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let name = entry
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let subject = entry
                .get("subject")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            if subtype == "FreeText" {
                let nullable_colour = |value: Option<&serde_json::Value>| match value {
                    None => None,
                    Some(value) if value.is_null() => Some(None),
                    Some(value) => Some(Some(json_colour(Some(value)))),
                };
                let style = crate::annotation::FreeTextStyleEdit {
                    text: entry
                        .get("contents")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    rect: user_rect,
                    font_size: json_optional_f32(
                        entry.get("fontSize").or_else(|| entry.get("font_size")),
                        "fontSize",
                    )?,
                    text_color: json_optional_colour(entry.get("color")),
                    background: nullable_colour(
                        entry
                            .get("background")
                            .or_else(|| entry.get("fillColor")),
                    ),
                    border_color: nullable_colour(
                        entry
                            .get("borderColor")
                            .or_else(|| entry.get("border_color")),
                    ),
                    border_width: entry
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .map(|value| value as f32),
                    border_style: match entry.get("style") {
                        None => None,
                        Some(value) if value.is_null() => Some(None),
                        Some(value) => Some(Some(
                            value
                                .as_str()
                                .ok_or("style must be a string or null")?
                                .to_string(),
                        )),
                    },
                    opacity: entry
                        .get("opacity")
                        .and_then(|value| value.as_f64())
                        .map(|value| value as f32),
                    align: match entry.get("align").and_then(|value| value.as_u64()) {
                        None => None,
                        Some(value) if value <= 2 => Some(value as u8),
                        Some(_) => return Err("align must be 0, 1 or 2".to_string()),
                    },
                };
                let has_style = style.text.is_some()
                    || style.rect.is_some()
                    || style.font_size.is_some()
                    || style.text_color.is_some()
                    || style.background.is_some()
                    || style.border_color.is_some()
                    || style.border_width.is_some()
                    || style.border_style.is_some()
                    || style.opacity.is_some()
                    || style.align.is_some();
                let regenerate = entry
                    .get("regenerateAppearance")
                    .or_else(|| entry.get("regenerate_appearance"))
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                if has_style || regenerate {
                    crate::annotation::update_free_text_annotation_with_style(
                        document, annot_id, &style,
                    )?;
                }
                if flags.is_some() || author.is_some() || name.is_some() || subject.is_some() {
                    crate::annot_model::update_annotation(
                        document,
                        annot_id,
                        crate::annot_model::AnnotEdit {
                            flags,
                            author,
                            name,
                            subject,
                            ..crate::annot_model::AnnotEdit::default()
                        },
                    )
                    .map_err(|error| error.to_string())?;
                }
                continue;
            }
            let is_markup = matches!(
                subtype.as_str(),
                "Highlight" | "Underline" | "StrikeOut" | "Squiggly"
            );
            if is_markup {
                if let Some(rect) = user_rect {
                    let quad = [
                        rect[0], rect[3], rect[2], rect[3], rect[0], rect[1], rect[2], rect[1],
                    ];
                    if let Ok(dict) = document.get_dictionary_mut(annot_id) {
                        dict.set(
                            "QuadPoints",
                            Object::Array(quad.iter().map(|value| Object::Real(*value)).collect()),
                        );
                    }
                }
            }
            let colour = entry.get("color").map(|value| json_colour(Some(value)));
            let fill_colour = entry
                .get("fillColor")
                .or_else(|| entry.get("fill_color"))
                .map(|value| json_colour(Some(value)));
            let opacity = entry
                .get("opacity")
                .and_then(|value| value.as_f64())
                .map(|value| value as f32);
            let width = entry
                .get("width")
                .and_then(|value| value.as_f64())
                .map(|value| value as f32);
            let border_style = entry
                .get("style")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let strokes = entry
                .get("strokes")
                .and_then(|value| value.as_array())
                .map(|strokes| {
                    strokes
                        .iter()
                        .map(|stroke| {
                            let stroke = stroke
                                .as_array()
                                .ok_or_else(|| "stroke must be an array".to_string())?;
                            stroke
                                .iter()
                                .map(|point| {
                                    let point = point
                                        .as_array()
                                        .ok_or_else(|| "point must be an array".to_string())?;
                                    if point.len() != 2 {
                                        return Err("point needs x and y".to_string());
                                    }
                                    Ok([
                                        point[0].as_f64().unwrap_or(0.0) as f32,
                                        point[1].as_f64().unwrap_or(0.0) as f32,
                                    ])
                                })
                                .collect::<Result<Vec<_>, String>>()
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?;
            let explicit_regenerate = entry
                .get("regenerateAppearance")
                .or_else(|| entry.get("regenerate_appearance"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let appearance_supported = matches!(
                subtype.as_str(),
                "Highlight"
                    | "Underline"
                    | "StrikeOut"
                    | "Squiggly"
                    | "Square"
                    | "Circle"
                    | "Ink"
                    | "Caret"
                    | "Stamp"
                    | "Text"
            );
            let styled = colour.is_some()
                || fill_colour.is_some()
                || opacity.is_some()
                || width.is_some()
                || border_style.is_some()
                || user_rect.is_some()
                || strokes.is_some();
            let edit = crate::annot_model::AnnotEdit {
                colour,
                fill_colour,
                opacity,
                border_width: width,
                border_style,
                flags,
                contents: entry
                    .get("contents")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                author,
                name,
                subject,
                rect: user_rect,
                strokes,
                regenerate_appearance: explicit_regenerate
                    || (appearance_supported && styled),
                ..crate::annot_model::AnnotEdit::default()
            };
            crate::annot_model::update_annotation(document, annot_id, edit)
                .map_err(|error| error.to_string())?;
        }
    }
    // `deletes` removes annotations by object id: [[object, generation], ...]
    // or objects carrying an `id` pair.
    if let Some(deletes) = spec.get("deletes").and_then(|value| value.as_array()) {
        for entry in deletes {
            let id_value = entry.get("id").unwrap_or(entry);
            let Some(id) = id_value.as_array() else {
                return Err("delete needs an id [object, generation]".to_string());
            };
            if id.len() != 2 {
                return Err("delete id needs object and generation".to_string());
            }
            let annot_id = (
                id[0].as_u64().ok_or("id object must be a number")? as u32,
                id[1].as_u64().ok_or("id generation must be a number")? as u16,
            );
            delete_annotation(document, annot_id)?;
        }
    }
    Ok(())
}

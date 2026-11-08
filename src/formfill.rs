//! AcroForm text-field filling with generated widget appearances, and
//! flattening.
//!
//! Filling sets `/V` and regenerates the widget's `/AP /N` from the merged
//! `/DA` (default appearance), so the filled value renders in every viewer
//! without interactive form support.  Flattening composites the appearance
//! into the page content and removes the widget annotations — the reference
//! parity rule `AcroFormFieldsAreReadableAndFillable`
//! (`spec/reference-parity.allium`).

use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream, StringFormat};
use torcular_syntax::{Document, ObjectId, PdfFile};

use crate::{save_edited, WriteError};

/// One text-field assignment: fully qualified field name → value.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldValue {
    pub name: String,
    pub value: String,
}

/// Creates a filled document: every named text field gets `/V` set and a
/// regenerated widget appearance.  With `flatten`, the widget appearances are
/// composited into the page content and the widget annotations are removed.
pub fn write_with_filled_form(
    input: &PdfFile,
    assignments: &[FieldValue],
    flatten: bool,
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = incremental.then(|| document.clone());
    for assignment in assignments {
        // A read-only field is left untouched; other assignments still apply.
        if named_field_read_only(&document, &assignment.name) {
            continue;
        }
        fill_text_field(&mut document, &assignment.name, &assignment.value)
            .map_err(crate::WriteError::Edit)?;
    }
    if flatten {
        flatten_fields(&mut document).map_err(crate::WriteError::Edit)?;
    }
    save_edited(input, original, document)
}

/// Fills a choice (`/Ch`) field: the value must match one of the `/Opt`
/// entries (export values); sets `/V` and regenerates the widget appearance
/// showing the selected text.
fn fill_choice_field(
    document: &mut Document,
    field_id: ObjectId,
    value: &str,
) -> Result<ObjectId, String> {
    let (options, widgets) = {
        let dict = document
            .get_dictionary(field_id)
            .map_err(|error| format!("field: {error}"))?;
        let options: Vec<String> = dict
            .get_deref(b"Opt", document)
            .ok()
            .and_then(|value| value.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .map(|item| match item {
                        Object::String(bytes, _) => {
                            torcular_content::metadata::decode_pdf_string(bytes)
                        }
                        Object::Name(name) => String::from_utf8_lossy(name).into_owned(),
                        Object::Array(pair) => pair
                            .first()
                            .and_then(|export| match export {
                                Object::String(bytes, _) => {
                                    Some(torcular_content::metadata::decode_pdf_string(bytes))
                                }
                                _ => None,
                            })
                            .unwrap_or_default(),
                        _ => String::new(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut widgets = Vec::new();
        if let Some(kids) = dict
            .get(b"Kids")
            .ok()
            .and_then(|value| value.as_array().ok())
        {
            for kid in kids {
                if let Object::Reference(id) = kid {
                    widgets.push(*id);
                }
            }
        }
        if widgets.is_empty() {
            widgets.push(field_id);
        }
        (options, widgets)
    };
    if let Some(matched) = options.iter().find(|option| option == &value) {
        let matched = matched.clone();
        let widget_list = widgets.clone();
        {
            let field_dict = document
                .get_dictionary_mut(field_id)
                .map_err(|error| format!("field: {error}"))?;
            field_dict.set(
                "V",
                Object::String(matched.as_bytes().to_vec(), StringFormat::Literal),
            );
        }
        let da = field_default_appearance(document, field_id, &widget_list);
        for widget_id in &widget_list {
            generate_widget_appearance(
                document,
                field_id,
                *widget_id,
                &widget_list,
                &matched,
                &da,
            )?;
        }
        return Ok(field_id);
    }
    Err(format!(
        "value {value:?} is not one of the field options: {options:?}"
    ))
}

/// Fills a button (`/Btn`) field — checkbox/radio: `value` is the on-state
/// name (`"On"`, `"Yes"`, `"1"` all mean checked; anything else clears to
/// `/Off`).  The appearance is the font's own `/AP /N` states, so only `/V`
/// and `/AS` change.
fn fill_button_field(
    document: &mut Document,
    field_id: ObjectId,
    widgets: Vec<ObjectId>,
    value: &str,
) -> Result<ObjectId, String> {
    // A push button has no value; filling it must be a no-op in Acrobat and
    // pdfium (cpdf_formfield.cpp:409-414).
    let flags = document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get(b"Ff").ok())
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(0);
    if flags & (1 << 16) != 0 {
        return Err("push buttons cannot be filled".to_string());
    }

    // /Opt gives the export value of each control in widget order; without
    // it the on-state name is the export value (pdfium
    // cpdf_formcontrol.cpp:91-111, pdf.js annotation.js:3760-3810).
    let options = document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get_deref(b"Opt", document).ok())
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|item| match item {
                    Object::String(bytes, _) => {
                        Some(torcular_content::metadata::decode_pdf_string(bytes))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let widget_ids = if widgets.is_empty() {
        vec![field_id]
    } else {
        widgets
    };

    let mut controls = Vec::new();
    for (index, widget_id) in widget_ids.iter().enumerate() {
        let Some(states) = document
            .get_dictionary(*widget_id)
            .ok()
            .and_then(|dict| dict.get_deref(b"AP", document).ok())
            .and_then(|ap| ap.as_dict().ok())
            .and_then(|ap| ap.get(b"N").ok())
            .and_then(|normal| normal.as_dict().ok())
        else {
            continue;
        };
        let Some(on_state) = states
            .iter()
            .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
            .find(|name| name != "Off")
        else {
            continue;
        };
        let export = options
            .get(index)
            .cloned()
            .unwrap_or_else(|| on_state.clone());
        controls.push((*widget_id, on_state, export));
    }

    let normalized = value.trim();
    let off = normalized.is_empty()
        || matches!(
            normalized.to_ascii_lowercase().as_str(),
            "off" | "false" | "0"
        );
    let selected = if off {
        None
    } else {
        let index = controls
            .iter()
            .position(|(_, on_state, export)| export == normalized || on_state == normalized)
            .or_else(|| {
                controls
                    .iter()
                    .position(|(_, _, export)| export.eq_ignore_ascii_case(normalized))
            })
            .or_else(|| {
                let on_token = matches!(
                    normalized.to_ascii_lowercase().as_str(),
                    "on" | "yes" | "true" | "1" | "checked"
                );
                (on_token && !controls.is_empty()).then_some(0)
            })
            .ok_or_else(|| format!("button field has no value {normalized:?}"))?;
        Some(index)
    };

    let field_value = selected
        .and_then(|index| controls.get(index))
        .map(|(_, _, export)| export.clone())
        .unwrap_or_else(|| "Off".to_string());
    {
        let field_dict = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field: {error}"))?;
        field_dict.set("V", Object::Name(field_value.as_bytes().to_vec()));
    }
    for (index, (widget_id, on_state, _)) in controls.iter().enumerate() {
        if let Ok(dict) = document.get_dictionary_mut(*widget_id) {
            let state = if Some(index) == selected {
                on_state.as_str()
            } else {
                "Off"
            };
            dict.set("AS", Object::Name(state.as_bytes().to_vec()));
        }
    }
    Ok(field_id)
}

/// Sets `/V` on the named text field and regenerates its widget `/AP /N`.
pub fn fill_text_field(
    document: &mut Document,
    name: &str,
    value: &str,
) -> Result<ObjectId, String> {
    if value.is_empty() {
        return Err("empty field values are not supported yet".to_string());
    }
    let (field_id, widget_ids) = find_fillable_field(document, name)?;
    if inherited_read_only(document, field_id) {
        return Err(format!("field {name:?} is read-only"));
    }
    let da = field_default_appearance(document, field_id, &widget_ids);
    let field_type = document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get(b"FT").ok())
        .and_then(|value| value.as_name().ok())
        .map(|name| name.to_vec());
    if field_type.as_deref() == Some(b"Ch") {
        return fill_choice_field(document, field_id, value);
    }
    if field_type.as_deref() == Some(b"Btn") {
        return fill_button_field(document, field_id, widget_ids, value);
    }
    // The value: ASCII stays a literal string; anything else becomes a
    // UTF-16BE hex string with the BOM so viewers decode it correctly.
    let ascii = value.chars().all(|ch| (32..=126).contains(&(ch as u8)));
    let value_object = if ascii {
        Object::String(value.as_bytes().to_vec(), StringFormat::Literal)
    } else {
        let mut units = vec![0xFE, 0xFF];
        for unit in value.encode_utf16() {
            units.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(units, StringFormat::Hexadecimal)
    };
    {
        let field = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field object: {error}"))?;
        field.set("V", value_object.clone());
    }
    for widget_id in &widget_ids {
        generate_widget_appearance(document, field_id, *widget_id, &widget_ids, value, &da)?;
    }
    Ok(field_id)
}

/// Composites every widget appearance into its page content and removes the
/// widget annotations.
pub fn flatten_fields(document: &mut Document) -> Result<usize, String> {
    let pages: Vec<ObjectId> = torcular_content::document_info(document)
        .map_err(|error| format!("page tree: {error}"))?
        .pages
        .into_iter()
        .map(|page| page.object_id)
        .collect();
    let mut flattened = 0usize;
    let mut flattened_ids = Vec::new();
    for page_id in pages {
        let annot_ids: Vec<ObjectId> = match document.get_dictionary(page_id) {
            Ok(page) => match page.get(b"Annots") {
                Ok(Object::Reference(id)) => match document.get_object(*id) {
                    Ok(Object::Array(array)) => array
                        .iter()
                        .filter_map(|item| item.as_reference().ok())
                        .collect(),
                    _ => Vec::new(),
                },
                Ok(Object::Array(array)) => array
                    .iter()
                    .filter_map(|item| item.as_reference().ok())
                    .collect(),
                _ => Vec::new(),
            },
            _ => continue,
        };
        let mut page_flattened = Vec::new();
        for annot_id in annot_ids {
            let Some(dict) = document.get_dictionary(annot_id).ok().cloned() else {
                continue;
            };
            // Invisible, hidden and NoView widgets are not painted; they stay
            // in /Annots and /Fields (pdfium fpdf_flatten.cpp:130-160).
            let flags = dict.get(b"F").and_then(Object::as_i64).unwrap_or(0);
            if flags & 0x23 != 0 {
                continue;
            }
            let Some(appearance) = widget_appearance_stream(document, &dict) else {
                continue;
            };
            let Some(rect) = annotation_rect(&dict) else {
                continue;
            };
            composite_appearance(document, page_id, appearance, rect)?;
            flattened += 1;
            page_flattened.push(annot_id);
            flattened_ids.push(annot_id);
        }
        remove_widget_annots(document, page_id, &page_flattened)?;
    }
    prune_flattened_fields(document, &flattened_ids);
    Ok(flattened)
}

// ---------------------------------------------------------------------------
// field lookup
// ---------------------------------------------------------------------------

fn find_fillable_field(
    document: &Document,
    name: &str,
) -> Result<(ObjectId, Vec<ObjectId>), String> {
    let catalog = document
        .catalog()
        .map_err(|error| format!("catalog: {error}"))?;
    let acroform = match catalog.get(b"AcroForm").ok() {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        _ => None,
    };
    let Some(acroform) = acroform else {
        return Err("document has no /AcroForm".to_string());
    };
    let fields = acroform
        .get_deref(b"Fields", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .ok_or_else(|| "AcroForm has no /Fields".to_string())?
        .clone();
    let mut found = None;
    let mut widgets = Vec::new();
    walk_fill(document, &fields, "", name, &mut found, &mut widgets, 0);
    match found {
        Some(field_id) => Ok((field_id, widgets)),
        None => Err(format!("field {name:?} not found")),
    }
}

fn named_field_read_only(document: &Document, name: &str) -> bool {
    find_fillable_field(document, name)
        .ok()
        .is_some_and(|(field_id, _)| inherited_read_only(document, field_id))
}

/// `/Ff` bit 1 (ReadOnly) is inheritable through the field tree.
fn inherited_read_only(document: &Document, field_id: ObjectId) -> bool {
    let mut current = Some(field_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if dict
            .get(b"Ff")
            .ok()
            .and_then(|object| object.as_i64().ok())
            .is_some_and(|flags| flags & 1 != 0)
        {
            return true;
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|object| object.as_reference().ok());
    }
    false
}

fn walk_fill(
    document: &Document,
    objects: &[Object],
    parent_name: &str,
    wanted: &str,
    found: &mut Option<ObjectId>,
    widgets: &mut Vec<ObjectId>,
    depth: usize,
) {
    if depth > 32 || found.is_some() {
        return;
    }
    for object in objects {
        let dict = match object {
            Object::Reference(id) => document.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        };
        let Some(dict) = dict else { continue };
        let partial = dict
            .get(b"T")
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(torcular_content::metadata::decode_pdf_string)
            .unwrap_or_default();
        let name = match (parent_name.is_empty(), partial.is_empty()) {
            (true, _) => partial,
            (false, true) => parent_name.to_string(),
            (false, false) => format!("{parent_name}.{partial}"),
        };
        let field_type = dict.get(b"FT").ok().and_then(|value| value.as_name().ok());
        let kids = dict
            .get(b"Kids")
            .ok()
            .and_then(|value| value.as_array().ok())
            .cloned();
        if name == wanted
            && matches!(field_type, Some(b"Tx") | Some(b"Ch") | Some(b"Btn"))
            && found.is_none()
        {
            *found = Some(current_id(document, dict));
        }
        match &kids {
            Some(kids) => {
                // Widget kids of a terminal field belong to the found field.
                let is_terminal = dict.has(b"FT") || field_type.is_some();
                if is_terminal && name == wanted && *found == Some(current_id(document, dict)) {
                    for kid in kids {
                        if let Object::Reference(id) = kid {
                            widgets.push(*id);
                        }
                    }
                }
                walk_fill(document, kids, &name, wanted, found, widgets, depth + 1);
            }
            None => {
                // A merged field+widget dict: the widget is the field itself.
                if *found == Some(current_id(document, dict))
                    && dict.get(b"Subtype").ok().and_then(|v| v.as_name().ok()) == Some(b"Widget")
                {
                    widgets.push(current_id(document, dict));
                }
            }
        }
    }
}

/// Recovers the object id of a field dict reached through the walk: scan the
/// reference the walk came from.  The walk passes references down, so this
/// looks the id up by identity in the object table.
fn current_id(document: &Document, dict: &Dictionary) -> ObjectId {
    for (id, object) in &document.objects {
        if let Object::Dictionary(candidate) = object {
            if std::ptr::eq(candidate, dict) {
                return *id;
            }
        }
    }
    (0, 0)
}

// ---------------------------------------------------------------------------
// appearance generation
// ---------------------------------------------------------------------------

/// `/DA` resolution: widget, then the field `/Parent` chain, then AcroForm,
/// then a Helvetica fallback (pdfium cpdf_formcontrol.cpp:193-204,
/// cpdf_formcontrol.cpp:213-270; pdf.js annotation.js:972-982).
fn field_default_appearance(
    document: &Document,
    field_id: ObjectId,
    widgets: &[ObjectId],
) -> String {
    let text = |dict: &Dictionary| match dict.get(b"DA").ok()? {
        Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    };
    for widget_id in widgets {
        if let Ok(dict) = document.get_dictionary(*widget_id) {
            if let Some(da) = text(dict) {
                return da;
            }
        }
    }
    let mut current = document.get_dictionary(field_id).ok();
    for _ in 0..32 {
        let Some(dict) = current else {
            break;
        };
        if let Some(da) = text(dict) {
            return da;
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok());
    }
    if let Ok(catalog) = document.catalog() {
        let acroform = match catalog.get(b"AcroForm").ok() {
            Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
            Some(Object::Dictionary(dict)) => Some(dict),
            _ => None,
        };
        if let Some(acroform) = acroform {
            if let Some(da) = text(acroform) {
                return da;
            }
        }
    }
    "/Helv 12 Tf 0 g".to_string()
}

/// Parses `/Helv 12 Tf 0 g` into (font resource name, size, [r g b]).
fn parse_da(da: &str) -> (String, f32, [f32; 3]) {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    let mut font = "Helv".to_string();
    let mut size = 12.0f32;
    let mut color = [0.0f32, 0.0, 0.0];
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].starts_with('/') {
            font = tokens[index][1..].to_string();
            if index + 2 < tokens.len() && tokens[index + 2] == "Tf" {
                size = tokens[index + 1].parse().unwrap_or(12.0);
            }
        }
        match tokens[index] {
            "g" if index >= 1 => {
                color = [tokens[index - 1].parse().unwrap_or(0.0), 0.0, 0.0];
            }
            "rg" if index >= 3 => {
                color = [
                    tokens[index - 3].parse().unwrap_or(0.0),
                    tokens[index - 2].parse().unwrap_or(0.0),
                    tokens[index - 1].parse().unwrap_or(0.0),
                ];
            }
            _ => {}
        }
        index += 1;
    }
    (font, size, color)
}

/// Field flags and /MaxLen, following the field /Parent chain; /MaxLen may
/// also live on a widget kid.
fn field_flags(document: &Document, field_id: ObjectId, widgets: &[ObjectId]) -> (u32, usize) {
    let mut flags = 0u32;
    let mut max_len = 0usize;
    let mut current = document.get_dictionary(field_id).ok();
    for _ in 0..32 {
        let Some(dict) = current else {
            break;
        };
        if flags == 0 {
            flags = dict
                .get(b"Ff")
                .and_then(Object::as_i64)
                .map(|value| value.max(0) as u32)
                .unwrap_or(0);
        }
        if max_len == 0 {
            max_len = dict
                .get(b"MaxLen")
                .and_then(Object::as_i64)
                .map(|value| value.max(0) as usize)
                .unwrap_or(0);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok());
    }
    if max_len == 0 {
        for widget_id in widgets {
            if let Ok(dict) = document.get_dictionary(*widget_id) {
                if let Ok(value) = dict.get(b"MaxLen").and_then(Object::as_i64) {
                    max_len = value.max(0) as usize;
                    break;
                }
            }
        }
    }
    (flags, max_len)
}

fn generate_widget_appearance(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    widgets: &[ObjectId],
    value: &str,
    da: &str,
) -> Result<(), String> {
    let (font_name, mut font_size, color) = parse_da(da);
    let (rect, da_font_ref) = {
        let dict = document
            .get_dictionary(widget_id)
            .map_err(|error| format!("widget: {error}"))?;
        let rect = annotation_rect(dict).unwrap_or([0.0, 0.0, 0.0, 0.0]);
        // The /DA font name maps through widget/field /DR, AcroForm /DR and
        // finally the page /Resources /Font.
        let da_font_ref = da_font_resource(document, field_id, widget_id, &font_name);
        (rect, da_font_ref)
    };
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    if width <= 0.0 || height <= 0.0 {
        return Ok(()); // Invisible widget: nothing to generate.
    }
    let (flags, max_len) = field_flags(document, field_id, widgets);
    let multiline = flags & (1 << 12) != 0;
    let password = flags & (1 << 13) != 0;
    let comb = flags & (1 << 24) != 0 && max_len > 0 && !multiline && !password;
    let display = if password {
        "*".repeat(value.chars().count())
    } else {
        value.to_string()
    };
    if font_size <= 0.0 {
        // `/DA` with a 0 Tf size means "fit the box" (pdfium
        // cpdf_generateap.cpp:117-123; pdf.js annotation.js:2516-2525).
        // Estimate from the box: cap at 70% of the height and at a 0.5 em
        // average advance.  A later slice can measure the actual font.
        let characters = display.chars().count().max(1) as f32;
        let by_height = height * 0.7;
        let by_width = width / (characters * 0.5);
        font_size = by_height.min(by_width).clamp(1.0, 200.0);
    }

    // The appearance font: the /DR resource when present, otherwise a fresh
    // standard Helvetica.
    let font_id = match da_font_ref {
        Some(id) => id,
        None => document.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec()),
            "Subtype" => Object::Name(b"Type1".to_vec()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec()),
            "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec()),
        }),
    };

    let mut content = String::new();
    content.push_str(&format!(
        "/Tx BMC\nq\n1 1 1 rg 0 0 {width:.2} {height:.2} re f\nBT\n/{font_name} {font_size:.2} Tf {} {} {} rg\n",
        color[0], color[1], color[2]
    ));
    if comb {
        // One character per equal cell (comb is valid only with /MaxLen > 0
        // and without multiline/password/file-select).
        let cells = max_len.max(1) as f32;
        let cell = width / cells;
        let size = font_size.min(cell * 0.8).min(height * 0.8).max(1.0);
        let baseline = (height - size) / 2.0 + size * 0.2;
        content.push_str(&format!("/{font_name} {size:.2} Tf "));
        for (index, ch) in display.chars().take(max_len).enumerate() {
            let x = index as f32 * cell + cell * 0.25;
            content.push_str(&format!(
                "1 0 0 1 {x:.2} {baseline:.2} Tm ({}) Tj\n",
                escape_literal(&ch.to_string())
            ));
        }
    } else if multiline {
        // Wrap on word boundaries with an approximate 0.5 em advance and fit
        // as many lines as the box height allows.
        let chars_per_line = (width / (font_size * 0.5)).max(1.0) as usize;
        let leading = font_size * 1.2;
        let mut lines = Vec::new();
        let mut line = String::new();
        for word in display.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if candidate.chars().count() > chars_per_line && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line = word.to_string();
            } else {
                line = candidate;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        let mut baseline = height - font_size;
        for line in lines.iter().take((height / leading).max(1.0) as usize) {
            content.push_str(&format!(
                "1 0 0 1 2 {baseline:.2} Tm ({}) Tj\n",
                escape_literal(line)
            ));
            baseline -= leading;
        }
    } else {
        content.push_str(&format!(
            "1 0 0 1 2 {:.2} Tm ({}) Tj\n",
            (height - font_size) / 2.0 + font_size * 0.2,
            escape_literal(&display)
        ));
    }
    content.push_str("ET\nQ\nEMC\n");

    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec()),
            "Subtype" => Object::Name(b"Form".to_vec()),
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(width.round() as i64),
                Object::Integer(height.round() as i64),
            ],
            "Resources" => dictionary! {
                "Font" => dictionary! {
                    font_name.clone() => Object::Reference(font_id),
                },
            },
        },
        content.into_bytes(),
    ));

    let widget = document
        .get_dictionary_mut(widget_id)
        .map_err(|error| format!("widget: {error}"))?;
    widget.set(
        "AP",
        Object::Dictionary(dictionary! {
            "N" => Object::Reference(appearance_id),
        }),
    );
    Ok(())
}

/// The /DA font name resolved through widget/field `/DR`, AcroForm `/DR`,
/// then the page `/Resources /Font` (pdfium cpdf_formcontrol.cpp:213-270;
/// pdf.js annotation.js:2017-2030).
fn da_font_resource(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    font_name: &str,
) -> Option<ObjectId> {
    let lookup_dr = |document: &mut Document, dict: &Dictionary| -> Option<ObjectId> {
        let dr = dict.get_deref(b"DR", document).ok()?.as_dict().ok()?;
        let fonts = dr.get_deref(b"Font", document).ok()?.as_dict().ok()?;
        for (name, value) in fonts.iter() {
            if String::from_utf8_lossy(name) == font_name {
                return match value {
                    Object::Reference(id) => Some(*id),
                    Object::Dictionary(dict) => {
                        Some(document.add_object(Object::Dictionary(dict.clone())))
                    }
                    _ => None,
                };
            }
        }
        None
    };

    if let Ok(widget) = document.get_dictionary(widget_id).cloned() {
        if let Some(id) = lookup_dr(document, &widget) {
            return Some(id);
        }
    }
    let mut current = document.get_dictionary(field_id).ok().cloned();
    for _ in 0..32 {
        let Some(dict) = current else {
            break;
        };
        if let Some(id) = lookup_dr(document, &dict) {
            return Some(id);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok().cloned());
    }
    if let Ok(catalog) = document.catalog() {
        let acroform = match catalog.get(b"AcroForm").ok() {
            Some(Object::Reference(id)) => document.get_dictionary(*id).ok().cloned(),
            Some(Object::Dictionary(dict)) => Some(dict.clone()),
            _ => None,
        };
        if let Some(acroform) = acroform {
            if let Some(id) = lookup_dr(document, &acroform) {
                return Some(id);
            }
        }
    }
    // Page /Resources /Font, following inherited /Resources.
    let page_id = document
        .get_dictionary(widget_id)
        .ok()
        .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
        .or_else(|| {
            document
                .get_dictionary(field_id)
                .ok()
                .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
        });
    let mut page = page_id.and_then(|id| document.get_dictionary(id).ok().cloned());
    for _ in 0..32 {
        let Some(dict) = page else {
            break;
        };
        if let Ok(resources) = dict.get_deref(b"Resources", document) {
            if let Ok(resources) = resources.as_dict() {
                if let Ok(fonts) = resources.get_deref(b"Font", document) {
                    if let Ok(fonts) = fonts.as_dict() {
                        for (name, value) in fonts.iter() {
                            if String::from_utf8_lossy(name) == font_name {
                                return match value {
                                    Object::Reference(id) => Some(*id),
                                    Object::Dictionary(dict) => {
                                        Some(document.add_object(Object::Dictionary(dict.clone())))
                                    }
                                    _ => None,
                                };
                            }
                        }
                    }
                }
            }
        }
        page = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok().cloned());
    }
    None
}

fn escape_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

// ---------------------------------------------------------------------------
// flattening
// ---------------------------------------------------------------------------

fn widget_appearance_stream(document: &mut Document, dict: &Dictionary) -> Option<ObjectId> {
    let ap = match dict.get(b"AP").ok()? {
        Object::Reference(id) => document.get_dictionary(*id).ok()?.clone(),
        Object::Dictionary(ap) => ap.clone(),
        _ => return None,
    };
    let normal = ap.get(b"N").ok()?.clone();
    match normal {
        Object::Reference(id) => {
            let object = document.get_object(id).ok()?.clone();
            match object {
                Object::Stream(_) => Some(id),
                Object::Dictionary(states) => selected_state_stream(document, dict, &states),
                _ => None,
            }
        }
        Object::Dictionary(states) => selected_state_stream(document, dict, &states),
        _ => None,
    }
}

/// `/AS`, then `/V`, then `Off` select a state-dictionary appearance
/// (pdfium cpdf_annot.cpp:133-142).  A direct stream in the state dictionary
/// is promoted to an indirect object so the compositor can reference it.
fn selected_state_stream(
    document: &mut Document,
    widget: &Dictionary,
    states: &Dictionary,
) -> Option<ObjectId> {
    let state = widget
        .get(b"AS")
        .and_then(Object::as_name)
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            widget
                .get(b"V")
                .and_then(Object::as_name)
                .ok()
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(b"Off");
    match states.get(state).ok()? {
        Object::Reference(id) => Some(*id),
        Object::Stream(stream) => Some(document.add_object(Object::Stream(stream.clone()))),
        _ => None,
    }
}

fn annotation_rect(dict: &Dictionary) -> Option<[f32; 4]> {
    let array = dict
        .get(b"Rect")
        .ok()
        .and_then(|value| value.as_array().ok())?;
    let values: Vec<f32> = array
        .iter()
        .filter_map(|value| value.as_float().ok())
        .collect();
    (values.len() == 4).then(|| [values[0], values[1], values[2], values[3]])
}

/// Appends the appearance form to the page content: the form XObject lands in
/// the page /Resources /XObject and one `Do` draws it mapped from the /BBox
/// onto the /Rect.
fn composite_appearance(
    document: &mut Document,
    page_id: ObjectId,
    appearance_id: ObjectId,
    rect: [f32; 4],
) -> Result<(), String> {
    let (bbox, content, resources) = {
        let stream = document
            .get_object(appearance_id)
            .and_then(Object::as_stream)
            .map_err(|error| format!("appearance: {error}"))?;
        let bbox: Vec<f32> = stream
            .dict
            .get(b"BBox")
            .ok()
            .and_then(|value| value.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .filter_map(|value| value.as_float().ok())
                    .collect()
            })
            .unwrap_or_default();
        let content = stream
            .get_plain_content()
            .map_err(|error| format!("appearance: {error}"))?;
        // The appearance's own /Resources (the /DA font) travel with it.
        let resources = stream.dict.get(b"Resources").ok().cloned();
        (bbox, content, resources)
    };
    let (bw, bh) = if bbox.len() == 4 {
        ((bbox[2] - bbox[0]).max(1e-3), (bbox[3] - bbox[1]).max(1e-3))
    } else {
        (1.0, 1.0)
    };
    let sw = (rect[2] - rect[0]) / bw;
    let sh = (rect[3] - rect[1]) / bh;
    let name = format!("TorcularFlat{}", flattened_counter());
    // Register the form XObject in the page resources, carrying the
    // appearance's own font resources (the /DA font).
    let mut form_dict = dictionary! {
        "Type" => Object::Name(b"XObject".to_vec()),
        "Subtype" => Object::Name(b"Form".to_vec()),
        "BBox" => bbox.iter().map(|v| (*v as f64).into()).collect::<Vec<Object>>(),
    };
    if let Some(dict) = resources {
        form_dict.set("Resources", dict);
    }
    let form_id = document.add_object(Stream::new(form_dict, content));
    let draw = format!(
        "q {:.6} 0 0 {:.6} {:.6} {:.6} cm /{name} Do Q\n",
        sw,
        sh,
        rect[0] - bbox.first().copied().unwrap_or(0.0) * sw,
        rect[1] - bbox.get(1).copied().unwrap_or(0.0) * sh,
    );
    append_to_page_content(document, page_id, draw.as_bytes())?;
    // Put the form XObject in the page resources under its name.
    register_page_xobject(document, page_id, &name, form_id)
}

fn flattened_counter() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn register_page_xobject(
    document: &mut Document,
    page_id: ObjectId,
    name: &str,
    form_id: ObjectId,
) -> Result<(), String> {
    // The page /Resources may be a direct dict, an indirect dict, or absent.
    let resources_id = match document.get_dictionary(page_id) {
        Ok(page) => match page.get(b"Resources") {
            Ok(Object::Reference(id)) => Some(*id),
            Ok(Object::Dictionary(_)) => None,
            _ => None,
        },
        _ => None,
    };
    if let Some(resources_id) = resources_id {
        let mut xobjects = match document.get_dictionary(resources_id) {
            Ok(dict) => match dict.get(b"XObject").ok() {
                Some(Object::Reference(id)) => {
                    document.get_dictionary(*id).cloned().unwrap_or_default()
                }
                Some(Object::Dictionary(dict)) => dict.clone(),
                _ => Dictionary::default(),
            },
            _ => Dictionary::default(),
        };
        xobjects.set(name, Object::Reference(form_id));
        let dict = document
            .get_dictionary_mut(resources_id)
            .map_err(|error| format!("resources: {error}"))?;
        dict.set("XObject", Object::Dictionary(xobjects));
        return Ok(());
    }
    let inline_resources = match document.get_dictionary(page_id) {
        Ok(page) => match page.get(b"Resources").ok() {
            Some(Object::Dictionary(dict)) => Some(dict.clone()),
            _ => None,
        },
        _ => None,
    };
    if let Some(mut resources) = inline_resources {
        let mut xobjects = match resources.get(b"XObject").ok() {
            Some(Object::Reference(id)) => {
                document.get_dictionary(*id).cloned().unwrap_or_default()
            }
            Some(Object::Dictionary(dict)) => dict.clone(),
            _ => Dictionary::default(),
        };
        xobjects.set(name, Object::Reference(form_id));
        resources.set("XObject", Object::Dictionary(xobjects));
        let page_dict = document
            .get_dictionary_mut(page_id)
            .map_err(|error| format!("page: {error}"))?;
        page_dict.set("Resources", Object::Dictionary(resources));
        return Ok(());
    }
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page: {error}"))?;
    page_dict.set(
        "Resources",
        Object::Dictionary(dictionary! {
            "XObject" => dictionary! {
                name => Object::Reference(form_id),
            },
        }),
    );
    Ok(())
}

fn append_to_page_content(
    document: &mut Document,
    page_id: ObjectId,
    extra: &[u8],
) -> Result<(), String> {
    let content_ref = {
        let page_dict = document
            .get_dictionary(page_id)
            .map_err(|error| format!("page: {error}"))?;
        match page_dict.get(b"Contents").ok() {
            Some(Object::Reference(id)) => *id,
            Some(Object::Stream(_)) => return append_to_inline_content(document, page_id, extra),
            Some(Object::Array(_)) => return append_to_array_content(document, page_id, extra),
            _ => return Err("page /Contents missing".to_string()),
        }
    };
    let Object::Stream(stream) = document
        .get_object_mut(content_ref)
        .map_err(|error| format!("content: {error}"))?
    else {
        return Err("content object is not a stream".to_string());
    };
    let mut data = stream
        .get_plain_content()
        .map_err(|error| format!("content: {error}"))?;
    data.extend_from_slice(b"\n");
    data.extend_from_slice(extra);
    stream.set_plain_content(data);
    Ok(())
}

fn append_to_inline_content(
    document: &mut Document,
    page_id: ObjectId,
    extra: &[u8],
) -> Result<(), String> {
    // Read the content first (immutable), then write it back (mutable).
    let mut data = match document.get_dictionary(page_id) {
        Ok(page) => match page.get(b"Contents").ok() {
            Some(Object::Stream(stream)) => stream
                .get_plain_content()
                .map_err(|error| format!("content: {error}"))?,
            _ => return Err("inline content missing".to_string()),
        },
        _ => return Err("page missing".to_string()),
    };
    data.extend_from_slice(b"\n");
    data.extend_from_slice(extra);
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page: {error}"))?;
    let Some(Object::Stream(stream)) = page_dict.get_mut(b"Contents").ok() else {
        return Err("inline content missing".to_string());
    };
    stream.set_plain_content(data);
    Ok(())
}

fn append_to_array_content(
    document: &mut Document,
    page_id: ObjectId,
    extra: &[u8],
) -> Result<(), String> {
    // Append a new content stream object and push it onto the /Contents array.
    let new_id = document.add_object(Stream::new(Dictionary::default(), extra.to_vec()));
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page: {error}"))?;
    let array = page_dict
        .get(b"Contents")
        .ok()
        .and_then(|value| value.as_array().ok())
        .cloned()
        .unwrap_or_default();
    let mut array = array;
    array.push(Object::Reference(new_id));
    page_dict.set("Contents", Object::Array(array));
    Ok(())
}

fn remove_widget_annots(
    document: &mut Document,
    page_id: ObjectId,
    flattened: &[ObjectId],
) -> Result<(), String> {
    if flattened.is_empty() {
        return Ok(());
    }
    let annot_ids: Vec<ObjectId> = match document.get_dictionary(page_id) {
        Ok(page) => match page.get(b"Annots") {
            Ok(Object::Reference(id)) => match document.get_object(*id) {
                Ok(Object::Array(array)) => array
                    .iter()
                    .filter_map(|item| item.as_reference().ok())
                    .collect(),
                _ => Vec::new(),
            },
            Ok(Object::Array(array)) => array
                .iter()
                .filter_map(|item| item.as_reference().ok())
                .collect(),
            _ => Vec::new(),
        },
        _ => return Ok(()),
    };
    let keep: Vec<Object> = annot_ids
        .into_iter()
        .filter(|id| !flattened.contains(id))
        .map(Object::Reference)
        .collect();
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page: {error}"))?;
    if keep.is_empty() {
        page_dict.remove(b"Annots");
    } else {
        page_dict.set("Annots", Object::Array(keep));
    }
    Ok(())
}

/// Removes flattened widget controls from `/AcroForm /Fields`, dropping a
/// field whose controls are all gone, and the AcroForm itself when empty and
/// not an XFA carrier.
fn prune_flattened_fields(document: &mut Document, flattened: &[ObjectId]) {
    if flattened.is_empty() {
        return;
    }
    let Some(catalog_id) = document
        .trailer
        .get(b"Root")
        .ok()
        .and_then(|root| root.as_reference().ok())
    else {
        return;
    };
    let Some((acroform_id, acroform)) =
        document
            .catalog()
            .ok()
            .and_then(|catalog| match catalog.get(b"AcroForm").ok()? {
                Object::Reference(id) => {
                    Some((Some(*id), document.get_dictionary(*id).ok()?.clone()))
                }
                Object::Dictionary(dict) => Some((None, dict.clone())),
                _ => None,
            })
    else {
        return;
    };
    let fields = acroform
        .get_deref(b"Fields", document)
        .ok()
        .and_then(|value| value.as_array().ok())
        .cloned()
        .unwrap_or_default();
    let pruned = prune_field_array(document, &fields, flattened, 0);
    let acroform_has_xfa = acroform.has(b"XFA");
    if let Some(acroform_id) = acroform_id {
        if let Ok(dict) = document.get_dictionary_mut(acroform_id) {
            dict.set("Fields", Object::Array(pruned.clone()));
        }
    } else if let Ok(catalog) = document.get_dictionary_mut(catalog_id) {
        if let Ok(Object::Dictionary(dict)) = catalog.get_mut(b"AcroForm") {
            dict.set("Fields", Object::Array(pruned.clone()));
        }
    }
    if pruned.is_empty() && !acroform_has_xfa {
        if let Ok(catalog) = document.get_dictionary_mut(catalog_id) {
            catalog.remove(b"AcroForm");
        }
    }
}

fn prune_field_array(
    document: &mut Document,
    fields: &[Object],
    flattened: &[ObjectId],
    depth: usize,
) -> Vec<Object> {
    if depth > 32 {
        return fields.to_vec();
    }
    let mut keep = Vec::new();
    for field in fields {
        let Object::Reference(id) = field else {
            keep.push(field.clone());
            continue;
        };
        if flattened.contains(id) {
            continue;
        }
        let Ok(dict) = document.get_dictionary(*id).cloned() else {
            keep.push(field.clone());
            continue;
        };
        if let Ok(kids) = dict.get(b"Kids").and_then(Object::as_array) {
            let pruned = prune_field_array(document, kids, flattened, depth + 1);
            if pruned.is_empty() {
                // Every control of this field was flattened; the field has no
                // remaining widget and is removed.
                continue;
            }
            if let Ok(dict) = document.get_dictionary_mut(*id) {
                dict.set("Kids", Object::Array(pruned));
            }
        }
        keep.push(field.clone());
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    /// An AcroForm with a /Ch dropdown (options red/green/blue) and a /Btn
    /// checkbox (states Off/Yes).
    fn choice_pdf() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let choice_id = doc.new_object_id();
        let checkbox_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"1 1 1 rg 0 0 400 300 re f".to_vec(),
        ));
        let empty =
            |doc: &mut Document| doc.add_object(Stream::new(Dictionary::default(), b"".to_vec()));
        let off_1 = empty(&mut doc);
        let red_1 = empty(&mut doc);
        let green_1 = empty(&mut doc);
        let blue_1 = empty(&mut doc);
        let off_2 = empty(&mut doc);
        let yes_2 = empty(&mut doc);
        doc.objects.insert(
            choice_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "FT" => Object::Name(b"Ch".to_vec()),
                "T" => Object::String(b"color".to_vec(), StringFormat::Literal),
                "Rect" => vec![
                    Object::Integer(50),
                    Object::Integer(200),
                    Object::Integer(150),
                    Object::Integer(230),
                ],
                "P" => Object::Reference(page_id),
                "Opt" => vec![
                    Object::String(b"red".to_vec(), StringFormat::Literal),
                    Object::String(b"green".to_vec(), StringFormat::Literal),
                    Object::String(b"blue".to_vec(), StringFormat::Literal),
                ],
                "AP" => dictionary! {
                    "N" => dictionary! {
                        "Off" => Object::Reference(off_1),
                        "red" => Object::Reference(red_1),
                        "green" => Object::Reference(green_1),
                        "blue" => Object::Reference(blue_1),
                    },
                },
            }),
        );
        doc.objects.insert(
            checkbox_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "FT" => Object::Name(b"Btn".to_vec()),
                "T" => Object::String(b"subscribe".to_vec(), StringFormat::Literal),
                "Rect" => vec![
                    Object::Integer(200),
                    Object::Integer(200),
                    Object::Integer(220),
                    Object::Integer(220),
                ],
                "P" => Object::Reference(page_id),
                "AP" => dictionary! {
                    "N" => dictionary! {
                        "Off" => Object::Reference(off_2),
                        "Yes" => Object::Reference(yes_2),
                    },
                },
            }),
        );
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(choice_id),
                Object::Reference(checkbox_id),
            ],
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "Annots" => vec![
                    Object::Reference(choice_id),
                    Object::Reference(checkbox_id),
                ],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec()),
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    /// A minimal AcroForm document with one text field carrying a widget.
    fn acroform_pdf_with_da(da: &str) -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec()),
            "Subtype" => Object::Name(b"Type1".to_vec()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec()),
        });
        let dr_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
        });
        let field_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"1 1 1 rg 0 0 400 300 re f".to_vec(),
        ));
        doc.objects.insert(
            field_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "FT" => Object::Name(b"Tx".to_vec()),
                "T" => Object::String(b"name".to_vec(), StringFormat::Literal),
                "Rect" => vec![
                    Object::Integer(50),
                    Object::Integer(200),
                    Object::Integer(250),
                    Object::Integer(230),
                ],
                "P" => Object::Reference(page_id),
            }),
        );
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
            "DA" => Object::String(da.as_bytes().to_vec(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "Annots" => vec![Object::Reference(field_id)],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
                },
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec()),
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn acroform_pdf() -> PdfFile {
        acroform_pdf_with_da("/Helv 10 Tf 0 g")
    }

    fn appearance_content(document: &Document, field_name: &str) -> String {
        let field = torcular_content::document_form_fields(document)
            .into_iter()
            .find(|field| field.name == field_name)
            .expect("field");
        let fields = document
            .catalog()
            .unwrap()
            .get_deref(b"AcroForm", document)
            .unwrap()
            .as_dict()
            .unwrap()
            .get_deref(b"Fields", document)
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let _ = field;
        let Object::Reference(field_id) = fields[0] else {
            panic!("field ref");
        };
        let field = document.get_dictionary(field_id).unwrap();
        let Object::Dictionary(ap) = field.get(b"AP").unwrap() else {
            panic!("AP dict");
        };
        let Object::Reference(nid) = ap.get(b"N").unwrap() else {
            panic!("N ref");
        };
        let Object::Stream(stream) = document.get_object(*nid).unwrap() else {
            panic!("N stream");
        };
        String::from_utf8_lossy(&stream.content).into_owned()
    }

    #[test]
    fn zero_da_size_is_auto_sized() {
        let input = acroform_pdf_with_da("/Helv 0 Tf 0 g");
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "fits").unwrap();
        let content = appearance_content(&document, "name");
        let size = content
            .split("Tf")
            .next()
            .and_then(|prefix| prefix.split_whitespace().last())
            .and_then(|value| value.parse::<f32>().ok())
            .expect("Tf size");
        assert!(size > 0.0, "auto-sized appearance: {content}");
    }

    #[test]
    fn read_only_fields_are_left_untouched() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let fields = document
            .catalog()
            .unwrap()
            .get_deref(b"AcroForm", &document)
            .unwrap()
            .as_dict()
            .unwrap()
            .get_deref(b"Fields", &document)
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let Object::Reference(field_id) = fields[0] else {
            panic!("field ref");
        };
        document
            .get_dictionary_mut(field_id)
            .unwrap()
            .set("Ff", Object::Integer(1));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);

        let mut document = input.document().unwrap();
        let error = fill_text_field(&mut document, "name", "blocked").unwrap_err();
        assert!(error.contains("read-only"), "{error}");
        let dictionary = document.get_dictionary(field_id).unwrap();
        assert!(!dictionary.has(b"V"));

        // The batch writer skips the read-only field instead of failing.
        let output = write_with_filled_form(
            &input,
            &[FieldValue {
                name: "name".to_string(),
                value: "blocked".to_string(),
            }],
            false,
            false,
        )
        .unwrap();
        let output = PdfFile::from_bytes(output);
        let document = output.document().unwrap();
        let fields = torcular_content::document_form_fields(&document);
        assert_eq!(fields[0].value, None);
    }

    #[test]
    fn filling_sets_the_value_and_generates_the_appearance() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "filled value").unwrap();

        let fields = torcular_content::document_form_fields(&document);
        let field = fields.iter().find(|f| f.name == "name").unwrap();
        assert_eq!(field.value.as_deref(), Some("filled value"));

        // The widget gained a generated /AP /N whose content draws the value.
        let fields_array = document
            .catalog()
            .unwrap()
            .get_deref(b"AcroForm", &document)
            .unwrap()
            .as_dict()
            .unwrap()
            .get_deref(b"Fields", &document)
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let Object::Reference(field_id) = fields_array[0] else {
            panic!("field ref");
        };
        let field = document.get_dictionary(field_id).unwrap();
        let ap = field.get(b"AP").expect("widget /AP generated");
        let Object::Dictionary(ap) = ap else {
            panic!("AP dict")
        };
        let Object::Reference(nid) = ap.get(b"N").unwrap() else {
            panic!("N ref")
        };
        let stream = document.get_object(*nid).unwrap();
        let Object::Stream(stream) = stream else {
            panic!("N stream")
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("filled value"), "{content}");
        assert!(content.contains("/Helv 10.00 Tf"), "{content}");
    }

    #[test]
    fn filling_and_flattening_bake_the_value_into_the_page() {
        let input = acroform_pdf();
        let output = write_with_filled_form(
            &input,
            &[FieldValue {
                name: "name".into(),
                value: "flat text".into(),
            }],
            true,
            false,
        )
        .unwrap();
        let reparsed = PdfFile::from_bytes(output).document().unwrap();

        // The flattened content stream draws the form XObject with the text.
        let info = torcular_content::document_info(&reparsed).unwrap();
        let page_id = info.pages[0].object_id;
        let page = reparsed.get_dictionary(page_id).unwrap();
        let contents = page.get(b"Contents").unwrap();
        let Object::Reference(content_id) = contents else {
            panic!("contents ref")
        };
        let stream = reparsed.get_object(*content_id).unwrap();
        let Object::Stream(stream) = stream else {
            panic!("content stream")
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("/TorcularFlat"), "{content}");

        // The widget annotation is gone, and the empty AcroForm is removed.
        let annots = page.get(b"Annots");
        assert!(annots.is_err() || matches!(annots.unwrap(), Object::Array(a) if a.is_empty()));
        assert!(reparsed.catalog().unwrap().get(b"AcroForm").is_err());
    }

    fn acroform_with_flags(flags: i64, max_len: Option<i64>) -> PdfFile {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let field_id = {
            let fields = document
                .catalog()
                .unwrap()
                .get_deref(b"AcroForm", &document)
                .unwrap()
                .as_dict()
                .unwrap()
                .get_deref(b"Fields", &document)
                .unwrap()
                .as_array()
                .unwrap();
            let Object::Reference(id) = fields[0] else {
                panic!("field ref");
            };
            id
        };
        let field = document.get_dictionary_mut(field_id).unwrap();
        field.set("Ff", Object::Integer(flags));
        if let Some(max_len) = max_len {
            field.set("MaxLen", Object::Integer(max_len));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    #[test]
    fn password_fields_mask_the_appearance() {
        let input = acroform_with_flags(1 << 13, None);
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "secret").unwrap();
        let content = appearance_content(&document, "name");
        assert!(content.contains("(******)"), "{content}");
        assert!(!content.contains("secret"), "{content}");
    }

    #[test]
    fn multiline_fields_wrap_and_fit_the_box() {
        let input = acroform_with_flags(1 << 12, None);
        let mut document = input.document().unwrap();
        fill_text_field(
            &mut document,
            "name",
            "word word word word word word word word word word",
        )
        .unwrap();
        let content = appearance_content(&document, "name");
        assert!(content.matches(" Tj").count() >= 2, "{content}");
    }

    #[test]
    fn comb_fields_place_one_character_per_cell() {
        let input = acroform_with_flags(1 << 24, Some(4));
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "AB").unwrap();
        let content = appearance_content(&document, "name");
        assert_eq!(content.matches(" Tm").count(), 2, "{content}");
        assert!(
            content.contains("(A) Tj") && content.contains("(B) Tj"),
            "{content}"
        );
    }

    #[test]
    fn field_da_and_dr_override_acroform_defaults() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let field_id = {
            let fields = document
                .catalog()
                .unwrap()
                .get_deref(b"AcroForm", &document)
                .unwrap()
                .as_dict()
                .unwrap()
                .get_deref(b"Fields", &document)
                .unwrap()
                .as_array()
                .unwrap();
            let Object::Reference(id) = fields[0] else {
                panic!("field ref");
            };
            id
        };
        let font_id = document.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec()),
            "Subtype" => Object::Name(b"Type1".to_vec()),
            "BaseFont" => Object::Name(b"Courier".to_vec()),
        });
        let field = document.get_dictionary_mut(field_id).unwrap();
        field.set(
            "DA",
            Object::String(b"/F2 8 Tf 0 g".to_vec(), StringFormat::Literal),
        );
        field.set(
            "DR",
            Object::Dictionary(dictionary! {
                "Font" => dictionary! { "F2" => Object::Reference(font_id) },
            }),
        );
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);

        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "field font").unwrap();
        let content = appearance_content(&document, "name");
        assert!(content.contains("/F2 8.00 Tf"), "{content}");
        assert!(!content.contains("/Helv"), "{content}");
    }

    #[test]
    fn hidden_widgets_survive_flattening() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let field_id = {
            let fields = document
                .catalog()
                .unwrap()
                .get_deref(b"AcroForm", &document)
                .unwrap()
                .as_dict()
                .unwrap()
                .get_deref(b"Fields", &document)
                .unwrap()
                .as_array()
                .unwrap();
            let Object::Reference(id) = fields[0] else {
                panic!("field ref");
            };
            id
        };
        document
            .get_dictionary_mut(field_id)
            .unwrap()
            .set("F", Object::Integer(2));
        assert_eq!(flatten_fields(&mut document).unwrap(), 0);

        let info = torcular_content::document_info(&document).unwrap();
        let page = document.get_dictionary(info.pages[0].object_id).unwrap();
        let Object::Array(annots) = page.get(b"Annots").unwrap() else {
            panic!("annots");
        };
        assert!(annots
            .iter()
            .any(|item| item.as_reference().ok() == Some(field_id)));
        let acroform = document
            .catalog()
            .unwrap()
            .get_deref(b"AcroForm", &document)
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(acroform.get(b"Fields").is_ok());
    }

    #[test]
    fn choice_fields_require_a_valid_option() {
        let input = choice_pdf();
        let mut document = input.document().unwrap();
        assert!(fill_text_field(&mut document, "color", "mauve").is_err());
        fill_text_field(&mut document, "color", "green").unwrap();
        let fields = torcular_content::document_form_fields(&document);
        let field = fields.iter().find(|f| f.name == "color").unwrap();
        assert_eq!(field.value.as_deref(), Some("green"));
    }

    fn radio_pdf() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let field_id = doc.new_object_id();
        let widget_one = doc.new_object_id();
        let widget_two = doc.new_object_id();
        let appearance = || {
            Stream::new(
                dictionary! {
                    "Type" => Object::Name(b"XObject".to_vec()),
                    "Subtype" => Object::Name(b"Form".to_vec()),
                    "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                },
                b"0 0 10 10 re f".to_vec(),
            )
        };
        let one = doc.add_object(appearance());
        let two = doc.add_object(appearance());
        let off_one = doc.add_object(appearance());
        let off_two = doc.add_object(appearance());
        doc.objects.insert(
            widget_one,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "Parent" => Object::Reference(field_id),
                "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
                "AP" => Object::Dictionary(dictionary! {
                    "N" => Object::Dictionary(dictionary! {
                        "Off" => Object::Reference(off_one),
                        "One" => Object::Reference(one),
                    }),
                }),
            }),
        );
        doc.objects.insert(
            widget_two,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "Parent" => Object::Reference(field_id),
                "Rect" => vec![40.into(), 10.into(), 60.into(), 30.into()],
                "AP" => Object::Dictionary(dictionary! {
                    "N" => Object::Dictionary(dictionary! {
                        "Off" => Object::Reference(off_two),
                        "Two" => Object::Reference(two),
                    }),
                }),
            }),
        );
        doc.objects.insert(
            field_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()),
                "Subtype" => Object::Name(b"Widget".to_vec()),
                "FT" => Object::Name(b"Btn".to_vec()),
                "T" => Object::String(b"pick".to_vec(), StringFormat::Literal),
                "Ff" => Object::Integer(32768),
                "Opt" => vec![
                    Object::String(b"One".to_vec(), StringFormat::Literal),
                    Object::String(b"Two".to_vec(), StringFormat::Literal),
                ],
                "Kids" => vec![
                    Object::Reference(widget_one),
                    Object::Reference(widget_two),
                ],
                "P" => Object::Reference(page_id),
            }),
        );
        let content_id = doc.add_object(Stream::new(Dictionary::default(), Vec::new()));
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "Annots" => vec![
                    Object::Reference(widget_one),
                    Object::Reference(widget_two),
                ],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
        });
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec()),
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    #[test]
    fn radio_export_values_select_exactly_one_widget() {
        let input = radio_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "pick", "Two").unwrap();
        let fields = torcular_content::document_form_fields(&document);
        assert_eq!(fields[0].value.as_deref(), Some("Two"));

        let mut states = Vec::new();
        for object in document.objects.values() {
            let Object::Dictionary(dict) = object else {
                continue;
            };
            if dict.get(b"Subtype").ok().and_then(|v| v.as_name().ok()) == Some(b"Widget")
                && dict.get(b"FT").is_err()
            {
                let state = dict
                    .get(b"AS")
                    .ok()
                    .and_then(|v| v.as_name().ok())
                    .map(|v| String::from_utf8_lossy(v).into_owned());
                states.push(state);
            }
        }
        states.sort();
        assert_eq!(
            states,
            vec![Some("Off".to_string()), Some("Two".to_string())]
        );

        fill_text_field(&mut document, "pick", "Off").unwrap();
        let fields = torcular_content::document_form_fields(&document);
        assert_eq!(fields[0].value.as_deref(), Some("Off"));
        assert!(fill_text_field(&mut document, "pick", "Three").is_err());
    }

    #[test]
    fn checkbox_fields_flip_the_on_state() {
        let input = choice_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "subscribe", "On").unwrap();
        let fields = torcular_content::document_form_fields(&document);
        let field = fields.iter().find(|f| f.name == "subscribe").unwrap();
        assert_eq!(field.value.as_deref(), Some("Yes"));
        fill_text_field(&mut document, "subscribe", "off").unwrap();
        let fields = torcular_content::document_form_fields(&document);
        let field = fields.iter().find(|f| f.name == "subscribe").unwrap();
        assert_eq!(field.value.as_deref(), Some("Off"));
    }

    #[test]
    fn unknown_fields_are_reported() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        assert!(fill_text_field(&mut document, "nosuch", "x").is_err());
    }

    #[test]
    fn annotation_write_still_round_trips() {
        // The two write paths coexist: an annotation then a filled form.
        let input = acroform_pdf();
        let annot_spec = crate::annotation::FreeTextAnnotation {
            page: 1,
            rect: [50.0, 250.0, 250.0, 290.0],
            text: "note".to_string(),
            ..crate::annotation::FreeTextAnnotation::default()
        };
        let with_annot =
            crate::annotation::write_with_annotations(&input, &[annot_spec], false).unwrap();
        let output = write_with_filled_form(
            &PdfFile::from_bytes(with_annot),
            &[FieldValue {
                name: "name".into(),
                value: "v".into(),
            }],
            false,
            false,
        )
        .unwrap();
        let reparsed = PdfFile::from_bytes(output).document().unwrap();
        let fields = torcular_content::document_form_fields(&reparsed);
        assert_eq!(fields[0].value.as_deref(), Some("v"));
    }
}

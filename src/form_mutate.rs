//! AcroForm property write-back from JavaScript field/widget mutations.
//!
//! [`apply_field_mutations`] updates field and widget dictionaries in place:
//! rich-text `/RV`/`/V`, choice `/Opt`/`/I`/`/V`, button `/Opt` and `/AS`,
//! flags, `/MaxLen`, `/Q`, `/DA`, and widget `/MK` captions/colours.  The
//! combined [`write_with_form_state`] applies property mutations and value
//! assignments in one transaction and uses the existing appearance baking,
//! flattening and incremental/full save path.

use torcular_content::forms::rich_text_plain;
use torcular_js::{ChoiceItem, FieldMutation};
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, PdfFile};

use crate::edit::EditTransaction;
use crate::formfill::{
    annotation_rect, appearance_text_encodable, bake_form_appearances, da_font_resource,
    defer_appearance, escape_literal, field_default_appearance, field_flags, fill_text_field,
    find_fillable_field, flatten_fields, inherited_read_only, named_field_read_only, parse_da,
    regenerate_choice_appearance, regenerate_display, FieldValue,
};
use crate::WriteError;

/// Applies a batch of field/widget property mutations to `document`.
pub fn apply_field_mutations(
    document: &mut Document,
    mutations: &[FieldMutation],
) -> Result<(), String> {
    for mutation in mutations {
        apply_field_mutation(document, mutation)?;
    }
    Ok(())
}

/// Applies one field/widget property mutation to `document`.
pub fn apply_field_mutation(
    document: &mut Document,
    mutation: &FieldMutation,
) -> Result<(), String> {
    let (field_id, _) = find_fillable_field(document, &mutation.name)?;
    let field_type = inherited_name(document, field_id, b"FT").unwrap_or_default();
    let is_button = field_type.as_slice() == b"Btn";
    let read_only_before = inherited_read_only(document, field_id);

    if let Some(flags) = mutation.flags {
        dictionary_mut(document, field_id)?.set("Ff", Object::Integer(i64::from(flags)));
    }
    if let Some(max_len) = mutation.max_len {
        let dict = dictionary_mut(document, field_id)?;
        if max_len == 0 {
            dict.remove(b"MaxLen");
        } else {
            dict.set("MaxLen", Object::Integer(max_len as i64));
        }
    }
    if let Some(alignment) = mutation.alignment {
        dictionary_mut(document, field_id)?.set("Q", Object::Integer(alignment.clamp(0, 2)));
    }
    if let Some(default_value) = &mutation.default_value {
        dictionary_mut(document, field_id)?.set("DV", pdf_text_string(default_value));
    }

    let widget_ids = mutation_widget_ids(document, field_id);
    let effective_flags = field_flags(document, field_id, &widget_ids).0;

    let da_changed = mutation.default_appearance.is_some()
        || mutation.text_font.is_some()
        || mutation.text_size.is_some()
        || (mutation.text_color.is_some() && !is_button);
    if da_changed {
        let base_da = mutation
            .default_appearance
            .clone()
            .or_else(|| field_default_appearance(document, field_id, &widget_ids));
        let new_da = build_da(
            base_da.as_deref(),
            mutation.text_font.as_deref(),
            mutation.text_size,
            mutation.text_color.as_deref(),
        );
        dictionary_mut(document, field_id)?.set(
            "DA",
            Object::String(new_da.into_bytes().into(), StringFormat::Literal),
        );
        for widget_id in &widget_ids {
            if *widget_id == field_id {
                continue;
            }
            let widget_da = document.get_dictionary(*widget_id).ok().and_then(|dict| {
                match dict.get(b"DA").ok()? {
                    Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).into_owned()),
                    _ => None,
                }
            });
            if let Some(widget_da) = widget_da {
                let updated = build_da(
                    Some(&widget_da),
                    mutation.text_font.as_deref(),
                    mutation.text_size,
                    mutation.text_color.as_deref(),
                );
                dictionary_mut(document, *widget_id)?.set(
                    "DA",
                    Object::String(updated.into_bytes().into(), StringFormat::Literal),
                );
            }
        }
    }

    let mut text_display: Option<String> = None;
    let mut rich_changed = false;
    if !read_only_before {
        if let Some(segments) = &mutation.rich_value {
            rich_changed = true;
            let markup = segments.concat();
            if markup.is_empty() {
                let dict = dictionary_mut(document, field_id)?;
                dict.remove(b"RV");
                dict.remove(b"V");
                text_display = Some(String::new());
            } else {
                let plain = rich_text_plain(&markup);
                let dict = dictionary_mut(document, field_id)?;
                dict.set("RV", pdf_text_string(&markup));
                dict.set("V", pdf_text_string(&plain));
                text_display = Some(plain);
            }
        } else if mutation.clear_rich_text {
            dictionary_mut(document, field_id)?.remove(b"RV");
            rich_changed = true;
        }
    }

    let mut choice_changed = false;
    if field_type.as_slice() == b"Ch"
        && (mutation.items.is_some()
            || mutation.selected_indices.is_some()
            || mutation.export_values.is_some())
    {
        choice_changed = true;
        let mut items = mutation
            .items
            .clone()
            .unwrap_or_else(|| read_choice_items(document, field_id));
        if let Some(exports) = &mutation.export_values {
            if items.len() == exports.len() {
                for (item, export) in items.iter_mut().zip(exports.iter()) {
                    item.export = export.clone();
                }
            } else {
                items = exports
                    .iter()
                    .enumerate()
                    .map(|(index, export)| ChoiceItem {
                        export: export.clone(),
                        display: items
                            .get(index)
                            .map(|item| item.display.clone())
                            .unwrap_or_else(|| export.clone()),
                    })
                    .collect();
            }
        }
        if mutation.items.is_some() || mutation.export_values.is_some() {
            write_choice_opt(document, field_id, &items)?;
        }
        let selected: Vec<usize> = if let Some(indices) = &mutation.selected_indices {
            let mut unique = Vec::new();
            for index in indices {
                if *index < items.len() && !unique.contains(index) {
                    unique.push(*index);
                }
            }
            unique
        } else {
            current_choice_selection(document, field_id, &items)
        };
        if !read_only_before {
            if mutation.selected_indices.is_some() {
                if selected.is_empty() {
                    let dict = dictionary_mut(document, field_id)?;
                    dict.remove(b"I");
                    dict.remove(b"V");
                } else {
                    let dict = dictionary_mut(document, field_id)?;
                    dict.set(
                        "I",
                        Object::Array(
                            selected
                                .iter()
                                .map(|index| Object::Integer(*index as i64))
                                .collect(),
                        ),
                    );
                    let values: Vec<String> = selected
                        .iter()
                        .filter_map(|index| items.get(*index).map(|item| item.export.clone()))
                        .collect();
                    let value_object = if values.len() > 1 {
                        Object::Array(values.iter().map(|value| pdf_text_string(value)).collect())
                    } else if let Some(first) = values.first() {
                        pdf_text_string(first)
                    } else {
                        pdf_text_string("")
                    };
                    dict.set("V", value_object);
                }
            } else if (mutation.items.is_some() || mutation.export_values.is_some())
                && !selected.is_empty()
            {
                let dict = dictionary_mut(document, field_id)?;
                dict.set(
                    "I",
                    Object::Array(
                        selected
                            .iter()
                            .map(|index| Object::Integer(*index as i64))
                            .collect(),
                    ),
                );
                let values: Vec<String> = selected
                    .iter()
                    .filter_map(|index| items.get(*index).map(|item| item.export.clone()))
                    .collect();
                let value_object = if values.len() > 1 {
                    Object::Array(values.iter().map(|value| pdf_text_string(value)).collect())
                } else if let Some(first) = values.first() {
                    pdf_text_string(first)
                } else {
                    pdf_text_string("")
                };
                dict.set("V", value_object);
            }
        }
    }

    if is_button {
        if let Some(exports) = &mutation.export_values {
            dictionary_mut(document, field_id)?.set(
                "Opt",
                Object::Array(
                    exports
                        .iter()
                        .map(|export| pdf_text_string(export))
                        .collect(),
                ),
            );
        }
    }

    let mut any_mk_changed = false;
    let mut caption_changed = false;
    let field_fill = mutation.fill_color.as_ref();
    let field_border = mutation
        .stroke_color
        .as_ref()
        .or(mutation.border_color.as_ref());
    let field_text_mk = if is_button {
        mutation.text_color.as_ref()
    } else {
        None
    };
    let mut apply_field_colors = |mk: &mut Dictionary| {
        if let Some(components) = field_fill {
            set_mk_color(mk, b"BG", components);
            any_mk_changed = true;
        }
        if let Some(components) = field_border {
            set_mk_color(mk, b"BC", components);
            any_mk_changed = true;
        }
        if let Some(components) = field_text_mk {
            set_mk_color(mk, b"C", components);
            any_mk_changed = true;
        }
        for face in &mutation.captions {
            mk.set(caption_key(face.face), pdf_text_string(&face.value));
            any_mk_changed = true;
            if face.face == 0 {
                caption_changed = true;
            }
        }
        for face in &mutation.icons {
            if face.value.is_empty() {
                mk.remove(icon_key(face.face));
            } else {
                mk.set(icon_key(face.face), pdf_text_string(&face.value));
            }
            any_mk_changed = true;
        }
    };
    for widget_id in &widget_ids {
        with_mk(document, *widget_id, &mut apply_field_colors)?;
    }

    for widget in &mutation.widgets {
        let Some(widget_id) = widget_ids.get(widget.index).copied() else {
            continue;
        };
        let mut apply_widget = |mk: &mut Dictionary| {
            if let Some(caption) = &widget.caption {
                let face = widget.caption_face.unwrap_or(0);
                mk.set(caption_key(face), pdf_text_string(caption));
                any_mk_changed = true;
                if face == 0 {
                    caption_changed = true;
                }
            }
            if let Some(icon) = &widget.icon {
                let face = widget.icon_face.unwrap_or(0);
                if icon.is_empty() {
                    mk.remove(icon_key(face));
                } else {
                    mk.set(icon_key(face), pdf_text_string(icon));
                }
                any_mk_changed = true;
            }
            if let Some(components) = &widget.color {
                set_mk_color(mk, b"C", components);
                any_mk_changed = true;
            }
            if let Some(components) = &widget.background {
                set_mk_color(mk, b"BG", components);
                any_mk_changed = true;
            }
            if let Some(components) = &widget.border_color {
                set_mk_color(mk, b"BC", components);
                any_mk_changed = true;
            }
        };
        with_mk(document, widget_id, &mut apply_widget)?;
        if let Some(state) = &widget.current_state {
            let dict = dictionary_mut(document, widget_id)?;
            if state.is_empty() {
                dict.remove(b"AS");
            } else {
                dict.set("AS", Object::Name(state.as_bytes().to_vec().into()));
            }
        }
        if let Some(export) = &widget.export_value {
            if is_button {
                update_widget_export(document, field_id, widget.index, export)?;
            }
        }
    }

    if is_button && effective_flags & (1 << 16) != 0 && (caption_changed || any_mk_changed) {
        for widget_id in &widget_ids {
            let caption = widget_mk_caption(document, *widget_id)
                .or_else(|| field_mk_caption(document, field_id))
                .unwrap_or_default();
            if !caption.is_empty() {
                regenerate_button_appearance(document, field_id, *widget_id, &caption)?;
            }
        }
    }

    if field_type.as_slice() == b"Tx" && (rich_changed || mutation.flags.is_some() || da_changed) {
        let value = text_display
            .unwrap_or_else(|| read_current_field_value(document, field_id).unwrap_or_default());
        regenerate_display(document, field_id, &widget_ids, &value)?;
    }
    if field_type.as_slice() == b"Ch" && (choice_changed || mutation.flags.is_some() || da_changed)
    {
        let items = read_choice_items(document, field_id);
        let labels: Vec<String> = items.iter().map(|item| item.display.clone()).collect();
        let selected = current_choice_selection(document, field_id, &items);
        let top_index = field_top_index(document, field_id);
        let combo = effective_flags & (1 << 17) != 0;
        let display = selected
            .first()
            .and_then(|index| items.get(*index))
            .map(|item| item.display.clone())
            .unwrap_or_else(|| read_current_field_value(document, field_id).unwrap_or_default());
        regenerate_choice_appearance(
            document,
            field_id,
            &widget_ids,
            &labels,
            &selected,
            top_index,
            combo,
            &display,
        )?;
    }

    Ok(())
}

/// Applies property mutations and value assignments in one transaction, then
/// bakes appearances and saves incrementally or fully.
pub fn write_with_form_state(
    input: &PdfFile,
    assignments: &[FieldValue],
    mutations: &[FieldMutation],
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
    let protected: std::collections::BTreeSet<String> = assignments
        .iter()
        .filter(|assignment| named_field_read_only(&document, &assignment.name))
        .map(|assignment| assignment.name.clone())
        .collect();
    apply_field_mutations(&mut document, mutations).map_err(WriteError::Edit)?;
    for assignment in assignments {
        if protected.contains(&assignment.name) {
            continue;
        }
        fill_text_field(&mut document, &assignment.name, &assignment.value)
            .map_err(WriteError::Edit)?;
    }
    bake_form_appearances(&mut document).map_err(WriteError::Edit)?;
    if flatten {
        flatten_fields(&mut document).map_err(WriteError::Edit)?;
    }
    EditTransaction::save_document(document, input, original).map_err(WriteError::from)
}

fn dictionary_mut(document: &mut Document, id: ObjectId) -> Result<&mut Dictionary, String> {
    document
        .get_dictionary_mut(id)
        .map_err(|error| format!("field object: {error}"))
}

fn inherited_name(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<Vec<u8>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(name) = dict.get(key).and_then(Object::as_name) {
            return Some(name.to_vec());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn mutation_widget_ids(document: &Document, field_id: ObjectId) -> Vec<ObjectId> {
    let Ok(dict) = document.get_dictionary(field_id) else {
        return vec![field_id];
    };
    let is_widget = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget");
    let mut widgets = Vec::new();
    if is_widget {
        widgets.push(field_id);
    }
    if let Ok(kids) = dict.get_deref(b"Kids", document).and_then(Object::as_array) {
        for kid in kids {
            let Object::Reference(id) = kid else {
                continue;
            };
            let kid_is_widget = document
                .get_dictionary(*id)
                .ok()
                .and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
                .is_some_and(|name| name == b"Widget");
            if kid_is_widget {
                widgets.push(*id);
            }
        }
    }
    if widgets.is_empty() {
        widgets.push(field_id);
    }
    widgets
}

fn pdf_text_string(text: &str) -> Object {
    let ascii = text.chars().all(|ch| (' '..='~').contains(&ch));
    if ascii {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    } else {
        let mut units = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            units.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(units.into(), StringFormat::Hexadecimal)
    }
}

fn build_da(
    base: Option<&str>,
    font: Option<&str>,
    size: Option<f64>,
    color: Option<&[f64]>,
) -> String {
    let (mut font_name, mut font_size, _) = base
        .map(parse_da)
        .unwrap_or_else(|| ("Helv".to_string(), 12.0, [0.0, 0.0, 0.0]));
    if let Some(font) = font {
        let trimmed = font.trim().trim_start_matches('/');
        if !trimmed.is_empty() {
            font_name = trimmed.to_string();
        }
    }
    if let Some(size) = size {
        if size.is_finite() && size >= 0.0 {
            font_size = size as f32;
        }
    }
    let color_ops = match color {
        Some(components) => color_ops(components),
        None => base
            .map(base_color_ops)
            .unwrap_or_else(|| "0 g".to_string()),
    };
    format!("/{font_name} {font_size} Tf {color_ops}")
}

fn base_color_ops(base: &str) -> String {
    let tokens: Vec<&str> = base.split_whitespace().collect();
    let mut color = String::from("0 g");
    for (index, token) in tokens.iter().enumerate() {
        match *token {
            "g" if index >= 1 => color = format!("{} g", tokens[index - 1]),
            "rg" if index >= 3 => {
                color = format!(
                    "{} {} {} rg",
                    tokens[index - 3],
                    tokens[index - 2],
                    tokens[index - 1]
                );
            }
            "k" if index >= 4 => {
                color = format!(
                    "{} {} {} {} k",
                    tokens[index - 4],
                    tokens[index - 3],
                    tokens[index - 2],
                    tokens[index - 1]
                );
            }
            _ => {}
        }
    }
    color
}

fn color_ops(components: &[f64]) -> String {
    let finite = |value: &f64| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    match components.len() {
        0 => "0 g".to_string(),
        1 => format!("{} g", finite(&components[0])),
        2 | 3 => format!(
            "{} {} {} rg",
            finite(&components[0]),
            finite(components.get(1).unwrap_or(&0.0)),
            finite(components.get(2).unwrap_or(&0.0))
        ),
        _ => format!(
            "{} {} {} {} k",
            finite(&components[0]),
            finite(&components[1]),
            finite(&components[2]),
            finite(&components[3])
        ),
    }
}

fn read_field_value_object(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Some(text) = object_text(document, dict.get(key).ok()) {
            return Some(text);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_current_field_value(document: &Document, field_id: ObjectId) -> Option<String> {
    read_field_value_object(document, field_id, b"V")
        .or_else(|| read_field_value_object(document, field_id, b"DV"))
}

fn object_text(document: &Document, object: Option<&Object>) -> Option<String> {
    match object? {
        Object::String(bytes, _) => Some(torcular_content::metadata::decode_pdf_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Real(value) => Some(value.to_string()),
        Object::Array(values) => {
            let joined = values
                .iter()
                .filter_map(|value| object_text(document, Some(value)))
                .collect::<Vec<_>>()
                .join(", ");
            (!joined.is_empty()).then_some(joined)
        }
        Object::Reference(id) => object_text(document, document.get_object(*id).ok()),
        _ => None,
    }
}

fn read_inherited_opt(document: &Document, field_id: ObjectId) -> Option<Vec<Object>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(options) = dict.get_deref(b"Opt", document).and_then(Object::as_array) {
            return Some(options.to_vec());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_choice_items(document: &Document, field_id: ObjectId) -> Vec<ChoiceItem> {
    read_inherited_opt(document, field_id)
        .unwrap_or_default()
        .iter()
        .map(|option| match option {
            Object::String(bytes, _) => {
                let text = torcular_content::metadata::decode_pdf_string(bytes);
                ChoiceItem {
                    export: text.clone(),
                    display: text,
                }
            }
            Object::Name(name) => {
                let text = String::from_utf8_lossy(name).into_owned();
                ChoiceItem {
                    export: text.clone(),
                    display: text,
                }
            }
            Object::Array(pair) => {
                let export = pair
                    .first()
                    .and_then(|value| object_text(document, Some(value)))
                    .unwrap_or_default();
                let display = pair
                    .get(1)
                    .and_then(|value| object_text(document, Some(value)))
                    .unwrap_or_else(|| export.clone());
                ChoiceItem { export, display }
            }
            _ => ChoiceItem {
                export: String::new(),
                display: String::new(),
            },
        })
        .collect()
}

fn write_choice_opt(
    document: &mut Document,
    field_id: ObjectId,
    items: &[ChoiceItem],
) -> Result<(), String> {
    let options: Vec<Object> = items
        .iter()
        .map(|item| {
            if item.export == item.display {
                pdf_text_string(&item.export)
            } else {
                Object::Array(vec![
                    pdf_text_string(&item.export),
                    pdf_text_string(&item.display),
                ])
            }
        })
        .collect();
    dictionary_mut(document, field_id)?.set("Opt", Object::Array(options));
    Ok(())
}

fn read_choice_indices(document: &Document, field_id: ObjectId) -> Option<Vec<usize>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(object) = dict.get_deref(b"I", document) {
            let raw: Vec<i64> = match object {
                Object::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_i64().ok())
                    .collect(),
                other => other.as_i64().ok().into_iter().collect(),
            };
            return Some(
                raw.into_iter()
                    .filter(|index| *index >= 0)
                    .map(|index| index as usize)
                    .collect(),
            );
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn current_choice_selection(
    document: &Document,
    field_id: ObjectId,
    items: &[ChoiceItem],
) -> Vec<usize> {
    if let Some(indices) = read_choice_indices(document, field_id) {
        let filtered: Vec<usize> = indices
            .into_iter()
            .filter(|index| *index < items.len())
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    if let Some(value) = read_current_field_value(document, field_id) {
        if let Some(index) = items.iter().position(|item| item.export == value) {
            return vec![index];
        }
        let parts: Vec<String> = value
            .split(',')
            .map(|part| part.trim().to_string())
            .collect();
        let mut indices = Vec::new();
        for part in parts {
            if let Some(index) = items.iter().position(|item| item.export == part) {
                indices.push(index);
            }
        }
        return indices;
    }
    Vec::new()
}

fn field_top_index(document: &Document, field_id: ObjectId) -> usize {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Some(value) = dict
            .get(b"TI")
            .ok()
            .and_then(|object| object.as_i64().ok())
            .filter(|value| *value >= 0)
        {
            return value as usize;
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    0
}

fn with_mk(
    document: &mut Document,
    widget_id: ObjectId,
    apply: &mut impl FnMut(&mut Dictionary),
) -> Result<(), String> {
    let mut mk = match document.get_dictionary(widget_id).ok().and_then(|dict| {
        match dict.get(b"MK").ok()? {
            Object::Dictionary(mk) => Some(mk.clone()),
            Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
            _ => None,
        }
    }) {
        Some(mk) => mk,
        None => Dictionary::default(),
    };
    apply(&mut mk);
    dictionary_mut(document, widget_id)?.set("MK", Object::Dictionary(mk));
    Ok(())
}

fn set_mk_color(mk: &mut Dictionary, key: &[u8], components: &[f64]) {
    let array: Vec<Object> = components
        .iter()
        .map(|component| {
            let value = if component.is_finite() {
                component.clamp(0.0, 1.0)
            } else {
                0.0
            };
            Object::Real(value as f32)
        })
        .collect();
    mk.set(key, Object::Array(array));
}

fn caption_key(face: u8) -> &'static [u8] {
    match face {
        1 => b"RC",
        2 => b"AC",
        _ => b"CA",
    }
}

fn icon_key(face: u8) -> &'static [u8] {
    match face {
        1 => b"RI",
        2 => b"IX",
        _ => b"I",
    }
}

fn update_widget_export(
    document: &mut Document,
    field_id: ObjectId,
    index: usize,
    export: &str,
) -> Result<(), String> {
    let existing = read_inherited_opt(document, field_id).unwrap_or_default();
    let mut options = existing;
    while options.len() <= index {
        options.push(Object::String(Vec::new().into(), StringFormat::Literal));
    }
    options[index] = pdf_text_string(export);
    dictionary_mut(document, field_id)?.set("Opt", Object::Array(options));
    Ok(())
}

fn read_mk_dict(document: &Document, id: ObjectId) -> Option<Dictionary> {
    let dict = document.get_dictionary(id).ok()?;
    match dict.get(b"MK").ok()? {
        Object::Dictionary(mk) => Some(mk.clone()),
        Object::Reference(mk_id) => document.get_dictionary(*mk_id).ok().cloned(),
        _ => None,
    }
}

fn widget_mk_caption(document: &Document, widget_id: ObjectId) -> Option<String> {
    let mk = read_mk_dict(document, widget_id)?;
    match mk.get(b"CA").ok()? {
        Object::String(bytes, _) => Some(torcular_content::metadata::decode_pdf_string(bytes)),
        _ => None,
    }
}

fn field_mk_caption(document: &Document, field_id: ObjectId) -> Option<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        if let Some(caption) = widget_mk_caption(document, id) {
            return Some(caption);
        }
        current = document
            .get_dictionary(id)
            .ok()?
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_mk_array(document: &Document, widget_id: ObjectId, key: &[u8]) -> Option<Vec<f32>> {
    let mk = read_mk_dict(document, widget_id)?;
    let array = mk.get(key).ok()?.as_array().ok()?;
    Some(
        array
            .iter()
            .filter_map(|value| value.as_float().ok().map(|value| value as f32))
            .collect(),
    )
}

fn mk_color_ops(components: &[f32]) -> String {
    match components.len() {
        0 => "0 g".to_string(),
        1 => format!("{} g", components[0]),
        2 | 3 => format!(
            "{} {} {} rg",
            components[0],
            components.get(1).copied().unwrap_or(0.0),
            components.get(2).copied().unwrap_or(0.0)
        ),
        _ => format!(
            "{} {} {} {} k",
            components[0], components[1], components[2], components[3]
        ),
    }
}

fn regenerate_button_appearance(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    caption: &str,
) -> Result<bool, String> {
    if !appearance_text_encodable(caption) {
        return defer_appearance(document);
    }
    let Some(da) = field_default_appearance(document, field_id, &[widget_id]) else {
        return defer_appearance(document);
    };
    let rect = document
        .get_dictionary(widget_id)
        .ok()
        .and_then(annotation_rect)
        .unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    if width <= 0.0 || height <= 0.0 {
        return Ok(false);
    }
    let (font_name, mut font_size, da_color) = parse_da(&da);
    let Some(font_id) = da_font_resource(document, field_id, widget_id, &font_name) else {
        return defer_appearance(document);
    };
    if font_size <= 0.0 {
        let characters = caption.chars().count().max(1) as f32;
        font_size = (height * 0.7)
            .min(width / (characters * 0.5))
            .clamp(1.0, 200.0);
    }
    let background = read_mk_array(document, widget_id, b"BG")
        .map(|components| mk_color_ops(&components))
        .unwrap_or_else(|| "1 1 1 rg".to_string());
    let text_color = read_mk_array(document, widget_id, b"C")
        .map(|components| mk_color_ops(&components))
        .unwrap_or_else(|| {
            color_ops(&[da_color[0] as f64, da_color[1] as f64, da_color[2] as f64])
        });
    let text_width = caption.chars().count() as f32 * font_size * 0.5;
    let x = ((width - text_width) / 2.0).max(2.0);
    let baseline = (height - font_size) / 2.0 + font_size * 0.2;
    let content = format!(
        "/Tx BMC\nq\n{background} 0 0 {width:.2} {height:.2} re f\nBT\n/{font_name} {font_size:.2} Tf {text_color}\n1 0 0 1 {x:.2} {baseline:.2} Tm ({}) Tj\nET\nQ\nEMC\n",
        escape_literal(caption)
    );
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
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
    dictionary_mut(document, widget_id)?.set(
        "AP",
        Object::Dictionary(dictionary! {
            "N" => Object::Reference(appearance_id),
        }),
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_content::document_form_fields;
    use torcular_js::{FaceText, WidgetMutation};
    use torcular_syntax::lopdf::Dictionary as LopdfDictionary;

    fn form_fixture() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        });
        let dr_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
        });
        let content_id = doc.add_object(Stream::new(
            LopdfDictionary::default(),
            b"0 0 400 300 re S".to_vec(),
        ));
        let rich_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Tx".to_vec().into()),
            "T" => Object::String(b"rich".to_vec().into(), StringFormat::Literal),
            "V" => Object::String(b"old".to_vec().into(), StringFormat::Literal),
            "DV" => Object::String(b"old".to_vec().into(), StringFormat::Literal),
            "RV" => Object::String(b"<p>old</p>".to_vec().into(), StringFormat::Literal),
            "Ff" => Object::Integer(1 << 25),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 150.into(), 250.into(), 180.into()],
            "P" => Object::Reference(page_id),
        });
        let choice_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Ch".to_vec().into()),
            "T" => Object::String(b"choice".to_vec().into(), StringFormat::Literal),
            "V" => Object::String(b"a".to_vec().into(), StringFormat::Literal),
            "Opt" => vec![
                Object::Array(vec![
                    Object::String(b"a".to_vec().into(), StringFormat::Literal),
                    Object::String(b"Alpha".to_vec().into(), StringFormat::Literal),
                ]),
                Object::Array(vec![
                    Object::String(b"b".to_vec().into(), StringFormat::Literal),
                    Object::String(b"Beta".to_vec().into(), StringFormat::Literal),
                ]),
            ],
            "I" => Object::Integer(0),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 90.into(), 250.into(), 130.into()],
            "P" => Object::Reference(page_id),
        });
        let button_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Btn".to_vec().into()),
            "T" => Object::String(b"button".to_vec().into(), StringFormat::Literal),
            "Ff" => Object::Integer(1 << 16),
            "MK" => dictionary! {
                "CA" => Object::String(b"Old".to_vec().into(), StringFormat::Literal),
            },
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 40.into(), 150.into(), 70.into()],
            "P" => Object::Reference(page_id),
        });
        let off_id = doc.add_object(Stream::new(LopdfDictionary::default(), Vec::new()));
        let yes_id = doc.add_object(Stream::new(LopdfDictionary::default(), Vec::new()));
        let check_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Btn".to_vec().into()),
            "T" => Object::String(b"check".to_vec().into(), StringFormat::Literal),
            "V" => Object::Name(b"Off".to_vec().into()),
            "Opt" => vec![Object::String(b"Yes".to_vec().into(), StringFormat::Literal)],
            "AP" => dictionary! {
                "N" => dictionary! {
                    "Off" => Object::Reference(off_id),
                    "Yes" => Object::Reference(yes_id),
                },
            },
            "Rect" => vec![200.into(), 40.into(), 220.into(), 60.into()],
            "P" => Object::Reference(page_id),
        });
        let fields = vec![
            Object::Reference(rich_id),
            Object::Reference(choice_id),
            Object::Reference(button_id),
            Object::Reference(check_id),
        ];
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => fields.clone(),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "MediaBox" => vec![0.into(), 0.into(), 400.into(), 300.into()],
                "Annots" => fields,
                "Resources" => dictionary! {
                    "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
                },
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
        let mut current = object;
        for _ in 0..8 {
            match current {
                Object::Reference(id) => current = document.get_object(*id).ok()?,
                other => return Some(other),
            }
        }
        None
    }

    fn appearance_content(document: &Document, field_name: &str) -> String {
        let field = document_form_fields(document)
            .into_iter()
            .find(|field| field.name == field_name)
            .expect("field");
        let field_id = field
            .object_id
            .or_else(|| {
                find_fillable_field(document, field_name)
                    .ok()
                    .map(|(id, _)| id)
            })
            .expect("field id");
        let dict = document.get_dictionary(field_id).unwrap();
        let ap = resolve(document, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(document, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        let stream = match normal {
            Object::Stream(stream) => stream,
            Object::Dictionary(states) => {
                let state = dict
                    .get(b"AS")
                    .ok()
                    .and_then(|value| value.as_name().ok())
                    .unwrap_or(b"Off");
                let selected = states.get(state).ok().unwrap();
                resolve(document, selected).unwrap().as_stream().unwrap()
            }
            _ => panic!("appearance N is not a stream or state dictionary"),
        };
        String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned()
    }

    fn field_dict<'a>(document: &'a Document, name: &str) -> &'a LopdfDictionary {
        let field = document_form_fields(document)
            .into_iter()
            .find(|field| field.name == name)
            .expect("field");
        document
            .get_dictionary(field.object_id.expect("indirect field"))
            .unwrap()
    }

    #[test]
    fn rich_text_mutation_writes_rv_v_and_saves_full_and_incremental() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            rich_value: Some(vec!["<b>new</b>".to_string()]),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        assert_eq!(
            dict.get(b"RV").unwrap().as_str().unwrap(),
            b"<b>new</b>".as_slice()
        );
        assert_eq!(dict.get(b"V").unwrap().as_str().unwrap(), b"new".as_slice());
        assert!(appearance_content(&document, "rich").contains("(new) Tj"));
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.value.as_deref(), Some("new"));
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));

        let full = write_with_form_state(&input, &[], &[mutation.clone()], false, false).unwrap();
        assert!(!full.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(full).document().unwrap();
        let rich = document_form_fields(&reloaded)
            .into_iter()
            .find(|field| field.name == "rich")
            .unwrap();
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));
        assert_eq!(rich.value.as_deref(), Some("new"));

        let incremental = write_with_form_state(&input, &[], &[mutation], false, true).unwrap();
        assert!(incremental.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(incremental).document().unwrap();
        let rich = document_form_fields(&reloaded)
            .into_iter()
            .find(|field| field.name == "rich")
            .unwrap();
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));
        assert_eq!(rich.value.as_deref(), Some("new"));
    }

    #[test]
    fn explicit_value_assignment_overrides_rich_derived_value() {
        let input = form_fixture();
        let mutation = FieldMutation {
            rich_value: Some(vec!["<b>mapped</b>".to_string()]),
            ..FieldMutation::new("rich")
        };
        let bytes = write_with_form_state(
            &input,
            &[FieldValue {
                name: "rich".to_string(),
                value: "manual".to_string(),
            }],
            &[mutation],
            false,
            false,
        )
        .unwrap();
        let document = PdfFile::from_bytes(bytes).document().unwrap();
        let dict = field_dict(&document, "rich");
        assert_eq!(
            dict.get(b"RV").unwrap().as_str().unwrap(),
            b"<b>mapped</b>".as_slice()
        );
        assert_eq!(
            dict.get(b"V").unwrap().as_str().unwrap(),
            b"manual".as_slice()
        );
    }

    #[test]
    fn choice_items_and_selection_mutations_update_opt_i_v_and_label() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            items: Some(vec![
                ChoiceItem {
                    export: "x".to_string(),
                    display: "Ex".to_string(),
                },
                ChoiceItem {
                    export: "y".to_string(),
                    display: "Why".to_string(),
                },
            ]),
            selected_indices: Some(vec![1]),
            ..FieldMutation::new("choice")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.options, ["x", "y"]);
        assert_eq!(choice.option_labels, ["Ex", "Why"]);
        assert_eq!(choice.selected_indices, vec![1]);
        assert_eq!(choice.value.as_deref(), Some("y"));
        let dict = field_dict(&document, "choice");
        assert_eq!(dict.get(b"V").unwrap().as_str().unwrap(), b"y".as_slice());
        assert!(appearance_content(&document, "choice").contains("(Why) Tj"));

        let multi = FieldMutation {
            flags: Some(1 << 21),
            items: Some(vec![
                ChoiceItem {
                    export: "x".to_string(),
                    display: "Ex".to_string(),
                },
                ChoiceItem {
                    export: "y".to_string(),
                    display: "Yy".to_string(),
                },
                ChoiceItem {
                    export: "z".to_string(),
                    display: "Zed".to_string(),
                },
            ]),
            selected_indices: Some(vec![0, 2]),
            ..FieldMutation::new("choice")
        };
        apply_field_mutation(&mut document, &multi).unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.selected_indices, vec![0, 2]);
        assert_eq!(choice.value.as_deref(), Some("x, z"));
        assert!(choice.choice_is_multi);
        let dict = field_dict(&document, "choice");
        let Object::Array(values) = dict.get(b"V").unwrap() else {
            panic!("multi-select V should be an array");
        };
        assert_eq!(values.len(), 2);
        let content = appearance_content(&document, "choice");
        assert!(content.contains("(Ex) Tj"), "{content}");
        assert!(content.contains("(Zed) Tj"), "{content}");

        apply_field_mutation(
            &mut document,
            &FieldMutation {
                export_values: Some(vec!["x2".to_string(), "y2".to_string(), "z2".to_string()]),
                ..FieldMutation::new("choice")
            },
        )
        .unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.options, ["x2", "y2", "z2"]);
        assert_eq!(choice.option_labels, ["Ex", "Yy", "Zed"]);
        assert_eq!(choice.selected_indices, vec![0, 2]);
        assert_eq!(choice.value.as_deref(), Some("x2, z2"));
    }

    #[test]
    fn widget_caption_and_color_mutations_write_mk_and_appearance() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            captions: vec![FaceText {
                face: 0,
                value: "Submit".to_string(),
            }],
            icons: vec![FaceText {
                face: 1,
                value: "roll".to_string(),
            }],
            fill_color: Some(vec![0.25, 0.5, 0.75]),
            border_color: Some(vec![0.0, 0.0, 0.0]),
            widgets: vec![WidgetMutation {
                color: Some(vec![1.0, 0.0, 0.0]),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("button")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let button_id = fields
            .iter()
            .find(|field| field.name == "button")
            .and_then(|field| field.object_id)
            .unwrap();
        let mk = document
            .get_dictionary(button_id)
            .unwrap()
            .get(b"MK")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        assert_eq!(
            mk.get(b"CA").unwrap().as_str().unwrap(),
            b"Submit".as_slice()
        );
        assert_eq!(mk.get(b"RI").unwrap().as_str().unwrap(), b"roll".as_slice());
        let background = mk.get(b"BG").unwrap().as_array().unwrap();
        let values: Vec<f32> = background
            .iter()
            .map(|value| value.as_float().unwrap() as f32)
            .collect();
        assert_eq!(values, vec![0.25, 0.5, 0.75]);
        let caption_color = mk.get(b"C").unwrap().as_array().unwrap();
        assert_eq!(caption_color[0].as_float().unwrap() as f32, 1.0);
        let content = appearance_content(&document, "button");
        assert!(content.contains("(Submit) Tj"), "{content}");
        assert!(content.contains("0.25 0.5 0.75 rg"), "{content}");
        assert!(content.contains("1 0 0 rg"), "{content}");
    }

    #[test]
    fn widget_level_caption_and_export_values_override_mk_and_opt() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            export_values: Some(vec!["On".to_string()]),
            widgets: vec![WidgetMutation {
                caption: Some("Go".to_string()),
                background: Some(vec![0.9, 0.9, 0.9]),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("check")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let check = fields.iter().find(|field| field.name == "check").unwrap();
        assert_eq!(check.options, ["On"]);
        let check_id = check.object_id.unwrap();
        let mk = document
            .get_dictionary(check_id)
            .unwrap()
            .get(b"MK")
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(mk.get(b"CA").unwrap().as_str().unwrap(), b"Go".as_slice());
        assert!(mk.get(b"BG").is_ok());
    }

    #[test]
    fn flags_da_and_button_value_write_as_state() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            flags: Some((1 << 25) | 1 | 2),
            max_len: Some(20),
            alignment: Some(2),
            text_font: Some("Helv".to_string()),
            text_size: Some(14.0),
            text_color: Some(vec![0.2, 0.4, 0.6]),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.flags, (1 << 25) | 1 | 2);
        assert!(rich.read_only);
        assert!(rich.required);
        assert_eq!(rich.max_len, Some(20));
        assert_eq!(rich.alignment, Some(2));
        let dict = field_dict(&document, "rich");
        let da = String::from_utf8_lossy(dict.get(b"DA").unwrap().as_str().unwrap()).into_owned();
        assert_eq!(da, "/Helv 14 Tf 0.2 0.4 0.6 rg");
        let content = appearance_content(&document, "rich");
        assert!(content.contains("/Helv 14.00 Tf"), "{content}");
        assert!(content.contains("0.2 0.4 0.6 rg"), "{content}");

        let input = form_fixture();
        let bytes = write_with_form_state(
            &input,
            &[FieldValue {
                name: "check".to_string(),
                value: "On".to_string(),
            }],
            &[FieldMutation {
                export_values: Some(vec!["On".to_string()]),
                ..FieldMutation::new("check")
            }],
            false,
            false,
        )
        .unwrap();
        let document = PdfFile::from_bytes(bytes).document().unwrap();
        let fields = document_form_fields(&document);
        let check = fields.iter().find(|field| field.name == "check").unwrap();
        assert_eq!(check.value.as_deref(), Some("On"));
        assert_eq!(
            check.widgets[0].current_state.as_deref(),
            Some("Yes"),
            "widget /AS follows the AP on-state while /V stores the export value"
        );
    }

    #[test]
    fn read_only_field_ignores_value_mutations_but_keeps_property_changes() {
        let mut input_doc = form_fixture().document().unwrap();
        let rich_id = find_fillable_field(&input_doc, "rich").unwrap().0;
        input_doc
            .get_dictionary_mut(rich_id)
            .unwrap()
            .set("Ff", Object::Integer((1 << 25) | 1));
        let mut bytes = Vec::new();
        input_doc.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                rich_value: Some(vec!["<b>blocked</b>".to_string()]),
                max_len: Some(16),
                ..FieldMutation::new("rich")
            },
        )
        .unwrap();
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.value.as_deref(), Some("old"));
        assert_eq!(rich.rich_text.as_deref(), Some("<p>old</p>"));
        assert_eq!(rich.max_len, Some(16));
    }
}

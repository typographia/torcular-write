//! AcroForm text-field filling with generated widget appearances, and
//! flattening.
//!
//! Filling sets `/V` and regenerates the widget's `/AP /N` from the merged
//! `/DA` (default appearance), so the filled value renders in every viewer
//! without interactive form support.  Flattening composites the appearance
//! into the page content and removes the widget annotations — the reference
//! parity rule `AcroFormFieldsAreReadableAndFillable`
//! (`spec/reference-parity.allium`).

#![cfg_attr(not(feature = "edit"), allow(dead_code, unused_imports))]

use torcular_syntax::lopdf::{dictionary, Dictionary, Object, Stream, StringFormat};
use torcular_syntax::{Document, ObjectId, PdfFile};

use crate::edit::EditTransaction;
use crate::WriteError;

#[cfg(feature = "edit")]
/// One text-field assignment: fully qualified field name → value.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldValue {
    pub name: String,
    pub value: String,
}

/// What one calculation-order run did.  The `/V` entries are already written
/// back into the document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CalculationReport {
    /// Fields visited in `/CO` order, whether or not they had a calculate
    /// action.
    pub order: Vec<String>,
    /// Fields whose calculated value was accepted by validate and written.
    pub updated: Vec<String>,
    /// Fields whose validate action rejected the calculated value; their
    /// stored `/V` is unchanged.
    pub rejected: Vec<String>,
    /// Targets skipped because only text and combo boxes calculate (list
    /// boxes run on a selection change).
    pub skipped: Vec<String>,
}

/// Creates a filled document: every named text field gets `/V` set and a
/// regenerated widget appearance.  With `flatten`, the widget appearances are
/// composited into the page content and the widget annotations are removed.
///
/// When the AcroForm sets `/NeedAppearances`, every widget is re-baked from
/// the stored value first and the flag is cleared
/// (`EPDF_FORM_REPAIR_BAKE_APPEARANCES`, fpdfsdk/epdf_form.cpp:2090-2158).
// The mutation owns its walk; `EditTransaction::save_document` owns the save path (A3).
#[cfg(feature = "edit")]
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
    // Stale appearances written by another producer are replaced, not
    // trusted; the flag is cleared only when every widget could be baked.
    bake_form_appearances(&mut document).map_err(crate::WriteError::Edit)?;
    if flatten {
        flatten_fields(&mut document).map_err(crate::WriteError::Edit)?;
    }
    EditTransaction::save_document(document, input, original).map_err(WriteError::from)
}

/// Fills a choice (`/Ch`) field: the value must match one of the `/Opt`
/// export values; sets `/V` and `/I` together and regenerates the widget
/// appearance showing the display label.
fn fill_choice_field(
    document: &mut Document,
    field_id: ObjectId,
    value: &str,
) -> Result<ObjectId, String> {
    let (options, flags, top_index, widgets) = {
        let dict = document
            .get_dictionary(field_id)
            .map_err(|error| format!("field: {error}"))?;
        let options: Vec<(String, String)> = dict
            .get_deref(b"Opt", document)
            .ok()
            .and_then(|value| value.as_array().ok())
            .map(|array| {
                array
                    .iter()
                    .map(|item| match item {
                        Object::String(bytes, _) => {
                            let text = torcular_content::metadata::decode_pdf_string(bytes);
                            (text.clone(), text)
                        }
                        Object::Name(name) => {
                            let text = String::from_utf8_lossy(name).into_owned();
                            (text.clone(), text)
                        }
                        Object::Array(pair) => {
                            let export = pair
                                .first()
                                .and_then(|value| match value {
                                    Object::String(bytes, _) => {
                                        Some(torcular_content::metadata::decode_pdf_string(bytes))
                                    }
                                    Object::Name(name) => {
                                        Some(String::from_utf8_lossy(name).into_owned())
                                    }
                                    _ => None,
                                })
                                .unwrap_or_default();
                            let display = pair
                                .get(1)
                                .and_then(|value| match value {
                                    Object::String(bytes, _) => {
                                        Some(torcular_content::metadata::decode_pdf_string(bytes))
                                    }
                                    Object::Name(name) => {
                                        Some(String::from_utf8_lossy(name).into_owned())
                                    }
                                    _ => None,
                                })
                                .unwrap_or_else(|| export.clone());
                            (export, display)
                        }
                        _ => (String::new(), String::new()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let flags = dict
            .get(b"Ff")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .unwrap_or(0) as u32;
        let top_index = dict
            .get(b"TI")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .filter(|value| *value >= 0)
            .unwrap_or(0) as usize;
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
        (options, flags, top_index, widgets)
    };
    let selected: Vec<usize> =
        if let Some(index) = options.iter().position(|(export, _)| export == value) {
            vec![index]
        } else {
            let mut indices = Vec::new();
            if flags & (1 << 21) != 0 {
                let parts: Vec<&str> = value
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .collect();
                let mut matched = !parts.is_empty();
                for part in parts {
                    if let Some(index) = options.iter().position(|(export, _)| export == part) {
                        if !indices.contains(&index) {
                            indices.push(index);
                        }
                    } else {
                        matched = false;
                        break;
                    }
                }
                if !matched {
                    indices.clear();
                }
            }
            if indices.is_empty() {
                return Err(format!(
                    "value {value:?} is not one of the field options: {:?}",
                    options
                        .iter()
                        .map(|(export, _)| export.as_str())
                        .collect::<Vec<_>>()
                ));
            }
            indices
        };
    let exports: Vec<String> = selected
        .iter()
        .filter_map(|index| options.get(*index).map(|(export, _)| export.clone()))
        .collect();
    let display = selected
        .first()
        .and_then(|index| options.get(*index))
        .map(|(_, display)| display.clone())
        .unwrap_or_default();
    {
        let field_dict = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field: {error}"))?;
        let value_object = if exports.len() > 1 {
            Object::Array(
                exports
                    .iter()
                    .map(|export| {
                        Object::String(export.as_bytes().to_vec().into(), StringFormat::Literal)
                    })
                    .collect(),
            )
        } else {
            Object::String(
                exports
                    .first()
                    .cloned()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec()
                    .into(),
                StringFormat::Literal,
            )
        };
        field_dict.set("V", value_object);
        // `/I` is zero-based into `/Opt` and is written with `/V`.
        field_dict.set(
            "I",
            Object::Array(
                selected
                    .iter()
                    .map(|index| Object::Integer(*index as i64))
                    .collect(),
            ),
        );
    }
    let da = field_default_appearance(document, field_id, &widgets);
    let combo = flags & (1 << 17) != 0;
    let labels = options
        .iter()
        .map(|(_, display)| display.clone())
        .collect::<Vec<_>>();
    for widget_id in &widgets {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            &widgets,
            &display,
            da.as_deref(),
            Some(ChoiceAppearance {
                combo,
                labels: &labels,
                selected: &selected,
                top_index,
            }),
        )?;
    }
    Ok(field_id)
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
        let on_state = document
            .get_dictionary(*widget_id)
            .ok()
            .and_then(|dict| dict.get_deref(b"AP", document).ok())
            .and_then(|ap| ap.as_dict().ok())
            .and_then(|ap| ap.get(b"N").ok())
            .and_then(|normal| normal.as_dict().ok())
            .and_then(|states| {
                states
                    .iter()
                    .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
                    .find(|name| name != "Off")
            })
            .or_else(|| options.get(index).cloned())
            .unwrap_or_else(|| "Yes".to_string());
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
        field_dict.set("V", Object::Name(field_value.as_bytes().to_vec().into()));
    }
    for (index, (widget_id, on_state, _)) in controls.iter().enumerate() {
        if let Ok(dict) = document.get_dictionary_mut(*widget_id) {
            let state = if Some(index) == selected {
                on_state.as_str()
            } else {
                "Off"
            };
            dict.set("AS", Object::Name(state.as_bytes().to_vec().into()));
        }
    }
    Ok(field_id)
}

/// Sets `/V` on the named text field and regenerates its widget `/AP /N`.
#[cfg(feature = "edit")]
pub fn fill_text_field(
    document: &mut Document,
    name: &str,
    value: &str,
) -> Result<ObjectId, String> {
    if value.is_empty() {
        return clear_text_field(document, name);
    }
    let (field_id, widget_ids) = find_fillable_field(document, name)?;
    if inherited_read_only(document, field_id) {
        return Err(format!("field {name:?} is read-only"));
    }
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
    write_text_value(document, field_id, &widget_ids, value)?;
    Ok(field_id)
}

/// Removes /V (and a stale /RV) from a text field and regenerates empty
/// widget appearances, which is how a reader clears a filled field.
#[cfg(feature = "edit")]
pub fn clear_text_field(document: &mut Document, name: &str) -> Result<ObjectId, String> {
    let (field_id, widget_ids) = find_fillable_field(document, name)?;
    if inherited_read_only(document, field_id) {
        return Err(format!("field {name:?} is read-only"));
    }
    let field_type = document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get(b"FT").ok())
        .and_then(|value| value.as_name().ok())
        .map(|name| name.to_vec());
    if field_type.as_deref() != Some(b"Tx") {
        return Err(format!("field {name:?} is not a text field"));
    }
    {
        let field = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field object: {error}"))?;
        field.remove(b"V");
        field.remove(b"RV");
    }
    let da = field_default_appearance(document, field_id, &widget_ids);
    for widget_id in &widget_ids {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            &widget_ids,
            "",
            da.as_deref(),
            None,
        )?;
    }
    Ok(field_id)
}

/// Stores `/V` (ASCII literal, otherwise UTF-16BE with a BOM) and regenerates
/// the widget appearances for a text field.
pub(crate) fn write_text_value(
    document: &mut Document,
    field_id: ObjectId,
    widget_ids: &[ObjectId],
    value: &str,
) -> Result<(), String> {
    let ascii = value.chars().all(|ch| (32..=126).contains(&(ch as u8)));
    let value_object = if ascii {
        Object::String(value.as_bytes().to_vec().into(), StringFormat::Literal)
    } else {
        let mut units = vec![0xFE, 0xFF];
        for unit in value.encode_utf16() {
            units.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(units.into(), StringFormat::Hexadecimal)
    };
    {
        let field = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field object: {error}"))?;
        field.set("V", value_object);
    }
    let da = field_default_appearance(document, field_id, widget_ids);
    for widget_id in widget_ids {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            widget_ids,
            value,
            da.as_deref(),
            None,
        )?;
    }
    Ok(())
}

/// One terminal field with widget controls, collected for a re-bake.
struct AppearanceTarget {
    field_id: ObjectId,
    widgets: Vec<ObjectId>,
    field_type: Vec<u8>,
    value: Option<String>,
    labels: Vec<String>,
    selected: Vec<usize>,
    top_index: usize,
    combo: bool,
}

/// Regenerates every widget appearance when the AcroForm sets
/// `/NeedAppearances`, then clears the flag.  The stored `/AP` may not match
/// `/V`; the regenerated stream is generated from the value and the merged
/// `/DA` + `/DR`.  If any widget cannot be encoded the flag stays set
/// (pdfium `EPDF_FORM_REPAIR_BAKE_APPEARANCES`, fpdfsdk/epdf_form.cpp:2090-2158).
#[cfg(feature = "edit")]
pub fn bake_form_appearances(document: &mut Document) -> Result<usize, String> {
    if !torcular_content::forms::document_needs_appearances(document) {
        return Ok(0);
    }
    // Clear first: `defer_appearance` sets it again when a widget cannot be
    // baked, so the final state distinguishes "all baked" from "deferred".
    set_need_appearances(document, false);
    let targets = collect_appearance_targets(document);
    let mut baked = 0usize;
    for target in targets {
        let da = field_default_appearance(document, target.field_id, &target.widgets);
        for widget_id in target.widgets {
            let generated = match target.field_type.as_slice() {
                b"Tx" => generate_widget_appearance(
                    document,
                    target.field_id,
                    widget_id,
                    &[widget_id],
                    target.value.as_deref().unwrap_or(""),
                    da.as_deref(),
                    None,
                )?,
                b"Ch" => {
                    let selected = target.selected.clone();
                    let display = selected
                        .first()
                        .and_then(|index| target.labels.get(*index))
                        .cloned()
                        .or_else(|| target.value.clone())
                        .unwrap_or_default();
                    generate_widget_appearance(
                        document,
                        target.field_id,
                        widget_id,
                        &[widget_id],
                        &display,
                        da.as_deref(),
                        Some(ChoiceAppearance {
                            combo: target.combo,
                            labels: &target.labels,
                            selected: &selected,
                            top_index: target.top_index,
                        }),
                    )?
                }
                // Button appearances are state streams toggled through /AS;
                // a generated text appearance would be wrong.
                _ => false,
            };
            if generated {
                baked += 1;
            }
        }
    }
    Ok(baked)
}

fn collect_appearance_targets(document: &Document) -> Vec<AppearanceTarget> {
    let mut targets = Vec::new();
    let Some(acroform) = document.catalog().ok().and_then(|catalog| {
        catalog
            .get_deref(b"AcroForm", document)
            .ok()
            .and_then(|object| object.as_dict().ok())
    }) else {
        return targets;
    };
    let fields = acroform
        .get_deref(b"Fields", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|fields| fields.to_vec())
        .unwrap_or_default();
    collect_targets_in(document, &fields, 0, &mut targets);
    targets
}

fn collect_targets_in(
    document: &Document,
    fields: &[Object],
    depth: usize,
    targets: &mut Vec<AppearanceTarget>,
) {
    if depth > 32 {
        return;
    }
    for field in fields {
        let Object::Reference(id) = field else {
            continue;
        };
        let Ok(dict) = document.get_dictionary(*id) else {
            continue;
        };
        let field_type = inherited_name(document, *id, b"FT");
        let is_widget = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget");
        let current_is_field = field_type.is_some() || is_widget;
        let mut widgets = Vec::new();
        let mut child_fields = Vec::new();
        if let Ok(kids) = dict.get_deref(b"Kids", document).and_then(Object::as_array) {
            for kid in kids {
                let Object::Reference(kid_id) = kid else {
                    continue;
                };
                let kid_is_widget = document
                    .get_dictionary(*kid_id)
                    .ok()
                    .and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
                    .map(|name| name == b"Widget")
                    .unwrap_or(false);
                if current_is_field && kid_is_widget {
                    widgets.push(*kid_id);
                } else {
                    child_fields.push(kid.clone());
                }
            }
        }
        if widgets.is_empty() && current_is_field && is_widget {
            widgets.push(*id);
        }
        if current_is_field && !widgets.is_empty() {
            let flags = inherited_i64(document, *id, b"Ff").unwrap_or(0) as u32;
            let labels = inherited_choice_labels(document, *id);
            let selected = choice_selected_indices(document, *id, labels.len());
            let value = inherited_field_string(document, *id, b"V")
                .or_else(|| inherited_field_string(document, *id, b"DV"));
            targets.push(AppearanceTarget {
                field_id: *id,
                widgets,
                field_type: field_type.unwrap_or_default(),
                value,
                labels,
                selected,
                top_index: dict
                    .get(b"TI")
                    .ok()
                    .and_then(|object| object.as_i64().ok())
                    .filter(|value| *value >= 0)
                    .unwrap_or(0) as usize,
                combo: flags & (1 << 17) != 0,
            });
        }
        if !child_fields.is_empty() {
            collect_targets_in(document, &child_fields, depth + 1, targets);
        }
    }
}

/// Nearest `/FT` on the field or its `/Parent` chain.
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

fn inherited_i64(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<i64> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(value) = dict.get(key).and_then(Object::as_i64) {
            return Some(value);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn inherited_field_string(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Some(value) = field_object_string(document, dict.get(key).ok()) {
            return Some(value);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn field_object_string(document: &Document, object: Option<&Object>) -> Option<String> {
    match object? {
        Object::String(bytes, _) => Some(torcular_content::metadata::decode_pdf_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Array(values) => {
            let text = values
                .iter()
                .filter_map(|value| field_object_string(document, Some(value)))
                .collect::<Vec<_>>()
                .join(", ");
            (!text.is_empty()).then_some(text)
        }
        Object::Reference(id) => field_object_string(document, document.get_object(*id).ok()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Real(value) => Some(value.to_string()),
        _ => None,
    }
}

fn inherited_choice_labels(document: &Document, field_id: ObjectId) -> Vec<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(options) = dict.get_deref(b"Opt", document).and_then(Object::as_array) {
            return options
                .iter()
                .map(|option| match option {
                    Object::Array(pair) => pair
                        .get(1)
                        .and_then(|value| match value {
                            Object::String(bytes, _) => {
                                Some(torcular_content::metadata::decode_pdf_string(bytes))
                            }
                            Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    Object::String(bytes, _) => {
                        torcular_content::metadata::decode_pdf_string(bytes)
                    }
                    Object::Name(name) => String::from_utf8_lossy(name).into_owned(),
                    _ => String::new(),
                })
                .collect();
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    Vec::new()
}

fn choice_selected_indices(document: &Document, field_id: ObjectId, count: usize) -> Vec<usize> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(object) = dict.get_deref(b"I", document) {
            let raw: Vec<i64> = match object {
                Object::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_i64().ok())
                    .collect(),
                other => other.as_i64().ok().into_iter().collect(),
            };
            return raw
                .into_iter()
                .filter(|index| *index >= 0 && (*index as usize) < count)
                .map(|index| index as usize)
                .collect();
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    Vec::new()
}

/// Runs the AcroForm `/CO` calculation order after a value change.
///
/// Every target runs in array order; only text fields and combo boxes
/// calculate (a list box only on a selection change).  Each accepted
/// calculation is followed by validate and then format.  A rejected validate
/// restores the value that was stored before the calculation
/// (pdfium fpdfsdk/cpdfsdk_interactiveform.cpp:261-313; pdf.js
/// scripting_api/event.js:313-366).
#[cfg(feature = "edit")]
pub fn calculate_form_fields(
    document: &mut Document,
    provider: &mut dyn torcular_js::JsProvider,
    trigger: &str,
    selection_changed: bool,
) -> Result<CalculationReport, String> {
    let fields = torcular_content::document_form_fields(document);
    let info = torcular_content::forms::document_form_info(document);
    let mut report = CalculationReport::default();
    if info.calculation_order.is_empty() {
        return Ok(report);
    }
    for field_id in info.calculation_order {
        let Some(field) = fields
            .iter()
            .find(|field| field.object_id == Some(field_id))
        else {
            continue;
        };
        report.order.push(field.name.clone());
        let is_text = field.field_type == torcular_content::FieldType::Text;
        let is_combo =
            field.field_type == torcular_content::FieldType::Choice && field.choice_is_combo;
        let is_list =
            field.field_type == torcular_content::FieldType::Choice && !field.choice_is_combo;
        // A list box calculates only when its own selection changed; other
        // commit events leave its `/V` alone (pdfium
        // cpdfsdk_interactiveform.cpp:261-313).
        let list_selection_change =
            selection_changed && (trigger.is_empty() || trigger == field.name);
        if !(is_text || is_combo || (is_list && list_selection_change)) {
            report.skipped.push(field.name.clone());
            continue;
        }
        let Some(script) = field.actions.calculate.as_deref() else {
            report.skipped.push(field.name.clone());
            continue;
        };
        let widget_ids = field_widget_ids(document, field_id);
        let saved = field.value.clone().unwrap_or_default();
        let event = calculation_event(field, &saved);
        let entries = calculation_entries(&fields);
        let calculated = torcular_js::run_action(
            provider,
            torcular_js::ActionKind::Calculate,
            &event,
            script,
            &entries,
        )
        .map_err(|error| format!("calculate {}: {error}", field.name))?;
        if !calculated.accepted {
            report.skipped.push(field.name.clone());
            continue;
        }
        let mut value = saved.clone();
        if let Some(result) = calculated.value_string() {
            value = result;
            write_calculated_value(document, field, field_id, &widget_ids, &value)?;
        }
        let mut validate_rejected = false;
        if let Some(validate) = field.actions.validate.as_deref() {
            let event = calculation_event(field, &value);
            let outcome = torcular_js::run_action(
                provider,
                torcular_js::ActionKind::Validate,
                &event,
                validate,
                &calculation_entries(&fields),
            )
            .map_err(|error| format!("validate {}: {error}", field.name))?;
            if !outcome.accepted {
                validate_rejected = true;
            } else if let Some(result) = outcome.value_string() {
                // A validate script may rewrite the value (Acrobat commits the
                // modified event.value when it does not reject).
                if result != value {
                    value = result;
                    write_calculated_value(document, field, field_id, &widget_ids, &value)?;
                }
            }
        }
        if validate_rejected {
            // Rejected validate leaves /V unchanged at the pre-calculation
            // value (and its appearance follows it).
            if value != saved {
                write_calculated_value(document, field, field_id, &widget_ids, &saved)?;
            }
            report.rejected.push(field.name.clone());
            continue;
        }
        if let Some(format) = field.actions.format.as_deref() {
            let event = calculation_event(field, &value);
            let formatted = torcular_js::run_action(
                provider,
                torcular_js::ActionKind::Format,
                &event,
                format,
                &calculation_entries(&fields),
            )
            .map_err(|error| format!("format {}: {error}", field.name))?;
            // Formatting changes the painted text, not the stored /V.
            if let Some(display) = formatted.value_string() {
                if display != value {
                    regenerate_display(document, field_id, &widget_ids, &display)?;
                }
            }
        }
        report.updated.push(field.name.clone());
    }
    Ok(report)
}

/// Stores a calculated choice value: `/V` and `/I` are written together for
/// a matching export value; an editable combo box stores the text as-is.
pub(crate) fn write_choice_value(
    document: &mut Document,
    field_id: ObjectId,
    widget_ids: &[ObjectId],
    value: &str,
) -> Result<(), String> {
    let (options, flags, top_index) = {
        let dict = document
            .get_dictionary(field_id)
            .map_err(|error| format!("field: {error}"))?;
        let mut options = Vec::new();
        if let Ok(array) = dict.get_deref(b"Opt", document).and_then(Object::as_array) {
            for option in array {
                match option {
                    Object::String(bytes, _) => {
                        let text = torcular_content::metadata::decode_pdf_string(bytes);
                        options.push((text.clone(), text));
                    }
                    Object::Name(name) => {
                        let text = String::from_utf8_lossy(name).into_owned();
                        options.push((text.clone(), text));
                    }
                    Object::Array(pair) => {
                        let export = pair
                            .first()
                            .and_then(|value| match value {
                                Object::String(bytes, _) => {
                                    Some(torcular_content::metadata::decode_pdf_string(bytes))
                                }
                                Object::Name(name) => {
                                    Some(String::from_utf8_lossy(name).into_owned())
                                }
                                _ => None,
                            })
                            .unwrap_or_default();
                        let display = pair
                            .get(1)
                            .and_then(|value| match value {
                                Object::String(bytes, _) => {
                                    Some(torcular_content::metadata::decode_pdf_string(bytes))
                                }
                                Object::Name(name) => {
                                    Some(String::from_utf8_lossy(name).into_owned())
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| export.clone());
                        options.push((export, display));
                    }
                    _ => {}
                }
            }
        }
        let flags = dict
            .get(b"Ff")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .unwrap_or(0) as u32;
        let top_index = dict
            .get(b"TI")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .filter(|value| *value >= 0)
            .unwrap_or(0) as usize;
        (options, flags, top_index)
    };
    let Some(index) = options.iter().position(|(export, _)| export == value) else {
        // Editable combo boxes accept text outside /Opt; list boxes do not,
        // but the caller already checked the field is a calculate target.
        return write_text_value(document, field_id, widget_ids, value);
    };
    let export = options[index].0.clone();
    let display = options[index].1.clone();
    {
        let field = document
            .get_dictionary_mut(field_id)
            .map_err(|error| format!("field: {error}"))?;
        field.set(
            "V",
            Object::String(export.as_bytes().to_vec().into(), StringFormat::Literal),
        );
        field.set("I", Object::Array(vec![Object::Integer(index as i64)]));
    }
    let labels = options
        .iter()
        .map(|(_, display)| display.clone())
        .collect::<Vec<_>>();
    let da = field_default_appearance(document, field_id, widget_ids);
    for widget_id in widget_ids {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            widget_ids,
            &display,
            da.as_deref(),
            Some(ChoiceAppearance {
                combo: flags & (1 << 17) != 0,
                labels: &labels,
                selected: &[index],
                top_index,
            }),
        )?;
    }
    Ok(())
}

fn write_calculated_value(
    document: &mut Document,
    field: &torcular_content::FormField,
    field_id: ObjectId,
    widget_ids: &[ObjectId],
    value: &str,
) -> Result<(), String> {
    if field.field_type == torcular_content::FieldType::Choice {
        write_choice_value(document, field_id, widget_ids, value)
    } else {
        write_text_value(document, field_id, widget_ids, value)
    }
}

fn calculation_event(field: &torcular_content::FormField, value: &str) -> torcular_js::FieldEvent {
    let field_type = match field.field_type {
        torcular_content::FieldType::Text => "text",
        torcular_content::FieldType::Button => "button",
        torcular_content::FieldType::Choice if field.choice_is_combo => "combobox",
        torcular_content::FieldType::Choice => "listbox",
        torcular_content::FieldType::Signature => "signature",
        torcular_content::FieldType::Unknown => "unknown",
    };
    let mut event = torcular_js::FieldEvent::new(
        field.name.clone(),
        torcular_js::JsValue::String(value.to_string()),
    )
    .with_target(field.name.clone())
    .with_page(field.page.map(|page| page.saturating_sub(1)));
    event.field_type = field_type.to_string();
    event
}

fn calculation_entries(fields: &[torcular_content::FormField]) -> Vec<torcular_js::FieldEntry> {
    fields
        .iter()
        .filter(|field| !field.is_push_button())
        .map(|field| {
            // Per-type contribution: list boxes supply one selection, buttons
            // their checked export value, text/combo boxes `/V`
            // (pdf.js scripting_api/aform.js:360-392).
            let value = if field.is_list_box() {
                field
                    .selected_indices
                    .first()
                    .and_then(|index| field.options.get(*index))
                    .cloned()
                    .or_else(|| field.value.clone())
            } else {
                field.value.clone()
            };
            let kind = match field.field_type {
                torcular_content::FieldType::Text => torcular_js::FieldKind::Text,
                torcular_content::FieldType::Button if field.is_push_button() => {
                    torcular_js::FieldKind::PushButton
                }
                torcular_content::FieldType::Button => torcular_js::FieldKind::Button,
                torcular_content::FieldType::Choice if field.choice_is_combo => {
                    torcular_js::FieldKind::ComboBox
                }
                torcular_content::FieldType::Choice => torcular_js::FieldKind::ListBox,
                torcular_content::FieldType::Signature => torcular_js::FieldKind::Signature,
                torcular_content::FieldType::Unknown => torcular_js::FieldKind::Unknown,
            };
            torcular_js::FieldEntry::new(
                field.name.clone(),
                torcular_js::JsValue::String(value.unwrap_or_default()),
            )
            .with_kind(kind)
            .with_page(field.page.map(|page| page.saturating_sub(1)))
        })
        .collect()
}

fn field_widget_ids(document: &Document, field_id: ObjectId) -> Vec<ObjectId> {
    let Ok(dict) = document.get_dictionary(field_id) else {
        return Vec::new();
    };
    let mut widgets = Vec::new();
    if let Ok(kids) = dict.get_deref(b"Kids", document).and_then(Object::as_array) {
        for kid in kids {
            if let Object::Reference(id) = kid {
                if document
                    .get_dictionary(*id)
                    .ok()
                    .and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
                    .is_some_and(|name| name == b"Widget")
                {
                    widgets.push(*id);
                }
            }
        }
    }
    if widgets.is_empty() && dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget")
    {
        widgets.push(field_id);
    }
    widgets
}

/// Paints formatted text without changing `/V`.
pub(crate) fn regenerate_display(
    document: &mut Document,
    field_id: ObjectId,
    widget_ids: &[ObjectId],
    display: &str,
) -> Result<(), String> {
    let da = field_default_appearance(document, field_id, widget_ids);
    for widget_id in widget_ids {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            widget_ids,
            display,
            da.as_deref(),
            None,
        )?;
    }
    Ok(())
}

/// Regenerates a choice widget's appearance from updated `/Opt` labels and
/// selected indices.
pub(crate) fn regenerate_choice_appearance(
    document: &mut Document,
    field_id: ObjectId,
    widget_ids: &[ObjectId],
    labels: &[String],
    selected: &[usize],
    top_index: usize,
    combo: bool,
    display: &str,
) -> Result<(), String> {
    let da = field_default_appearance(document, field_id, widget_ids);
    for widget_id in widget_ids {
        generate_widget_appearance(
            document,
            field_id,
            *widget_id,
            widget_ids,
            display,
            da.as_deref(),
            Some(ChoiceAppearance {
                combo,
                labels,
                selected,
                top_index,
            }),
        )?;
    }
    Ok(())
}

/// Composites every widget appearance into its page content and removes the
/// widget annotations.
#[cfg(feature = "edit")]
pub fn flatten_fields(document: &mut Document) -> Result<usize, String> {
    flatten_fields_in_range(document, 0, u32::MAX)
}

/// Flattens widgets on the zero-based inclusive page range `start..=end`.
#[cfg(feature = "edit")]
pub fn flatten_fields_in_range(
    document: &mut Document,
    start: u32,
    end: u32,
) -> Result<usize, String> {
    flatten_range(document, start, end, false)
}

/// Flattens every annotation with a normal appearance on the zero-based
/// inclusive page range, removing both markup and widget annotations.
#[cfg(feature = "edit")]
pub fn flatten_annotations_in_range(
    document: &mut Document,
    start: u32,
    end: u32,
) -> Result<usize, String> {
    flatten_range(document, start, end, true)
}

/// Flattens every annotation with a normal appearance on all pages.
#[cfg(feature = "edit")]
pub fn flatten_annotations(document: &mut Document) -> Result<usize, String> {
    flatten_selected(document, None, true)
}

/// Flattens every annotation with a normal appearance on the listed zero-based
/// pages.  Duplicate page indices are ignored.
#[cfg(feature = "edit")]
pub fn flatten_annotations_in_pages(
    document: &mut Document,
    pages: &[u32],
) -> Result<usize, String> {
    let selected: std::collections::BTreeSet<u32> = pages.iter().copied().collect();
    flatten_selected(document, Some(&selected), true)
}

fn flatten_range(
    document: &mut Document,
    start: u32,
    end: u32,
    include_annotations: bool,
) -> Result<usize, String> {
    flatten_bounded(document, start, end, include_annotations)
}

fn flatten_bounded(
    document: &mut Document,
    start: u32,
    end: u32,
    include_annotations: bool,
) -> Result<usize, String> {
    flatten_filtered(document, include_annotations, |page_index| {
        page_index >= start && page_index <= end
    })
}

fn flatten_selected(
    document: &mut Document,
    selected: Option<&std::collections::BTreeSet<u32>>,
    include_annotations: bool,
) -> Result<usize, String> {
    flatten_filtered(document, include_annotations, |page_index| {
        selected.is_none_or(|selected| selected.contains(&page_index))
    })
}

fn flatten_filtered(
    document: &mut Document,
    include_annotations: bool,
    include_page: impl Fn(u32) -> bool,
) -> Result<usize, String> {
    let pages: Vec<ObjectId> = torcular_content::document_info(document)
        .map_err(|error| format!("page tree: {error}"))?
        .pages
        .into_iter()
        .map(|page| page.object_id)
        .collect();
    let mut flattened = 0usize;
    let mut flattened_ids = Vec::new();
    for (page_index, page_id) in pages.into_iter().enumerate() {
        let page_index = page_index as u32;
        if !include_page(page_index) {
            continue;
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
            _ => continue,
        };
        let mut page_flattened = Vec::new();
        for annot_id in annot_ids {
            let Some(dict) = document.get_dictionary(annot_id).ok().cloned() else {
                continue;
            };
            let is_widget = dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|name| name == b"Widget");
            if !is_widget && !include_annotations {
                continue;
            }
            // Invisible, hidden and NoView annotations are not painted; they
            // stay in /Annots and /Fields (pdfium fpdf_flatten.cpp:130-160).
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
            if is_widget {
                flattened_ids.push(annot_id);
            }
        }
        remove_widget_annots(document, page_id, &page_flattened)?;
    }
    prune_flattened_fields(document, &flattened_ids);
    Ok(flattened)
}

// ---------------------------------------------------------------------------
// field lookup
// ---------------------------------------------------------------------------

pub(crate) fn find_fillable_field(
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

pub(crate) fn named_field_read_only(document: &Document, name: &str) -> bool {
    find_fillable_field(document, name)
        .ok()
        .is_some_and(|(field_id, _)| inherited_read_only(document, field_id))
}

/// `/Ff` bit 1 (ReadOnly) is inheritable through the field tree.
pub(crate) fn inherited_read_only(document: &Document, field_id: ObjectId) -> bool {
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

/// `/DA` resolution: widget, then the field `/Parent` chain, then AcroForm.
/// An absent `/DA` returns `None`: the writer sets `/NeedAppearances` instead
/// of inventing a Helvetica (pdfium cpdf_formcontrol.cpp:193-204,
/// cpdf_formcontrol.cpp:213-270; pdf.js annotation.js:972-982).
pub(crate) fn field_default_appearance(
    document: &Document,
    field_id: ObjectId,
    widgets: &[ObjectId],
) -> Option<String> {
    let text = |dict: &Dictionary| match dict.get(b"DA").ok()? {
        Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    };
    for widget_id in widgets {
        if let Ok(dict) = document.get_dictionary(*widget_id) {
            if let Some(da) = text(dict) {
                return Some(da);
            }
        }
    }
    let mut current = document.get_dictionary(field_id).ok();
    for _ in 0..32 {
        let Some(dict) = current else {
            break;
        };
        if let Some(da) = text(dict) {
            return Some(da);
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
                return Some(da);
            }
        }
    }
    None
}

/// Sets or removes the AcroForm `/NeedAppearances` flag.  A reader that sees
/// the flag must regenerate appearances from the value; a writer sets it when
/// it cannot encode a correct appearance.
pub(crate) fn set_need_appearances(document: &mut Document, value: bool) {
    let acroform_id = document.catalog().ok().and_then(|catalog| {
        catalog
            .get(b"AcroForm")
            .ok()
            .and_then(|object| object.as_reference().ok())
    });
    if let Some(id) = acroform_id {
        if let Ok(dict) = document.get_dictionary_mut(id) {
            if value {
                dict.set("NeedAppearances", Object::Boolean(true));
            } else {
                dict.remove(b"NeedAppearances");
            }
        }
        return;
    }
    if let Ok(catalog) = document.catalog_mut() {
        if let Ok(Object::Dictionary(dict)) = catalog.get_mut(b"AcroForm") {
            if value {
                dict.set("NeedAppearances", Object::Boolean(true));
            } else {
                dict.remove(b"NeedAppearances");
            }
        }
    }
}

/// A value the writer cannot encode into a simple-font appearance: set the
/// flag rather than emitting a wrong `/AP`.
pub(crate) fn defer_appearance(document: &mut Document) -> Result<bool, String> {
    set_need_appearances(document, true);
    Ok(false)
}

/// True when every character can be written into the appearance's literal
/// string in a simple font with WinAnsiEncoding.
pub(crate) fn appearance_text_encodable(text: &str) -> bool {
    text.chars()
        .all(|ch| (' '..='~').contains(&ch) || ch == '\n' || ch == '\t')
}

/// A choice widget's list rows: display labels, selected row indices and the
/// first visible row (`/TI`).  A combo box shows only the selected label.
#[derive(Clone, Copy)]
struct ChoiceAppearance<'a> {
    combo: bool,
    labels: &'a [String],
    selected: &'a [usize],
    top_index: usize,
}

/// Parses `/Helv 12 Tf 0 g` into (font resource name, size, [r g b]).
pub(crate) fn parse_da(da: &str) -> (String, f32, [f32; 3]) {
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
pub(crate) fn field_flags(
    document: &Document,
    field_id: ObjectId,
    widgets: &[ObjectId],
) -> (u32, usize) {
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

pub(crate) fn normalize_rotation_degrees(degrees: i64) -> Option<i64> {
    let normalized = degrees.rem_euclid(360);
    (normalized % 90 == 0).then_some(normalized)
}

pub(crate) fn widget_rotation_degrees(document: &Document, widget_id: ObjectId) -> i64 {
    let mut current = Some(widget_id);
    for _ in 0..32 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        let mk = match dict.get(b"MK").ok() {
            Some(Object::Dictionary(mk)) => Some(mk.clone()),
            Some(Object::Reference(mk_id)) => document.get_dictionary(*mk_id).ok().cloned(),
            _ => None,
        };
        if let Some(mk) = mk {
            if let Some(value) = mk.get(b"R").ok().and_then(|object| object.as_i64().ok()) {
                if let Some(normalized) = normalize_rotation_degrees(value) {
                    return normalized;
                }
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    0
}

/// Applies `/MK /R` to an appearance body generated inside a physical BBox:
/// returns the logical content size and the PDF `cm` operator that rotates it
/// into the physical box.
pub(crate) fn rotation_layout(
    rotation: i64,
    physical_width: f32,
    physical_height: f32,
) -> (f32, f32, Option<String>) {
    match rotation.rem_euclid(360) {
        90 => (
            physical_height,
            physical_width,
            Some(format!("0 1 -1 0 {physical_width:.2} 0 cm")),
        ),
        180 => (
            physical_width,
            physical_height,
            Some(format!(
                "-1 0 0 -1 {physical_width:.2} {physical_height:.2} cm"
            )),
        ),
        270 => (
            physical_height,
            physical_width,
            Some(format!("0 -1 1 0 0 {physical_height:.2} cm")),
        ),
        _ => (physical_width, physical_height, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn generate_widget_appearance(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    widgets: &[ObjectId],
    value: &str,
    da: Option<&str>,
    choice: Option<ChoiceAppearance<'_>>,
) -> Result<bool, String> {
    let Some(da) = da else {
        // No /DA: the appearance has to come from a viewer that honours
        // /NeedAppearances; do not invent a face (M7/M13).
        return defer_appearance(document);
    };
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
    let physical_width = rect[2] - rect[0];
    let physical_height = rect[3] - rect[1];
    if physical_width <= 0.0 || physical_height <= 0.0 {
        return Ok(false); // Invisible widget: nothing to generate.
    }
    let rotation = widget_rotation_degrees(document, widget_id);
    let (width, height, rotation_cm) = rotation_layout(rotation, physical_width, physical_height);
    let (flags, max_len) = field_flags(document, field_id, widgets);
    let multiline = flags & (1 << 12) != 0;
    let password = flags & (1 << 13) != 0;
    let comb = flags & (1 << 24) != 0 && max_len > 0 && !multiline && !password;
    let display = if password {
        "*".repeat(value.chars().count())
    } else {
        value.to_string()
    };
    if !appearance_text_encodable(&display) {
        return defer_appearance(document);
    }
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

    // The appearance font is the resolved /DR resource.  A missing alias is
    // not replaced by an invented Helvetica: the value is still stored and
    // /NeedAppearances asks the viewer to generate the appearance.
    let Some(font_id) = da_font_ref else {
        return defer_appearance(document);
    };

    let mut content = String::new();
    content.push_str("/Tx BMC\nq\n");
    if let Some(rotation_cm) = &rotation_cm {
        content.push_str(rotation_cm);
        content.push('\n');
    }
    content.push_str(&format!(
        "1 1 1 rg 0 0 {width:.2} {height:.2} re f\nBT\n/{font_name} {font_size:.2} Tf {} {} {} rg\n",
        color[0], color[1], color[2]
    ));
    if let Some(choice) = choice.filter(|choice| !choice.combo) {
        // A list box paints visible rows starting at /TI and highlights the
        // selected indices (pdfium cpdf_generateap.cpp list-box path).
        let leading = font_size * 1.2;
        let rows = ((height / leading).floor() as usize).max(1);
        for (row, option_index) in (choice.top_index..choice.labels.len())
            .take(rows)
            .enumerate()
        {
            let top = height - row as f32 * leading;
            if choice.selected.contains(&option_index) {
                content.push_str(&format!(
                    "0.75 0.75 0.75 rg 0 {:.2} {width:.2} {leading:.2} re f\n",
                    top - leading
                ));
            }
            let baseline = top - leading + (leading - font_size) / 2.0 + font_size * 0.2;
            content.push_str(&format!(
                "{} {} {} rg 1 0 0 1 2 {baseline:.2} Tm ({}) Tj\n",
                color[0],
                color[1],
                color[2],
                escape_literal(&choice.labels[option_index])
            ));
        }
    } else if comb {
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
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(physical_width.round() as i64),
                Object::Integer(physical_height.round() as i64),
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
    Ok(true)
}

/// The /DA font name resolved through widget/field `/DR`, AcroForm `/DR`,
/// then the page `/Resources /Font` (pdfium cpdf_formcontrol.cpp:213-270;
/// pdf.js annotation.js:2017-2030).
pub(crate) fn da_font_resource(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    font_name: &str,
) -> Option<ObjectId> {
    let widget = document.get_dictionary(widget_id).ok().cloned();
    let mut field_chain = Vec::new();
    let mut current = document.get_dictionary(field_id).ok().cloned();
    for _ in 0..32 {
        let Some(dict) = current else {
            break;
        };
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok().cloned());
        field_chain.push(dict);
    }
    // Page /Resources /Font, following inherited /Resources.
    let page_id = widget
        .as_ref()
        .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
        .or_else(|| {
            field_chain
                .first()
                .and_then(|dict| dict.get(b"P").ok().and_then(|p| p.as_reference().ok()))
        });
    da_font_resource_from_parts(document, widget.as_ref(), &field_chain, page_id, font_name)
}

/// `da_font_resource` for callers that already hold the widget dictionary and
/// the field /Parent chain (an inline annotation has no object id).  The
/// lookup order is widget /DR, each field /DR, AcroForm /DR, then the page
/// /Resources /Font at `page_hint`.
pub(crate) fn da_font_resource_from_parts(
    document: &mut Document,
    widget: Option<&Dictionary>,
    field_chain: &[Dictionary],
    page_hint: Option<ObjectId>,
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

    if let Some(widget) = widget {
        if let Some(id) = lookup_dr(document, widget) {
            return Some(id);
        }
    }
    for dict in field_chain {
        if let Some(id) = lookup_dr(document, dict) {
            return Some(id);
        }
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
    let mut page = page_hint.and_then(|id| document.get_dictionary(id).ok().cloned());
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

pub(crate) fn escape_literal(text: &str) -> String {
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

pub(crate) fn annotation_rect(dict: &Dictionary) -> Option<[f32; 4]> {
    let array = dict
        .get(b"Rect")
        .ok()
        .and_then(|value| value.as_array().ok())?;
    let values: Vec<f32> = array
        .iter()
        .filter_map(|value| value.as_float().ok())
        .collect();
    (values.len() == 4).then(|| {
        // A reversed rectangle is normalized; the placement scale is always
        // positive (pdfium fpdf_annot.cpp GetRect normalizes bounds).
        [
            values[0].min(values[2]),
            values[1].min(values[3]),
            values[0].max(values[2]),
            values[1].max(values[3]),
        ]
    })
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
    let (bbox, matrix, content, resources) = {
        let stream = document
            .get_object(appearance_id)
            .and_then(Object::as_stream)
            .map_err(|error| format!("appearance: {error}"))?;
        let numbers = |key: &[u8]| -> Vec<f32> {
            stream
                .dict
                .get(key)
                .ok()
                .and_then(|value| value.as_array().ok())
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|value| value.as_float().ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        let bbox = numbers(b"BBox");
        let matrix = numbers(b"Matrix");
        let content = stream
            .get_plain_content()
            .map_err(|error| format!("appearance: {error}"))?;
        // The appearance's own /Resources (the /DA font) travel with it.
        let resources = stream.dict.get(b"Resources").ok().cloned();
        (bbox, matrix, content, resources)
    };
    // The /Matrix maps the form space into the page; placement works on the
    // axis-aligned bounds of the transformed /BBox, so rotation and skew stay
    // inside the form stream instead of being baked into the annotation.
    let aabb = if bbox.len() == 4 {
        transformed_aabb(&bbox, &matrix)
    } else {
        [0.0, 0.0, 1.0, 1.0]
    };
    let aw = aabb[2] - aabb[0];
    let ah = aabb[3] - aabb[1];
    let (sw, sh) = if aw.abs() <= 1e-6 || ah.abs() <= 1e-6 {
        // A degenerate box still draws, with scale 1 at the rect origin
        // (pdfium fpdf_annot.cpp:326-360).
        (1.0, 1.0)
    } else {
        ((rect[2] - rect[0]) / aw, (rect[3] - rect[1]) / ah)
    };
    let name = format!("TorcularFlat{}", flattened_counter());
    // Register the form XObject in the page resources, carrying the
    // appearance's own font resources (the /DA font).
    let mut form_dict = dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Form".to_vec().into()),
        "BBox" => bbox.iter().map(|v| (*v as f64).into()).collect::<Vec<Object>>(),
    };
    if matrix.len() == 6 {
        form_dict.set(
            "Matrix",
            matrix
                .iter()
                .map(|v| (*v as f64).into())
                .collect::<Vec<Object>>(),
        );
    }
    if let Some(dict) = resources {
        form_dict.set("Resources", dict);
    }
    let form_id = document.add_object(Stream::new(form_dict, content));
    let draw = format!(
        "q {:.6} 0 0 {:.6} {:.6} {:.6} cm /{name} Do Q\n",
        sw,
        sh,
        rect[0] - aabb[0] * sw,
        rect[1] - aabb[1] * sh,
    );
    append_to_page_content(document, page_id, draw.as_bytes())?;
    // Put the form XObject in the page resources under its name.
    register_page_xobject(document, page_id, &name, form_id)
}

/// Axis-aligned bounds of a `/BBox` transformed by a form `/Matrix`.
fn transformed_aabb(bbox: &[f32], matrix: &[f32]) -> [f32; 4] {
    let [a, b, c, d, e, f] = if matrix.len() == 6 {
        [
            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5],
        ]
    } else {
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
    };
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (x, y) in [
        (bbox[0], bbox[1]),
        (bbox[2], bbox[1]),
        (bbox[0], bbox[3]),
        (bbox[2], bbox[3]),
    ] {
        let tx = a * x + c * y + e;
        let ty = b * x + d * y + f;
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    [min_x, min_y, max_x, max_y]
}

fn flattened_counter() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn register_page_xobject(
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

pub(crate) fn append_to_page_content(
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

#[cfg(all(test, feature = "edit"))]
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
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
                "FT" => Object::Name(b"Ch".to_vec().into()),
                "T" => Object::String(b"color".to_vec().into(), StringFormat::Literal),
                "Rect" => vec![
                    Object::Integer(50),
                    Object::Integer(200),
                    Object::Integer(150),
                    Object::Integer(230),
                ],
                "P" => Object::Reference(page_id),
                "Opt" => vec![
                    Object::String(b"red".to_vec().into(), StringFormat::Literal),
                    Object::String(b"green".to_vec().into(), StringFormat::Literal),
                    Object::String(b"blue".to_vec().into(), StringFormat::Literal),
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
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
                "FT" => Object::Name(b"Btn".to_vec().into()),
                "T" => Object::String(b"subscribe".to_vec().into(), StringFormat::Literal),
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
        let font_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        });
        let dr_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
        });
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(choice_id),
                Object::Reference(checkbox_id),
            ],
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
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

    /// A minimal AcroForm document with one text field carrying a widget.
    fn acroform_pdf_with_da(da: &str) -> PdfFile {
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
        let field_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(
            Dictionary::default(),
            b"1 1 1 rg 0 0 400 300 re f".to_vec(),
        ));
        doc.objects.insert(
            field_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
                "FT" => Object::Name(b"Tx".to_vec().into()),
                "T" => Object::String(b"name".to_vec().into(), StringFormat::Literal),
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
            "DA" => Object::String(da.as_bytes().to_vec().into(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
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

    fn acroform_pdf() -> PdfFile {
        acroform_pdf_with_da("/Helv 10 Tf 0 g")
    }

    fn appearance_content(document: &Document, field_name: &str) -> String {
        let field = torcular_content::document_form_fields(document)
            .into_iter()
            .find(|field| field.name == field_name)
            .expect("field");
        let field_id = field.object_id.expect("indirect field");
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
    fn clearing_a_text_field_drops_the_value_and_the_drawn_text() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "filled value").unwrap();
        assert!(appearance_content(&document, "name").contains("filled value"));

        clear_text_field(&mut document, "name").unwrap();
        let field = torcular_content::document_form_fields(&document)
            .into_iter()
            .find(|field| field.name == "name")
            .expect("field");
        let field_id = field.object_id.expect("indirect field");
        assert!(document
            .get_dictionary(field_id)
            .unwrap()
            .get(b"V")
            .is_err());
        let content = appearance_content(&document, "name");
        assert!(!content.contains("filled value"), "{content}");

        // An empty value is the same request as clearing the field.
        fill_text_field(&mut document, "name", "again").unwrap();
        assert!(appearance_content(&document, "name").contains("again"));
        fill_text_field(&mut document, "name", "").unwrap();
        let content = appearance_content(&document, "name");
        assert!(!content.contains("again"), "{content}");
    }

    #[test]
    fn flattening_a_page_range_only_touches_that_range() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "flatten me").unwrap();
        assert_eq!(flatten_fields_in_range(&mut document, 1, 3).unwrap(), 0);
        assert_eq!(flatten_fields_in_range(&mut document, 0, 0).unwrap(), 1);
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
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Courier".to_vec().into()),
        });
        let field = document.get_dictionary_mut(field_id).unwrap();
        field.set(
            "DA",
            Object::String(b"/F2 8 Tf 0 g".to_vec().into(), StringFormat::Literal),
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
                    "Type" => Object::Name(b"XObject".to_vec().into()),
                    "Subtype" => Object::Name(b"Form".to_vec().into()),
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
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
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
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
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
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
                "FT" => Object::Name(b"Btn".to_vec().into()),
                "T" => Object::String(b"pick".to_vec().into(), StringFormat::Literal),
                "Ff" => Object::Integer(32768),
                "Opt" => vec![
                    Object::String(b"One".to_vec().into(), StringFormat::Literal),
                    Object::String(b"Two".to_vec().into(), StringFormat::Literal),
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
                "Type" => Object::Name(b"Page".to_vec().into()),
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
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
        });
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

    #[test]
    fn need_appearances_rebakes_stale_appearances_and_clears_the_flag() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        set_need_appearances(&mut document, true);
        let (field_id, _) = find_fillable_field(&document, "name").unwrap();
        document.get_dictionary_mut(field_id).unwrap().set(
            "V",
            Object::String(b"stale value".to_vec().into(), StringFormat::Literal),
        );

        assert!(torcular_content::forms::document_needs_appearances(
            &document
        ));
        assert_eq!(bake_form_appearances(&mut document).unwrap(), 1);
        let content = appearance_content(&document, "name");
        assert!(content.contains("stale value"), "{content}");
        // All widgets baked: the flag is cleared.
        assert!(!torcular_content::forms::document_needs_appearances(
            &document
        ));
    }

    #[test]
    fn unencodable_value_defers_with_need_appearances() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "café").unwrap();
        // The UTF-16 /V is stored but no appearance is invented.
        let fields = torcular_content::document_form_fields(&document);
        assert_eq!(fields[0].value.as_deref(), Some("café"));
        assert!(torcular_content::forms::document_needs_appearances(
            &document
        ));
        let (field_id, _) = find_fillable_field(&document, "name").unwrap();
        assert!(document
            .get_dictionary(field_id)
            .unwrap()
            .get(b"AP")
            .is_err());
    }

    #[test]
    fn unresolvable_da_font_defers_to_need_appearances() {
        // `/Missing` is not in /DR (which only holds Helv): do not replace it
        // with a Helvetica face (M7).
        let input = acroform_pdf_with_da("/Missing 10 Tf 0 g");
        let mut document = input.document().unwrap();
        fill_text_field(&mut document, "name", "plain").unwrap();
        assert!(torcular_content::forms::document_needs_appearances(
            &document
        ));
        let (field_id, _) = find_fillable_field(&document, "name").unwrap();
        assert!(document
            .get_dictionary(field_id)
            .unwrap()
            .get(b"AP")
            .is_err());
    }

    #[test]
    fn bake_keeps_need_appearances_when_a_font_cannot_be_resolved() {
        let input = acroform_pdf_with_da("/Missing 10 Tf 0 g");
        let mut document = input.document().unwrap();
        set_need_appearances(&mut document, true);
        assert_eq!(bake_form_appearances(&mut document).unwrap(), 0);
        assert!(torcular_content::forms::document_needs_appearances(
            &document
        ));
    }

    #[test]
    fn choice_fill_writes_v_and_i_and_paints_the_display_label() {
        let input = choice_pdf();
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "color").unwrap();
        document.get_dictionary_mut(field_id).unwrap().set(
            "Opt",
            Object::Array(vec![
                Object::Array(vec![
                    Object::string_literal(b"R".to_vec()),
                    Object::string_literal(b"Red".to_vec()),
                ]),
                Object::Array(vec![
                    Object::string_literal(b"G".to_vec()),
                    Object::string_literal(b"Green".to_vec()),
                ]),
            ]),
        );
        fill_text_field(&mut document, "color", "G").unwrap();

        let field_dict = document.get_dictionary(field_id).unwrap();
        assert_eq!(
            field_dict.get(b"V").unwrap().as_str().unwrap(),
            b"G".as_slice()
        );
        let Object::Array(indices) = field_dict.get(b"I").unwrap() else {
            panic!("I array");
        };
        assert_eq!(indices[0].as_i64().unwrap(), 1);

        let fields = torcular_content::document_form_fields(&document);
        let field = fields.iter().find(|field| field.name == "color").unwrap();
        assert_eq!(field.value.as_deref(), Some("G"));
        assert_eq!(field.selected_indices, vec![1]);
        assert_eq!(field.option_labels, ["Red", "Green"]);
        let content = appearance_content(&document, "color");
        assert!(content.contains("(Green) Tj"), "{content}");
        assert!(!content.contains("(G) Tj"), "{content}");
    }

    #[test]
    fn list_box_appearance_starts_at_ti() {
        let input = choice_pdf();
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "color").unwrap();
        {
            let field = document.get_dictionary_mut(field_id).unwrap();
            field.set(
                "Opt",
                Object::Array(vec![
                    Object::string_literal(b"a".to_vec()),
                    Object::string_literal(b"b".to_vec()),
                    Object::string_literal(b"c".to_vec()),
                    Object::string_literal(b"d".to_vec()),
                ]),
            );
            field.set("TI", Object::Integer(2));
        }
        fill_text_field(&mut document, "color", "c").unwrap();
        let content = appearance_content(&document, "color");
        // Two rows fit (height 30, 10 pt leading 12): rows start at /TI = 2.
        assert!(content.contains("(c) Tj"), "{content}");
        assert!(content.contains("(d) Tj"), "{content}");
        assert!(!content.contains("(a) Tj"), "{content}");
        assert!(!content.contains("(b) Tj"), "{content}");
    }

    /// A document with a text field `/CO` chain, a list box and a push button.
    fn calculation_pdf(calculation_order: &[&str]) -> PdfFile {
        calculation_pdf_with_validate(calculation_order, b"event.rc = false;")
    }

    fn calculation_pdf_with_validate(
        calculation_order: &[&str],
        validate_script: &[u8],
    ) -> PdfFile {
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
        let content_id = doc.add_object(Stream::new(Dictionary::default(), Vec::new()));
        let mut field_ids = std::collections::BTreeMap::new();
        let mut annots = Vec::new();
        for (name, field_type, value, extra) in [
            ("a", "Tx", Some("1"), true),
            ("b", "Tx", Some("2"), true),
            ("l", "Ch", Some("x"), true),
            ("p", "Btn", None, true),
        ] {
            let mut dict = dictionary! {
                "Type" => Object::Name(b"Annot".to_vec().into()),
                "Subtype" => Object::Name(b"Widget".to_vec().into()),
                "FT" => Object::Name(field_type.as_bytes().to_vec().into()),
                "T" => Object::String(name.as_bytes().to_vec().into(), StringFormat::Literal),
                "Rect" => vec![
                    Object::Integer(50),
                    Object::Integer(200),
                    Object::Integer(150),
                    Object::Integer(230),
                ],
                "P" => Object::Reference(page_id),
            };
            if let Some(value) = value {
                dict.set(
                    "V",
                    Object::String(value.as_bytes().to_vec().into(), StringFormat::Literal),
                );
            }
            if field_type == "Ch" {
                dict.set(
                    "Opt",
                    Object::Array(vec![
                        Object::string_literal(b"x".to_vec()),
                        Object::string_literal(b"y".to_vec()),
                    ]),
                );
            }
            if field_type == "Btn" {
                dict.set("Ff", Object::Integer(1 << 16));
            }
            if extra {
                let calculate = doc.add_object(dictionary! {
                    "S" => "JavaScript",
                    "JS" => Object::String(
                        format!("event.value = '{name}';").into_bytes().into(),
                        StringFormat::Literal,
                    ),
                });
                let mut actions = dictionary! { "C" => Object::Reference(calculate) };
                if name == "a" {
                    let format = doc.add_object(dictionary! {
                        "S" => "JavaScript",
                        "JS" => Object::String(b"event.value = 'formatted';".to_vec().into(), StringFormat::Literal),
                    });
                    actions.set("F", Object::Reference(format));
                }
                if name == "b" {
                    let validate = doc.add_object(dictionary! {
                        "S" => "JavaScript",
                        "JS" => Object::String(
                            validate_script.to_vec().into(),
                            StringFormat::Literal,
                        ),
                    });
                    actions.set("V", Object::Reference(validate));
                }
                dict.set("AA", Object::Dictionary(actions));
            }
            let id = doc.add_object(dict);
            field_ids.insert(name, id);
            annots.push(Object::Reference(id));
        }
        let order = calculation_order
            .iter()
            .filter_map(|name| field_ids.get(name).map(|id| Object::Reference(*id)))
            .collect();
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => annots.clone(),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
            "CO" => Object::Array(order),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "Annots" => Object::Array(annots),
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

    #[test]
    fn accepted_validate_rewrites_the_value_and_appearance() {
        use torcular_js::{ActionKind, CallbackProvider, JsRequest, JsValue};

        let input = calculation_pdf_with_validate(&["b"], b"event.value = event.value + '!';");
        let mut document = input.document().unwrap();
        let mut provider = CallbackProvider::new(|request: &JsRequest<'_>| {
            match (request.action, request.field_name) {
                (ActionKind::Calculate, "b") => Ok(JsValue::String("2".to_string())),
                (ActionKind::Validate, "b") => Ok(JsValue::String("[true,\"2!\"]".to_string())),
                _ => Ok(JsValue::Undefined),
            }
        });
        let report = calculate_form_fields(&mut document, &mut provider, "a", false).unwrap();
        assert!(report.rejected.is_empty());
        let fields = torcular_content::document_form_fields(&document);
        let b = fields.iter().find(|field| field.name == "b").unwrap();
        assert_eq!(b.value.as_deref(), Some("2!"));
        assert!(appearance_content(&document, "b").contains("(2!) Tj"));
    }

    #[test]
    fn calculation_runs_co_then_validate_then_format() {
        use torcular_js::{ActionKind, CallbackProvider, JsRequest, JsValue};

        let input = calculation_pdf(&["a", "l", "b", "p"]);
        let mut document = input.document().unwrap();
        let mut calls: Vec<(ActionKind, String)> = Vec::new();
        let mut provider = CallbackProvider::new(|request: &JsRequest<'_>| {
            calls.push((request.action, request.field_name.to_string()));
            match (request.action, request.field_name) {
                (ActionKind::Calculate, "a") => Ok(JsValue::Number(10.0)),
                (ActionKind::Format, "a") => Ok(JsValue::String("formatted 10".to_string())),
                (ActionKind::Calculate, "b") => Ok(JsValue::Number(20.0)),
                (ActionKind::Validate, "b") => Ok(JsValue::String("[false,null]".to_string())),
                _ => Ok(JsValue::Undefined),
            }
        });
        let report = calculate_form_fields(&mut document, &mut provider, "a", false).unwrap();

        assert_eq!(report.order, ["a", "l", "b", "p"]);
        assert_eq!(report.updated, ["a"]);
        assert_eq!(report.rejected, ["b"]);
        assert_eq!(report.skipped, ["l", "p"]);
        assert_eq!(
            calls,
            vec![
                (ActionKind::Calculate, "a".to_string()),
                (ActionKind::Format, "a".to_string()),
                (ActionKind::Calculate, "b".to_string()),
                (ActionKind::Validate, "b".to_string()),
            ]
        );

        let fields = torcular_content::document_form_fields(&document);
        let a = fields.iter().find(|field| field.name == "a").unwrap();
        // Formatting changes the painted text, not the stored value.
        assert_eq!(a.value.as_deref(), Some("10"));
        assert!(appearance_content(&document, "a").contains("formatted 10"));
        // A rejected validate leaves the pre-calculation value in place.
        let b = fields.iter().find(|field| field.name == "b").unwrap();
        assert_eq!(b.value.as_deref(), Some("2"));
        assert!(appearance_content(&document, "b").contains("(2) Tj"));
        let l = fields.iter().find(|field| field.name == "l").unwrap();
        assert_eq!(l.value.as_deref(), Some("x"));
        let p = fields.iter().find(|field| field.name == "p").unwrap();
        assert_eq!(p.value, None);
    }

    #[test]
    fn calculation_marks_a_list_box_as_a_target_on_selection_change() {
        use torcular_js::{ActionKind, CallbackProvider, JsRequest, JsValue};

        let input = calculation_pdf(&["l"]);
        let mut document = input.document().unwrap();
        let calls = std::cell::Cell::new(0usize);
        let mut provider = CallbackProvider::new(|request: &JsRequest<'_>| {
            calls.set(calls.get() + 1);
            assert_eq!(request.action, ActionKind::Calculate);
            assert_eq!(request.field_name, "l");
            Ok(JsValue::String("y".to_string()))
        });
        // Another field's selection change does not run this list box.
        let report = calculate_form_fields(&mut document, &mut provider, "a", true).unwrap();
        assert_eq!(report.skipped, ["l"]);
        assert_eq!(calls.get(), 0);
        let report = calculate_form_fields(&mut document, &mut provider, "l", true).unwrap();
        assert_eq!(report.updated, ["l"]);
        assert_eq!(calls.get(), 1);
        let fields = torcular_content::document_form_fields(&document);
        let l = fields.iter().find(|field| field.name == "l").unwrap();
        assert_eq!(l.value.as_deref(), Some("y"));
        assert_eq!(l.selected_indices, vec![1]);
    }

    #[test]
    fn flatten_maps_the_matrix_transformed_bbox_to_a_normalized_rect() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "name").unwrap();
        let appearance_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => Object::Name(b"XObject".to_vec().into()),
                "Subtype" => Object::Name(b"Form".to_vec().into()),
                "BBox" => vec![0.into(), 0.into(), 100.into(), 20.into()],
                "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 10.into(), 10.into()],
            },
            b"0 0 100 20 re f".to_vec(),
        ));
        let field = document.get_dictionary_mut(field_id).unwrap();
        field.set(
            "AP",
            Object::Dictionary(dictionary! {
                "N" => Object::Reference(appearance_id),
            }),
        );
        // Reversed /Rect: 100,200 -> 300,300 after normalization.
        field.set("Rect", vec![300.into(), 300.into(), 100.into(), 200.into()]);
        assert_eq!(flatten_fields(&mut document).unwrap(), 1);
        let info = torcular_content::document_info(&document).unwrap();
        let page = document.get_dictionary(info.pages[0].object_id).unwrap();
        let Object::Reference(content_id) = page.get(b"Contents").unwrap() else {
            panic!("contents");
        };
        let Object::Stream(stream) = document.get_object(*content_id).unwrap() else {
            panic!("stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        // aabb = [10 10 210 50]; rect = 200x100 -> scale 1 x 2.5,
        // translate = (100 - 10, 200 - 25).
        assert!(
            content.contains("1.000000 0 0 2.500000 90.000000 175.000000 cm"),
            "{content}"
        );
    }

    #[test]
    fn flatten_draws_a_degenerate_appearance_box_with_scale_one() {
        let input = acroform_pdf();
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "name").unwrap();
        let appearance_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => Object::Name(b"XObject".to_vec().into()),
                "Subtype" => Object::Name(b"Form".to_vec().into()),
                "BBox" => vec![5.into(), 5.into(), 5.into(), 5.into()],
            },
            b"0 0 1 1 re f".to_vec(),
        ));
        let field = document.get_dictionary_mut(field_id).unwrap();
        field.set(
            "AP",
            Object::Dictionary(dictionary! {
                "N" => Object::Reference(appearance_id),
            }),
        );
        field.set("Rect", vec![100.into(), 200.into(), 300.into(), 300.into()]);
        assert_eq!(flatten_fields(&mut document).unwrap(), 1);
        let info = torcular_content::document_info(&document).unwrap();
        let page = document.get_dictionary(info.pages[0].object_id).unwrap();
        let Object::Reference(content_id) = page.get(b"Contents").unwrap() else {
            panic!("contents");
        };
        let Object::Stream(stream) = document.get_object(*content_id).unwrap() else {
            panic!("stream");
        };
        let content = String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
        // Scale 1 anchored at the rect origin, not a negative or huge scale.
        assert!(
            content.contains("1.000000 0 0 1.000000 95.000000 195.000000 cm"),
            "{content}"
        );
    }
}

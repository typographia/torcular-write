//! Optional-content group visibility write-back from JavaScript actions.
//!
//! OCG visibility lives in the catalog `/OCProperties` dictionary: a view
//! configuration's `/BaseState`, `/ON`, `/OFF` and `/AS` entries.  A script
//! state change is persisted by putting the OCG reference in `/ON` or
//! `/OFF` and removing any `/AS` override for that group.

use std::collections::BTreeMap;

use torcular_js::{OcgOrderNode, OcgStateMutation};
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId};
use torcular_syntax::Document;

fn resolve_object<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..16 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

fn has_view_intent(dict: &Dictionary) -> bool {
    let Some(intent) = dict.get(b"Intent").ok() else {
        return false;
    };
    match intent {
        Object::Array(items) => items.iter().any(|item| {
            item.as_name()
                .is_ok_and(|name| name == b"View" || name == b"All")
        }),
        other => other
            .as_name()
            .is_ok_and(|name| name == b"View" || name == b"All"),
    }
}

fn ocg_names(document: &Document, properties: &Dictionary) -> BTreeMap<String, ObjectId> {
    let mut names = BTreeMap::new();
    let Some(array) = properties
        .get(b"OCGs")
        .ok()
        .and_then(|object| resolve_object(document, object))
        .and_then(|object| object.as_array().ok())
    else {
        return names;
    };
    for item in array {
        let Ok(id) = item.as_reference() else {
            continue;
        };
        let Some(dict) = resolve_object(document, item).and_then(|object| object.as_dict().ok())
        else {
            continue;
        };
        let Some(name) = dict
            .get(b"Name")
            .ok()
            .and_then(|object| resolve_object(document, object))
            .and_then(|object| object.as_str().ok())
            .map(torcular_content::metadata::decode_pdf_string)
        else {
            continue;
        };
        names.entry(name).or_insert(id);
    }
    names
}

fn set_usage_view_state(
    document: &mut Document,
    ocg_id: ObjectId,
    state: bool,
) -> Result<(), String> {
    let Ok(dict) = document.get_dictionary(ocg_id) else {
        return Ok(());
    };
    let Some(usage_object) = dict.get(b"Usage").ok().cloned() else {
        return Ok(());
    };
    let (usage_id, mut usage) = match usage_object {
        Object::Reference(id) => (
            Some(id),
            match document.get_dictionary(id) {
                Ok(value) => value.clone(),
                Err(_) => return Ok(()),
            },
        ),
        Object::Dictionary(value) => (None, value),
        _ => return Ok(()),
    };
    let Some(view_object) = usage.get(b"View").ok().cloned() else {
        return Ok(());
    };
    let (view_id, mut view) = match view_object {
        Object::Reference(id) => (
            Some(id),
            match document.get_dictionary(id) {
                Ok(value) => value.clone(),
                Err(_) => return Ok(()),
            },
        ),
        Object::Dictionary(value) => (None, value),
        _ => return Ok(()),
    };
    view.set(
        "ViewState",
        Object::Name(if state { b"ON".to_vec() } else { b"OFF".to_vec() }.into()),
    );
    if let Some(id) = view_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("OCG Usage View: {error}"))? = view;
    } else {
        usage.set("View", Object::Dictionary(view));
        if let Some(id) = usage_id {
            *document
                .get_dictionary_mut(id)
                .map_err(|error| format!("OCG Usage: {error}"))? = usage;
        } else {
            let mut updated = document
                .get_dictionary(ocg_id)
                .map_err(|error| format!("OCG dictionary: {error}"))?
                .clone();
            updated.set("Usage", Object::Dictionary(usage));
            *document
                .get_dictionary_mut(ocg_id)
                .map_err(|error| format!("OCG dictionary: {error}"))? = updated;
        }
    }
    Ok(())
}

fn remove_as_override(config: &mut Dictionary, target: ObjectId) {
    let Some(Object::Array(items)) = config.get(b"AS").ok().cloned() else {
        return;
    };
    let mut kept = Vec::new();
    let mut index = 0usize;
    while index < items.len() {
        match &items[index] {
            Object::Dictionary(event) => {
                let paired = matches!(items.get(index + 1), Some(Object::Dictionary(_)));
                let mut event = event.clone();
                if let Some(Object::Array(ocgs)) = event.get(b"OCGs").ok().cloned() {
                    let filtered: Vec<Object> = ocgs
                        .into_iter()
                        .filter(|item| item.as_reference().ok() != Some(target))
                        .collect();
                    if !filtered.is_empty() || event.get(b"OCGs").ok().and_then(|object| object.as_array().ok()).is_some_and(|array| {
                        array.iter().any(|item| item.as_reference().ok() == Some(target))
                    }) {
                        if filtered.is_empty() {
                            index += if paired { 2 } else { 1 };
                            continue;
                        }
                        event.set("OCGs", Object::Array(filtered));
                    }
                }
                kept.push(Object::Dictionary(event));
                if paired {
                    kept.push(items[index + 1].clone());
                    index += 2;
                } else {
                    index += 1;
                }
            }
            other if other.as_reference().ok() == Some(target) => {
                let skip_name = items
                    .get(index + 1)
                    .is_some_and(|item| matches!(item, Object::Name(_)));
                index += if skip_name { 2 } else { 1 };
            }
            other => {
                kept.push(other.clone());
                index += 1;
            }
        }
    }
    if kept.is_empty() {
        config.remove(b"AS");
    } else {
        config.set("AS", Object::Array(kept));
    }
}

enum ConfigSlot {
    D,
    DRef(ObjectId),
    ConfigsDirect(usize),
    ConfigsRef(ObjectId),
}

/// Applies OCG visibility mutations to the catalog `/OCProperties`.
pub fn apply_ocg_states(
    document: &mut Document,
    states: &[OcgStateMutation],
) -> Result<(), String> {
    if states.is_empty() {
        return Ok(());
    }
    let catalog_id = document
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|error| format!("catalog root: {error}"))?;
    let catalog = document
        .get_dictionary(catalog_id)
        .map_err(|error| format!("catalog: {error}"))?
        .clone();
    let ocproperties = catalog
        .get(b"OCProperties")
        .ok()
        .cloned()
        .ok_or_else(|| "document has no OCG properties".to_string())?;
    let (properties_id, mut properties) = match ocproperties {
        Object::Reference(id) => (
            Some(id),
            document
                .get_dictionary(id)
                .map_err(|error| format!("OCProperties: {error}"))?
                .clone(),
        ),
        Object::Dictionary(dict) => (None, dict),
        _ => return Err("document OCG properties are not a dictionary".to_string()),
    };
    let names = ocg_names(document, &properties);
    let mut updates = Vec::new();
    for state in states {
        let id = names
            .get(&state.name)
            .copied()
            .ok_or_else(|| format!("OCG {:?} was not found", state.name))?;
        updates.push((id, state.state));
    }

    let mut slot = None;
    let mut config = None;
    if let Some(Object::Array(configs)) = properties.get(b"Configs").ok().cloned() {
        for (index, item) in configs.iter().enumerate() {
            let Some(dict) =
                resolve_object(document, item).and_then(|object| object.as_dict().ok())
            else {
                continue;
            };
            if !has_view_intent(dict) {
                continue;
            }
            match item {
                Object::Reference(id) => {
                    slot = Some(ConfigSlot::ConfigsRef(*id));
                }
                Object::Dictionary(_) => {
                    slot = Some(ConfigSlot::ConfigsDirect(index));
                }
                _ => continue,
            }
            config = Some(dict.clone());
            break;
        }
    }
    if config.is_none() {
        if let Some(object) = properties.get(b"D").ok().cloned() {
            match object {
                Object::Reference(id) => {
                    config = Some(
                        document
                            .get_dictionary(id)
                            .map_err(|error| format!("OCMD config: {error}"))?
                            .clone(),
                    );
                    slot = Some(ConfigSlot::DRef(id));
                }
                Object::Dictionary(dict) => {
                    config = Some(dict);
                    slot = Some(ConfigSlot::D);
                }
                _ => return Err("document default OCG config is not a dictionary".to_string()),
            }
        }
    }
    let (slot, mut config) = match (slot, config) {
        (Some(slot), Some(config)) => (slot, config),
        _ => (ConfigSlot::D, Dictionary::default()),
    };

    let mut on = config
        .get(b"ON")
        .ok()
        .and_then(|object| object.as_array().ok())
        .cloned()
        .unwrap_or_default();
    let mut off = config
        .get(b"OFF")
        .ok()
        .and_then(|object| object.as_array().ok())
        .cloned()
        .unwrap_or_default();
    for (id, state) in updates {
        on.retain(|item| item.as_reference().ok() != Some(id));
        off.retain(|item| item.as_reference().ok() != Some(id));
        if state {
            on.push(Object::Reference(id));
        } else {
            off.push(Object::Reference(id));
        }
        remove_as_override(&mut config, id);
        set_usage_view_state(document, id, state)?;
    }
    if on.is_empty() {
        config.remove(b"ON");
    } else {
        config.set("ON", Object::Array(on));
    }
    if off.is_empty() {
        config.remove(b"OFF");
    } else {
        config.set("OFF", Object::Array(off));
    }

    match slot {
        ConfigSlot::D => {
            properties.set("D", Object::Dictionary(config));
        }
        ConfigSlot::DRef(id) => {
            *document
                .get_dictionary_mut(id)
                .map_err(|error| format!("OCMD config: {error}"))? = config;
        }
        ConfigSlot::ConfigsRef(id) => {
            *document
                .get_dictionary_mut(id)
                .map_err(|error| format!("OCMD config: {error}"))? = config;
        }
        ConfigSlot::ConfigsDirect(index) => {
            if let Some(Object::Array(mut configs)) = properties.get(b"Configs").ok().cloned() {
                if let Some(entry) = configs.get_mut(index) {
                    *entry = Object::Dictionary(config);
                }
                properties.set("Configs", Object::Array(configs));
            }
        }
    }
    if let Some(id) = properties_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("OCProperties: {error}"))? = properties;
    } else {
        document
            .get_dictionary_mut(catalog_id)
            .map_err(|error| format!("catalog: {error}"))?
            .set("OCProperties", Object::Dictionary(properties));
    }
    Ok(())
}

/// Applies an OCG display-order tree to `/OCProperties /D /Order`.
pub fn apply_ocg_order(document: &mut Document, order: &[OcgOrderNode]) -> Result<(), String> {
    let catalog_id = document
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|error| format!("catalog root: {error}"))?;
    let catalog = document
        .get_dictionary(catalog_id)
        .map_err(|error| format!("catalog: {error}"))?
        .clone();
    let ocproperties = catalog
        .get(b"OCProperties")
        .ok()
        .cloned()
        .ok_or_else(|| "document has no OCG properties".to_string())?;
    let (properties_id, mut properties) = match ocproperties {
        Object::Reference(id) => (
            Some(id),
            document
                .get_dictionary(id)
                .map_err(|error| format!("OCProperties: {error}"))?
                .clone(),
        ),
        Object::Dictionary(dict) => (None, dict),
        _ => return Err("document OCG properties are not a dictionary".to_string()),
    };
    let names = ocg_names(document, &properties);
    fn encode(
        nodes: &[OcgOrderNode],
        names: &BTreeMap<String, ObjectId>,
    ) -> Vec<Object> {
        let mut out = Vec::with_capacity(nodes.len());
        for node in nodes {
            match node {
                OcgOrderNode::Object(name) => {
                    if let Some(id) = names.get(name) {
                        out.push(Object::Reference(*id));
                    }
                }
                OcgOrderNode::Label(label) => {
                    out.push(crate::metadata::text_object(label));
                }
                OcgOrderNode::Group(children) => {
                    let group = encode(children, names);
                    if !group.is_empty() {
                        out.push(Object::Array(group));
                    }
                }
            }
        }
        out
    }
    let order_array = encode(order, &names);
    let (config_id, mut config) = match properties.get(b"D").ok().cloned() {
        Some(Object::Reference(id)) => (
            Some(id),
            document
                .get_dictionary(id)
                .map_err(|error| format!("OCMD config: {error}"))?
                .clone(),
        ),
        Some(Object::Dictionary(dict)) => (None, dict),
        _ => (None, Dictionary::new()),
    };
    if order_array.is_empty() {
        config.remove(b"Order");
    } else {
        config.set("Order", Object::Array(order_array));
    }
    if let Some(id) = config_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("OCMD config: {error}"))? = config;
    } else {
        properties.set("D", Object::Dictionary(config));
    }
    if let Some(id) = properties_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("OCProperties: {error}"))? = properties;
    } else {
        document
            .get_dictionary_mut(catalog_id)
            .map_err(|error| format!("catalog: {error}"))?
            .set("OCProperties", Object::Dictionary(properties));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::{Document, Object, ObjectId, PdfFile};

    fn ocg_document() -> (Document, ObjectId, ObjectId, ObjectId) {
        let mut document = Document::new();
        let catalog_id = document.new_object_id();
        let pages_id = document.new_object_id();
        let ocg_id = document.add_object(dictionary! {
            "Type" => Object::Name(b"OCG".to_vec().into()),
            "Name" => Object::String(b"Layer A".to_vec().into(), torcular_syntax::lopdf::StringFormat::Literal),
        });
        let ocg_b = document.add_object(dictionary! {
            "Type" => Object::Name(b"OCG".to_vec().into()),
            "Name" => Object::String(b"Layer B".to_vec().into(), torcular_syntax::lopdf::StringFormat::Literal),
        });
        let properties_id = document.add_object(dictionary! {
            "OCGs" => vec![Object::Reference(ocg_id), Object::Reference(ocg_b)],
            "D" => dictionary! {
                "BaseState" => Object::Name(b"ON".to_vec().into()),
                "ON" => vec![Object::Reference(ocg_id)],
                "OFF" => vec![Object::Reference(ocg_b)],
                "AS" => vec![
                    Object::Reference(ocg_b),
                    Object::Name(b"OFF".to_vec().into()),
                ],
            },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => Vec::<Object>::new(),
                "Count" => Object::Integer(0),
            }),
        );
        document.objects.insert(
            catalog_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Catalog".to_vec().into()),
                "Pages" => Object::Reference(pages_id),
                "OCProperties" => Object::Reference(properties_id),
            }),
        );
        document.trailer.set("Root", catalog_id);
        (document, ocg_id, ocg_b, properties_id)
    }

    #[test]
    fn toggles_on_off_arrays_and_removes_as_overrides() {
        let (mut document, ocg_id, ocg_b, properties_id) = ocg_document();
        apply_ocg_states(
            &mut document,
            &[
                OcgStateMutation {
                    name: "Layer A".to_string(),
                    state: false,
                },
                OcgStateMutation {
                    name: "Layer B".to_string(),
                    state: true,
                },
            ],
        )
        .unwrap();
        let properties = document.get_dictionary(properties_id).unwrap();
        let config = properties.get(b"D").unwrap().as_dict().unwrap();
        let on: Vec<ObjectId> = config
            .get(b"ON")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_reference().ok())
            .collect();
        let off: Vec<ObjectId> = config
            .get(b"OFF")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_reference().ok())
            .collect();
        assert_eq!(on, vec![ocg_b]);
        assert_eq!(off, vec![ocg_id]);
        assert!(config.get(b"AS").is_err());

        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let mut reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        apply_ocg_states(
            &mut reloaded,
            &[OcgStateMutation {
                name: "Layer B".to_string(),
                state: false,
            }],
        )
        .unwrap();
        let config = reloaded
            .get_dictionary(properties_id)
            .unwrap()
            .get(b"D")
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(config.get(b"ON").is_err());
        let off: Vec<ObjectId> = config
            .get(b"OFF")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_reference().ok())
            .collect();
        assert_eq!(off, vec![ocg_id, ocg_b]);
    }

    #[test]
    fn writes_view_usage_state_for_ocgs_with_usage_dictionary() {
        let (mut document, ocg_id, ocg_b, _) = ocg_document();
        let view_id = document.add_object(dictionary! {
            "ViewState" => Object::Name(b"OFF".to_vec().into()),
        });
        document
            .get_dictionary_mut(ocg_id)
            .unwrap()
            .set(
                "Usage",
                Object::Dictionary(dictionary! {
                    "View" => Object::Reference(view_id),
                }),
            );
        apply_ocg_states(
            &mut document,
            &[OcgStateMutation {
                name: "Layer A".to_string(),
                state: true,
            }],
        )
        .unwrap();
        assert_eq!(
            document
                .get_dictionary(view_id)
                .unwrap()
                .get(b"ViewState")
                .unwrap()
                .as_name()
                .unwrap(),
            b"ON".as_slice()
        );
        apply_ocg_states(
            &mut document,
            &[OcgStateMutation {
                name: "Layer A".to_string(),
                state: false,
            }],
        )
        .unwrap();
        assert_eq!(
            document
                .get_dictionary(view_id)
                .unwrap()
                .get(b"ViewState")
                .unwrap()
                .as_name()
                .unwrap(),
            b"OFF".as_slice()
        );
        assert!(document.get_dictionary(ocg_b).is_ok());
    }

    #[test]
    fn updates_configs_view_entry_and_rejects_unknown_ocg() {
        let (mut document, ocg_id, ocg_b, properties_id) = ocg_document();
        let config_id = document.add_object(dictionary! {
            "Intent" => vec![Object::Name(b"View".to_vec().into())],
            "BaseState" => Object::Name(b"OFF".to_vec().into()),
            "ON" => Vec::<Object>::new(),
            "OFF" => Vec::<Object>::new(),
        });
        document
            .get_dictionary_mut(properties_id)
            .unwrap()
            .set(
                "Configs",
                Object::Array(vec![Object::Reference(config_id)]),
            );
        apply_ocg_states(
            &mut document,
            &[OcgStateMutation {
                name: "Layer B".to_string(),
                state: true,
            }],
        )
        .unwrap();
        let config = document.get_dictionary(config_id).unwrap();
        let on: Vec<ObjectId> = config
            .get(b"ON")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_reference().ok())
            .collect();
        assert_eq!(on, vec![ocg_b]);
        assert_ne!(on, vec![ocg_id]);
        assert!(apply_ocg_states(
            &mut document,
            &[OcgStateMutation {
                name: "Missing".to_string(),
                state: true,
            }]
        )
        .is_err());
    }
    #[test]
    fn writes_nested_ocg_order_with_labels() {
        let (mut document, ocg_a, ocg_b, properties_id) = ocg_document();
        apply_ocg_order(
            &mut document,
            &[
                OcgOrderNode::Object("Layer B".to_string()),
                OcgOrderNode::Group(vec![
                    OcgOrderNode::Object("Layer A".to_string()),
                    OcgOrderNode::Label("Section".to_string()),
                ]),
            ],
        )
        .unwrap();
        let properties = document.get_dictionary(properties_id).unwrap().clone();
        let config = properties.get(b"D").unwrap().as_dict().unwrap();
        let order = config.get(b"Order").unwrap().as_array().unwrap();
        assert_eq!(order.len(), 2);
        assert_eq!(order[0].as_reference().unwrap(), ocg_b);
        let group = order[1].as_array().unwrap();
        assert_eq!(group.len(), 2);
        assert_eq!(group[0].as_reference().unwrap(), ocg_a);
        assert_eq!(group[1].as_str().unwrap(), b"Section");

        apply_ocg_order(&mut document, &[]).unwrap();
        let properties = document.get_dictionary(properties_id).unwrap().clone();
        let config = properties.get(b"D").unwrap().as_dict().unwrap();
        assert!(config.get(b"Order").is_err());
    }

}

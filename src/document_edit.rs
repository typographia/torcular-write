//! Document-level Acrobat JavaScript actions (`/AA` on the catalog).

pub use torcular_js::{DocumentActionEdit, DocumentScriptEdit};
use torcular_syntax::lopdf::Dictionary;
use torcular_syntax::{Document, Object, PdfFile};

use crate::WriteError;

fn action_trigger_key(trigger: &str) -> Option<&'static [u8]> {
    match trigger.trim().to_ascii_lowercase().as_str() {
        "willclose" | "wc" => Some(b"WC"),
        "willsave" | "ws" => Some(b"WS"),
        "didsave" | "ds" => Some(b"DS"),
        "willprint" | "wp" => Some(b"WP"),
        "didprint" | "dp" => Some(b"DP"),
        _ => None,
    }
}

/// Applies document-level `/AA` action edits to the catalog, in order.
pub fn apply_document_actions(
    document: &mut Document,
    edits: &[DocumentActionEdit],
) -> Result<(), String> {
    let existing = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"AA").ok())
        .cloned();
    let mut aa = match existing {
        Some(Object::Dictionary(dict)) => dict,
        Some(Object::Reference(id)) => document.get_dictionary(id).ok().cloned().unwrap_or_default(),
        _ => Dictionary::new(),
    };
    for edit in edits {
        let Some(key) = action_trigger_key(&edit.trigger) else {
            continue;
        };
        if edit.remove || edit.script.is_empty() {
            aa.remove(key);
        } else {
            let mut entry = Dictionary::new();
            entry.set("S", Object::Name(b"JavaScript".to_vec().into()));
            entry.set("JS", crate::metadata::text_object(&edit.script));
            aa.set(key.to_vec(), Object::Dictionary(entry));
        }
    }
    let catalog = document.catalog_mut().map_err(|error| error.to_string())?;
    if aa.is_empty() {
        catalog.remove(b"AA");
    } else {
        catalog.set("AA", Object::Dictionary(aa));
    }
    Ok(())
}

/// Applies document-level JavaScript action edits and saves the result.
pub fn write_with_document_actions(
    input: &PdfFile,
    edits: &[DocumentActionEdit],
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    crate::annotation::write_with_edit(input, incremental, |document| {
        apply_document_actions(document, edits)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn fixture() -> Document {
        let mut document = Document::with_version("1.7");
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages),
        });
        document.trailer.set("Root", catalog);
        document
    }

    #[test]
    fn applies_and_removes_document_javascript_actions() {
        let mut document = fixture();
        apply_document_actions(
            &mut document,
            &[
                DocumentActionEdit {
                    trigger: "WillSave".to_string(),
                    script: "app.alert('saved');".to_string(),
                    remove: false,
                },
                DocumentActionEdit {
                    trigger: "DidPrint".to_string(),
                    script: "\u{4e2d}\u{6587}".to_string(),
                    remove: false,
                },
            ],
        )
        .unwrap();
        let aa = document
            .catalog()
            .unwrap()
            .get(b"AA")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let save = aa.get(b"WS").unwrap().as_dict().unwrap();
        assert_eq!(save.get(b"S").unwrap().as_name().unwrap(), b"JavaScript");
        assert_eq!(
            save.get(b"JS").unwrap().as_str().unwrap(),
            b"app.alert('saved');"
        );
        let print = aa.get(b"DP").unwrap().as_dict().unwrap();
        let mut expected = vec![0xFE, 0xFF];
        for unit in "\u{4e2d}\u{6587}".encode_utf16() {
            expected.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(print.get(b"JS").unwrap().as_str().unwrap(), expected.as_slice());
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reloaded = PdfFile::from_bytes(bytes);
        let reloaded_document = reloaded.document().unwrap();
        let actions = torcular_content::document_actions(&reloaded_document);
        assert_eq!(actions.events.get("WS").map(String::as_str), Some("app.alert('saved');"));
        assert_eq!(actions.events.get("DP").map(String::as_str), Some("\u{4e2d}\u{6587}"));

        apply_document_actions(
            &mut document,
            &[
                DocumentActionEdit {
                    trigger: "WillSave".to_string(),
                    script: String::new(),
                    remove: true,
                },
                DocumentActionEdit {
                    trigger: "DidPrint".to_string(),
                    script: String::new(),
                    remove: true,
                },
            ],
        )
        .unwrap();
        assert!(document.catalog().unwrap().get(b"AA").is_err());
    }
    #[test]
    fn rewrites_javascript_name_tree_and_preserves_other_names() {
        use torcular_js::DocumentScriptEdit;
        use torcular_syntax::lopdf::dictionary;
        let mut document = fixture();
        document
            .catalog_mut()
            .unwrap()
            .set(
                "Names",
                Object::Dictionary(dictionary! {
                    "Dests" => Object::Dictionary(dictionary! {}),
                }),
            );
        apply_document_scripts(
            &mut document,
            &[
                DocumentScriptEdit {
                    name: "My Code".to_string(),
                    script: "app.beep(0);".to_string(),
                    remove: false,
                },
                DocumentScriptEdit {
                    name: "Other".to_string(),
                    script: "app.alert(1);".to_string(),
                    remove: false,
                },
            ],
        )
        .unwrap();
        let names = document
            .catalog()
            .unwrap()
            .get_deref(b"Names", &document)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        assert!(names.get(b"Dests").is_ok());
        let leaf = names
            .get(b"JavaScript")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let pairs = leaf.get(b"Names").unwrap().as_array().unwrap();
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[0].as_str().unwrap(), b"My Code");
        let first = document
            .get_object(pairs[1].as_reference().unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(first.get(b"S").unwrap().as_name().unwrap(), b"JavaScript");
        assert_eq!(first.get(b"JS").unwrap().as_str().unwrap(), b"app.beep(0);");
        assert_eq!(pairs[2].as_str().unwrap(), b"Other");

        apply_document_scripts(
            &mut document,
            &[
                DocumentScriptEdit {
                    name: "My Code".to_string(),
                    script: "app.beep(1);".to_string(),
                    remove: false,
                },
                DocumentScriptEdit {
                    name: "Other".to_string(),
                    script: String::new(),
                    remove: true,
                },
            ],
        )
        .unwrap();
        let names = document
            .catalog()
            .unwrap()
            .get_deref(b"Names", &document)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let leaf = names
            .get(b"JavaScript")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let pairs = leaf.get(b"Names").unwrap().as_array().unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].as_str().unwrap(), b"My Code");
        let first = document
            .get_object(pairs[1].as_reference().unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(first.get(b"JS").unwrap().as_str().unwrap(), b"app.beep(1);");

        apply_document_scripts(
            &mut document,
            &[DocumentScriptEdit {
                name: "My Code".to_string(),
                script: String::new(),
                remove: true,
            }],
        )
        .unwrap();
        let names = document
            .catalog()
            .unwrap()
            .get_deref(b"Names", &document)
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        assert!(names.get(b"JavaScript").is_err());
        assert!(names.get(b"Dests").is_ok());
    }

}

/// Applies document-level `/Names /JavaScript` script edits, rebuilding one
/// sorted name-tree leaf while preserving other `/Names` categories.
pub fn apply_document_scripts(
    document: &mut Document,
    edits: &[torcular_js::DocumentScriptEdit],
) -> Result<(), String> {
    use std::collections::BTreeMap;
    let names_value = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Names").ok())
        .cloned();
    let (names_id, mut names) = match names_value {
        Some(Object::Reference(id)) => (
            Some(id),
            document.get_dictionary(id).ok().cloned().unwrap_or_default(),
        ),
        Some(Object::Dictionary(dict)) => (None, dict),
        _ => (None, Dictionary::new()),
    };
    let mut entries: BTreeMap<String, Object> = BTreeMap::new();
    if let Some(tree) = names.get(b"JavaScript").ok() {
        collect_script_tree(document, tree, &mut entries, 0);
    }
    for edit in edits {
        if edit.name.is_empty() {
            continue;
        }
        if edit.remove || edit.script.is_empty() {
            entries.remove(&edit.name);
        } else {
            let mut entry = Dictionary::new();
            entry.set("S", Object::Name(b"JavaScript".to_vec().into()));
            entry.set("JS", crate::metadata::text_object(&edit.script));
            let action_id = document.add_object(entry);
            entries.insert(edit.name.clone(), Object::Reference(action_id));
        }
    }
    if entries.is_empty() {
        names.remove(b"JavaScript");
    } else {
        let mut sorted: Vec<(Vec<u8>, Object)> = entries
            .into_iter()
            .map(|(name, value)| {
                let key = match crate::metadata::text_object(&name) {
                    Object::String(bytes, _) => bytes.to_vec(),
                    _ => name.into_bytes(),
                };
                (key, value)
            })
            .collect();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        let mut pairs = Vec::with_capacity(sorted.len() * 2);
        for (key, value) in sorted {
            pairs.push(Object::String(
                torcular_syntax::lopdf::PdfString::new(key),
                torcular_syntax::lopdf::StringFormat::Literal,
            ));
            pairs.push(value);
        }
        let mut leaf = Dictionary::new();
        leaf.set("Names", Object::Array(pairs));
        names.set("JavaScript", Object::Dictionary(leaf));
    }
    if let Some(id) = names_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("catalog Names dictionary: {error}"))? = names;
    } else {
        document
            .catalog_mut()
            .map_err(|error| format!("catalog: {error}"))?
            .set("Names", Object::Dictionary(names));
    }
    Ok(())
}

fn collect_script_tree(
    document: &Document,
    object: &Object,
    entries: &mut std::collections::BTreeMap<String, Object>,
    depth: u8,
) {
    if depth > 16 {
        return;
    }
    let resolved = match object {
        Object::Reference(id) => document.get_object(*id).ok(),
        other => Some(other),
    };
    let Some(resolved) = resolved else {
        return;
    };
    match resolved {
        Object::Dictionary(dict) => {
            if let Ok(Object::Array(pairs)) = dict.get(b"Names") {
                let mut index = 0usize;
                while index + 1 < pairs.len() {
                    let key_bytes = match &pairs[index] {
                        Object::String(bytes, _) => Some(bytes.as_slice()),
                        _ => None,
                    };
                    if let Some(key_bytes) = key_bytes {
                        let name = torcular_content::metadata::decode_pdf_string(key_bytes);
                        entries.insert(name, pairs[index + 1].clone());
                    }
                    index += 2;
                }
            }
            if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
                for kid in kids {
                    collect_script_tree(document, kid, entries, depth + 1);
                }
            }
        }
        Object::Array(pairs) => {
            let mut index = 0usize;
            while index + 1 < pairs.len() {
                if let Object::String(bytes, _) = &pairs[index] {
                    let name = torcular_content::metadata::decode_pdf_string(bytes.as_slice());
                    entries.insert(name, pairs[index + 1].clone());
                }
                index += 2;
            }
        }
        _ => {}
    }
}

/// Applies document-level JavaScript script edits and saves the result.
pub fn write_with_document_scripts(
    input: &PdfFile,
    edits: &[torcular_js::DocumentScriptEdit],
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    crate::annotation::write_with_edit(input, incremental, |document| {
        apply_document_scripts(document, edits)
    })
}

//! Document-level Acrobat JavaScript actions (`/AA` on the catalog).

use torcular_js::DocumentActionEdit;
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
}

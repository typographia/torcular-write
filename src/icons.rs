//! Document-level named icons (`/Names /TorcularIcons`).
//!
//! Acrobat's document-level named-icon tree has no public PDF layout.  The
//! writer stores Torcular-managed icons in a standard PDF name tree under the
//! private catalog key `/Names /TorcularIcons`: keys are sorted PDF strings
//! and values are references to Form XObject streams (the same appearance
//! representation button `/MK` icons use).  Each form carries a private
//! `/TorcularIcon` dictionary with `/Format`, `/Width` and `/Height` so the
//! reader can reconstruct the JavaScript icon metadata without decoding the
//! image.  Other PDF readers ignore the unknown `/Names` category.

use std::collections::BTreeMap;

use torcular_content::metadata::decode_pdf_string;
use torcular_js::{DocumentIconEdit, IconArtwork};
use torcular_syntax::lopdf::{Dictionary, Object, PdfString, StringFormat};
use torcular_syntax::{Document, ObjectId, PdfFile};

use crate::WriteError;

const ICON_TREE_KEY: &[u8] = b"TorcularIcons";

/// Applies document-level named-icon edits in order.
///
/// Each edit either embeds new artwork, aliases an existing named icon
/// (`source_icon`), or removes a name.  The icon name tree is rebuilt and
/// other `/Names` categories are preserved.
pub fn apply_icon_edits(document: &mut Document, edits: &[DocumentIconEdit]) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let mut entries = collect_entries(document)?;
    for edit in edits {
        if edit.name.is_empty() {
            return Err("icon name is empty".to_string());
        }
        if edit.remove {
            entries.remove(&edit.name);
            continue;
        }
        if let Some(artwork) = &edit.artwork {
            let embedded = crate::form_mutate::embed_icon_artwork(document, artwork)?
                .ok_or_else(|| format!("icon {:?} has no artwork bytes", edit.name))?;
            annotate_icon_stream(
                document,
                embedded.form_id,
                &embedded.format,
                embedded.width,
                embedded.height,
            )?;
            entries.insert(edit.name.clone(), Object::Reference(embedded.form_id));
            continue;
        }
        if let Some(source) = &edit.source_icon {
            let value = entries.get(source).cloned().ok_or_else(|| {
                format!(
                    "icon {:?} references unknown named icon {:?}",
                    edit.name, source
                )
            })?;
            entries.insert(edit.name.clone(), value);
            continue;
        }
        return Err(format!(
            "icon {:?} has neither artwork bytes nor a source icon",
            edit.name
        ));
    }
    rebuild_icon_tree(document, &entries)
}

fn annotate_icon_stream(
    document: &mut Document,
    form_id: ObjectId,
    format: &str,
    width: f32,
    height: f32,
) -> Result<(), String> {
    let object = document
        .get_object_mut(form_id)
        .map_err(|error| format!("icon form {form_id:?}: {error}"))?;
    let Object::Stream(stream) = object else {
        return Err(format!("icon form {form_id:?} is not a stream"));
    };
    let mut meta = Dictionary::new();
    meta.set("Format", Object::string_literal(format.as_bytes().to_vec()));
    meta.set(
        "Width",
        Object::Integer(width.round().max(0.0) as i64),
    );
    meta.set(
        "Height",
        Object::Integer(height.round().max(0.0) as i64),
    );
    stream.dict.set("TorcularIcon", Object::Dictionary(meta));
    Ok(())
}

fn collect_entries(document: &Document) -> Result<BTreeMap<String, Object>, String> {
    let Ok(catalog) = document.catalog() else {
        return Ok(BTreeMap::new());
    };
    let names = match catalog.get_opt(b"Names") {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        _ => None,
    };
    let Some(names) = names else {
        return Ok(BTreeMap::new());
    };
    let root = match names.get_opt(ICON_TREE_KEY) {
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok(),
        Some(Object::Dictionary(dict)) => Some(dict),
        _ => None,
    };
    let mut entries = BTreeMap::new();
    if let Some(root) = root {
        collect_node(document, root, &mut entries, 0);
    }
    Ok(entries)
}

fn collect_node(
    document: &Document,
    node: &Dictionary,
    entries: &mut BTreeMap<String, Object>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(names) = node.get(b"Names").and_then(Object::as_array) {
        let mut index = 0usize;
        while index + 1 < names.len() {
            let key = match &names[index] {
                Object::String(bytes, _) => Some(decode_pdf_string(bytes)),
                Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
                _ => None,
            };
            if let Some(key) = key {
                entries.insert(key, names[index + 1].clone());
            }
            index += 2;
        }
    }
    if let Ok(kids) = node.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            let dict = match kid {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            };
            if let Some(dict) = dict {
                collect_node(document, dict, entries, depth + 1);
            }
        }
    }
}

fn rebuild_icon_tree(
    document: &mut Document,
    entries: &BTreeMap<String, Object>,
) -> Result<(), String> {
    let names_value = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Names").ok().cloned());
    let (names_id, mut names) = match names_value {
        Some(Object::Reference(id)) => (
            Some(id),
            document.get_dictionary(id).ok().cloned().unwrap_or_default(),
        ),
        Some(Object::Dictionary(dict)) => (None, dict),
        _ => (None, Dictionary::new()),
    };
    if entries.is_empty() {
        names.remove(ICON_TREE_KEY);
    } else {
        let mut sorted: Vec<(Vec<u8>, Object)> = entries
            .iter()
            .map(|(name, value)| {
                let key = match crate::metadata::text_object(name) {
                    Object::String(bytes, _) => bytes.to_vec(),
                    _ => name.as_bytes().to_vec(),
                };
                (key, value.clone())
            })
            .collect();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        let mut pairs = Vec::with_capacity(sorted.len() * 2);
        for (key, value) in sorted {
            pairs.push(Object::String(PdfString::new(key), StringFormat::Literal));
            pairs.push(value);
        }
        let mut leaf = Dictionary::new();
        leaf.set("Names", Object::Array(pairs));
        names.set(ICON_TREE_KEY.to_vec(), Object::Dictionary(leaf));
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

/// Applies named-icon edits and saves the result (incremental when possible).
pub fn write_with_icons(
    input: &PdfFile,
    edits: &[DocumentIconEdit],
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    crate::annotation::write_with_edit(input, incremental, |document| {
        apply_icon_edits(document, edits)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_content::{document_icons, DocumentIcon};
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

    fn artwork(bytes: &[u8], format: &str) -> IconArtwork {
        let mut artwork = IconArtwork::new(0, bytes.to_vec());
        artwork.format = format.to_string();
        artwork
    }

    #[test]
    fn icon_edits_roundtrip_through_catalog_name_tree() {
        let mut document = fixture();
        document.catalog_mut().unwrap().set(
            "Names",
            Object::Dictionary(dictionary! {
                "Dests" => Object::Dictionary(dictionary! {}),
            }),
        );
        apply_icon_edits(
            &mut document,
            &[
                DocumentIconEdit {
                    name: "logo".to_string(),
                    remove: false,
                    artwork: Some(artwork(crate::formula::TEST_PNG_1X1, "png")),
                    source_icon: None,
                },
                DocumentIconEdit {
                    name: "logoAlias".to_string(),
                    remove: false,
                    artwork: None,
                    source_icon: Some("logo".to_string()),
                },
            ],
        )
        .unwrap();

        let (form_ref, pairs) = {
            let names = document
                .catalog()
                .unwrap()
                .get(b"Names")
                .unwrap()
                .as_dict()
                .unwrap();
            assert!(names.get(b"Dests").is_ok());
            let tree = names
                .get(b"TorcularIcons")
                .unwrap()
                .as_dict()
                .unwrap();
            let pairs = tree.get(b"Names").unwrap().as_array().unwrap().to_vec();
            assert_eq!(pairs.len(), 4);
            assert_eq!(pairs[0].as_str().unwrap(), b"logo");
            assert_eq!(pairs[2].as_str().unwrap(), b"logoAlias");
            assert_eq!(pairs[1], pairs[3], "alias shares the icon form reference");
            (pairs[1].as_reference().unwrap(), pairs)
        };

        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let file = PdfFile::from_bytes(bytes);
        let saved = file.document().unwrap();
        let icons = document_icons(&saved);
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0].name, "logo");
        assert_eq!(icons[0].format, "png");
        assert_eq!(icons[0].width, Some(1));
        assert_eq!(icons[0].height, Some(1));
        assert_eq!(icons[1].name, "logoAlias");
        assert_eq!(
            icons,
            vec![
                DocumentIcon {
                    name: "logo".to_string(),
                    format: "png".to_string(),
                    width: Some(1),
                    height: Some(1),
                },
                DocumentIcon {
                    name: "logoAlias".to_string(),
                    format: "png".to_string(),
                    width: Some(1),
                    height: Some(1),
                }
            ]
        );

        let _ = pairs;
        let form = saved.get_object(form_ref).unwrap().as_stream().unwrap();
        assert_eq!(form.dict.get(b"Subtype").unwrap().as_name().unwrap(), b"Form");
        let meta = form.dict.get(b"TorcularIcon").unwrap().as_dict().unwrap();
        assert_eq!(meta.get(b"Format").unwrap().as_str().unwrap(), b"png");
        assert_eq!(meta.get(b"Width").unwrap().as_i64().unwrap(), 1);
        assert_eq!(meta.get(b"Height").unwrap().as_i64().unwrap(), 1);

        apply_icon_edits(
            &mut document,
            &[DocumentIconEdit {
                name: "logo".to_string(),
                remove: true,
                artwork: None,
                source_icon: None,
            }],
        )
        .unwrap();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let file = PdfFile::from_bytes(bytes);
        let saved = file.document().unwrap();
        let icons = document_icons(&saved);
        assert_eq!(icons.len(), 1);
        assert_eq!(icons[0].name, "logoAlias");
    }

    #[test]
    fn unknown_source_and_empty_artwork_are_rejected() {
        let mut document = fixture();
        let error = apply_icon_edits(
            &mut document,
            &[DocumentIconEdit {
                name: "missing".to_string(),
                remove: false,
                artwork: None,
                source_icon: Some("nope".to_string()),
            }],
        )
        .unwrap_err();
        assert!(error.contains("unknown named icon"), "{error}");

        let error = apply_icon_edits(
            &mut document,
            &[DocumentIconEdit {
                name: "empty".to_string(),
                remove: false,
                artwork: Some(artwork(b"", "png")),
                source_icon: None,
            }],
        )
        .unwrap_err();
        assert!(error.contains("no artwork bytes"), "{error}");
    }

    #[test]
    fn write_with_icons_saves_incrementally_and_removes_last_entry() {
        let mut document = fixture();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes.clone());
        let saved = write_with_icons(
            &input,
            &[DocumentIconEdit {
                name: "stamp".to_string(),
                remove: false,
                artwork: Some(artwork(crate::formula::TEST_PNG_1X1, "png")),
                source_icon: None,
            }],
            true,
        )
        .unwrap();
        assert!(saved.starts_with(&bytes));
        let file = PdfFile::from_bytes(saved.clone());
        let saved_doc = file.document().unwrap();
        assert_eq!(document_icons(&saved_doc).len(), 1);

        let input = PdfFile::from_bytes(saved);
        let removed = write_with_icons(
            &input,
            &[DocumentIconEdit {
                name: "stamp".to_string(),
                remove: true,
                artwork: None,
                source_icon: None,
            }],
            true,
        )
        .unwrap();
        let file = PdfFile::from_bytes(removed);
        let removed_doc = file.document().unwrap();
        assert!(document_icons(&removed_doc).is_empty());
        let catalog = removed_doc.catalog().unwrap();
        let names = catalog.get_deref(b"Names", &removed_doc).unwrap();
        let names = names.as_dict().unwrap();
        assert!(names.get(b"TorcularIcons").is_err());
    }
}

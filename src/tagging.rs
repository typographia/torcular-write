//! Tagged-PDF structure element editing: alternative text (`/Alt`).

use torcular_syntax::lopdf::{Dictionary, ObjectId};
use torcular_syntax::{Document, Object, PdfFile};

use crate::WriteError;

/// One `/Alt` edit addressed by 1-based page and marked-content id (MCID).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltTextEdit {
    /// 1-based page number.
    pub page: u32,
    /// Marked-content id on that page.
    pub mcid: u32,
    /// New alternative text; `None` removes `/Alt`.
    pub alt: Option<String>,
}

/// What [`apply_alt_text_edits`] changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AltTextReport {
    /// Structure elements updated (added, replaced, or removed).
    pub updated: usize,
}

fn deref<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    match object {
        Object::Reference(id) => document.get_object(*id).ok(),
        other => Some(other),
    }
}

fn integer(value: &Object) -> Option<i64> {
    match value {
        Object::Integer(number) => Some(*number),
        Object::Real(number) => Some((*number as f64) as i64),
        _ => None,
    }
}

fn as_array<'a>(document: &'a Document, value: &'a Object) -> Option<&'a [Object]> {
    deref(document, value)?.as_array().ok().map(Vec::as_slice)
}

fn as_dict<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Dictionary> {
    deref(document, value)?.as_dict().ok()
}

/// Resolves the structure element referenced by the page's parent tree for
/// `mcid`.
fn element_for_mcid(document: &Document, page_id: ObjectId, mcid: u32) -> Result<ObjectId, String> {
    let page = document
        .get_dictionary(page_id)
        .map_err(|_| format!("page object {} is not a dictionary", page_id.0))?;
    let struct_parents = page
        .get(b"StructParents")
        .ok()
        .and_then(integer)
        .ok_or_else(|| "page has no /StructParents entry".to_string())?;
    let catalog = document
        .catalog()
        .map_err(|error| format!("document has no catalog: {error}"))?;
    let root = catalog
        .get(b"StructTreeRoot")
        .map_err(|_| "document has no /StructTreeRoot".to_string())?;
    let root =
        as_dict(document, root).ok_or_else(|| "/StructTreeRoot is not a dictionary".to_string())?;
    let parent_tree = root
        .get(b"ParentTree")
        .map_err(|_| "structure root has no /ParentTree".to_string())?;
    let parent_tree = as_dict(document, parent_tree)
        .ok_or_else(|| "/ParentTree is not a dictionary".to_string())?;
    let nums = parent_tree
        .get(b"Nums")
        .map_err(|_| "/ParentTree has no /Nums array".to_string())?;
    let nums =
        as_array(document, nums).ok_or_else(|| "/ParentTree /Nums is not an array".to_string())?;
    let mut entry = None;
    for pair in nums.chunks_exact(2) {
        if integer(&pair[0]) == Some(struct_parents) {
            entry = Some(&pair[1]);
            break;
        }
    }
    let entry = entry
        .ok_or_else(|| format!("parent tree has no entry for /StructParents {struct_parents}"))?;
    let tree =
        as_array(document, entry).ok_or_else(|| "parent tree entry is not an array".to_string())?;
    let slot = tree.get(mcid as usize).ok_or_else(|| {
        format!("MCID {mcid} is out of range for /StructParents {struct_parents}")
    })?;
    match slot {
        Object::Reference(id) => Ok(*id),
        _ => Err(format!(
            "MCID {mcid} does not reference a structure element"
        )),
    }
}

/// Applies `/Alt` edits in order.  Each edit must resolve to a structure
/// element; any failure aborts without saving.
pub fn apply_alt_text_edits(
    document: &mut Document,
    edits: &[AltTextEdit],
) -> Result<AltTextReport, String> {
    let pages = document.get_pages();
    let mut resolved = Vec::with_capacity(edits.len());
    for edit in edits {
        let page_id = pages
            .get(&edit.page)
            .copied()
            .ok_or_else(|| format!("page {} is out of range", edit.page))?;
        let element_id = element_for_mcid(document, page_id, edit.mcid)
            .map_err(|error| format!("page {} MCID {}: {error}", edit.page, edit.mcid))?;
        resolved.push((element_id, edit.alt.as_deref()));
    }
    let mut report = AltTextReport::default();
    for (element_id, alt) in resolved {
        let dict = document
            .get_dictionary_mut(element_id)
            .map_err(|_| format!("structure element {} is not a dictionary", element_id.0))?;
        match alt {
            Some(text) => {
                dict.set("Alt", crate::metadata::text_object(text));
            }
            None => {
                dict.remove(b"Alt");
            }
        }
        report.updated += 1;
    }
    Ok(report)
}

/// Applies `/Alt` edits and saves the result (optionally as an incremental
/// update).
pub fn write_with_alt_texts(
    input: &PdfFile,
    edits: &[AltTextEdit],
    incremental: bool,
) -> Result<(Vec<u8>, AltTextReport), WriteError> {
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let base = incremental.then(|| document.clone());
    let report = apply_alt_text_edits(&mut document, edits).map_err(WriteError::Edit)?;
    let bytes = crate::edit::EditTransaction::save_document(document, input, base)
        .map_err(WriteError::from)?;
    Ok((bytes, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn fixture() -> Vec<u8> {
        let mut document = Document::with_version("1.7");
        let pages_id = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "StructParents" => 0,
        });
        document
            .get_object_mut(pages_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        document
            .get_object_mut(pages_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Count", Object::Integer(1));
        let elem_id = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "Figure",
            "P" => root_placeholder(),
            "Pg" => Object::Reference(page_id),
            "K" => 0,
        });
        let root_id = document.add_object(dictionary! {
            "Type" => "StructTreeRoot",
            "K" => Object::Reference(elem_id),
            "ParentTree" => dictionary! {
                "Nums" => vec![
                    0.into(),
                    vec![Object::Reference(elem_id)].into(),
                ],
            },
        });
        document
            .get_object_mut(elem_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("P", Object::Reference(root_id));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "StructTreeRoot" => Object::Reference(root_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn root_placeholder() -> Object {
        Object::Null
    }

    fn alt_of(bytes: &[u8]) -> Option<String> {
        let document = PdfFile::from_bytes(bytes.to_vec()).document().unwrap();
        let root_id = document
            .catalog()
            .unwrap()
            .get(b"StructTreeRoot")
            .unwrap()
            .as_reference()
            .unwrap();
        let root = document.get_dictionary(root_id).unwrap();
        let elem_id = root.get(b"K").unwrap().as_reference().unwrap();
        let elem = document.get_dictionary(elem_id).unwrap();
        match elem.get(b"Alt").ok() {
            Some(Object::String(bytes, _)) => {
                Some(String::from_utf8_lossy(bytes.as_slice()).into_owned())
            }
            _ => None,
        }
    }

    #[test]
    fn sets_and_removes_alt_text_by_page_and_mcid() {
        let input = PdfFile::from_bytes(fixture());
        let (output, report) = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: Some("A red circle".to_string()),
            }],
            false,
        )
        .unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(alt_of(&output).as_deref(), Some("A red circle"));
        let reloaded = PdfFile::from_bytes(output.clone());
        let (removed, report) = write_with_alt_texts(
            &reloaded,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: None,
            }],
            false,
        )
        .unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(alt_of(&removed), None);
    }

    #[test]
    fn incremental_alt_edit_preserves_the_original_prefix() {
        let original = fixture();
        let input = PdfFile::from_bytes(original.clone());
        let (output, _) = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: Some("Figure alt".to_string()),
            }],
            true,
        )
        .unwrap();
        assert!(output.starts_with(&original));
        assert_eq!(alt_of(&output).as_deref(), Some("Figure alt"));
    }

    #[test]
    fn rejects_missing_page_and_unknown_mcid() {
        let input = PdfFile::from_bytes(fixture());
        let missing_page = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 2,
                mcid: 0,
                alt: Some("x".to_string()),
            }],
            false,
        )
        .unwrap_err();
        assert!(missing_page.to_string().contains("out of range"));
        let missing_mcid = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 7,
                alt: Some("x".to_string()),
            }],
            false,
        )
        .unwrap_err();
        assert!(missing_mcid.to_string().contains("out of range"));
    }
}

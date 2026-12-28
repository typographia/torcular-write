//! Outline / bookmark editing (`edit` feature).
//!
//! The outline tree is addressed by indirect object ids so a host can read
//! [`outline_entries`] (ids included), apply a batch of [`OutlineEdit`]
//! operations, and write the document through the shared edit transaction.
//! Operations preserve each item dictionary's unrelated keys (actions, style,
//! colour, custom entries); only the tree links and `/Count` values are
//! rebuilt after the batch.  Page destinations use `/Dest [page /Fit]` and
//! URI destinations use a `/A << /S /URI /URI (...) >>` action.
#![cfg(feature = "edit")]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use torcular_content::metadata::decode_pdf_string;
use torcular_syntax::lopdf::{Dictionary, Object, ObjectId};
use torcular_syntax::Document;

use crate::metadata::text_object;
use crate::WriteError;

/// One outline mutation in a batch.  Field names are camelCase in JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum OutlineEdit {
    /// Add a bookmarked item at `index` under `parent` (`None` = root level).
    Add {
        #[serde(default)]
        parent: Option<ObjectId>,
        #[serde(default)]
        index: Option<usize>,
        title: String,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        uri: Option<String>,
        #[serde(default)]
        style: Option<u8>,
        #[serde(default)]
        color: Option<[f32; 3]>,
        #[serde(default = "default_open")]
        open: bool,
    },
    /// Update presentation or destination fields of an existing item.
    Update {
        id: ObjectId,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        uri: Option<String>,
        #[serde(default)]
        clear_destination: bool,
        #[serde(default)]
        style: Option<u8>,
        #[serde(default)]
        color: Option<[f32; 3]>,
        #[serde(default)]
        open: Option<bool>,
    },
    /// Remove an item and its descendants.
    Remove { id: ObjectId },
    /// Move an existing item under another parent at `index`.
    Move {
        id: ObjectId,
        #[serde(default)]
        parent: Option<ObjectId>,
        #[serde(default)]
        index: usize,
    },
}

fn default_open() -> bool {
    true
}

/// Summary of one [`apply_outline_edits`] batch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEditReport {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub moved: usize,
    pub total: usize,
    pub added_ids: Vec<ObjectId>,
}

/// One outline item as returned by [`outline_entries`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub id: ObjectId,
    pub title: String,
    pub page: Option<u32>,
    pub open: bool,
    pub style: Option<u8>,
    pub color: Option<[f32; 3]>,
    pub action: Option<String>,
    pub uri: Option<String>,
    pub children: Vec<OutlineEntry>,
}

struct Node {
    children: Vec<ObjectId>,
    open: bool,
}

struct OutlineTree {
    root: Option<ObjectId>,
    top: Vec<ObjectId>,
    nodes: BTreeMap<ObjectId, Node>,
}

fn load_tree(document: &Document) -> Result<OutlineTree, FormatError> {
    let catalog = document.catalog().map_err(|_| FormatError::MissingCatalog)?;
    let Some(root) = catalog
        .get(b"Outlines")
        .ok()
        .and_then(reference_id)
    else {
        return Ok(OutlineTree {
            root: None,
            top: Vec::new(),
            nodes: BTreeMap::new(),
        });
    };
    let mut nodes = BTreeMap::new();
    let mut visited = BTreeSet::new();
    let top = read_level(document, root, &mut nodes, &mut visited, 0)?;
    Ok(OutlineTree {
        root: Some(root),
        top,
        nodes,
    })
}

fn read_level(
    document: &Document,
    parent: ObjectId,
    nodes: &mut BTreeMap<ObjectId, Node>,
    visited: &mut BTreeSet<ObjectId>,
    depth: usize,
) -> Result<Vec<ObjectId>, FormatError> {
    if depth > 64 {
        return Err(FormatError::Tree("outline tree too deep".into()));
    }
    let parent_dict = document
        .get_dictionary(parent)
        .map_err(|_| FormatError::Tree("outline parent is not a dictionary".into()))?;
    let mut current = parent_dict.get(b"First").ok().and_then(reference_id);
    let mut children = Vec::new();
    while let Some(id) = current {
        if !visited.insert(id) {
            return Err(FormatError::Tree("outline cycle".into()));
        }
        let dictionary = document
            .get_dictionary(id)
            .map_err(|_| FormatError::Tree("outline item is not a dictionary".into()))?;
        let open = dictionary
            .get(b"Count")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .map(|count| count >= 0)
            .unwrap_or(true);
        current = dictionary.get(b"Next").ok().and_then(reference_id);
        let nested = read_level(document, id, nodes, visited, depth + 1)?;
        nodes.insert(id, Node { children: nested, open });
        children.push(id);
    }
    Ok(children)
}

fn reference_id(object: &Object) -> Option<ObjectId> {
    match object {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

enum FormatError {
    MissingCatalog,
    Tree(String),
    Edit(String),
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCatalog => write!(f, "document has no catalog"),
            Self::Tree(message) => write!(f, "invalid outline tree: {message}"),
            Self::Edit(message) => write!(f, "{message}"),
        }
    }
}

fn page_ids(document: &Document) -> Result<BTreeMap<u32, ObjectId>, FormatError> {
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err(FormatError::Edit("document has no pages".into()));
    }
    Ok(pages)
}

fn page_object(page_ids: &BTreeMap<u32, ObjectId>, page: u32) -> Result<ObjectId, FormatError> {
    page_ids
        .get(&page)
        .copied()
        .ok_or_else(|| FormatError::Edit(format!("page {page} out of range")))
}

fn apply_edit(
    document: &mut Document,
    tree: &mut OutlineTree,
    edit: &OutlineEdit,
    report: &mut OutlineEditReport,
    pages: &BTreeMap<u32, ObjectId>,
) -> Result<(), FormatError> {
    match edit {
        OutlineEdit::Add {
            parent,
            index,
            title,
            page,
            uri,
            style,
            color,
            open,
        } => {
            if page.is_some() && uri.is_some() {
                return Err(FormatError::Edit(
                    "outline add: pass page or uri, not both".into(),
                ));
            }
            if let Some(parent) = parent {
                if !tree.nodes.contains_key(parent) {
                    return Err(FormatError::Edit(format!(
                        "outline add: unknown parent {}.{}",
                        parent.0, parent.1
                    )));
                }
            }
            let dictionary = build_item_dictionary(title, page.as_ref(), uri.as_deref(), *style, color, pages)?;
            let id = document.add_object(Object::Dictionary(dictionary));
            let target = match parent {
                Some(parent) => &mut tree
                    .nodes
                    .get_mut(parent)
                    .ok_or_else(|| FormatError::Edit("outline parent disappeared".into()))?
                    .children,
                None => &mut tree.top,
            };
            let at = index.unwrap_or(target.len()).min(target.len());
            target.insert(at, id);
            tree.nodes.insert(
                id,
                Node {
                    children: Vec::new(),
                    open: *open,
                },
            );
            report.added += 1;
            report.added_ids.push(id);
        }
        OutlineEdit::Update {
            id,
            title,
            page,
            uri,
            clear_destination,
            style,
            color,
            open,
        } => {
            if !tree.nodes.contains_key(id) {
                return Err(FormatError::Edit(format!(
                    "outline update: unknown item {}.{}",
                    id.0, id.1
                )));
            }
            if *clear_destination && (page.is_some() || uri.is_some()) {
                return Err(FormatError::Edit(
                    "outline update: clearDestination cannot be combined with page/uri".into(),
                ));
            }
            if page.is_some() && uri.is_some() {
                return Err(FormatError::Edit(
                    "outline update: pass page or uri, not both".into(),
                ));
            }
            let dictionary = document
                .get_dictionary_mut(*id)
                .map_err(|_| FormatError::Edit("outline item is not a dictionary".into()))?;
            if let Some(title) = title {
                dictionary.set("Title", text_object(title));
            }
            if *clear_destination {
                dictionary.remove(b"Dest");
                dictionary.remove(b"A");
            }
            if let Some(page) = page {
                set_page_destination(dictionary, *page, pages)?;
            }
            if let Some(uri) = uri {
                set_uri_action(dictionary, uri);
            }
            if let Some(style) = style {
                dictionary.set("F", Object::Integer(i64::from(*style)));
            }
            if let Some(color) = color {
                set_color(dictionary, *color);
            }
            if let Some(open) = open {
                if let Some(node) = tree.nodes.get_mut(id) {
                    node.open = *open;
                }
            }
            report.updated += 1;
        }
        OutlineEdit::Remove { id } => {
            if !tree.nodes.contains_key(id) {
                return Err(FormatError::Edit(format!(
                    "outline remove: unknown item {}.{}",
                    id.0, id.1
                )));
            }
            let parent = parent_of(tree, *id);
            let container = match parent {
                Some(parent) => &mut tree
                    .nodes
                    .get_mut(&parent)
                    .ok_or_else(|| FormatError::Edit("outline parent disappeared".into()))?
                    .children,
                None => &mut tree.top,
            };
            if let Some(position) = container.iter().position(|item| item == id) {
                container.remove(position);
            }
            let removed = remove_subtree(tree, *id);
            for removed_id in &removed {
                document.objects.remove(removed_id);
            }
            report.removed += removed.len();
        }
        OutlineEdit::Move { id, parent, index } => {
            if !tree.nodes.contains_key(id) {
                return Err(FormatError::Edit(format!(
                    "outline move: unknown item {}.{}",
                    id.0, id.1
                )));
            }
            if let Some(parent) = parent {
                if !tree.nodes.contains_key(parent) {
                    return Err(FormatError::Edit(format!(
                        "outline move: unknown parent {}.{}",
                        parent.0, parent.1
                    )));
                }
                if is_in_subtree(tree, *id, *parent) {
                    return Err(FormatError::Edit(
                        "outline move: cannot move an item into its own subtree".into(),
                    ));
                }
            }
            let old_parent = parent_of(tree, *id);
            let old_container = match old_parent {
                Some(parent) => &mut tree
                    .nodes
                    .get_mut(&parent)
                    .ok_or_else(|| FormatError::Edit("outline parent disappeared".into()))?
                    .children,
                None => &mut tree.top,
            };
            if let Some(position) = old_container.iter().position(|item| item == id) {
                old_container.remove(position);
            }
            let target = match parent {
                Some(parent) => &mut tree
                    .nodes
                    .get_mut(parent)
                    .ok_or_else(|| FormatError::Edit("outline parent disappeared".into()))?
                    .children,
                None => &mut tree.top,
            };
            let at = (*index).min(target.len());
            target.insert(at, *id);
            report.moved += 1;
        }
    }
    Ok(())
}

fn build_item_dictionary(
    title: &str,
    page: Option<&u32>,
    uri: Option<&str>,
    style: Option<u8>,
    color: &Option<[f32; 3]>,
    pages: &BTreeMap<u32, ObjectId>,
) -> Result<Dictionary, FormatError> {
    let mut dictionary = Dictionary::new();
    dictionary.set("Title", text_object(title));
    if let Some(page) = page {
        set_page_destination(&mut dictionary, *page, pages)?;
    }
    if let Some(uri) = uri {
        set_uri_action(&mut dictionary, uri);
    }
    if let Some(style) = style {
        dictionary.set("F", Object::Integer(i64::from(style)));
    }
    if let Some(color) = color {
        set_color(&mut dictionary, *color);
    }
    Ok(dictionary)
}

fn set_page_destination(
    dictionary: &mut Dictionary,
    page: u32,
    pages: &BTreeMap<u32, ObjectId>,
) -> Result<(), FormatError> {
    let page_id = page_object(pages, page)?;
    dictionary.set(
        "Dest",
        Object::Array(vec![
            Object::Reference(page_id),
            Object::Name("Fit".into()),
        ]),
    );
    dictionary.remove(b"A");
    Ok(())
}

fn set_uri_action(dictionary: &mut Dictionary, uri: &str) {
    dictionary.set(
        "A",
        Object::Dictionary({
            let mut action = Dictionary::new();
            action.set("S", Object::Name("URI".into()));
            action.set("URI", text_object(uri));
            action
        }),
    );
    dictionary.remove(b"Dest");
}

fn set_color(dictionary: &mut Dictionary, color: [f32; 3]) {
    dictionary.set(
        "C",
        Object::Array(vec![
            Object::Real(color[0]),
            Object::Real(color[1]),
            Object::Real(color[2]),
        ]),
    );
}

fn parent_of(tree: &OutlineTree, id: ObjectId) -> Option<ObjectId> {
    for (parent, node) in &tree.nodes {
        if node.children.contains(&id) {
            return Some(*parent);
        }
    }
    None
}

fn remove_subtree(tree: &mut OutlineTree, id: ObjectId) -> Vec<ObjectId> {
    let mut removed = Vec::new();
    let Some(node) = tree.nodes.remove(&id) else {
        return removed;
    };
    removed.push(id);
    for child in node.children {
        removed.extend(remove_subtree(tree, child));
    }
    removed
}

fn is_in_subtree(tree: &OutlineTree, root: ObjectId, candidate: ObjectId) -> bool {
    if root == candidate {
        return true;
    }
    let Some(node) = tree.nodes.get(&root) else {
        return false;
    };
    node.children
        .iter()
        .any(|child| is_in_subtree(tree, *child, candidate))
}

fn total_descendants(children: &[ObjectId], tree: &OutlineTree) -> usize {
    children
        .iter()
        .map(|child| {
            1 + tree
                .nodes
                .get(child)
                .map(|node| total_descendants(&node.children, tree))
                .unwrap_or(0)
        })
        .sum()
}

fn visible_descendants(children: &[ObjectId], tree: &OutlineTree) -> usize {
    children
        .iter()
        .map(|child| {
            let nested = tree
                .nodes
                .get(child)
                .map(|node| {
                    if node.open {
                        visible_descendants(&node.children, tree)
                    } else {
                        0
                    }
                })
                .unwrap_or(0);
            1 + nested
        })
        .sum()
}

fn rebuild_tree(document: &mut Document, tree: &mut OutlineTree) -> Result<(), FormatError> {
    if tree.nodes.is_empty() {
        if let Some(root) = tree.root.take() {
            document.objects.remove(&root);
        }
        if let Ok(catalog) = document.catalog_mut() {
            catalog.remove(b"Outlines");
        }
        return Ok(());
    }
    let root = match tree.root {
        Some(root) if document.objects.contains_key(&root) => root,
        _ => {
            let mut root_dict = Dictionary::new();
            root_dict.set("Type", Object::Name("Outlines".into()));
            let root = document.add_object(Object::Dictionary(root_dict));
            document
                .catalog_mut()
                .map_err(|_| FormatError::MissingCatalog)?
                .set("Outlines", Object::Reference(root));
            tree.root = Some(root);
            root
        }
    };
    write_level(document, root, &tree.top, tree)?;
    let root_dict = document
        .get_dictionary_mut(root)
        .map_err(|_| FormatError::Tree("outline root is not a dictionary".into()))?;
    root_dict.set("Type", Object::Name("Outlines".into()));
    root_dict.set(
        "Count",
        Object::Integer(visible_descendants(&tree.top, tree) as i64),
    );
    set_first_last(root_dict, &tree.top);
    Ok(())
}

fn write_level(
    document: &mut Document,
    parent: ObjectId,
    children: &[ObjectId],
    tree: &OutlineTree,
) -> Result<(), FormatError> {
    for (index, child) in children.iter().enumerate() {
        let node = tree
            .nodes
            .get(child)
            .ok_or_else(|| FormatError::Tree("missing outline node".into()))?;
        let previous = index.checked_sub(1).and_then(|at| children.get(at));
        let next = children.get(index + 1);
        let dictionary = document
            .get_dictionary_mut(*child)
            .map_err(|_| FormatError::Tree("outline item is not a dictionary".into()))?;
        dictionary.set("Parent", Object::Reference(parent));
        match previous {
            Some(previous) => dictionary.set("Prev", Object::Reference(*previous)),
            None => {
                dictionary.remove(b"Prev");
            }
        }
        match next {
            Some(next) => dictionary.set("Next", Object::Reference(*next)),
            None => {
                dictionary.remove(b"Next");
            }
        }
        if node.children.is_empty() {
            dictionary.remove(b"Count");
        } else {
            let magnitude = if node.open {
                visible_descendants(&node.children, tree)
            } else {
                total_descendants(&node.children, tree)
            };
            let count = i64::try_from(magnitude).unwrap_or(i64::MAX);
            dictionary.set(
                "Count",
                Object::Integer(if node.open { count } else { -count }),
            );
        }
        write_level(document, *child, &node.children, tree)?;
    }
    let parent_dict = document
        .get_dictionary_mut(parent)
        .map_err(|_| FormatError::Tree("outline parent is not a dictionary".into()))?;
    set_first_last(parent_dict, children);
    Ok(())
}

fn set_first_last(dictionary: &mut Dictionary, children: &[ObjectId]) {
    match children.first() {
        Some(first) => dictionary.set("First", Object::Reference(*first)),
        None => {
            dictionary.remove(b"First");
        }
    }
    match children.last() {
        Some(last) => dictionary.set("Last", Object::Reference(*last)),
        None => {
            dictionary.remove(b"Last");
        }
    }
}

/// Applies a batch of outline edits in order and returns counts.
pub fn apply_outline_edits(
    document: &mut Document,
    edits: &[OutlineEdit],
) -> Result<OutlineEditReport, WriteError> {
    let mut tree = load_tree(document).map_err(|error| WriteError::Edit(error.to_string()))?;
    let pages = page_ids(document).map_err(|error| WriteError::Edit(error.to_string()))?;
    let mut report = OutlineEditReport::default();
    for edit in edits {
        apply_edit(document, &mut tree, edit, &mut report, &pages)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
    }
    rebuild_tree(document, &mut tree).map_err(|error| WriteError::Edit(error.to_string()))?;
    report.total = tree.nodes.len();
    Ok(report)
}

/// Reads the outline tree with object ids for editing by hosts.
pub fn outline_entries(document: &Document) -> Result<Vec<OutlineEntry>, WriteError> {
    let tree = load_tree(document).map_err(|error| WriteError::Edit(error.to_string()))?;
    let pages = document.get_pages();
    build_entries(document, &tree, &tree.top, &pages)
}

fn build_entries(
    document: &Document,
    tree: &OutlineTree,
    ids: &[ObjectId],
    pages: &BTreeMap<u32, ObjectId>,
) -> Result<Vec<OutlineEntry>, WriteError> {
    let mut entries = Vec::with_capacity(ids.len());
    for id in ids {
        let dictionary = document
            .get_dictionary(*id)
            .map_err(|_| WriteError::Edit(format!("outline item {}.{} is missing", id.0, id.1)))?;
        let title = dictionary
            .get(b"Title")
            .ok()
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string)
            .unwrap_or_default();
        let action = dictionary
            .get(b"A")
            .ok()
            .and_then(|value| resolve_dictionary(document, value))
            .and_then(|action| action.get(b"S").ok())
            .and_then(|value| value.as_name().ok())
            .map(|name| String::from_utf8_lossy(name).into_owned());
        let uri = dictionary
            .get(b"A")
            .ok()
            .and_then(|value| resolve_dictionary(document, value))
            .filter(|action| {
                action
                    .get(b"S")
                    .ok()
                    .and_then(|value| value.as_name().ok())
                    == Some(b"URI".as_slice())
            })
            .and_then(|action| action.get(b"URI").ok())
            .and_then(|value| value.as_str().ok())
            .map(decode_pdf_string);
        let page = destination_page(document, dictionary, pages);
        let style = dictionary
            .get(b"F")
            .ok()
            .and_then(|value| value.as_i64().ok())
            .map(|flags| (flags & 0xff) as u8);
        let color = dictionary.get(b"C").ok().and_then(|value| {
            let array = value.as_array().ok()?;
            let mut rgb = [0.0f32; 3];
            for (slot, item) in rgb.iter_mut().zip(array.iter()) {
                *slot = item.as_float().ok()?;
            }
            (array.len() >= 3).then_some(rgb)
        });
        let open = tree
            .nodes
            .get(id)
            .map(|node| node.open)
            .unwrap_or(true);
        let children = tree
            .nodes
            .get(id)
            .map(|node| build_entries(document, tree, &node.children, pages))
            .transpose()?
            .unwrap_or_default();
        entries.push(OutlineEntry {
            id: *id,
            title,
            page,
            open,
            style,
            color,
            action,
            uri,
            children,
        });
    }
    Ok(entries)
}

fn resolve_object<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    match object {
        Object::Reference(id) => document.objects.get(id),
        other => Some(other),
    }
}

fn resolve_dictionary<'a>(
    document: &'a Document,
    object: &'a Object,
) -> Option<&'a Dictionary> {
    match resolve_object(document, object)? {
        Object::Dictionary(dictionary) => Some(dictionary),
        _ => None,
    }
}

fn destination_page(
    document: &Document,
    dictionary: &Dictionary,
    pages: &BTreeMap<u32, ObjectId>,
) -> Option<u32> {
    if let Ok(dest) = dictionary.get(b"Dest") {
        if let Some(page) = destination_page_from_object(document, dest, pages) {
            return Some(page);
        }
    }
    let action = dictionary
        .get(b"A")
        .ok()
        .and_then(|value| resolve_dictionary(document, value))?;
    if action
        .get(b"S")
        .ok()
        .and_then(|value| value.as_name().ok())
        != Some(b"GoTo".as_slice())
    {
        return None;
    }
    action
        .get(b"D")
        .ok()
        .and_then(|value| destination_page_from_object(document, value, pages))
}

fn destination_page_from_object(
    document: &Document,
    object: &Object,
    pages: &BTreeMap<u32, ObjectId>,
) -> Option<u32> {
    let resolved = resolve_object(document, object)?;
    let array = resolved.as_array().ok()?;
    let first = array.first()?;
    match first {
        Object::Reference(id) => pages
            .iter()
            .find(|(_, page_id)| *page_id == id)
            .map(|(number, _)| *number),
        Object::Integer(index) => u32::try_from(*index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .filter(|page| *page as usize <= pages.len()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object};
    use torcular_syntax::PdfFile;

    fn fixture() -> Document {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let mut kids = Vec::new();
        for _ in 0..3 {
            let page = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => Object::Reference(pages_id),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            });
            kids.push(Object::Reference(page));
        }
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => 3,
            }),
        );
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog));
        document
    }

    #[test]
    fn adds_edits_moves_and_removes_outline_items() {
        let mut document = fixture();
        let report = apply_outline_edits(
            &mut document,
            &[
                OutlineEdit::Add {
                    parent: None,
                    index: None,
                    title: "Chapter 1".into(),
                    page: Some(1),
                    uri: None,
                    style: Some(2),
                    color: Some([1.0, 0.0, 0.0]),
                    open: true,
                },
                OutlineEdit::Add {
                    parent: None,
                    index: None,
                    title: "Web".into(),
                    page: None,
                    uri: Some("https://example.com".into()),
                    style: None,
                    color: None,
                    open: true,
                },
            ],
        )
        .expect("adds");
        assert_eq!(report.added, 2);
        assert_eq!(report.added_ids.len(), 2);
        let chapter = report.added_ids[0];

        let report = apply_outline_edits(
            &mut document,
            &[
                OutlineEdit::Add {
                    parent: Some(chapter),
                    index: None,
                    title: "Section".into(),
                    page: Some(2),
                    uri: None,
                    style: None,
                    color: None,
                    open: false,
                },
                OutlineEdit::Update {
                    id: chapter,
                    title: Some("Chapter One".into()),
                    page: None,
                    uri: None,
                    clear_destination: false,
                    style: None,
                    color: None,
                    open: Some(false),
                },
            ],
        )
        .expect("edits");
        assert_eq!(report.added, 1);
        assert_eq!(report.updated, 1);
        let section = report.added_ids[0];

        let entries = outline_entries(&document).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "Chapter One");
        assert_eq!(entries[0].page, Some(1));
        assert_eq!(entries[0].children.len(), 1);
        assert!(!entries[0].open);
        assert_eq!(entries[0].children[0].page, Some(2));
        assert_eq!(entries[1].uri.as_deref(), Some("https://example.com"));
        assert_eq!(entries[1].action.as_deref(), Some("URI"));

        apply_outline_edits(
            &mut document,
            &[
                OutlineEdit::Move {
                    id: section,
                    parent: None,
                    index: 0,
                },
                OutlineEdit::Remove { id: chapter },
            ],
        )
        .expect("moves and removes");
        let entries = outline_entries(&document).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "Section");
        assert_eq!(entries[1].title, "Web");
        assert!(entries[0].children.is_empty());
    }

    #[test]
    fn removing_all_items_drops_the_outline_dictionary() {
        let mut document = fixture();
        let report = apply_outline_edits(
            &mut document,
            &[OutlineEdit::Add {
                parent: None,
                index: None,
                title: "Only".into(),
                page: Some(1),
                uri: None,
                style: None,
                color: None,
                open: true,
            }],
        )
        .expect("adds");
        apply_outline_edits(
            &mut document,
            &[OutlineEdit::Remove {
                id: report.added_ids[0],
            }],
        )
        .expect("removes");
        assert!(outline_entries(&document).unwrap().is_empty());
        assert!(!document.catalog().unwrap().has(b"Outlines"));

        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let parsed = PdfFile::from_bytes(bytes).document().expect("parse");
        assert!(parsed.catalog().unwrap().get(b"Outlines").is_err());
    }

    #[test]
    fn malformed_or_out_of_range_edits_are_rejected() {
        let mut document = fixture();
        let error = apply_outline_edits(
            &mut document,
            &[OutlineEdit::Add {
                parent: None,
                index: None,
                title: "Bad".into(),
                page: Some(9),
                uri: None,
                style: None,
                color: None,
                open: true,
            }],
        )
        .unwrap_err();
        assert!(error.to_string().contains("page 9 out of range"), "{error}");

        let report = apply_outline_edits(
            &mut document,
            &[OutlineEdit::Add {
                parent: None,
                index: None,
                title: "Root".into(),
                page: Some(1),
                uri: None,
                style: None,
                color: None,
                open: true,
            }],
        )
        .unwrap();
        let id = report.added_ids[0];
        let error = apply_outline_edits(
            &mut document,
            &[OutlineEdit::Move {
                id,
                parent: Some(id),
                index: 0,
            }],
        )
        .unwrap_err();
        assert!(error.to_string().contains("own subtree"), "{error}");
    }

    #[test]
    fn outline_edit_json_round_trips_camel_case() {
        let edits: Vec<OutlineEdit> = serde_json::from_str(
            r#"[{"op":"add","title":"Chapter","page":1,"open":true},{"op":"update","id":[5,0],"clearDestination":true,"title":"X"}]"#,
        )
        .expect("deserialize edits");
        assert_eq!(edits.len(), 2);
        assert!(matches!(edits[0], OutlineEdit::Add { page: Some(1), .. }));
        assert!(matches!(
            edits[1],
            OutlineEdit::Update {
                clear_destination: true,
                ..
            }
        ));
    }
}

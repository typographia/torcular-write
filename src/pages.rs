//! Page-level document operations.
//!
//! A single flat `/Pages` node is rebuilt after every structural edit (the
//! shape pdfium and MuPDF use).  Imported pages deep-copy every reachable
//! object into the destination document, so no reference can fall back to the
//! source file, and page attributes inherited down the source tree are
//! materialised on the page before it leaves that tree (ISO 32000-1 搂7.7.3.4).
//!
//! All operations share the same three steps: resolve inherited page
//! attributes, rebuild the page tree, then retarget destinations (ISO 32000-1
//! 搂12.3.2.3) so a destination that names a removed page is dropped instead
//! of dangling.

use std::collections::{BTreeMap, BTreeSet};

use torcular_syntax::lopdf::{dictionary, StringFormat};
use torcular_syntax::{Dictionary, Document, Object, ObjectId, Stream};

/// A page selection.  Indices are 1-based, ranges are inclusive and clamped
/// to the document's page count like pdfium's `FPDF_ImportPages`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageSelection {
    All,
    Indices(Vec<u32>),
    Range(u32, u32),
}

/// The source a page is imported from.  The two variants are currently
/// equivalent; the type exists so a future in-place import can be told apart
/// without changing the public signatures.
pub enum PageSource<'a> {
    Same(&'a Document),
    Other(&'a Document),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageError {
    MissingCatalog,
    MissingPageTree,
    PageOutOfRange(u32),
    InvalidRotation(i32),
    InvalidTabOrder(String),
    NoDocuments,
    ObjectIdOverflow,
    Edit(String),
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCatalog => write!(f, "document has no catalog"),
            Self::MissingPageTree => write!(f, "document catalog has no /Pages tree"),
            Self::PageOutOfRange(page) => write!(f, "page {page} is out of range"),
            Self::InvalidRotation(value) => write!(f, "/Rotate {value} is not a multiple of 90"),
            Self::InvalidTabOrder(value) => write!(f, "unsupported page tab order {value:?}"),
            Self::NoDocuments => write!(f, "merge requires at least one document"),
            Self::ObjectIdOverflow => write!(f, "document has no free object id"),
            Self::Edit(message) => write!(f, "page edit failed: {message}"),
        }
    }
}

impl std::error::Error for PageError {}

fn edit(error: impl std::fmt::Display) -> PageError {
    PageError::Edit(error.to_string())
}

/// Imports `pages` from `src` into `dst`, returning the new pages' 1-based
/// numbers in `dst` order.
pub fn import_pages(
    dst: &mut Document,
    src: &Document,
    pages: PageSelection,
) -> Result<Vec<u32>, PageError> {
    let src_order: Vec<ObjectId> = src.get_pages().values().copied().collect();
    let selected = selection_indices(&pages, src_order.len() as u32);
    if selected.is_empty() {
        return Ok(Vec::new());
    }

    let existing = dst.get_pages().values().copied().collect::<Vec<_>>();
    lift_inherited_attributes(dst, &existing);
    let root = ensure_pages_root(dst)?;

    let named = collect_named_destinations(src);
    let imported = import_selected(dst, src, &src_order, &selected, root, &named)?;

    let mut order = existing;
    order.extend(imported.iter().copied());
    rebuild_page_tree(dst, &order)?;

    let valid: BTreeSet<ObjectId> = order.iter().copied().collect();
    retarget_page_references(dst, &valid)?;

    let first = order.len().saturating_sub(imported.len()) as u32 + 1;
    Ok((first..=order.len() as u32).collect())
}

/// Removes the 1-based pages in `pages` from `dst`.
pub fn remove_pages(dst: &mut Document, pages: &[u32]) -> Result<(), PageError> {
    let old_order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    lift_inherited_attributes(dst, &old_order);

    let removed: BTreeSet<u32> = pages
        .iter()
        .copied()
        .filter(|page| *page >= 1 && *page <= old_order.len() as u32)
        .collect();
    if removed.is_empty() {
        return Ok(());
    }

    let new_order: Vec<ObjectId> = old_order
        .iter()
        .enumerate()
        .filter(|(index, _)| !removed.contains(&((index + 1) as u32)))
        .map(|(_, id)| *id)
        .collect();

    rebuild_page_tree(dst, &new_order)?;
    let valid: BTreeSet<ObjectId> = new_order.iter().copied().collect();
    retarget_page_references(dst, &valid)?;
    remap_page_labels(dst, &old_order, &new_order);
    Ok(())
}

/// Moves the pages named by `from` so that they start at the 1-based
/// `to_index` of the resulting document.
pub fn move_pages(
    dst: &mut Document,
    from: PageSelection,
    to_index: u32,
) -> Result<(), PageError> {
    let old_order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let selected = selection_indices(&from, old_order.len() as u32);
    if selected.is_empty() {
        return Ok(());
    }
    lift_inherited_attributes(dst, &old_order);

    let moved: Vec<ObjectId> = selected
        .iter()
        .map(|page| old_order[(page - 1) as usize])
        .collect();
    let moved_set: BTreeSet<ObjectId> = moved.iter().copied().collect();
    let mut rest: Vec<ObjectId> = old_order
        .iter()
        .copied()
        .filter(|id| !moved_set.contains(id))
        .collect();
    let position = (to_index.saturating_sub(1) as usize).min(rest.len());
    let mut new_order = Vec::with_capacity(old_order.len());
    new_order.extend(rest.drain(..position));
    new_order.extend(moved);
    new_order.extend(rest);

    rebuild_page_tree(dst, &new_order)?;
    remap_page_labels(dst, &old_order, &new_order);
    Ok(())
}

/// Inserts a blank page before the 0-based `before` position (`-1` appends)
/// with the given width/height in points, returning the new page's 1-based
/// number.
pub fn insert_blank_page(
    dst: &mut Document,
    before: i32,
    width: f64,
    height: f64,
) -> Result<u32, PageError> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(PageError::Edit("invalid blank page size".to_string()));
    }
    let old_order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    lift_inherited_attributes(dst, &old_order);
    let root = ensure_pages_root(dst)?;
    let content_id = dst.add_object(Stream::new(Dictionary::new(), Vec::new()));
    let page_id = dst.add_object(dictionary! {
        "Type" => Object::Name(b"Page".to_vec().into()),
        "Parent" => Object::Reference(root),
        "MediaBox" => vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Real(width as f32),
            Object::Real(height as f32),
        ],
        "Contents" => Object::Reference(content_id),
        "Resources" => Object::Dictionary(Dictionary::new()),
    });
    let position = if before < 0 {
        old_order.len()
    } else {
        (before as usize).min(old_order.len())
    };
    let mut order = old_order.clone();
    order.insert(position, page_id);
    rebuild_page_tree(dst, &order)?;
    let valid: BTreeSet<ObjectId> = order.iter().copied().collect();
    retarget_page_references(dst, &valid)?;
    remap_page_labels(dst, &old_order, &order);
    Ok(position as u32 + 1)
}

/// Replaces the catalog `/PageLabels` tree with explicit per-page labels.
/// Entries are written with `/P` only, so every page displays exactly the
/// supplied string; an empty list removes the tree and restores default
/// numeric labels.
pub fn set_page_labels(dst: &mut Document, labels: &[String]) -> Result<(), PageError> {
    if labels.is_empty() {
        dst.catalog_mut().map_err(edit)?.remove(b"PageLabels");
        return Ok(());
    }
    let mut nums = Vec::with_capacity(labels.len() * 2);
    for (index, label) in labels.iter().enumerate() {
        nums.push(Object::Integer(index as i64));
        let mut entry = Dictionary::new();
        entry.set("P", Object::string_literal(label.as_str()));
        nums.push(Object::Dictionary(entry));
    }
    dst.catalog_mut()
        .map_err(edit)?
        .set("PageLabels", dictionary! { "Nums" => Object::Array(nums) });
    Ok(())
}

/// Sets or removes a page `/AA` JavaScript action (`Open` -> `/O`, `Close` -> `/C`).
pub fn set_page_action(
    dst: &mut Document,
    page_index: u32,
    trigger: &str,
    script: &str,
    remove: bool,
) -> Result<(), PageError> {
    let key: &[u8] = match trigger.trim().to_ascii_lowercase().as_str() {
        "open" | "o" => b"O",
        "close" | "c" => b"C",
        other => {
            return Err(PageError::Edit(format!(
                "unsupported page action trigger {other:?}"
            )));
        }
    };
    let order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let page_id = *order
        .get(page_index as usize)
        .ok_or(PageError::PageOutOfRange(page_index))?;
    let existing = match dst
        .get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"AA").ok())
    {
        Some(Object::Dictionary(dict)) => Some(dict.clone()),
        Some(Object::Reference(id)) => dst.get_dictionary(*id).ok().cloned(),
        _ => None,
    };
    let mut aa = existing.unwrap_or_default();
    if remove || script.is_empty() {
        aa.remove(key);
    } else {
        let mut entry = Dictionary::new();
        entry.set("S", Object::Name(b"JavaScript".to_vec().into()));
        entry.set("JS", pdf_text_object(script));
        aa.set(key.to_vec(), Object::Dictionary(entry));
    }
    let page = dst.get_dictionary_mut(page_id).map_err(edit)?;
    if aa.is_empty() {
        page.remove(b"AA");
    } else {
        page.set("AA", Object::Dictionary(aa));
    }
    Ok(())
}

fn pdf_text_object(text: &str) -> Object {
    if text.chars().all(|ch| (' '..='~').contains(&ch)) {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    } else {
        let mut units = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            units.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(units.into(), StringFormat::Hexadecimal)
    }
}

/// Sets or removes `/Trans` and `/Dur` on the zero-based inclusive page range.
pub fn set_page_transitions(
    dst: &mut Document,
    start: u32,
    end: u32,
    remove: bool,
    duration: f64,
    transition: &str,
    trans_duration: f64,
) -> Result<(), PageError> {
    let order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let dictionary = if remove || transition == "Replace" {
        None
    } else {
        Some(transition_dictionary(transition, trans_duration).ok_or_else(|| {
            PageError::Edit(format!("unsupported page transition {transition:?}"))
        })?)
    };
    for page_index in start..=end {
        let page_id = *order
            .get(page_index as usize)
            .ok_or(PageError::PageOutOfRange(page_index))?;
        let page = dst.get_dictionary_mut(page_id).map_err(edit)?;
        if duration >= 0.0 {
            page.set("Dur", Object::Real(duration as f32));
        } else {
            page.remove(b"Dur");
        }
        match &dictionary {
            Some(dictionary) => page.set("Trans", Object::Dictionary(dictionary.clone())),
            None => {
                page.remove(b"Trans");
            }
        }
    }
    Ok(())
}

fn transition_dictionary(name: &str, duration: f64) -> Option<Dictionary> {
    let mut dictionary = dictionary! { "D" => Object::Real(duration as f32) };
    let (style, dimension, motion, direction) = match name {
        "SplitHorizontalIn" => ("Split", Some("H"), Some("I"), None),
        "SplitHorizontalOut" => ("Split", Some("H"), Some("O"), None),
        "SplitVerticalIn" => ("Split", Some("V"), Some("I"), None),
        "SplitVerticalOut" => ("Split", Some("V"), Some("O"), None),
        "BlindsHorizontal" => ("Blinds", Some("H"), None, None),
        "BlindsVertical" => ("Blinds", Some("V"), None, None),
        "BoxIn" => ("Box", None, Some("I"), None),
        "BoxOut" => ("Box", None, Some("O"), None),
        "WipeRight" => ("Wipe", None, None, Some("R")),
        "WipeLeft" => ("Wipe", None, None, Some("L")),
        "WipeUp" => ("Wipe", None, None, Some("U")),
        "WipeDown" => ("Wipe", None, None, Some("D")),
        "GlitterRight" => ("Glitter", None, None, Some("R")),
        "GlitterDown" => ("Glitter", None, None, Some("D")),
        "GlitterRightDown" => ("Glitter", None, None, Some("RD")),
        "Dissolve" => ("Dissolve", None, None, None),
        "Random" => ("R", None, None, None),
        _ => return None,
    };
    dictionary.set("S", Object::Name(style.bytes().collect::<Vec<_>>().into()));
    if let Some(dimension) = dimension {
        dictionary.set("Dm", Object::Name(dimension.bytes().collect::<Vec<_>>().into()));
    }
    if let Some(motion) = motion {
        dictionary.set("M", Object::Name(motion.bytes().collect::<Vec<_>>().into()));
    }
    if let Some(direction) = direction {
        dictionary.set("Di", Object::Name(direction.bytes().collect::<Vec<_>>().into()));
    }
    Some(dictionary)
}

/// Sets the page's `/Tabs` entry to `R`, `C` or `S`.
pub fn set_page_tab_order(dst: &mut Document, page: u32, order: &str) -> Result<(), PageError> {
    let name = match order {
        "R" | "rows" | "row" => "R",
        "C" | "columns" | "column" => "C",
        "S" | "structure" => "S",
        other => return Err(PageError::InvalidTabOrder(other.to_string())),
    };
    let order_ids: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let page_id = *order_ids
        .get(page.checked_sub(1).ok_or(PageError::PageOutOfRange(page))? as usize)
        .ok_or(PageError::PageOutOfRange(page))?;
    dst.get_dictionary_mut(page_id)
        .map_err(edit)?
        .set("Tabs", Object::Name(name.bytes().collect::<Vec<_>>().into()));
    Ok(())
}

/// Sets `/MediaBox`, `/CropBox`, `/TrimBox`, `/BleedBox` or `/ArtBox` on the
/// zero-based inclusive page range `start..=end`.
pub fn set_page_box(
    dst: &mut Document,
    box_name: &str,
    start: u32,
    end: u32,
    rect: [f64; 4],
) -> Result<(), PageError> {
    let key = match box_name.trim().to_ascii_lowercase().as_str() {
        "media" | "mediabox" => "MediaBox",
        "crop" | "cropbox" => "CropBox",
        "trim" | "trimbox" => "TrimBox",
        "bleed" | "bleedbox" => "BleedBox",
        "art" | "artbox" => "ArtBox",
        other => return Err(edit(format!("unknown page box {other:?}"))),
    };
    let [left, bottom, right, top] = rect;
    if !left.is_finite()
        || !bottom.is_finite()
        || !right.is_finite()
        || !top.is_finite()
        || right <= left
        || top <= bottom
    {
        return Err(edit(format!("invalid page box rectangle {rect:?}")));
    }
    if start > end {
        return Ok(());
    }
    let order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let object = Object::Array(vec![
        Object::Real(left as f32),
        Object::Real(bottom as f32),
        Object::Real(right as f32),
        Object::Real(top as f32),
    ]);
    for page_index in start..=end {
        let page_id = *order
            .get(page_index as usize)
            .ok_or(PageError::PageOutOfRange(page_index))?;
        dst.get_dictionary_mut(page_id)
            .map_err(edit)?
            .set(key.as_bytes().to_vec(), object.clone());
    }
    Ok(())
}

/// Sets the page's effective `/Rotate` to `rotation`, modulo 360.
pub fn set_page_rotation(dst: &mut Document, page: u32, rotation: i32) -> Result<(), PageError> {
    if rotation % 90 != 0 {
        return Err(PageError::InvalidRotation(rotation));
    }
    let order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let page_id = *order
        .get(page.checked_sub(1).ok_or(PageError::PageOutOfRange(page))? as usize)
        .ok_or(PageError::PageOutOfRange(page))?;
    let next = i64::from(rotation).rem_euclid(360);
    dst.get_dictionary_mut(page_id)
        .map_err(edit)?
        .set("Rotate", Object::Integer(next));
    Ok(())
}

/// Adds `rotation` to the page's effective `/Rotate`, modulo 360
/// (ISO 32000-1 搂7.7.3.3).
pub fn rotate_page(dst: &mut Document, page: u32, rotation: i32) -> Result<(), PageError> {
    if rotation % 90 != 0 {
        return Err(PageError::InvalidRotation(rotation));
    }
    let order: Vec<ObjectId> = dst.get_pages().values().copied().collect();
    let page_id = *order
        .get(page.checked_sub(1).ok_or(PageError::PageOutOfRange(page))? as usize)
        .ok_or(PageError::PageOutOfRange(page))?;

    let current = inherited_rotate(dst, page_id).unwrap_or(0);
    let next = (current + i64::from(rotation)).rem_euclid(360);
    dst.get_dictionary_mut(page_id)
        .map_err(edit)?
        .set("Rotate", Object::Integer(next));
    Ok(())
}

/// Writes the selected pages of `src` into a new document and returns its
/// bytes.
pub fn extract_pages(src: &Document, pages: &[u32]) -> Result<Vec<u8>, PageError> {
    let src_order: Vec<ObjectId> = src.get_pages().values().copied().collect();
    let selected: Vec<u32> = pages
        .iter()
        .copied()
        .filter(|page| *page >= 1 && *page <= src_order.len() as u32)
        .collect();
    if selected.is_empty() {
        return Err(PageError::PageOutOfRange(pages.first().copied().unwrap_or(0)));
    }

    let (mut dst, root) = empty_document(&src.version)?;
    let named = collect_named_destinations(src);
    let imported = import_selected(&mut dst, src, &src_order, &selected, root, &named)?;
    rebuild_page_tree(&mut dst, &imported)?;

    let valid: BTreeSet<ObjectId> = imported.iter().copied().collect();
    retarget_page_references(&mut dst, &valid)?;
    save_document(&mut dst)
}

/// Merges `documents` in order into a new document and returns its bytes.
pub fn merge(documents: &[Document]) -> Result<Vec<u8>, PageError> {
    if documents.is_empty() {
        return Err(PageError::NoDocuments);
    }
    let version = documents
        .iter()
        .map(|document| document.version.clone())
        .max_by(|a, b| version_key(a).cmp(&version_key(b)))
        .unwrap_or_else(|| "1.4".to_string());
    let (mut dst, root) = empty_document(&version)?;

    let mut order = Vec::new();
    for src in documents {
        let src_order: Vec<ObjectId> = src.get_pages().values().copied().collect();
        let selected: Vec<u32> = (1..=src_order.len() as u32).collect();
        let named = collect_named_destinations(src);
        order.extend(import_selected(&mut dst, src, &src_order, &selected, root, &named)?);
    }
    rebuild_page_tree(&mut dst, &order)?;

    let valid: BTreeSet<ObjectId> = order.iter().copied().collect();
    retarget_page_references(&mut dst, &valid)?;
    save_document(&mut dst)
}

fn save_document(document: &mut Document) -> Result<Vec<u8>, PageError> {
    let mut output = Vec::new();
    document.save_to(&mut output).map_err(edit)?;
    Ok(output)
}

fn version_key(version: &str) -> (u8, u8) {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    (major, minor)
}

fn selection_indices(selection: &PageSelection, count: u32) -> Vec<u32> {
    match selection {
        PageSelection::All => (1..=count).collect(),
        PageSelection::Indices(indices) => {
            let mut seen = BTreeSet::new();
            indices
                .iter()
                .copied()
                .filter(|page| *page >= 1 && *page <= count && seen.insert(*page))
                .collect()
        }
        PageSelection::Range(start, end) => {
            if count == 0 || start > end {
                return Vec::new();
            }
            let first = (*start).max(1);
            let last = (*end).min(count);
            if first > last {
                Vec::new()
            } else {
                (first..=last).collect()
            }
        }
    }
}

const INHERITED_KEYS: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

fn catalog_id(document: &Document) -> Result<ObjectId, PageError> {
    document
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|_| PageError::MissingCatalog)
}

fn ensure_pages_root(document: &mut Document) -> Result<ObjectId, PageError> {
    let catalog = catalog_id(document)?;
    let existing = document
        .get_dictionary(catalog)
        .map_err(edit)?
        .get_opt(b"Pages")
        .cloned();
    match existing {
        Some(Object::Reference(id)) => Ok(id),
        Some(Object::Dictionary(dict)) => {
            let id = document.try_add_object(dict).map_err(|_| PageError::ObjectIdOverflow)?;
            document.get_dictionary_mut(catalog).map_err(edit)?.set(
                "Pages",
                Object::Reference(id),
            );
            Ok(id)
        }
        _ => {
            let id = push_pages_root(document)?;
            document.get_dictionary_mut(catalog).map_err(edit)?.set(
                "Pages",
                Object::Reference(id),
            );
            Ok(id)
        }
    }
}

fn push_pages_root(document: &mut Document) -> Result<ObjectId, PageError> {
    document
        .try_add_object(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(Vec::new()),
            "Count" => Object::Integer(0),
        })
        .map_err(|_| PageError::ObjectIdOverflow)
}

fn empty_document(version: &str) -> Result<(Document, ObjectId), PageError> {
    let mut document = Document::with_version(version);
    let catalog = document
        .try_add_object(dictionary! { "Type" => Object::Name("Catalog".into()) })
        .map_err(|_| PageError::ObjectIdOverflow)?;
    document.trailer.set("Root", Object::Reference(catalog));
    let root = push_pages_root(&mut document)?;
    document
        .get_dictionary_mut(catalog)
        .map_err(edit)?
        .set("Pages", Object::Reference(root));
    Ok((document, root))
}

fn rebuild_page_tree(document: &mut Document, order: &[ObjectId]) -> Result<(), PageError> {
    let root = ensure_pages_root(document)?;
    for page in order {
        if let Ok(dict) = document.get_dictionary_mut(*page) {
            dict.set("Parent", Object::Reference(root));
            if !dict.has(b"Type") {
                dict.set("Type", Object::Name("Page".into()));
            }
        }
    }
    let root_dict = document.get_dictionary_mut(root).map_err(edit)?;
    root_dict.set("Type", Object::Name("Pages".into()));
    root_dict.set(
        "Kids",
        Object::Array(order.iter().map(|id| Object::Reference(*id)).collect()),
    );
    root_dict.set("Count", Object::Integer(order.len() as i64));
    root_dict.remove(b"Parent");
    Ok(())
}

fn lift_inherited_attributes(document: &mut Document, pages: &[ObjectId]) {
    for page in pages {
        for key in INHERITED_KEYS {
            let inherited = {
                let Ok(dict) = document.get_dictionary(*page) else {
                    continue;
                };
                if dict.has(key) {
                    None
                } else {
                    inherited_object(document, *page, key)
                }
            };
            if let Some(value) = inherited {
                if let Ok(dict) = document.get_dictionary_mut(*page) {
                    dict.set(key.to_vec(), value);
                }
            }
        }
    }
}

fn inherited_object(document: &Document, page: ObjectId, key: &[u8]) -> Option<Object> {
    let mut current = document.get_dictionary(page).ok()?;
    for _ in 0..256 {
        if let Some(value) = current.get_opt(key) {
            return Some(value.clone());
        }
        let parent = current.get_opt(b"Parent")?.as_reference().ok()?;
        current = document.get_dictionary(parent).ok()?;
    }
    None
}

fn inherited_rotate(document: &Document, page: ObjectId) -> Option<i64> {
    inherited_object(document, page, b"Rotate").and_then(|value| {
        document
            .dereference(&value)
            .ok()
            .and_then(|(_, object)| object.as_i64().ok())
    })
}

// ---------------------------------------------------------------------------
// Deep copy
// ---------------------------------------------------------------------------

struct CopyContext<'a> {
    src: &'a Document,
    named: &'a BTreeMap<Vec<u8>, Object>,
    src_pages: &'a BTreeSet<ObjectId>,
    skip: &'a BTreeSet<ObjectId>,
}

fn import_selected(
    dst: &mut Document,
    src: &Document,
    src_order: &[ObjectId],
    selected: &[u32],
    dst_parent: ObjectId,
    named: &BTreeMap<Vec<u8>, Object>,
) -> Result<Vec<ObjectId>, PageError> {
    let mut src_pages = BTreeSet::new();
    for id in src.get_pages().values() {
        src_pages.insert(*id);
    }
    let mut skip = page_tree_nodes(src);
    if let Ok(catalog) = catalog_id(src) {
        skip.insert(catalog);
    }
    let context = CopyContext {
        src,
        named,
        src_pages: &src_pages,
        skip: &skip,
    };

    let mut mapping = BTreeMap::new();
    let mut new_ids = Vec::with_capacity(selected.len());
    for page in selected {
        let src_id = src_order[(*page - 1) as usize];
        let new_id = dst
            .try_add_object(Object::Null)
            .map_err(|_| PageError::ObjectIdOverflow)?;
        mapping.insert(src_id, new_id);
        new_ids.push(new_id);
    }

    for (page, new_id) in selected.iter().zip(new_ids.iter().copied()) {
        let src_id = src_order[(*page - 1) as usize];
        copy_page(&context, dst, src_id, new_id, dst_parent, &mut mapping)?;
    }
    Ok(new_ids)
}

fn page_tree_nodes(document: &Document) -> BTreeSet<ObjectId> {
    let mut nodes = BTreeSet::new();
    let Some(root) = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_opt(b"Pages"))
        .and_then(|pages| pages.as_reference().ok())
    else {
        return nodes;
    };
    collect_page_nodes(document, root, &mut nodes, 0);
    nodes
}

fn collect_page_nodes(
    document: &Document,
    node: ObjectId,
    nodes: &mut BTreeSet<ObjectId>,
    depth: usize,
) {
    if depth > 256 || !nodes.insert(node) {
        return;
    }
    let Ok(dict) = document.get_dictionary(node) else {
        return;
    };
    if let Ok(kids) = dict.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            if let Ok(id) = kid.as_reference() {
                collect_page_nodes(document, id, nodes, depth + 1);
            }
        }
    }
}

fn copy_page(
    context: &CopyContext<'_>,
    dst: &mut Document,
    src_id: ObjectId,
    new_id: ObjectId,
    dst_parent: ObjectId,
    mapping: &mut BTreeMap<ObjectId, ObjectId>,
) -> Result<(), PageError> {
    let source = context.src.get_dictionary(src_id).map_err(edit)?.clone();
    let mut page = Dictionary::new();
    for (key, value) in source.iter() {
        if key.as_slice() == b"Parent" {
            continue;
        }
        let copied = copy_destination_value(context, dst, &source, key.as_slice(), value, mapping)?;
        page.set(key.clone(), copied);
    }
    for key in INHERITED_KEYS {
        if !source.has(key) {
            if let Some(value) = inherited_object(context.src, src_id, key) {
                page.set(key.to_vec(), copy_value(context, dst, &value, mapping)?);
            }
        }
    }
    page.set("Type", Object::Name("Page".into()));
    page.set("Parent", Object::Reference(dst_parent));
    dst.set_object(new_id, Object::Dictionary(page));
    Ok(())
}

/// Deep-copies one object from `src` into `dst`, rewriting every reachable
/// reference and leaving source page-tree nodes as null placeholders.
pub(crate) fn copy_imported_value(
    dst: &mut Document,
    src: &Document,
    value: &Object,
) -> Result<Object, PageError> {
    let mut src_pages = BTreeSet::new();
    for id in src.get_pages().values() {
        src_pages.insert(*id);
    }
    let mut skip = page_tree_nodes(src);
    if let Ok(catalog) = catalog_id(src) {
        skip.insert(catalog);
    }
    let named = BTreeMap::new();
    let context = CopyContext {
        src,
        named: &named,
        src_pages: &src_pages,
        skip: &skip,
    };
    let mut mapping = BTreeMap::new();
    copy_value(&context, dst, value, &mut mapping)
}

fn copy_destination_value(
    context: &CopyContext<'_>,
    dst: &mut Document,
    source: &Dictionary,
    key: &[u8],
    value: &Object,
    mapping: &mut BTreeMap<ObjectId, ObjectId>,
) -> Result<Object, PageError> {
    let is_destination = key == b"Dest" || (key == b"D" && source.has(b"S"));
    if is_destination {
        if let Some(name) = named_key(value) {
            return match context.named.get(name) {
                Some(target) => copy_value(context, dst, target, mapping),
                None => Ok(Object::Null),
            };
        }
    }
    copy_value(context, dst, value, mapping)
}

fn copy_value(
    context: &CopyContext<'_>,
    dst: &mut Document,
    value: &Object,
    mapping: &mut BTreeMap<ObjectId, ObjectId>,
) -> Result<Object, PageError> {
    match value {
        Object::Reference(id) => {
            if let Some(new_id) = mapping.get(id) {
                return Ok(Object::Reference(*new_id));
            }
            if context.src_pages.contains(id) || context.skip.contains(id) {
                return Ok(Object::Null);
            }
            let source = match context.src.objects.get(id) {
                Some(object) => object.clone(),
                None => return Ok(Object::Null),
            };
            let new_id = dst
                .try_add_object(Object::Null)
                .map_err(|_| PageError::ObjectIdOverflow)?;
            mapping.insert(*id, new_id);
            let copied = copy_value(context, dst, &source, mapping)?;
            dst.set_object(new_id, copied);
            Ok(Object::Reference(new_id))
        }
        Object::Array(items) => {
            let mut copied = Vec::with_capacity(items.len());
            for item in items {
                copied.push(copy_value(context, dst, item, mapping)?);
            }
            Ok(Object::Array(copied))
        }
        Object::Dictionary(dict) => {
            let mut copied = Dictionary::new();
            for (key, item) in dict.iter() {
                let value =
                    copy_destination_value(context, dst, dict, key.as_slice(), item, mapping)?;
                copied.set(key.clone(), value);
            }
            Ok(Object::Dictionary(copied))
        }
        Object::Stream(stream) => {
            let mut dict = Dictionary::new();
            for (key, item) in stream.dict.iter() {
                dict.set(key.clone(), copy_value(context, dst, item, mapping)?);
            }
            let mut copy = Stream::new(dict, stream.content.clone());
            copy.allows_compression = stream.allows_compression;
            Ok(Object::Stream(copy))
        }
        other => Ok(other.clone()),
    }
}

fn named_key(value: &Object) -> Option<&[u8]> {
    match value {
        Object::Name(name) => Some(name.as_slice()),
        Object::String(string, _) => Some(string.as_slice()),
        _ => None,
    }
}

fn collect_named_destinations(document: &Document) -> BTreeMap<Vec<u8>, Object> {
    let mut destinations = BTreeMap::new();
    let Ok(catalog) = document.catalog() else {
        return destinations;
    };
    if let Some(names) = catalog.get_opt(b"Names") {
        if let Ok((_, names)) = document.dereference(names) {
            if let Some(dests) = names.as_dict().ok().and_then(|dict| dict.get_opt(b"Dests")) {
                walk_name_tree(document, dests, &mut destinations, 0);
            }
        }
    }
    if let Some(dests) = catalog.get_opt(b"Dests") {
        if let Ok((_, dests)) = document.dereference(dests) {
            if let Ok(dict) = dests.as_dict() {
                for (key, value) in dict.iter() {
                    destinations.insert(key.as_slice().to_vec(), value.clone());
                }
            }
        }
    }
    destinations
}

fn walk_name_tree(
    document: &Document,
    node: &Object,
    destinations: &mut BTreeMap<Vec<u8>, Object>,
    depth: usize,
) {
    if depth > 256 {
        return;
    }
    let Ok((_, node)) = document.dereference(node) else {
        return;
    };
    let Ok(dict) = node.as_dict() else {
        return;
    };
    if let Ok(names) = dict.get(b"Names").and_then(Object::as_array) {
        for pair in names.chunks(2) {
            if let [key, value] = pair {
                if let Some(name) = named_key(key) {
                    destinations.insert(name.to_vec(), value.clone());
                }
            }
        }
    }
    if let Ok(kids) = dict.get(b"Kids").and_then(Object::as_array) {
        for kid in kids {
            walk_name_tree(document, kid, destinations, depth + 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Destination and page-label retargeting
// ---------------------------------------------------------------------------

fn retarget_page_references(
    document: &mut Document,
    valid: &BTreeSet<ObjectId>,
) -> Result<(), PageError> {
    let mut removed_names = BTreeSet::new();
    clean_name_trees(document, valid, &mut removed_names);
    clean_catalog_dests(document, valid, &mut removed_names)?;

    let ids: Vec<ObjectId> = document.objects.keys().copied().collect();
    for id in ids {
        let Some(mut object) = document.objects.get(&id).cloned() else {
            continue;
        };
        clean_destinations_in_object(&mut object, document, valid, &removed_names);
        document.set_object(id, object);
    }
    Ok(())
}

fn clean_name_trees(
    document: &mut Document,
    valid: &BTreeSet<ObjectId>,
    removed_names: &mut BTreeSet<Vec<u8>>,
) {
    let Ok(catalog) = catalog_id(document) else {
        return;
    };
    let names = document
        .get_dictionary(catalog)
        .ok()
        .and_then(|catalog| catalog.get_opt(b"Names"))
        .cloned();
    let Some(names) = names else {
        return;
    };
    let (target_id, mut names_dict) = match names {
        Object::Reference(id) => {
            let Some(Object::Dictionary(dict)) = document.objects.get(&id).cloned() else {
                return;
            };
            (Some(id), dict)
        }
        Object::Dictionary(dict) => (None, dict),
        _ => return,
    };
    if let Some(dests) = names_dict.get_opt(b"Dests").cloned() {
        let cleaned = clean_name_tree_value(document, dests, valid, removed_names);
        names_dict.set("Dests", cleaned);
    }
    match target_id {
        Some(id) => document.set_object(id, Object::Dictionary(names_dict)),
        None => {
            if let Ok(catalog) = document.get_dictionary_mut(catalog) {
                catalog.set("Names", Object::Dictionary(names_dict));
            }
        }
    }
}

fn clean_name_tree_value(
    document: &mut Document,
    node: Object,
    valid: &BTreeSet<ObjectId>,
    removed_names: &mut BTreeSet<Vec<u8>>,
) -> Object {
    match node {
        Object::Reference(id) => {
            let Some(target) = document.objects.get(&id).cloned() else {
                return Object::Reference(id);
            };
            let cleaned = clean_name_tree_value(document, target, valid, removed_names);
            document.set_object(id, cleaned);
            Object::Reference(id)
        }
        Object::Dictionary(mut dict) => {
            if let Some(Object::Array(items)) = dict.get_opt(b"Names").cloned() {
                let mut kept = Vec::with_capacity(items.len());
                for pair in items.chunks(2) {
                    let [key, value] = pair else {
                        continue;
                    };
                    if destination_survives(document, value, valid, removed_names) {
                        kept.push(key.clone());
                        kept.push(value.clone());
                    } else if let Some(name) = named_key(key) {
                        removed_names.insert(name.to_vec());
                    }
                }
                dict.set("Names", Object::Array(kept));
            }
            if let Some(Object::Array(kids)) = dict.get_opt(b"Kids").cloned() {
                let cleaned: Vec<Object> = kids
                    .into_iter()
                    .map(|kid| clean_name_tree_value(document, kid, valid, removed_names))
                    .collect();
                dict.set("Kids", Object::Array(cleaned));
            }
            Object::Dictionary(dict)
        }
        other => other,
    }
}

fn clean_catalog_dests(
    document: &mut Document,
    valid: &BTreeSet<ObjectId>,
    removed_names: &mut BTreeSet<Vec<u8>>,
) -> Result<(), PageError> {
    let catalog = catalog_id(document)?;
    let dests = document
        .get_dictionary(catalog)
        .map_err(edit)?
        .get_opt(b"Dests")
        .cloned();
    let Some(dests) = dests else {
        return Ok(());
    };
    let cleaned = clean_old_dests_value(document, dests, valid, removed_names);
    document
        .get_dictionary_mut(catalog)
        .map_err(edit)?
        .set("Dests", cleaned);
    Ok(())
}

fn clean_old_dests_value(
    document: &mut Document,
    node: Object,
    valid: &BTreeSet<ObjectId>,
    removed_names: &mut BTreeSet<Vec<u8>>,
) -> Object {
    match node {
        Object::Reference(id) => {
            let Some(target) = document.objects.get(&id).cloned() else {
                return Object::Reference(id);
            };
            let cleaned = clean_old_dests_value(document, target, valid, removed_names);
            document.set_object(id, cleaned);
            Object::Reference(id)
        }
        Object::Dictionary(mut dict) => {
            let keys: Vec<Vec<u8>> = dict.iter().map(|(key, _)| key.as_slice().to_vec()).collect();
            for key in keys {
                let Some(value) = dict.get_opt(&key).cloned() else {
                    continue;
                };
                if !destination_survives(document, &value, valid, removed_names) {
                    dict.remove(&key);
                    removed_names.insert(key);
                }
            }
            Object::Dictionary(dict)
        }
        other => other,
    }
}

fn clean_destinations_in_object(
    object: &mut Object,
    document: &Document,
    valid: &BTreeSet<ObjectId>,
    removed_names: &BTreeSet<Vec<u8>>,
) {
    match object {
        Object::Dictionary(dict) => clean_destinations_in_dict(dict, document, valid, removed_names),
        Object::Stream(stream) => {
            clean_destinations_in_dict(&mut stream.dict, document, valid, removed_names);
        }
        Object::Array(items) => {
            for item in items {
                clean_destinations_in_object(item, document, valid, removed_names);
            }
        }
        _ => {}
    }
}

fn clean_destinations_in_dict(
    dict: &mut Dictionary,
    document: &Document,
    valid: &BTreeSet<ObjectId>,
    removed_names: &BTreeSet<Vec<u8>>,
) {
    if let Some(value) = dict.get_opt(b"Dest").cloned() {
        if !destination_survives(document, &value, valid, removed_names) {
            dict.remove(b"Dest");
        }
    }
    if dict.has(b"S") {
        if let Some(value) = dict.get_opt(b"D").cloned() {
            if !destination_survives(document, &value, valid, removed_names) {
                dict.remove(b"D");
            }
        }
    }
    let keys: Vec<Vec<u8>> = dict.iter().map(|(key, _)| key.as_slice().to_vec()).collect();
    for key in keys {
        if let Ok(value) = dict.get_mut(&key) {
            clean_destinations_in_object(value, document, valid, removed_names);
        }
    }
}

fn destination_survives(
    document: &Document,
    value: &Object,
    valid: &BTreeSet<ObjectId>,
    removed_names: &BTreeSet<Vec<u8>>,
) -> bool {
    match value {
        Object::Reference(id) => {
            if valid.contains(id) {
                return true;
            }
            match document.objects.get(id) {
                None => false,
                Some(Object::Dictionary(dict)) if dict.has_type(b"Page") => false,
                Some(Object::Stream(stream)) if stream.dict.has_type(b"Page") => false,
                Some(target) => destination_survives(document, target, valid, removed_names),
            }
        }
        Object::Array(items) => match items.first() {
            Some(Object::Reference(id)) => valid.contains(id),
            Some(Object::Null) | None => false,
            Some(_) => true,
        },
        Object::Dictionary(dict) => {
            if let Some(inner) = dict.get_opt(b"D") {
                return destination_survives(document, inner, valid, removed_names);
            }
            true
        }
        Object::Name(name) => !removed_names.contains(name.as_slice()),
        Object::String(string, _) => !removed_names.contains(string.as_slice()),
        Object::Null => false,
        _ => true,
    }
}

fn remap_page_labels(
    document: &mut Document,
    old_order: &[ObjectId],
    new_order: &[ObjectId],
) {
    let Ok(catalog) = catalog_id(document) else {
        return;
    };
    let labels = document
        .get_dictionary(catalog)
        .ok()
        .and_then(|catalog| catalog.get_opt(b"PageLabels"))
        .cloned();
    let Some(labels) = labels else {
        return;
    };
    let cleaned = remap_labels_value(document, labels, old_order, new_order);
    if let Ok(catalog) = document.get_dictionary_mut(catalog) {
        catalog.set("PageLabels", cleaned);
    }
}

fn remap_labels_value(
    document: &mut Document,
    node: Object,
    old_order: &[ObjectId],
    new_order: &[ObjectId],
) -> Object {
    match node {
        Object::Reference(id) => {
            let Some(target) = document.objects.get(&id).cloned() else {
                return Object::Reference(id);
            };
            let cleaned = remap_labels_value(document, target, old_order, new_order);
            document.set_object(id, cleaned);
            Object::Reference(id)
        }
        Object::Dictionary(mut dict) => {
            if let Some(Object::Array(nums)) = dict.get_opt(b"Nums").cloned() {
                let positions: BTreeMap<ObjectId, usize> = new_order
                    .iter()
                    .enumerate()
                    .map(|(index, id)| (*id, index))
                    .collect();
                let mut entries: Vec<(usize, Object)> = Vec::new();
                for pair in nums.chunks(2) {
                    let [Object::Integer(start), label] = pair else {
                        continue;
                    };
                    let Some(page) = usize::try_from(*start)
                        .ok()
                        .and_then(|index| old_order.get(index))
                    else {
                        continue;
                    };
                    if let Some(position) = positions.get(page) {
                        entries.push((*position, label.clone()));
                    }
                }
                entries.sort_by_key(|(position, _)| *position);
                let mut rebuilt = Vec::with_capacity(entries.len() * 2);
                for (position, label) in entries {
                    rebuilt.push(Object::Integer(position as i64));
                    rebuilt.push(label);
                }
                dict.set("Nums", Object::Array(rebuilt));
            }
            Object::Dictionary(dict)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Document {
        let mut document = Document::with_version("1.5");
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        });

        let mut pages = Vec::new();
        for number in 1..=3 {
            let content = format!("BT /F1 12 Tf 72 720 Td (Page {number}) Tj ET").into_bytes();
            let content_id = document.add_object(Stream::new(Dictionary::new(), content));
            let page_id = document.add_object(dictionary! {
                "Type" => Object::Name("Page".into()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
            });
            pages.push(page_id);
        }

        let kids: Vec<Object> = pages.iter().map(|id| Object::Reference(*id)).collect();
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name("Pages".into()),
                "Kids" => Object::Array(kids),
                "Count" => Object::Integer(3),
                "MediaBox" => Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
                "Resources" => Object::Reference(resources_id),
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));

        let to_third = document.add_object(dictionary! {
            "Type" => Object::Name("Annot".into()),
            "Subtype" => Object::Name("Link".into()),
            "Rect" => Object::Array(vec![0.into(), 0.into(), 100.into(), 100.into()]),
            "Dest" => Object::Array(vec![
                Object::Reference(pages[2]),
                Object::Name("Fit".into()),
            ]),
        });
        let to_second = document.add_object(dictionary! {
            "Type" => Object::Name("Annot".into()),
            "Subtype" => Object::Name("Link".into()),
            "Rect" => Object::Array(vec![0.into(), 120.into(), 100.into(), 220.into()]),
            "Dest" => Object::Array(vec![
                Object::Reference(pages[1]),
                Object::Name("Fit".into()),
            ]),
        });
        document
            .get_dictionary_mut(pages[0])
            .expect("page one")
            .set(
                "Annots",
                Object::Array(vec![
                    Object::Reference(to_third),
                    Object::Reference(to_second),
                ]),
            );

        let names_id = document.add_object(dictionary! {
            "Names" => Object::Array(vec![
                Object::string_literal("toSecond"),
                Object::Array(vec![
                    Object::Reference(pages[1]),
                    Object::Name("Fit".into()),
                ]),
                Object::string_literal("toThird"),
                Object::Array(vec![
                    Object::Reference(pages[2]),
                    Object::Name("Fit".into()),
                ]),
            ]),
        });
        let catalog = document.get_dictionary_mut(catalog_id).expect("catalog");
        catalog.set(
            "Names",
            dictionary! { "Dests" => Object::Reference(names_id) },
        );
        catalog.set(
            "PageLabels",
            dictionary! {
                "Nums" => Object::Array(vec![
                    Object::Integer(0),
                    dictionary! { "S" => Object::Name("D".into()) }.into(),
                    Object::Integer(1),
                    dictionary! { "S" => Object::Name("r".into()) }.into(),
                    Object::Integer(2),
                    dictionary! { "S" => Object::Name("D".into()), "P" => Object::string_literal("App-") }.into(),
                ]),
            },
        );

        document
    }

    fn page_ids(document: &Document) -> Vec<ObjectId> {
        document.get_pages().values().copied().collect()
    }

    fn page_content(document: &Document, page: u32) -> Vec<u8> {
        let id = *document.get_pages().get(&page).expect("page");
        document.get_page_content(id)
    }

    fn root_kids(document: &Document) -> Vec<ObjectId> {
        let root = document
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("pages root");
        document
            .get_dictionary(root)
            .expect("root dict")
            .get(b"Kids")
            .and_then(Object::as_array)
            .expect("kids")
            .iter()
            .filter_map(|kid| kid.as_reference().ok())
            .collect()
    }

    #[test]
    fn extract_page_two_keeps_its_content_and_inherited_attributes() {
        let source = fixture();
        let bytes = extract_pages(&source, &[2]).expect("extract");
        let output = Document::load_mem(&bytes).expect("parse output");

        assert_eq!(output.get_pages().len(), 1);
        assert_eq!(page_content(&output, 1), page_content(&source, 2));

        let page_id = *output.get_pages().get(&1).expect("page");
        let page = output.get_dictionary(page_id).expect("page dict");
        assert!(page.has(b"MediaBox"));
        assert!(page.has(b"Resources"));

        let root = output
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("root");
        assert_eq!(root_kids(&output), vec![page_id]);
        assert_eq!(
            page.get(b"Parent").and_then(Object::as_reference).ok(),
            Some(root)
        );
        let count = output
            .get_dictionary(root)
            .expect("root dict")
            .get(b"Count")
            .and_then(Object::as_i64)
            .expect("count");
        assert_eq!(count, 1);
    }

    #[test]
    fn merge_concatenates_pages_in_document_order() {
        let first = fixture();
        let second = fixture();
        let bytes = merge(&[first.clone(), second.clone()]).expect("merge");
        let output = Document::load_mem(&bytes).expect("parse output");

        assert_eq!(output.get_pages().len(), 6);
        assert_eq!(page_content(&output, 1), page_content(&first, 1));
        assert_eq!(page_content(&output, 2), page_content(&first, 2));
        assert_eq!(page_content(&output, 4), page_content(&second, 1));
        assert_eq!(page_content(&output, 6), page_content(&second, 3));

        let root = output
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("root");
        assert_eq!(
            output
                .get_dictionary(root)
                .expect("root dict")
                .get(b"Count")
                .and_then(Object::as_i64)
                .expect("count"),
            6
        );
        assert_eq!(root_kids(&output).len(), 6);
    }

    #[test]
    fn remove_page_fixes_count_and_drops_destinations_to_it() {
        let mut document = fixture();
        let before = page_ids(&document);
        remove_pages(&mut document, &[2]).expect("remove");

        assert_eq!(page_ids(&document), vec![before[0], before[2]]);
        assert_eq!(root_kids(&document), vec![before[0], before[2]]);

        let root = document
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("root");
        assert_eq!(
            document
                .get_dictionary(root)
                .expect("root dict")
                .get(b"Count")
                .and_then(Object::as_i64)
                .expect("count"),
            2
        );

        let annots = document
            .get_dictionary(before[0])
            .expect("page one")
            .get(b"Annots")
            .and_then(Object::as_array)
            .expect("annots");
        let mut destinations = Vec::new();
        for annot in annots {
            let id = annot.as_reference().expect("annot ref");
            let dict = document.get_dictionary(id).expect("annot");
            if let Some(Object::Array(dest)) = dict.get_opt(b"Dest") {
                destinations.push(dest[0].as_reference().expect("dest page"));
            }
        }
        assert_eq!(destinations, vec![before[2]]);

        let names = document
            .catalog()
            .expect("catalog")
            .get(b"Names")
            .and_then(Object::as_dict)
            .expect("names");
        let names_id = names
            .get(b"Dests")
            .and_then(Object::as_reference)
            .expect("dests node");
        let entries = document
            .get_dictionary(names_id)
            .expect("dests dict")
            .get(b"Names")
            .and_then(Object::as_array)
            .expect("names array");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            named_key(&entries[0]).expect("name"),
            b"toThird"
        );

        let nums = document
            .catalog()
            .expect("catalog")
            .get(b"PageLabels")
            .and_then(Object::as_dict)
            .expect("labels")
            .get(b"Nums")
            .and_then(Object::as_array)
            .expect("nums");
        assert_eq!(nums.len(), 4);
        assert_eq!(nums[0].as_i64().expect("index"), 0);
        assert_eq!(nums[2].as_i64().expect("index"), 1);
        assert_eq!(
            nums[3]
                .as_dict()
                .expect("label")
                .get(b"P")
                .and_then(Object::as_str)
                .expect("prefix"),
            b"App-"
        );
    }

    #[test]
    fn rotate_accumulates_modulo_360_from_the_inherited_value() {
        let mut document = fixture();
        let pages_id = document
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("root");
        document
            .get_dictionary_mut(pages_id)
            .expect("root dict")
            .set("Rotate", Object::Integer(90));

        let page = page_ids(&document)[1];
        rotate_page(&mut document, 2, 90).expect("rotate");
        assert_eq!(
            document
                .get_dictionary(page)
                .expect("page")
                .get(b"Rotate")
                .and_then(Object::as_i64)
                .expect("rotate"),
            180
        );
        rotate_page(&mut document, 2, 270).expect("rotate again");
        assert_eq!(
            document
                .get_dictionary(page)
                .expect("page")
                .get(b"Rotate")
                .and_then(Object::as_i64)
                .expect("rotate"),
            90
        );
    }


    #[test]
    fn set_page_rotation_overrides_inherited_rotation() {
        let mut document = fixture();
        let pages_id = document
            .catalog()
            .expect("catalog")
            .get(b"Pages")
            .and_then(Object::as_reference)
            .expect("root");
        document
            .get_dictionary_mut(pages_id)
            .expect("root dict")
            .set("Rotate", Object::Integer(90));

        let page = page_ids(&document)[1];
        set_page_rotation(&mut document, 2, 270).expect("set");
        assert_eq!(
            document
                .get_dictionary(page)
                .expect("page")
                .get(b"Rotate")
                .and_then(Object::as_i64)
                .expect("rotate"),
            270
        );
        set_page_rotation(&mut document, 2, -90).expect("set");
        assert_eq!(
            document
                .get_dictionary(page)
                .expect("page")
                .get(b"Rotate")
                .and_then(Object::as_i64)
                .expect("rotate"),
            270
        );
        assert!(set_page_rotation(&mut document, 2, 45).is_err());
    }

    #[test]
    fn set_page_action_writes_javascript_and_removes_it() {
        let mut document = fixture();
        set_page_action(&mut document, 0, "Open", "app.alert('hi');", false).unwrap();
        set_page_action(&mut document, 1, "Close", "\u{4e2d}\u{6587}", false).unwrap();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reloaded = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = reloaded.document().unwrap();
        let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
        let first = document.get_dictionary(pages[0]).unwrap();
        let aa = first.get(b"AA").unwrap().as_dict().unwrap();
        let open = aa.get(b"O").unwrap().as_dict().unwrap();
        assert_eq!(open.get(b"S").unwrap().as_name().unwrap(), b"JavaScript");
        assert_eq!(
            open.get(b"JS").unwrap().as_str().unwrap(),
            b"app.alert('hi');"
        );
        let second = document.get_dictionary(pages[1]).unwrap();
        let close = second
            .get(b"AA")
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"C")
            .unwrap()
            .as_dict()
            .unwrap();
        let mut expected = vec![0xFE, 0xFF];
        for unit in "\u{4e2d}\u{6587}".encode_utf16() {
            expected.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(close.get(b"JS").unwrap().as_str().unwrap(), expected.as_slice());

        let mut document = document.clone();
        set_page_action(&mut document, 0, "Open", "", true).unwrap();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reloaded = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = reloaded.document().unwrap();
        let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
        assert!(document.get_dictionary(pages[0]).unwrap().get(b"AA").is_err());
    }

    #[test]
    fn set_page_transitions_writes_dur_and_trans_dictionaries() {
        let mut document = fixture();
        set_page_transitions(&mut document, 0, 1, false, 5.0, "WipeRight", 2.0)
            .expect("transitions");
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reloaded = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = reloaded.document().unwrap();
        let transitions = torcular_content::document_page_transitions(&document);
        assert_eq!(transitions.len(), 3);
        assert_eq!(transitions[0].duration, 5.0);
        assert_eq!(transitions[0].transition, "WipeRight");
        assert_eq!(transitions[0].trans_duration, 2.0);
        assert_eq!(transitions[1].transition, "WipeRight");
        assert_eq!(transitions[2].transition, "Replace");
        assert_eq!(transitions[2].duration, -1.0);
    }

    #[test]
    fn set_page_tab_order_writes_the_page_tabs_name() {
        let mut document = fixture();
        let page = page_ids(&document)[1];
        set_page_tab_order(&mut document, 2, "C").expect("tab order");
        assert_eq!(
            document
                .get_dictionary(page)
                .expect("page")
                .get(b"Tabs")
                .and_then(Object::as_name)
                .expect("tabs"),
            b"C"
        );
        assert!(set_page_tab_order(&mut document, 2, "diagonal").is_err());
    }

    #[test]
    fn set_page_labels_writes_explicit_display_strings() {
        let mut document = fixture();
        set_page_labels(
            &mut document,
            &["Cover".to_string(), "i".to_string(), "2".to_string()],
        )
        .expect("labels");
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let reloaded = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = reloaded.document().unwrap();
        let labels = torcular_content::document_page_labels(&document);
        assert_eq!(
            labels.iter().map(|label| label.label.as_str()).collect::<Vec<_>>(),
            vec!["Cover", "i", "2"]
        );
    }

    #[test]
    fn move_last_page_to_first_changes_the_kids_order() {
        let mut document = fixture();
        let before = page_ids(&document);
        move_pages(&mut document, PageSelection::Indices(vec![3]), 1).expect("move");

        assert_eq!(
            page_ids(&document),
            vec![before[2], before[0], before[1]]
        );
        assert_eq!(
            root_kids(&document),
            vec![before[2], before[0], before[1]]
        );
    }

    #[test]
    fn imported_pages_deep_copy_objects_and_retarget_internal_destinations() {
        let source = fixture();
        let mut destination = fixture();
        let source_second_page = page_ids(&source)[1];

        let new_pages = import_pages(
            &mut destination,
            &source,
            PageSelection::Indices(vec![1, 3]),
        )
        .expect("import");
        assert_eq!(new_pages, vec![4, 5]);
        assert_eq!(destination.get_pages().len(), 5);
        assert_eq!(page_content(&destination, 4), page_content(&source, 1));
        assert_eq!(page_content(&destination, 5), page_content(&source, 3));

        let imported_first = page_ids(&destination)[3];
        let imported_third = page_ids(&destination)[4];
        let page = destination.get_dictionary(imported_first).expect("page");
        assert!(page.has(b"MediaBox"));
        assert!(page.has(b"Resources"));
        let resources = page
            .get(b"Resources")
            .and_then(Object::as_reference)
            .expect("resources ref");
        let source_resources = inherited_object(&source, page_ids(&source)[1], b"Resources")
            .and_then(|value| value.as_reference().ok())
            .expect("source resources");
        assert_ne!(resources, source_resources);
        assert!(destination.has_object(resources));

        let annots = page.get(b"Annots").and_then(Object::as_array).expect("annots");
        let to_third = annots[0].as_reference().expect("annot");
        let dest = destination
            .get_dictionary(to_third)
            .expect("imported annot")
            .get(b"Dest")
            .and_then(Object::as_array)
            .expect("dest");
        assert_eq!(dest[0].as_reference().expect("page"), imported_third);
        assert_ne!(
            dest[0].as_reference().expect("page"),
            source_second_page
        );
    }
}

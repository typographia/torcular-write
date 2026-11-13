//! Whole-page translation surgery (M4).
//!
//! The translation model clones every page, strips the text operators from
//! the clone and lays translated text on top; the original page is never
//! modified.  A reader shows the two as a spread — original left, translation
//! right — and every translation page stays traceable to its source page.
//! A later pass can drop the original pages to leave a translated-only
//! document, because the clones are self-contained pages, not overlays.
//!
//! Cloning shares every object the two pages can safely have in common:
//! graphics XObjects, fonts, shadings and untouched content streams keep
//! their original references, so the file grows by roughly one content
//! stream (plus any text-bearing Form XObjects, which are rewritten as new
//! objects so pages still sharing them keep theirs).  Text spans come from
//! [`torcular_content::scan_text_spans`].

use torcular_content::{scan_text_spans, TextSpans};
use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, Object};

use crate::WriteError;

/// What one page clone did, for the QA report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClonePageStats {
    /// Text objects spliced out of the clone's streams (page and cloned
    /// forms together).
    pub removed_text_objects: usize,
    /// Text bytes removed (before any replacement text is appended).
    pub removed_bytes: usize,
    /// Text objects kept because they carry an inline image.
    pub kept_inline_text_objects: usize,
    /// Form XObjects rewritten as new objects to strip their text.
    pub cloned_forms: usize,
    /// Content streams shared with the original page (no text in them).
    pub shared_streams: usize,
    /// Streams whose bytes could not be decoded for scanning; they are
    /// shared unchanged and the verification pass must catch any text left.
    pub unscanned_streams: usize,
}

/// A cloned, text-free twin of one source page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClonedPage {
    pub page_id: ObjectId,
    pub stats: ClonePageStats,
}

/// Clones `source_page`, removes its text operators and appends the clone to
/// the page tree right after the source, returning the new page id.
///
/// The clone carries a whitelist of page attributes (MediaBox, CropBox,
/// Rotate, UserUnit), a fresh Resources object whose leaf references are
/// shared with the source, spliced content streams, and no annotations or
/// structure-tree linkage (`/Annots`, `/StructParents`) — the original page
/// keeps those, and the translation page starts from clean semantics.
pub fn clone_page_without_text(
    document: &mut Document,
    source_page: ObjectId,
) -> Result<ClonedPage, WriteError> {
    let mut stats = ClonePageStats::default();
    let source_dict = document
        .get_dictionary(source_page)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .clone();

    // Page-level attributes the clone inherits verbatim.
    let mut page_dict = Dictionary::new();
    page_dict.set("Type", Object::Name(b"Page".to_vec()));
    for key in ["MediaBox", "CropBox", "Rotate", "UserUnit"] {
        if let Ok(value) = source_dict.get(key.as_bytes()) {
            page_dict.set(key, value.clone());
        }
    }
    if let Ok(parent) = source_dict.get(b"Parent") {
        page_dict.set("Parent", parent.clone());
    }

    // Resources: a fresh indirect object so later steps can add the output
    // font without touching anything the source page still points at.
    let resources_value = source_dict.get(b"Resources").cloned().unwrap_or(Object::Null);
    let resources_id = clone_resources(document, &resources_value, &mut stats)?;
    page_dict.set("Resources", Object::Reference(resources_id));

    // Content streams: shared when text-free, spliced when they carry text.
    let content_ids = document.get_page_contents(source_page);
    let mut contents: Vec<Object> = Vec::with_capacity(content_ids.len());
    for content_id in content_ids {
        let scanned = document
            .get_object(content_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content().map(|data| (stream, data)));
        let (stream, data) = match scanned {
            Ok((stream, data)) => (stream, data),
            Err(_) => {
                stats.unscanned_streams += 1;
                contents.push(Object::Reference(content_id));
                continue;
            }
        };
        let spans = scan_text_spans(&data);
        stats.kept_inline_text_objects += spans.objects_with_inline.len();
        if spans.objects.is_empty() {
            stats.shared_streams += 1;
            contents.push(Object::Reference(content_id));
            continue;
        }
        stats.removed_text_objects += spans.objects.len();
        stats.removed_bytes += spans.removed_bytes();
        let kept = splice_out_spans(&data, &spans);
        let mut dict = Dictionary::new();
        for key in ["Type", "Subtype", "BBox", "Matrix", "Group", "Resources", "Metadata"] {
            if let Ok(value) = stream.dict.get(key.as_bytes()) {
                dict.set(key, value.clone());
            }
        }
        let new_id = document.add_object(Stream::new(dict, kept));
        contents.push(Object::Reference(new_id));
    }
    page_dict.set(
        "Contents",
        match contents.len() {
            1 => contents.into_iter().next().unwrap_or(Object::Null),
            0 => Object::Null,
            _ => Object::Array(contents),
        },
    );

    let page_id = document.add_object(Object::Dictionary(page_dict));
    insert_page_after(document, source_page, page_id)?;
    Ok(ClonedPage { page_id, stats })
}

/// Removes the scanned text-object ranges from decoded stream bytes.
/// Objects flagged with inline images are not in `spans.objects` and stay.
pub(crate) fn splice_out_spans(data: &[u8], spans: &TextSpans) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_sub(spans.removed_bytes()));
    let mut at = 0usize;
    for range in &spans.objects {
        let start = range.start.min(data.len());
        let end = range.end.min(data.len());
        if start < at {
            // The scanner emits ordered, disjoint ranges; skip defensively
            // rather than panic on anything else.
            continue;
        }
        out.extend_from_slice(&data[at..start]);
        at = end;
    }
    out.extend_from_slice(&data[at..]);
    out
}

/// Copies a Resources value into a fresh indirect object, rewriting the
/// XObject entries whose forms carry text.  Leaf references (fonts, shadings,
/// images, states) are shared with the source document unchanged.
fn clone_resources(
    document: &mut Document,
    resources: &Object,
    stats: &mut ClonePageStats,
) -> Result<ObjectId, WriteError> {
    let mut dict = resolve_object(document, resources)
        .and_then(|resolved| resolved.as_dict().ok().cloned())
        .unwrap_or_default();
    let xobject_value = dict.get(b"XObject").ok();
    if let Some(xobjects) = cloned_xobject_dict(document, xobject_value, 0, stats)? {
        dict.set("XObject", Object::Dictionary(xobjects));
    }
    Ok(document.add_object(Object::Dictionary(dict)))
}

/// Applies the form-clone treatment to an `/XObject` dictionary value.
/// Returns a rewritten dictionary when any entry changed, `None` when the
/// input is absent or nothing needed cloning.
fn cloned_xobject_dict(
    document: &mut Document,
    value: Option<&Object>,
    depth: usize,
    stats: &mut ClonePageStats,
) -> Result<Option<Dictionary>, WriteError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let resolved = resolve_object(document, value);
    let Some(dict) = resolved.and_then(|resolved| resolved.as_dict().ok().cloned()) else {
        return Ok(None);
    };
    let mut out = dict.clone();
    let mut changed = false;
    for (name, entry) in dict.iter() {
        let Some(resolved) = resolve_object(document, entry).cloned() else {
            continue;
        };
        if is_form_xobject(&resolved) {
            if let Some(cloned) = clone_form(document, &resolved, depth + 1, stats)? {
                out.set(name.clone(), cloned);
                changed = true;
            }
        }
    }
    Ok(changed.then_some(out))
}

fn resolve_object<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Object> {
    match value {
        Object::Reference(id) => document.get_object(*id).ok(),
        _ => Some(value),
    }
}

fn is_form_xobject(object: &Object) -> bool {
    object
        .as_stream()
        .ok()
        .and_then(|stream| stream.dict.get(b"Subtype").ok())
        .and_then(|value| value.as_name().ok())
        .is_some_and(|name| name == b"Form")
}

/// Rewrites one Form XObject without its text.  Returns a fresh reference, or
/// `None` when the form has no text anywhere beneath it and can be shared
/// as-is.  Nested forms in the form's own Resources are treated the same way.
fn clone_form(
    document: &mut Document,
    form: &Object,
    depth: usize,
    stats: &mut ClonePageStats,
) -> Result<Option<Object>, WriteError> {
    if depth > 8 {
        return Ok(None);
    }
    let Some(stream) = form.as_stream().ok() else {
        return Ok(None);
    };
    let mut dict_snapshot = stream.dict.clone();
    let Ok(data) = stream.get_plain_content() else {
        return Ok(None);
    };
    let spans = scan_text_spans(&data);

    // Walk the form's own Resources so nested forms lose their text too.
    // The `/XObject` entries live under the form's Resources, not the form
    // dict itself.
    let mut nested_changed = false;
    if let Some(resources_value) = dict_snapshot.get(b"Resources").ok().cloned() {
        let resources_dict = resolve_object(document, &resources_value)
            .and_then(|resolved| resolved.as_dict().ok().cloned());
        if let Some(resources_dict) = resources_dict {
            let xobject_value = resources_dict.get(b"XObject").ok();
            if let Some(xobjects) =
                cloned_xobject_dict(document, xobject_value, depth, stats)?
            {
                let mut new_resources = resources_dict.clone();
                new_resources.set("XObject", Object::Dictionary(xobjects));
                form_set_resources(&mut dict_snapshot, Object::Dictionary(new_resources));
                nested_changed = true;
            }
        }
    }

    if spans.objects.is_empty() && !nested_changed {
        return Ok(None);
    }
    stats.removed_text_objects += spans.objects.len();
    stats.removed_bytes += spans.removed_bytes();
    stats.kept_inline_text_objects += spans.objects_with_inline.len();
    stats.cloned_forms += 1;

    // Same stream-dict whitelist as page content streams: decoded bytes must
    // not travel with a filter claim.  `dict_snapshot` may carry the updated
    // Resources from above.
    let mut dict = Dictionary::new();
    for key in ["Type", "Subtype", "BBox", "Matrix", "Group", "Resources", "Metadata"] {
        if let Ok(value) = dict_snapshot.get(key.as_bytes()) {
            dict.set(key, value.clone());
        }
    }
    let kept = splice_out_spans(&data, &spans);
    let id = document.add_object(Stream::new(dict, kept));
    Ok(Some(Object::Reference(id)))
}

/// Resolves references one level for a value we are about to mutate.  A
/// reference is replaced by an inline dictionary carrying the same content;
/// the caller's dict owns the result from then on.
fn resolve_object_mut(value: &mut Object) -> Option<&mut Object> {
    match value {
        Object::Dictionary(_) | Object::Stream(_) => Some(value),
        _ => None,
    }
}

/// Stores an updated Resources value on the form dict snapshot, replacing an
/// indirect reference with an inline dictionary when needed.
fn form_set_resources(dict: &mut Dictionary, resources: Object) {
    match dict.get_mut(b"Resources") {
        Ok(Object::Dictionary(_)) | Ok(Object::Stream(_)) => {
            dict.set("Resources", resources);
        }
        _ => {
            dict.set("Resources", resources);
        }
    }
}

/// Inserts `new_page` into the page tree right after `after_page` and bumps
/// the `/Count` of every `/Pages` node on the ancestor chain.
fn insert_page_after(
    document: &mut Document,
    after_page: ObjectId,
    new_page: ObjectId,
) -> Result<(), WriteError> {
    // The immediate parent holds the Kids array; every ancestor up to the
    // root counts leaves.
    let parent_id = document
        .get_dictionary(after_page)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .get(b"Parent")
        .and_then(Object::as_reference)
        .ok()
        .ok_or_else(|| {
            WriteError::Edit("source page has no /Parent; page tree surgery refused".into())
        })?;

    // Insert into the parent's Kids after the source entry.
    let parent_dict = document
        .get_dictionary_mut(parent_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let kids = parent_dict
        .get_mut(b"Kids")
        .and_then(Object::as_array_mut)
        .map_err(|_| WriteError::Edit("page parent has no /Kids array".into()))?;
    let position = kids
        .iter()
        .position(|kid| *kid == Object::Reference(after_page))
        .ok_or_else(|| WriteError::Edit("source page not found in its parent /Kids".into()))?;
    kids.insert(position + 1, Object::Reference(new_page));

    // Walk up the ancestor chain bumping /Count (the source page's chain is
    // the clone's chain).
    let mut ancestor = Some(parent_id);
    let mut guard = 0;
    while let Some(node_id) = ancestor {
        guard += 1;
        if guard > 64 {
            return Err(WriteError::Edit("page tree ancestor chain too deep".into()));
        }
        let dict = document
            .get_dictionary(node_id)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
        let parent = dict.get(b"Parent").and_then(Object::as_reference).ok();
        let is_pages = dict.get_type().is_ok_and(|kind| kind == b"Pages");
        if is_pages {
            let dict = document
                .get_dictionary_mut(node_id)
                .map_err(|error| WriteError::Edit(error.to_string()))?;
            let count = dict.get(b"Count").and_then(Object::as_i64).unwrap_or(0);
            dict.set("Count", count + 1);
        }
        ancestor = parent;
    }
    Ok(())
}

/// Appends a raw content-stream object to a page's `/Contents` (a
/// translation pass appends its text stream after the spliced graphics).
pub fn append_content_stream(
    document: &mut Document,
    page_id: ObjectId,
    content: &[u8],
) -> Result<ObjectId, WriteError> {
    let stream_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let existing = page.get(b"Contents").ok().cloned();
    let contents = match existing {
        Some(Object::Array(mut array)) => {
            array.push(Object::Reference(stream_id));
            Object::Array(array)
        }
        Some(single) => Object::Array(vec![single, Object::Reference(stream_id)]),
        None => Object::Reference(stream_id),
    };
    page.set("Contents", contents);
    Ok(stream_id)
}

/// Builds serialized content-stream bytes from operations.
pub fn encode_operations(operations: Vec<Operation>) -> Result<Vec<u8>, WriteError> {
    let content = Content { operations };
    content
        .encode()
        .map_err(|error| WriteError::Edit(format!("content encode: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_object(data: &[u8], extra: &[(&str, Object)]) -> Object {
        let mut dict = Dictionary::new();
        for (key, value) in extra {
            dict.set(*key, value.clone());
        }
        Object::Stream(Stream::new(dict, data.to_vec()))
    }

    fn page_with_text(content_bytes: &[u8]) -> (Document, ObjectId) {
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let form_id = document.add_object(stream_object(
            b"q 1 0 0 1 0 0 cm BT (form text) Tj ET Q",
            &[
                ("Subtype", Object::Name("Form".into())),
                (
                    "BBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(100),
                        Object::Integer(100),
                    ]),
                ),
            ],
        ));
        let resources = Object::Dictionary(dictionary! {
            "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }),
            "XObject" => Object::Dictionary(dictionary! { "Fr1" => Object::Reference(form_id) }),
        });
        let content_id = document.add_object(stream_object(content_bytes, &[]));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
            "Resources" => resources,
            "Contents" => Object::Reference(content_id),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
        }));
        document.trailer.set("Root", catalog_id);
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            page.set("Parent", Object::Reference(kids_id));
        }
        (document, page_id)
    }

    fn page_text(document: &Document, page_id: ObjectId) -> String {
        let mut out = String::new();
        for id in document.get_page_contents(page_id) {
            let Ok(object) = document.get_object(id) else {
                continue;
            };
            let Ok(stream) = object.as_stream() else {
                continue;
            };
            let Ok(bytes) = stream.get_plain_content() else {
                continue;
            };
            out.push_str(&String::from_utf8_lossy(&bytes));
            out.push('\n');
        }
        out
    }

    fn root_page_count(document: &Document) -> i64 {
        let pages = document
            .catalog()
            .and_then(|catalog| catalog.get_deref(b"Pages", document))
            .expect("root pages");
        pages
            .as_dict()
            .and_then(|dict| dict.get(b"Count"))
            .and_then(Object::as_i64)
            .expect("count")
    }

    #[test]
    fn clone_removes_page_and_form_text_and_keeps_the_original() {
        let (mut document, page_id) = page_with_text(b"BT (hello world) Tj ET 0 0 1 rg");
        let original_bytes = page_text(&document, page_id);
        assert!(original_bytes.contains("BT (hello world) Tj ET"));

        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        let stats = cloned.stats;
        assert_eq!(stats.removed_text_objects, 2); // page + form
        assert_eq!(stats.kept_inline_text_objects, 0);
        assert_eq!(stats.cloned_forms, 1);
        assert_eq!(stats.shared_streams, 0);

        // The original page is byte-identical.
        assert_eq!(page_text(&document, page_id), original_bytes);

        // The clone has no text-showing operator left.
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
        assert!(clone_text.contains("0 0 1 rg"));

        // The clone sits right after the source in the page tree.
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages, vec![page_id, cloned.page_id]);

        // The clone is a real page with the same media box.
        let dict = document.get_dictionary(cloned.page_id).expect("page dict");
        assert!(dict.get(b"MediaBox").is_ok());
        assert!(dict.get(b"Annots").is_err());
    }

    #[test]
    fn clone_shares_text_free_streams_and_copies_attributes() {
        let (mut document, page_id) = page_with_text(b"0 0 1 rg 10 20 m 30 40 l S");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.shared_streams, 1);
        assert_eq!(cloned.stats.removed_text_objects, 1); // the form
        assert_eq!(cloned.stats.cloned_forms, 1);
        // The stream object is the same reference.
        let ids = document.get_page_contents(cloned.page_id);
        let source_ids = document.get_page_contents(page_id);
        assert_eq!(ids, source_ids);
    }

    #[test]
    fn clone_counts_inline_image_text_objects_as_kept() {
        let content = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.kept_inline_text_objects, 1);
        assert_eq!(cloned.stats.removed_text_objects, 1); // the form
        // The page stream is shared (nothing removable outside the image).
        assert_eq!(cloned.stats.shared_streams, 1);
    }

    #[test]
    fn appended_stream_extends_contents_and_tree_count_tracks_clones() {
        let (mut document, page_id) = page_with_text(b"BT (a) Tj ET");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        let ops = vec![Operation::new(
            "Tj",
            vec![Object::string_literal("hi")],
        )];
        let bytes = encode_operations(ops).expect("encode");
        let stream_id =
            append_content_stream(&mut document, cloned.page_id, &bytes).expect("append");
        let ids = document.get_page_contents(cloned.page_id);
        assert_eq!(*ids.last().expect("contents"), stream_id);

        // A second page + clone keeps the tree order and the root count.
        let kids_id = document
            .get_dictionary(cloned.page_id)
            .and_then(|dict| dict.get(b"Parent"))
            .and_then(Object::as_reference)
            .expect("parent");
        let second = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(kids_id),
        }));
        insert_page_after(&mut document, cloned.page_id, second).expect("insert");
        let cloned2 = clone_page_without_text(&mut document, second).expect("clone2");
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages, vec![page_id, cloned.page_id, second, cloned2.page_id]);
        assert_eq!(root_page_count(&document), 4);
    }

    #[test]
    fn nested_forms_are_stripped_through_their_parent() {
        let (mut document, page_id) = page_with_text(b"BT (outer) Tj ET");
        // Swap the page-level form for one that references another form.
        let inner = document.add_object(stream_object(
            b"BT (inner text) Tj ET",
            &[("Subtype", Object::Name("Form".into()))],
        ));
        let outer = document.add_object(stream_object(
            b"q BT (outer text) Tj ET Q",
            &[
                ("Subtype", Object::Name("Form".into())),
                ("Resources", Object::Dictionary(dictionary! {
                    "XObject" => Object::Dictionary(dictionary! { "In" => Object::Reference(inner) }),
                })),
            ],
        ));
        let page_dict = document
            .get_dictionary_mut(page_id)
            .expect("page dict");
        let resources = page_dict
            .get_mut(b"Resources")
            .and_then(Object::as_dict_mut)
            .expect("resources dict");
        let xobjects = resources
            .get_mut(b"XObject")
            .and_then(Object::as_dict_mut)
            .expect("xobject dict");
        xobjects.set("Fr1", Object::Reference(outer));

        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert!(cloned.stats.cloned_forms >= 2);
        // Both the outer and the nested form lost their text.
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
    }
}

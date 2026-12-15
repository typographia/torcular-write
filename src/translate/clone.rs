//! Page cloning and text stripping: resource sharing, span splicing, form cloning.

use super::*;

pub(crate) fn stream_dict(dict: &Dictionary) -> Dictionary {
    let mut out = Dictionary::new();
    for key in ["Type", "Subtype", "BBox", "Matrix", "Group", "Resources", "Metadata"] {
        if let Ok(value) = dict.get(key.as_bytes()) {
            out.set(key, value.clone());
        }
    }
    out
}

/// What one page clone did, for the QA report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClonePageStats {
    /// Text markings spliced out of the clone's streams: whole `BT … ET`
    /// objects, stray show operators outside any object, show operators
    /// inside objects that carry an inline image, page and cloned forms
    /// together.
    pub removed_text_objects: usize,
    /// Text bytes removed (before any replacement text is appended).
    pub removed_bytes: usize,
    /// Text objects kept because they carry an inline image.
    pub kept_inline_text_objects: usize,
    /// Form XObjects rewritten as new objects to strip their text.
    pub cloned_forms: usize,
    /// Text objects kept because they select a clipping render mode
    /// (`Tr` 4-7).  Such text never paints; it only contributes to the clip
    /// path, so removing it would reshape whatever artwork the clip reveals.
    /// Only the in-place strip keeps these; the clone path keeps its old
    /// behaviour.
    pub kept_clip_text_objects: usize,
    /// Content streams shared with the original page (no text in them).
    pub shared_streams: usize,
    /// Streams whose bytes could not be decoded for scanning; they are
    /// shared unchanged and the verification pass must catch any text left.
    pub unscanned_streams: usize,
    /// Show operators deleted by a rectangle-scoped strip (0 for the
    /// whole-page strip and the clone path).
    pub selected_show_ops: usize,
    /// Show operators kept because their box missed every selection
    /// rectangle.
    pub kept_show_ops: usize,
    /// Show operators kept because their geometry was unknown (unresolved
    /// font, vertical writing mode, unaddressable stream).
    pub unresolved_show_ops: usize,
    /// Forms left text-bearing because the selection could not address them.
    pub kept_forms: usize,
    /// Forms reached from more than one matrix with differing selections;
    /// the union of their selections is removed.
    pub shared_forms: usize,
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
    page_dict.set("Type", Object::Name(b"Page".to_vec().into()));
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
    let mut visited: std::collections::HashMap<ObjectId, Option<ObjectId>> = Default::default();
    let resources_id = clone_resources(document, &resources_value, &mut stats, &mut visited, None)?;
    page_dict.set("Resources", Object::Reference(resources_id));

    // Content streams: shared when text-free, spliced when they carry text.
    let contents = spliced_contents(
        document,
        source_page,
        &mut stats,
        false,
        None,
        &Default::default(),
    )?;
    page_dict.set("Contents", contents);

    let page_id = document.add_object(Object::Dictionary(page_dict));
    insert_page_after(document, source_page, page_id)?;
    Ok(ClonedPage { page_id, stats })
}

/// Byte ranges of the emptied BDC/EMC pairs whose MCID the overlay re-emits.
///
/// ISO 32000-1 §14.8.4.4 requires an MCID to identify one content sequence
/// in the page's concatenated streams.  Keeping the source pair next to the
/// overlay's new pair would duplicate it, so the source pair is spliced out.
/// A pair is only unmarked when every show operator it held is also being
/// removed and no still-tagged sequence nested inside it would be orphaned;
/// anything ambiguous stays untouched rather than breaking its tag.
pub(crate) fn unmarked_mc_ranges(
    data: &[u8],
    spans: &TextSpans,
    unmark_mcids: &std::collections::BTreeSet<u32>,
    removed: &[std::ops::Range<usize>],
) -> Vec<std::ops::Range<usize>> {
    if unmark_mcids.is_empty() {
        return Vec::new();
    }
    let marked = scan_marked_content_spans(data);
    let shows: Vec<&std::ops::Range<usize>> = spans
        .op_spans
        .iter()
        .chain(spans.stray_show_ops.iter())
        .chain(spans.inline_object_show_ops.iter())
        .filter(|range| span_is_show_operator(&data[range.start..range.end]))
        .collect();
    let covered = |outer: &std::ops::Range<usize>, inner: &std::ops::Range<usize>| {
        outer.start <= inner.start && inner.end <= outer.end
    };
    marked
        .iter()
        .filter(|mark| unmark_mcids.contains(&mark.mcid))
        .filter(|mark| {
            let sequence = mark.begin.start..mark.end.end;
            shows.iter().all(|show| {
                !covered(&sequence, show) || removed.iter().any(|range| covered(range, show))
            })
        })
        .filter(|mark| {
            let sequence = mark.begin.start..mark.end.end;
            !marked.iter().any(|inner| {
                inner.mcid != mark.mcid
                    && !unmark_mcids.contains(&inner.mcid)
                    && covered(&sequence, &(inner.begin.start..inner.end.end))
            })
        })
        .flat_map(|mark| [mark.begin.clone(), mark.end.clone()])
        .collect()
}

/// Builds the /Contents value for a text-free version of page_id.
///
/// The whole run is wrapped in one q … Q pair of tiny streams (ISO
/// 32000-2 §7.8.2 treats the streams as one concatenation, so an unbalanced
/// q or a clip left active at the end of the source content would
/// otherwise leak into the appended translation stream and clip it away).
/// Text-free streams are shared by reference; text-bearing streams are
/// replaced by spliced copies.
pub(crate) fn spliced_contents(
    document: &mut Document,
    page_id: ObjectId,
    stats: &mut ClonePageStats,
    keep_clip_text: bool,
    selection: Option<&ShowSelection>,
    unmark_mcids: &std::collections::BTreeSet<u32>,
) -> Result<Object, WriteError> {
    let content_ids = document.get_page_contents(page_id);
    let q_id = document.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec()));
    let q_close_id = document.add_object(Stream::new(Dictionary::new(), b"Q\n".to_vec()));
    let mut contents: Vec<Object> = vec![Object::Reference(q_id)];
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
        // Rectangle-scoped strip: the selection already names the show
        // operators to delete (page geometry, clip objects and unresolved
        // fonts handled by the walker), so the stream keeps every other
        // byte, including the text state of partially selected objects.
        if let Some(selection) = selection {
            let selected: Vec<std::ops::Range<usize>> = selection.stream(content_id).to_vec();
            if selected.is_empty() {
                stats.shared_streams += 1;
                contents.push(Object::Reference(content_id));
                continue;
            }
            stats.removed_text_objects += spans
                .objects
                .iter()
                .filter(|object| {
                    selected
                        .iter()
                        .any(|range| object.start <= range.start && range.end <= object.end)
                })
                .count();
            stats.removed_bytes += selected.iter().map(|range| range.len()).sum::<usize>();
            let mut ranges = selected.clone();
            ranges.extend(unmarked_mc_ranges(&data, &spans, unmark_mcids, &selected));
            let kept = splice_ranges(&data, 0, ranges);
            let new_id = document.add_object(Stream::new(stream_dict(&stream.dict), kept));
            contents.push(Object::Reference(new_id));
            continue;
        }
        // Text render mode 4-7 adds the glyph outlines to the clip path and
        // paints nothing.  Removing the show operators would empty that
        // clip, so the artwork the clip reveals (a shading painted through
        // the word's outline, a pattern fill inside letter shapes) would
        // leak out over the whole clip rectangle.  Strip keeps such objects
        // whole; the clone path keeps its historical behaviour.
        let clip_objects: Vec<(usize, usize)> = if keep_clip_text {
            spans
                .objects
                .iter()
                .filter(|range| object_has_clip_render_mode(&data[range.start..range.end]))
                .map(|range| (range.start, range.end))
                .collect()
        } else {
            Vec::new()
        };
        stats.kept_clip_text_objects += clip_objects.len();
        let inside_clip_object = |range: &std::ops::Range<usize>| {
            clip_objects
                .iter()
                .any(|(start, end)| range.start >= *start && range.end <= *end)
        };
        // Only the show operators paint or build a clip.  Font selection,
        // text matrices, spacing and render mode are pure text state: keep
        // them so a clip-mode object further down still knows its font and
        // keeps contributing the same glyph outlines to the clip path.
        let op_spans: Vec<std::ops::Range<usize>> = if keep_clip_text {
            spans
                .op_spans
                .iter()
                .filter(|range| !inside_clip_object(range))
                .filter(|range| span_is_show_operator(&data[range.start..range.end]))
                .cloned()
                .collect()
        } else {
            spans.op_spans.clone()
        };
        // Stray show operators count too: a page whose /Contents array
        // splits one text object across streams (§7.8.2 concatenation —
        // BT opens in one stream, the TJ bodies continue in the next)
        // leaves every later stream with bare TJ bodies.  Those streams
        // have no BT..ET of their own, but sharing them unmodified keeps
        // the whole paragraph's original text on the page (45 leaks on
        // one document in the corpus sweep).
        if op_spans.is_empty()
            && spans.inline_object_show_ops.is_empty()
            && spans.stray_show_ops.is_empty()
        {
            stats.shared_streams += 1;
            contents.push(Object::Reference(content_id));
            continue;
        }
        stats.removed_text_objects += spans.objects.len()
            - clip_objects.len()
            + spans.stray_show_ops.len()
            + spans.inline_object_show_ops.len();
        stats.removed_bytes += op_spans.iter().map(|range| range.len()).sum::<usize>()
            + spans.stray_show_ops.iter().map(|range| range.len()).sum::<usize>()
            + spans.inline_object_show_ops.iter().map(|range| range.len()).sum::<usize>();
        let mut ranges: Vec<std::ops::Range<usize>> = op_spans;
        ranges.extend(spans.stray_show_ops.iter().cloned());
        ranges.extend(spans.inline_object_show_ops.iter().cloned());
        ranges.extend(unmarked_mc_ranges(&data, &spans, unmark_mcids, &ranges));
        let kept = splice_ranges(&data, 0, ranges);
        let new_id = document.add_object(Stream::new(stream_dict(&stream.dict), kept));
        contents.push(Object::Reference(new_id));
    }
    contents.push(Object::Reference(q_close_id));
    Ok(Object::Array(contents))
}

/// Removes every text-showing operator from page_id **in place**.
///
/// Unlike clone_page_without_text this keeps the page object: its object id,
/// page-tree position, /Annots, /StructParents and every other attribute
/// survive untouched.  Only /Contents is replaced (with the same q/Q-wrapped,
/// text-free streams the clone path produces) and /Resources is rewritten
/// only when a text-bearing Form XObject beneath it had to be replaced.
/// Non-text operators, inline images and text-free streams are preserved
/// byte-for-byte; a stream that cannot be decoded is left shared and counted
/// in unscanned_streams.
///
/// Forms are rewritten as new objects, so another page that shares the same
/// form keeps its text.
pub fn strip_text_in_place(
    document: &mut Document,
    page_id: ObjectId,
) -> Result<ClonePageStats, WriteError> {
    strip_with_selection(document, page_id, None, &Default::default())
}

/// [`strip_text_in_place`] with the MCIDs whose emptied BDC/EMC pairs are
/// removed from the content stream because the overlay re-emits them.
pub fn strip_text_in_place_unmark(
    document: &mut Document,
    page_id: ObjectId,
    unmark_mcids: &std::collections::BTreeSet<u32>,
) -> Result<ClonePageStats, WriteError> {
    strip_with_selection(document, page_id, None, unmark_mcids)
}

/// Removes only the text-showing operators whose page-space box intersects
/// one of `selection`, keeping every other byte of the page.
///
/// This is the region-scoped variant of [`strip_text_in_place`]: rectangles
/// are the source line boxes of the lines a translation replaced (PDF points,
/// bottom-left origin).  A text object that holds both selected and
/// unselected lines is split at the show-operator level, so its text state
/// and the unselected lines stay.  Geometry is resolved from the page's own
/// fonts; a show operator whose box cannot be established (unknown font,
/// vertical writing mode, undecodable stream) is kept and counted in the
/// stats.  An empty `selection` leaves the page untouched.
pub fn strip_text_spans_in_place(
    document: &mut Document,
    page_id: ObjectId,
    selection: &[Rect],
    search: &FontSearch,
) -> Result<ClonePageStats, WriteError> {
    strip_text_spans_in_place_unmark(document, page_id, selection, search, &Default::default())
}

/// [`strip_text_spans_in_place`] with the MCIDs whose emptied BDC/EMC pairs
/// are removed because the overlay re-emits them.
pub fn strip_text_spans_in_place_unmark(
    document: &mut Document,
    page_id: ObjectId,
    selection: &[Rect],
    search: &FontSearch,
    unmark_mcids: &std::collections::BTreeSet<u32>,
) -> Result<ClonePageStats, WriteError> {
    if selection.is_empty() {
        return Ok(ClonePageStats::default());
    }
    let plan = crate::select::select_show_ops(document, page_id, selection, search);
    let mut stats = if plan.selected_ops == 0 {
        // Nothing intersected: leave the page object byte-for-byte alone.
        ClonePageStats::default()
    } else {
        strip_with_selection(document, page_id, Some(&plan), unmark_mcids)?
    };
    stats.selected_show_ops = plan.selected_ops;
    stats.kept_show_ops = plan.kept_ops;
    stats.unresolved_show_ops = plan.unresolved_ops;
    stats.kept_forms += plan.unscanned_forms;
    stats.shared_forms = plan.shared_forms;
    Ok(stats)
}

pub(crate) fn strip_with_selection(
    document: &mut Document,
    page_id: ObjectId,
    selection: Option<&ShowSelection>,
    unmark_mcids: &std::collections::BTreeSet<u32>,
) -> Result<ClonePageStats, WriteError> {
    let mut stats = ClonePageStats::default();
    let page_dict = document
        .get_dictionary(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .clone();
    if !page_dict.get_type().is_ok_and(|kind| kind == b"Page") {
        return Err(WriteError::Edit(format!("object {page_id:?} is not a page")));
    }

    // Rewrite text-bearing forms before touching /Contents; the page keeps
    // its own resource graph (and any leaf references) when nothing needed
    // cloning.
    let resources = effective_page_resources(document, &page_dict);
    let mut visited: std::collections::HashMap<ObjectId, Option<ObjectId>> = Default::default();
    let new_resources = match resources.as_ref() {
        Some(value) => {
            cloned_resources_if_needed(document, value, &mut stats, &mut visited, selection)?
        }
        None => None,
    };

    let contents = spliced_contents(document, page_id, &mut stats, true, selection, unmark_mcids)?;
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    page.set("Contents", contents);
    if let Some(resources_id) = new_resources {
        page.set("Resources", Object::Reference(resources_id));
    }
    Ok(stats)
}

/// The resource dictionary a page actually paints with: its own /Resources
/// when present, otherwise the nearest ancestor's (ISO 32000-1 §7.7.3.4).
pub(crate) fn effective_page_resources(document: &Document, page_dict: &Dictionary) -> Option<Object> {
    let mut current = Some(page_dict.clone());
    let mut guard = 0;
    while let Some(dict) = current {
        guard += 1;
        if guard > 64 {
            return None;
        }
        if let Ok(value) = dict.get(b"Resources") {
            return Some(value.clone());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|value| value.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok())
            .cloned();
    }
    None
}

/// A fresh Resources object with text-bearing forms replaced, or None when
/// every form beneath it is already text-free (the caller then keeps the
/// original reference, sharing it with every other page).
pub(crate) fn cloned_resources_if_needed(
    document: &mut Document,
    resources: &Object,
    stats: &mut ClonePageStats,
    visited: &mut std::collections::HashMap<ObjectId, Option<ObjectId>>,
    selection: Option<&ShowSelection>,
) -> Result<Option<ObjectId>, WriteError> {
    let Some(dict) = resolve_object(document, resources)
        .and_then(|resolved| resolved.as_dict().ok().cloned())
    else {
        return Ok(None);
    };
    let xobject_value = dict.get(b"XObject").ok();
    let Some(xobjects) = cloned_xobject_dict(document, xobject_value, 0, stats, visited, selection)? else {
        return Ok(None);
    };
    let mut new_dict = dict;
    new_dict.set("XObject", Object::Dictionary(xobjects));
    Ok(Some(document.add_object(Object::Dictionary(new_dict))))
}

/// Removes the scanned text-operator ranges (inside `BT … ET` objects) and
/// stray text-show operators from decoded stream bytes.  The enclosing
/// `BT … ET` objects and every non-text operator inside them stay: real
/// producers set fill colours and draw rule rectangles inside text objects
/// (a LaTeX table header sets the next row-band gray just before `ET`), and
/// pdfium executes those — deleting the whole object erased live graphics
/// from the clone.  Objects flagged with inline images are not in
/// `spans.op_spans`; their show operators are listed separately and stay
/// removed here.  Stray `Tj`/`TJ`/`'`/`"` outside any `BT … ET` are illegal
/// but real (pdfium renders them, several producers emit them) — leaving
/// them would break the "no original text on the clone" invariant.
pub(crate) fn splice_out_spans(data: &[u8], spans: &TextSpans) -> Vec<u8> {
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::with_capacity(
        spans.op_spans.len()
            + spans.stray_show_ops.len()
            + spans.inline_object_show_ops.len(),
    );
    ranges.extend(spans.op_spans.iter().cloned());
    ranges.extend(spans.stray_show_ops.iter().cloned());
    ranges.extend(spans.inline_object_show_ops.iter().cloned());
    let removed = spans.removed_bytes()
        + spans.stray_show_ops.iter().map(|range| range.len()).sum::<usize>()
        + spans.inline_object_show_ops.iter().map(|range| range.len()).sum::<usize>();
    splice_ranges(data, removed, ranges)
}

/// Removes the given byte ranges from a decoded stream.  Ranges may arrive
/// unordered; the scanner emits disjoint ones and anything overlapping an
/// already-removed range is skipped defensively.
pub(crate) fn splice_ranges(
    data: &[u8],
    removed_hint: usize,
    mut ranges: Vec<std::ops::Range<usize>>,
) -> Vec<u8> {
    ranges.sort_by_key(|range| range.start);
    let mut out = Vec::with_capacity(data.len().saturating_sub(removed_hint));
    let mut at = 0usize;
    for range in &ranges {
        let start = range.start.min(data.len());
        let end = range.end.min(data.len());
        if start < at {
            continue;
        }
        out.extend_from_slice(&data[at..start]);
        at = end;
    }
    out.extend_from_slice(&data[at..]);
    out
}

/// True when the scanned operator span (operands plus operator keyword) is a
/// text-showing operator.  Everything else in a text object is harmless text
/// state that the strip leaves in place.
pub(crate) fn span_is_show_operator(span: &[u8]) -> bool {
    let mut end = span.len();
    while end > 0 && is_pdf_space(span[end - 1]) {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && !is_pdf_space(span[start - 1]) && !is_pdf_delimiter(span[start - 1]) {
        start -= 1;
    }
    matches!(&span[start..end], b"Tj" | b"TJ" | b"'" | b"\"")
}

/// True when a `BT … ET` object selects a clipping text render mode
/// (`Tr` 4-7).  Such text paints nothing; it only contributes glyph outlines
/// to the clip path, which the artwork under it depends on.
pub(crate) fn object_has_clip_render_mode(bytes: &[u8]) -> bool {
    let mut last_number: Option<f64> = None;
    let mut i = 0usize;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        match b {
            b'%' => {
                while i < n && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                i += 1;
                let mut depth = 1usize;
                while i < n && depth > 0 {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                last_number = None;
            }
            b'<' => {
                if i + 1 < n && bytes[i + 1] == b'<' {
                    i += 2;
                } else {
                    while i < n && bytes[i] != b'>' {
                        i += 1;
                    }
                    i += 1;
                }
                last_number = None;
            }
            b'>' | b']' | b'}' | b')' => {
                i += 1;
                last_number = None;
            }
            b'[' | b'{' | b'/' => {
                if b == b'/' {
                    i += 1;
                    while i < n && !is_pdf_delimiter(bytes[i]) && !is_pdf_space(bytes[i]) {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
                last_number = None;
            }
            _ if is_pdf_space(b) => i += 1,
            _ => {
                let start = i;
                while i < n && !is_pdf_delimiter(bytes[i]) && !is_pdf_space(bytes[i]) {
                    i += 1;
                }
                let token = &bytes[start..i];
                if token == b"Tr" {
                    if last_number.is_some_and(|value| (4.0..=7.0).contains(&value)) {
                        return true;
                    }
                    last_number = None;
                } else if let Some(value) = std::str::from_utf8(token)
                    .ok()
                    .and_then(|text| text.parse::<f64>().ok())
                {
                    last_number = Some(value);
                } else {
                    last_number = None;
                }
            }
        }
    }
    false
}

pub(crate) fn is_pdf_space(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

pub(crate) fn is_pdf_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

/// Copies a Resources value into a fresh indirect object, rewriting the
/// XObject entries whose forms carry text.  Leaf references (fonts, shadings,
/// images, states) are shared with the source document unchanged.
pub(crate) fn clone_resources(
    document: &mut Document,
    resources: &Object,
    stats: &mut ClonePageStats,
    visited: &mut std::collections::HashMap<ObjectId, Option<ObjectId>>,
    selection: Option<&ShowSelection>,
) -> Result<ObjectId, WriteError> {
    let mut dict = resolve_object(document, resources)
        .and_then(|resolved| resolved.as_dict().ok().cloned())
        .unwrap_or_default();
    let xobject_value = dict.get(b"XObject").ok();
    if let Some(xobjects) = cloned_xobject_dict(document, xobject_value, 0, stats, visited, selection)? {
        dict.set("XObject", Object::Dictionary(xobjects));
    }
    Ok(document.add_object(Object::Dictionary(dict)))
}

/// Applies the form-clone treatment to an `/XObject` dictionary value.
/// Returns a rewritten dictionary when any entry changed, `None` when the
/// input is absent or nothing needed cloning.
pub(crate) fn cloned_xobject_dict(
    document: &mut Document,
    value: Option<&Object>,
    depth: usize,
    stats: &mut ClonePageStats,
    visited: &mut std::collections::HashMap<ObjectId, Option<ObjectId>>,
    selection: Option<&ShowSelection>,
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
            let key = match entry {
                Object::Reference(id) => Some(*id),
                _ => None,
            };
            if let Some(cloned) =
                clone_form(document, &resolved, depth + 1, stats, visited, key, selection)?
            {
                out.set(name.clone(), cloned);
                changed = true;
            }
        }
    }
    Ok(changed.then_some(out))
}

pub(crate) fn resolve_object<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Object> {
    match value {
        Object::Reference(id) => document.get_object(*id).ok(),
        _ => Some(value),
    }
}

pub(crate) fn is_form_xobject(object: &Object) -> bool {
    object
        .as_stream()
        .ok()
        .and_then(|stream| stream.dict.get(b"Subtype").ok())
        .and_then(|value| value.as_name().ok())
        .is_some_and(|name| name == b"Form")
}

/// A font declared by a form XObject on the page.  Figure labels routinely
/// carry their own fonts in the form's `/Resources`, which the page's own
/// resource dictionary never lists.
pub(crate) struct FormFontRef {
    pub(crate) base_name: String,
    pub(crate) font_id: ObjectId,
}

/// Fonts reachable through the page's form XObjects, recursively.  A form
/// without `/Resources` inherits the caller's, which the walk has already
/// visited, so only forms that declare resources are followed.
pub(crate) fn form_font_refs(document: &Document, page_id: ObjectId) -> Vec<FormFontRef> {
    let mut out: Vec<FormFontRef> = Vec::new();
    let mut seen_forms: std::collections::BTreeSet<ObjectId> = Default::default();
    let mut stack: Vec<Dictionary> = Vec::new();
    // Effective page resources: the page's own, else inherited from the
    // nearest ancestor (ISO 32000-1 7.7.3.4).
    let mut ancestor = document.get_dictionary(page_id).ok().cloned();
    while let Some(dict) = ancestor {
        if let Ok(value) = dict.get(b"Resources") {
            if let Some(resources) = resolve_object(document, value).and_then(|o| o.as_dict().ok()) {
                stack.push(resources.clone());
            }
            break;
        }
        ancestor = dict
            .get(b"Parent")
            .ok()
            .and_then(|value| value.as_reference().ok())
            .and_then(|id| document.get_dictionary(id).ok())
            .cloned();
    }
    while let Some(resources) = stack.pop() {
        if let Ok(value) = resources.get(b"Font") {
            if let Some(fonts) = resolve_object(document, value).and_then(|o| o.as_dict().ok()) {
                for (_name, entry) in fonts.iter() {
                    let Some(font_id) = entry.as_reference().ok() else {
                        continue;
                    };
                    if out.iter().any(|existing| existing.font_id == font_id) {
                        continue;
                    }
                    let Some(font_dict) = document.get_dictionary(font_id).ok() else {
                        continue;
                    };
                    let Some(base_name) = font_dict
                        .get(b"BaseFont")
                        .ok()
                        .and_then(|value| value.as_name().ok())
                        .map(|name| String::from_utf8_lossy(name).into_owned())
                    else {
                        continue;
                    };
                    out.push(FormFontRef { base_name, font_id });
                }
            }
        }
        if let Ok(value) = resources.get(b"XObject") {
            if let Some(xobjects) = resolve_object(document, value).and_then(|o| o.as_dict().ok()) {
                for (_name, entry) in xobjects.iter() {
                    let Some(id) = entry.as_reference().ok() else {
                        continue;
                    };
                    if !seen_forms.insert(id) {
                        continue;
                    }
                    let Ok(object) = document.get_object(id) else {
                        continue;
                    };
                    if !is_form_xobject(object) {
                        continue;
                    }
                    let Ok(stream) = object.as_stream() else {
                        continue;
                    };
                    if let Ok(value) = stream.dict.get(b"Resources") {
                        if let Some(nested) =
                            resolve_object(document, value).and_then(|o| o.as_dict().ok())
                        {
                            stack.push(nested.clone());
                        }
                    }
                }
            }
        }
    }
    out
}

/// Rewrites one Form XObject without its text.  Returns a fresh reference, or
/// `None` when the form has no text anywhere beneath it and can be shared
/// as-is.  Nested forms in the form's own Resources are treated the same way.
pub(crate) fn clone_form(
    document: &mut Document,
    form: &Object,
    depth: usize,
    stats: &mut ClonePageStats,
    visited: &mut std::collections::HashMap<ObjectId, Option<ObjectId>>,
    key: Option<ObjectId>,
    selection: Option<&ShowSelection>,
) -> Result<Option<Object>, WriteError> {
    // Shared forms resolve ONCE: a resource graph where several parents
    // reference the same form (a Gartner deck's nested XObject tree hung
    // the corpus sweep at 100% CPU inside cloned_xobject_dict) must not
    // re-scan the subtree per reference — that is exponential in the
    // sharing depth.  Memoize by the entry's object id: Some(new id) =
    // reference the text-stripped clone, None = the form has no text
    // anywhere beneath it and shares as-is.  (Depth-limit failures are
    // not memoized — their outcome is path-dependent.)
    if let Some(key) = key {
        // A populated entry short-circuits; the writes happen at the two
        // terminal sites below (no-text share / fresh clone).  Never
        // pre-insert: a placeholder None here would poison the very call
        // that is about to compute the real outcome.
        if let Some(Some(new_id)) = visited.get(&key) {
            return Ok(Some(Object::Reference(*new_id)));
        }
        if visited.contains_key(&key) {
            return Ok(None); // known text-free: share as-is
        }
    }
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
                cloned_xobject_dict(document, xobject_value, depth, stats, visited, selection)?
            {
                let mut new_resources = resources_dict.clone();
                new_resources.set("XObject", Object::Dictionary(xobjects));
                form_set_resources(&mut dict_snapshot, Object::Dictionary(new_resources));
                nested_changed = true;
            }
        }
    }

    let has_text = !(spans.op_spans.is_empty()
        && spans.inline_object_show_ops.is_empty()
        && spans.stray_show_ops.is_empty());
    let selected: Vec<std::ops::Range<usize>> = match (selection, key) {
        (Some(selection), Some(key)) => selection.form(key).to_vec(),
        (Some(_), None) => {
            // An inline form dictionary has no object id, so its text cannot
            // be addressed by a rectangle-scoped strip; keep it and report.
            if has_text {
                stats.kept_forms += 1;
            }
            Vec::new()
        }
        (None, _) => Vec::new(),
    };
    let strip_all = selection.is_none();
    let nothing_to_strip = if strip_all { !has_text } else { selected.is_empty() };
    if nothing_to_strip && !nested_changed {
        if let Some(key) = key {
            visited.insert(key, None);
        }
        return Ok(None);
    }
    if strip_all {
        stats.removed_text_objects += spans.objects.len()
            + spans.stray_show_ops.len()
            + spans.inline_object_show_ops.len();
        stats.removed_bytes += spans.removed_bytes()
            + spans.stray_show_ops.iter().map(|range| range.len()).sum::<usize>()
            + spans.inline_object_show_ops.iter().map(|range| range.len()).sum::<usize>();
    } else {
        stats.removed_text_objects += spans
            .objects
            .iter()
            .filter(|object| {
                selected
                    .iter()
                    .any(|range| object.start <= range.start && range.end <= object.end)
            })
            .count();
        stats.removed_bytes += selected.iter().map(|range| range.len()).sum::<usize>();
    }
    stats.kept_inline_text_objects += spans.objects_with_inline.len();
    stats.cloned_forms += 1;

    // Same stream-dict whitelist as page content streams: decoded bytes must
    // not travel with a filter claim.  dict_snapshot may carry the updated
    // Resources from above.
    let dict = stream_dict(&dict_snapshot);
    let kept = if strip_all {
        splice_out_spans(&data, &spans)
    } else {
        splice_ranges(&data, 0, selected)
    };
    let id = document.add_object(Stream::new(dict, kept));
    if let Some(key) = key {
        visited.insert(key, Some(id));
    }
    Ok(Some(Object::Reference(id)))
}

/// Resolves references one level for a value we are about to mutate.  A
/// reference is replaced by an inline dictionary carrying the same content;
/// the caller's dict owns the result from then on.
pub(crate) fn resolve_object_mut(value: &mut Object) -> Option<&mut Object> {
    match value {
        Object::Dictionary(_) | Object::Stream(_) => Some(value),
        _ => None,
    }
}

/// Stores an updated Resources value on the form dict snapshot, replacing an
/// indirect reference with an inline dictionary when needed.
pub(crate) fn form_set_resources(dict: &mut Dictionary, resources: Object) {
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
pub(crate) fn insert_page_after(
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

    // Stamp the new page's /Parent now that it is known (clones copy it
    // from their source; fresh padding pages do not have one yet).
    if let Ok(new_dict) = document.get_dictionary_mut(new_page) {
        new_dict.set("Parent", Object::Reference(parent_id));
    }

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
///
/// The implementation lives in [`crate::content_edit`] so redaction and
/// translation share one splice; this re-export keeps the historical path.
pub use crate::content_edit::append_content_stream;

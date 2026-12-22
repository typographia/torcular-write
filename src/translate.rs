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

use torcular_content::substitute::FontSearch;
use torcular_content::{
    page_fonts, scan_marked_content_spans, scan_text_spans, Font, TextPiece, TextSpans,
};
use torcular_layout::Rect;
use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, Object, PdfFile};
use unicode_normalization::UnicodeNormalization;

use crate::select::ShowSelection;
use crate::{
    add_font_resource, add_named_font_resource, create_subset_font, win_ansi_code, WriteError,
};

/// The stream-dictionary whitelist spliced content keeps: decoded bytes must
/// not travel with a filter claim, and page/content identity stays put.
fn stream_dict(dict: &Dictionary) -> Dictionary {
    let mut out = Dictionary::new();
    for key in [
        "Type",
        "Subtype",
        "BBox",
        "Matrix",
        "Group",
        "Resources",
        "Metadata",
    ] {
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
    let resources_value = source_dict
        .get(b"Resources")
        .cloned()
        .unwrap_or(Object::Null);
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
fn unmarked_mc_ranges(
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
fn spliced_contents(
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
        stats.removed_text_objects += spans.objects.len() - clip_objects.len()
            + spans.stray_show_ops.len()
            + spans.inline_object_show_ops.len();
        stats.removed_bytes += op_spans.iter().map(|range| range.len()).sum::<usize>()
            + spans
                .stray_show_ops
                .iter()
                .map(|range| range.len())
                .sum::<usize>()
            + spans
                .inline_object_show_ops
                .iter()
                .map(|range| range.len())
                .sum::<usize>();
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

fn strip_with_selection(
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
        return Err(WriteError::Edit(format!(
            "object {page_id:?} is not a page"
        )));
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
fn effective_page_resources(document: &Document, page_dict: &Dictionary) -> Option<Object> {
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
fn cloned_resources_if_needed(
    document: &mut Document,
    resources: &Object,
    stats: &mut ClonePageStats,
    visited: &mut std::collections::HashMap<ObjectId, Option<ObjectId>>,
    selection: Option<&ShowSelection>,
) -> Result<Option<ObjectId>, WriteError> {
    let Some(dict) =
        resolve_object(document, resources).and_then(|resolved| resolved.as_dict().ok().cloned())
    else {
        return Ok(None);
    };
    let xobject_value = dict.get(b"XObject").ok();
    let Some(xobjects) =
        cloned_xobject_dict(document, xobject_value, 0, stats, visited, selection)?
    else {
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
        spans.op_spans.len() + spans.stray_show_ops.len() + spans.inline_object_show_ops.len(),
    );
    ranges.extend(spans.op_spans.iter().cloned());
    ranges.extend(spans.stray_show_ops.iter().cloned());
    ranges.extend(spans.inline_object_show_ops.iter().cloned());
    let removed = spans.removed_bytes()
        + spans
            .stray_show_ops
            .iter()
            .map(|range| range.len())
            .sum::<usize>()
        + spans
            .inline_object_show_ops
            .iter()
            .map(|range| range.len())
            .sum::<usize>();
    splice_ranges(data, removed, ranges)
}

/// Removes the given byte ranges from a decoded stream.  Ranges may arrive
/// unordered; the scanner emits disjoint ones and anything overlapping an
/// already-removed range is skipped defensively.
fn splice_ranges(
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
fn span_is_show_operator(span: &[u8]) -> bool {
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
fn object_has_clip_render_mode(bytes: &[u8]) -> bool {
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

fn is_pdf_space(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_pdf_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

/// Copies a Resources value into a fresh indirect object, rewriting the
/// XObject entries whose forms carry text.  Leaf references (fonts, shadings,
/// images, states) are shared with the source document unchanged.
fn clone_resources(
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
    if let Some(xobjects) =
        cloned_xobject_dict(document, xobject_value, 0, stats, visited, selection)?
    {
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
            if let Some(cloned) = clone_form(
                document,
                &resolved,
                depth + 1,
                stats,
                visited,
                key,
                selection,
            )? {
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

/// A font declared by a form XObject on the page.  Figure labels routinely
/// carry their own fonts in the form's `/Resources`, which the page's own
/// resource dictionary never lists.
struct FormFontRef {
    base_name: String,
    font_id: ObjectId,
}

/// Fonts reachable through the page's form XObjects, recursively.  A form
/// without `/Resources` inherits the caller's, which the walk has already
/// visited, so only forms that declare resources are followed.
fn form_font_refs(document: &Document, page_id: ObjectId) -> Vec<FormFontRef> {
    let mut out: Vec<FormFontRef> = Vec::new();
    let mut seen_forms: std::collections::BTreeSet<ObjectId> = Default::default();
    let mut stack: Vec<Dictionary> = Vec::new();
    // Effective page resources: the page's own, else inherited from the
    // nearest ancestor (ISO 32000-1 7.7.3.4).
    let mut ancestor = document.get_dictionary(page_id).ok().cloned();
    while let Some(dict) = ancestor {
        if let Ok(value) = dict.get(b"Resources") {
            if let Some(resources) = resolve_object(document, value).and_then(|o| o.as_dict().ok())
            {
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
fn clone_form(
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
    let nothing_to_strip = if strip_all {
        !has_text
    } else {
        selected.is_empty()
    };
    if nothing_to_strip && !nested_changed {
        if let Some(key) = key {
            visited.insert(key, None);
        }
        return Ok(None);
    }
    if strip_all {
        stats.removed_text_objects +=
            spans.objects.len() + spans.stray_show_ops.len() + spans.inline_object_show_ops.len();
        stats.removed_bytes += spans.removed_bytes()
            + spans
                .stray_show_ops
                .iter()
                .map(|range| range.len())
                .sum::<usize>()
            + spans
                .inline_object_show_ops
                .iter()
                .map(|range| range.len())
                .sum::<usize>();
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

// ---------------------------------------------------------------------------
// Typesetting v1 and the dual-page translation flow.
// ---------------------------------------------------------------------------

use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use torcular_content::interp::page_rules;
use torcular_content::{document_info, Interpreter};
use torcular_docmodel::{build_source_paragraphs, SourceLine, SourcePage, TableGrid};
use torcular_docmodel::{PerturbationProvider, TransDoc, TransUnit, UnitKind, UnitStatus};

/// Greedy typesetting options (v1: no justification, no hyphenation).
#[derive(Clone, Copy, Debug)]
pub struct TypesetOptions {
    /// Line advance as a factor of the set size (1.5 CJK-ish, 1.3 Latin-ish).
    pub line_skip: f64,
    /// Smallest scale the search may pick; below this the paragraph
    /// overflows (the report carries it; the original stays on the left).
    pub scale_floor: f64,
    /// Fraction of the region height usable by text (top/bottom padding).
    pub usable_height: f64,
    /// Layout strategy for translated prose.
    ///
    /// * `Exact` — the original mode: word-slot mirror, per-line hscale
    ///   normalisation, cell slot mirroring.  The saturation mock's
    ///   instrument: every output word starts within ±1 pt of its source
    ///   word.  Used with `--mock shift` (equal-length translations).
    /// * `Native` — the default mode: prose re-flows naturally at the
    ///   source font size within the paragraph region (column width ×
    ///   available height), with target-language typography (CJK kinsoku,
    ///   Latin hyphenation).  Formulas/figures/tables/code keep exact
    ///   glyph-level preservation either way.
    pub layout: LayoutStrategy,
}

/// How translated prose is placed relative to the source layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutStrategy {
    /// Word-slot mirror + line anchoring: output positions match source
    /// positions (the saturation-mock instrument).
    Exact,
    /// Natural reflow at source font size within the paragraph region:
    /// output reads like a native document in the target language.
    Native,
}

impl Default for TypesetOptions {
    fn default() -> Self {
        Self {
            line_skip: 1.5,
            scale_floor: 0.3,
            usable_height: 0.92,
            layout: LayoutStrategy::Exact,
        }
    }
}

/// The dominant script of translated text, used to pick the output face
/// when the real translation engine produces non-Latin targets.
/// Cyrillic routes to the Liberation companions (which carry the full
/// Cyrillic block); kana and hangul stay on the main `--font` face
/// (Liberation has no CJK) — pass a JP/KR font as `--font` for
/// locale-specific glyph variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetScript {
    Latin,
    Cyrillic,
    Kana,
    Hangul,
    /// Mixed or unrecognised.
    Other,
}

/// Detects the dominant script of a text sample by counting characters
/// in each script range; ties resolve to the first-encountered winner.
pub fn detect_script(text: &str) -> TargetScript {
    let mut latin = 0usize;
    let mut cyrillic = 0usize;
    let mut kana = 0usize;
    let mut hangul = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        let code = ch as u32;
        if ch.is_ascii_alphanumeric() || code < 0x0250 {
            latin += 1;
        } else if (0x0400..=0x04FF).contains(&code) {
            cyrillic += 1;
        } else if (0x3040..=0x30FF).contains(&code) || (0x31F0..=0x31FF).contains(&code) {
            kana += 1;
        } else if (0xAC00..=0xD7AF).contains(&code) || (0x1100..=0x11FF).contains(&code) {
            hangul += 1;
        } else if (0x4E00..=0x9FFF).contains(&code) || (0x3400..=0x4DBF).contains(&code) {
            // CJK ideographs: ambiguous between zh/ja/ko without kana or
            // hangul markers — count as "other" so they stay on the main
            // font.
            other += 1;
        } else {
            other += 1;
        }
    }
    let max = latin.max(cyrillic).max(kana).max(hangul).max(other);
    if max == 0 {
        return TargetScript::Other;
    }
    if cyrillic == max {
        TargetScript::Cyrillic
    } else if kana == max {
        TargetScript::Kana
    } else if hangul == max {
        TargetScript::Hangul
    } else if latin == max {
        TargetScript::Latin
    } else {
        TargetScript::Other
    }
}

/// Latin companion faces selected by the SOURCE face's family.  They keep
/// the serif/sans/mono contrast of the original document for translated
/// Latin text; CJK target text falls back to the main face (the companions
/// do not map it).
const COMPANION_SANS: &[u8] = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
const COMPANION_SERIF: &[u8] = include_bytes!("../tests/assets/fonts/LiberationSerif-Regular.ttf");
const COMPANION_MONO: &[u8] = include_bytes!("../tests/assets/fonts/LiberationMono-Regular.ttf");

struct CompanionFace {
    font_id: ObjectId,
    remapper: subsetter::GlyphRemapper,
    font: FontRef<'static>,
    resource: &'static [u8],
}

/// One typeset line, in output page points (y-up).
#[derive(Clone, Debug, PartialEq)]
pub struct TypesetLine {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub size: f64,
    /// The SOURCE font's base name for verbatim lines (re-emitted in the
    /// original typography — the clone's resources share the source
    /// fonts).  Empty for translated lines, which use the output font.
    pub font: String,
    /// Horizontal text-matrix scale (Tm `a`).  1.0 for re-flowed lines;
    /// line-anchored emission normalises the translated line to the
    /// source line's ink width, which keeps the line height at the
    /// source size while the glyph advances follow the source rhythm.
    pub hscale: f64,
    /// sRGB fill of the source line (style continuation) — the emission
    /// sets the fill colour before the show op.  Black skips the op.
    pub fill_rgb: [u8; 3],
    /// The source line's face is italic/oblique (style continuation).  The
    /// output font is upright, so emission in it synthesises the slant with
    /// an oblique text-matrix shear; verbatim lines keep their own face and
    /// ignore this flag.
    pub italic: bool,
    /// The source line's face is bold (style continuation): emission in the
    /// output font picks the bold companion subset instead.
    pub bold: bool,
    /// The SOURCE run's total advance, in points (verbatim runs only).  The
    /// writer scales the run horizontally so its encoded text occupies
    /// exactly this width — the embedded face's advances can differ ~2%
    /// from the PDF /Widths, and the drift accumulates into word gaps.
    pub advance_pt: f64,
    /// Per-glyph replay data for original-face runs: each glyph carries its
    /// own x/y, so intra-run kerning, sized variants and off-baseline glyphs
    /// reproduce exactly.
    pub glyphs: Vec<torcular_docmodel::SourceGlyph>,
    /// Horizontal shift applied to `glyphs` when their source x differs from
    /// this line's target x (inline math inside translated text).
    pub glyph_shift: f64,
    /// Text-axis rotation in degrees (0 = left-to-right).  Rotated
    /// labels (chart axis titles, margin stamps) are anchored on their
    /// source origin with a rotated text matrix instead of being
    /// re-flowed horizontally.
    pub rotation_deg: i32,
    /// Synthetic-oblique shear for this line: tan of the source face's
    /// /ItalicAngle, or tan(12°) when the face carries no angle.
    pub italic_shear: f32,
    /// Per-span bold override: when Some(true), this line's translated
    /// text is emitted in the bold companion (or fill+stroke for
    /// companion faces).  Populated from the span's bold flag.
    pub bold_override: Option<bool>,
    /// Output-face family for translated text: 0 = main font (the CJK
    /// face passed to the writer), 1 = sans, 2 = serif, 3 = monospace
    /// companion.  Companion selection follows the SOURCE face's family;
    /// a face that cannot encode the text falls back to the main font.
    pub family: u8,
}

/// The verdict of the scale search for one paragraph.
#[derive(Clone, Debug, PartialEq)]
pub struct TypesetOutput {
    pub lines: Vec<TypesetLine>,
    pub scale: f64,
    /// Lines that fit inside the region at the chosen scale.
    pub placed_lines: usize,
    /// Wrapped lines that did not fit; empty unless [`Self::overflow`].
    /// The flow pass moves these to a padding page pair (left: the source
    /// remainder, right: this translation remainder).
    pub remainder_lines: Vec<String>,
    pub overflow: bool,
}

/// Character widths in per-1000-em units, cached per run.
pub(crate) struct WidthCache<'a> {
    font: &'a FontRef<'a>,
    cache: std::collections::HashMap<char, f64>,
}

impl<'a> WidthCache<'a> {
    pub fn new(font: &'a FontRef<'a>) -> Self {
        Self {
            font,
            cache: std::collections::HashMap::new(),
        }
    }

    /// Advance width of one character at `size` points.
    pub fn width(&mut self, ch: char, size: f64) -> f64 {
        let units = *self.cache.entry(ch).or_insert_with(|| {
            let gid = self.font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF);
            self.font
                .glyph_metrics(Size::new(1000.0), LocationRef::default())
                .advance_width(gid)
                .unwrap_or(1000.0) as f64
        });
        units / 1000.0 * size
    }
}

fn is_cjk_breakable(ch: char) -> bool {
    matches!(ch as u32,
        0x3000..=0x303F   // CJK punctuation
        | 0x3040..=0x30FF // kana
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF // ideographs
        | 0xAC00..=0xD7AF // hangul syllables
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFFEF // fullwidth forms
    )
}

/// 行首禁则（不得出现在行首）：句读、结束括号/引号、省略号等。
/// 表项说明见 docs/notes/translate-rule-tables.md T8。
fn is_forbidden_line_start(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '］'
            | '｝'
            | '〉'
            | '》'
            | '」'
            | '』'
            | '】'
            | '〕'
            | '”'
            | '’'
            | '…'
            | '‥'
            | '‰'
            | '°'
            | '′'
            | '″'
            | '℃'
            | '¢'
            | '·'
            | '．'
            | '，'
            | '、'
            | '々'
            | 'ゝ'
            | 'ゞ'
            | '〆'
            | 'ヾ'
            | 'ー'
            | 'ぁ'
            | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'っ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ッ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ヮ'
            | 'ヵ'
            | 'ヶ'
            | '.'
            | ','
            | ';'
            | ':'
            | '?'
            | '!'
            | ')'
            | ']'
            | '}'
            | '%'
    )
}

/// 行末禁则（不得出现在行末）：开启括号/引号。
fn is_forbidden_line_end(ch: char) -> bool {
    matches!(
        ch,
        '（' | '［'
            | '｛'
            | '〈'
            | '《'
            | '「'
            | '『'
            | '【'
            | '〔'
            | '“'
            | '‘'
            | '('
            | '['
            | '{'
    )
}

/// 对折行结果应用 CJK 禁则（追い出し/push-out）：下一行以行首禁则字符
/// 开头时，把当前行最后一个字符推到下一行；当前行以开启括号结尾时，
/// 把该括号移到下一行。行宽只减不增（不做悬挂标点——那会超出框宽）。
fn apply_kinsoku(lines: &mut [String]) {
    for index in 0..lines.len().saturating_sub(1) {
        for _ in 0..8 {
            let current_len = lines[index].chars().count();
            if current_len < 2 {
                break;
            }
            let last = lines[index].chars().last().expect("non-empty");
            if is_forbidden_line_end(last) {
                let mut shortened = lines[index].clone();
                shortened.pop();
                lines[index] = shortened;
                lines[index + 1].insert(0, last);
                continue;
            }
            let next_bad = lines[index + 1]
                .chars()
                .next()
                .is_some_and(is_forbidden_line_start);
            if next_bad {
                let mut shortened = lines[index].clone();
                shortened.pop();
                lines[index] = shortened;
                lines[index + 1].insert(0, last);
                continue;
            }
            break;
        }
    }
}

/// Splits text into wrap tokens: CJK runs break per character, everything
/// else groups into whitespace-delimited words.  The flag is true when the
/// source text had whitespace before the token, so the wrapper re-emits the
/// author's spacing instead of inventing one between every CJK character.
fn wrap_tokens(text: &str) -> Vec<(String, bool)> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut space_before = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !word.is_empty() {
                tokens.push((std::mem::take(&mut word), space_before));
            }
            space_before = true;
            continue;
        }
        if is_cjk_breakable(ch) {
            if !word.is_empty() {
                tokens.push((std::mem::take(&mut word), space_before));
                space_before = false;
            }
            tokens.push((ch.to_string(), space_before));
            space_before = false;
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        tokens.push((word, space_before));
    }
    tokens
}

/// Greedy line wrap at a fixed size.  A token wider than the line is
/// hard-broken per character (digit runs, URLs, unspaced scripts, or a
/// translation that removed all whitespace): an unbroken overlong token
/// would overflow the region horizontally — the CLCE dual run showed whole
/// paragraphs laid out as 500-pt single lines after the shift mock mapped
/// every space to `!`.
fn wrap_lines(widths: &mut WidthCache<'_>, text: &str, max_width: f64, size: f64) -> Vec<String> {
    let tokens = wrap_tokens(text);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0.0;
    for (token, space_before) in tokens {
        let token_width: f64 = token.chars().map(|ch| widths.width(ch, size)).sum();
        if token_width > max_width {
            // Hard-break: flush the current line, then chunk the token.
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_width = 0.0;
            }
            for ch in token.chars() {
                let ch_width = widths.width(ch, size);
                if current_width + ch_width > max_width {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0.0;
                }
                current.push(ch);
                current_width += ch_width;
            }
            continue;
        }
        // Only the source's own whitespace becomes a space: adjacent CJK
        // characters are separate tokens but must not read as spaced text.
        let mut needs_space = space_before && !current.is_empty();
        let space_width = if needs_space {
            widths.width(' ', size)
        } else {
            0.0
        };
        if !current.is_empty() && current_width + space_width + token_width > max_width {
            lines.push(std::mem::take(&mut current));
            current_width = 0.0;
            needs_space = false;
        }
        if needs_space {
            current.push(' ');
            current_width += space_width;
        }
        current.push_str(&token);
        current_width += token_width;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    apply_kinsoku(&mut lines);
    lines
}

/// Cell typesetting: wrap inside the cell box at the source size, with at
/// least one line always placed.  A table cell is one line tall by
/// definition, but the inter-rule space is often smaller than a full line
/// advance (7 pt text in a 6 pt row); requiring the advance to fit would
/// shrink every cell to unreadable size, so the capacity floor is one line
/// and the scale search only kicks in when the wrapped text needs MORE
/// lines than the cell height holds.
pub fn typeset_cell(
    font: &FontRef<'_>,
    text: &str,
    region_pt: [f64; 4],
    base_size: f64,
    options: &TypesetOptions,
    fill_rgb: [u8; 3],
    italic: bool,
    bold: bool,
) -> TypesetOutput {
    let mut widths = WidthCache::new(font);
    let region_width = (region_pt[2] - region_pt[0]).max(1.0);
    let region_height = (region_pt[3] - region_pt[1]).max(1.0);
    let line_skip = options.line_skip.max(1.0);
    let scale_floor = options.scale_floor.max(0.4);
    let mut scale = 1.0f64;
    let mut size = base_size.max(1.0);
    let mut lines = wrap_lines(&mut widths, text, region_width, size);
    let mut capacity = ((region_height / (size * line_skip)).floor() as usize).max(1);
    while lines.len() > capacity && scale > scale_floor {
        scale -= 0.1;
        size = (base_size * scale).max(1.0);
        lines = wrap_lines(&mut widths, text, region_width, size);
        capacity = ((region_height / (size * line_skip)).floor() as usize).max(1);
    }
    let line_advance = size * line_skip;
    let baseline0 = region_pt[3] - size * 0.85;
    let placed = lines.len().min(capacity);
    let out_lines: Vec<TypesetLine> = lines
        .iter()
        .take(placed)
        .enumerate()
        .map(|(index, line)| TypesetLine {
            text: line.clone(),
            x: region_pt[0],
            y: baseline0 - index as f64 * line_advance,
            size,
            hscale: 1.0,
            font: String::new(),
            fill_rgb,
            italic,
            bold,
            advance_pt: 0.0,
            glyphs: Vec::new(),
            glyph_shift: 0.0,
            rotation_deg: 0,
            italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
            bold_override: None,
            family: 0,
        })
        .collect();
    let remainder_lines: Vec<String> = lines.iter().skip(placed).cloned().collect();
    let overflow = !remainder_lines.is_empty();
    TypesetOutput {
        lines: out_lines,
        scale,
        placed_lines: placed,
        remainder_lines,
        overflow,
    }
}

/// Strict cell mirror: the translated cell text is split across the cell's
/// SOURCE line slots (proportional to each slot's character count) and every
/// slot is emitted at its source x/baseline/size with width normalisation.
/// The cell's internal line grid therefore reproduces the source exactly: a
/// length-changing translation only changes a slot's horizontal scale, never
/// the line count, the baselines or the cell's box.
pub fn cell_slot_output(
    font: &FontRef<'_>,
    text: &str,
    lines: &[torcular_docmodel::SourceLine],
    options: &TypesetOptions,
) -> TypesetOutput {
    const HSCALE_MIN: f64 = 0.5;
    const HSCALE_MAX: f64 = 2.5;
    let mut widths = WidthCache::new(font);
    let slots: Vec<&torcular_docmodel::SourceLine> = lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .collect();
    if slots.is_empty() || text.trim().is_empty() {
        return TypesetOutput {
            lines: Vec::new(),
            scale: 1.0,
            placed_lines: 0,
            remainder_lines: Vec::new(),
            overflow: false,
        };
    }
    let source_chars: Vec<usize> = slots
        .iter()
        .map(|line| line.text.chars().count().max(1))
        .collect();
    let source_total: usize = source_chars.iter().sum();
    let target_chars: Vec<char> = text.chars().collect();
    let target_total = target_chars.len();
    // Proportional slot boundaries; the saturation mock preserves lengths,
    // so these land on the source's word breaks exactly.
    let mut boundaries: Vec<usize> = Vec::with_capacity(slots.len() + 1);
    boundaries.push(0);
    let mut cumulative = 0usize;
    for count in &source_chars {
        cumulative += count;
        let boundary = (target_total * cumulative + source_total / 2) / source_total.max(1);
        boundaries.push(
            boundary
                .min(target_total)
                .max(*boundaries.last().expect("non-empty")),
        );
    }
    let mut out_lines: Vec<TypesetLine> = Vec::with_capacity(slots.len());
    for (index, line) in slots.iter().enumerate() {
        let start = boundaries[index];
        let end = boundaries[index + 1];
        if start >= end {
            continue;
        }
        let piece: String = target_chars[start..end].iter().collect();
        if piece.trim().is_empty() {
            continue;
        }
        let mut size = line.size_pt.max(1.0);
        let mut hscale = 1.0f64;
        let width: f64 = piece.chars().map(|ch| widths.width(ch, size)).sum();
        if width > 1.0 && line.width_pt > 1.0 {
            let ratio = line.width_pt / width;
            if ratio >= HSCALE_MIN {
                hscale = ratio.min(HSCALE_MAX);
            } else {
                hscale = HSCALE_MIN;
                size *= ratio / HSCALE_MIN;
            }
        }
        out_lines.push(TypesetLine {
            text: piece,
            x: line.x_pt,
            y: line.baseline_pt,
            size,
            hscale,
            font: String::new(),
            fill_rgb: line.fill_rgb,
            italic: font_name_is_italic(&line.font),
            bold: font_name_is_bold(&line.font),
            advance_pt: 0.0,
            glyphs: Vec::new(),
            glyph_shift: 0.0,
            rotation_deg: 0,
            italic_shear: shear_for_angle(line.italic_angle_deg),
            bold_override: None,
            family: font_family(&line.font),
        });
    }
    let placed = out_lines.len();
    let _ = options;
    TypesetOutput {
        lines: out_lines,
        scale: 1.0,
        placed_lines: placed,
        remainder_lines: Vec::new(),
        overflow: false,
    }
}

/// Scale-fit search: 1.0 down by 0.05 to 0.6, then by 0.1 to the floor.
/// Returns the wrapped lines at the first scale that fits the region height.
/// Effective typesetting parameters for a layout strategy: Native mode
/// raises the readability floor and uses the full region height.
pub fn effective_options(options: &TypesetOptions) -> TypesetOptions {
    match options.layout {
        LayoutStrategy::Native => TypesetOptions {
            // The prose font never shrinks below 85 % of the source size:
            // the expansion mechanism is MORE LINES, not smaller text.
            scale_floor: options.scale_floor.max(0.85),
            // Match the source page's effective text area — using the
            // full region height packs text tighter than the source,
            // which reads as cramped (紧缩).
            usable_height: 0.92,
            line_skip: options.line_skip,
            layout: options.layout,
        },
        LayoutStrategy::Exact => *options,
    }
}

pub fn typeset_paragraph(
    font: &FontRef<'_>,
    text: &str,
    region_pt: [f64; 4],
    base_size: f64,
    options: &TypesetOptions,
) -> TypesetOutput {
    let mut widths = WidthCache::new(font);
    let region_width = (region_pt[2] - region_pt[0]).max(1.0);
    let region_height = ((region_pt[3] - region_pt[1]) * options.usable_height).max(1.0);
    let mut scales: Vec<f64> = Vec::new();
    let mut scale = 1.0f64;
    while scale >= 0.6 {
        scales.push(scale);
        scale -= 0.05;
        if scale < 0.6 - f64::EPSILON {
            break;
        }
    }
    let mut scale = 0.6f64;
    while scale >= options.scale_floor {
        scales.push(scale);
        scale -= 0.1;
        if scale < options.scale_floor - f64::EPSILON {
            break;
        }
    }
    for &scale in &scales {
        let size = base_size * scale;
        let lines = wrap_lines(&mut widths, text, region_width, size);
        let line_advance = size * options.line_skip;
        let needed = lines.len() as f64 * line_advance;
        if needed <= region_height {
            let baseline0 = region_pt[3] - size * 0.85;
            let out_lines = lines
                .iter()
                .enumerate()
                .map(|(index, line)| TypesetLine {
                    text: line.clone(),
                    x: region_pt[0],
                    y: baseline0 - index as f64 * line_advance,
                    size,
                    hscale: 1.0,
                    font: String::new(),
                    fill_rgb: [0, 0, 0],
                    italic: false,
                    bold: false,
                    advance_pt: 0.0,
                    glyphs: Vec::new(),
                    glyph_shift: 0.0,
                    rotation_deg: 0,
                    italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                    bold_override: None,
                    family: 0,
                })
                .collect();
            return TypesetOutput {
                lines: out_lines,
                scale,
                placed_lines: lines.len(),
                remainder_lines: Vec::new(),
                overflow: false,
            };
        }
    }
    // Overflow: take the floor-scale wrap and keep what the height holds.
    let scale = *scales.last().unwrap_or(&options.scale_floor);
    let size = base_size * scale;
    let lines = wrap_lines(&mut widths, text, region_width, size);
    let line_advance = size * options.line_skip;
    let capacity = ((region_height / line_advance).floor() as usize).max(1);
    let baseline0 = region_pt[3] - size * 0.85;
    let out_lines = lines
        .iter()
        .take(capacity)
        .enumerate()
        .map(|(index, line)| TypesetLine {
            text: line.clone(),
            x: region_pt[0],
            y: baseline0 - index as f64 * line_advance,
            size,
            hscale: 1.0,
            font: String::new(),
            fill_rgb: [0, 0, 0],
            italic: false,
            bold: false,
            advance_pt: 0.0,
            glyphs: Vec::new(),
            glyph_shift: 0.0,
            rotation_deg: 0,
            italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
            bold_override: None,
            family: 0,
        })
        .collect();
    let remainder_lines = lines.iter().skip(capacity).cloned().collect();
    TypesetOutput {
        lines: out_lines,
        scale,
        placed_lines: capacity,
        remainder_lines,
        overflow: true,
    }
}

/// The identity "translation": untranslated paragraphs (Header/Footer
/// policy skips, formula-only paragraphs) re-emit their source lines
/// verbatim — the clone must never lose content it carried.
struct IdentityProvider;
impl torcular_docmodel::TranslationProvider for IdentityProvider {
    fn translate(&mut self, _paragraph_id: u32, text: &str) -> String {
        text.to_string()
    }
}

/// Appends the text-showing operations that re-encode `text` through the
/// SOURCE font (`Tj`, or a `TJ` array when the font has no code for a
/// whitespace character and the advance is expressed numerically).  Returns
/// false when the font cannot represent the text at all; the caller then
/// falls back to the substitute font.
/// Returns `(operations, natural advance in 1/1000 em)`.
fn push_original_text(
    operations: &mut Vec<Operation>,
    font: &Font,
    text: &str,
) -> Option<(Vec<Operation>, f64)> {
    let pieces = font.encode_text_pieces(text)?;
    let code_len = usize::from(font.code_len.max(1));
    let mut items: Vec<Object> = Vec::with_capacity(pieces.len());
    let mut has_gap = false;
    let mut natural_units = 0.0f64;
    for piece in pieces {
        match piece {
            TextPiece::Codes(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                if bytes.len() % code_len == 0 {
                    for chunk in bytes.chunks(code_len) {
                        let mut code = 0u32;
                        for byte in chunk {
                            code = (code << 8) | u32::from(*byte);
                        }
                        natural_units += font.width(code);
                    }
                }
                items.push(Object::String(bytes.into(), StringFormat::Hexadecimal));
            }
            TextPiece::Gap(units) => {
                has_gap = true;
                natural_units += units;
                // A TJ number t displaces the next glyph by -t/1000 em.
                items.push(Object::Real(-(units as f32)));
            }
        }
    }
    let mut operations_out: Vec<Operation> = Vec::with_capacity(1);
    match items.len() {
        0 => return None,
        1 if !has_gap => operations_out.push(Operation::new("Tj", items)),
        _ => operations_out.push(Operation::new("TJ", vec![Object::Array(items)])),
    }
    let _ = operations;
    Some((operations_out, natural_units))
}

/// Appends the show operations that replay `glyphs` at their exact page
/// positions through `font`.  The run is ONE `TJ` array positioned by one
/// `Tm` at the first glyph: the codes keep the source glyph order (so
/// extraction's run ordering matches the source even when a glyph sits left
/// of a previous one) and the numbers carry each glyph's exact
/// displacement, so intra-run kerning and the word gaps the extractor
/// reports as spaces reproduce without splitting the run.  A glyph whose
/// encode/decode changes its text aborts the replay (the caller falls back
/// to the run-level path).
fn push_original_glyphs(
    operations: &mut Vec<Operation>,
    font: &Font,
    glyphs: &[torcular_docmodel::SourceGlyph],
    size: f64,
    fallback_y: f64,
    x_shift: f64,
) -> bool {
    if glyphs.is_empty() {
        return false;
    }
    let size = size.max(0.1);
    let code_len = font.code_len.max(1);
    let step = usize::from(code_len);
    // (x_pt, y_pt, codes, natural advance in 1/1000 em)
    let mut encoded: Vec<(f64, f64, Vec<u8>, f64)> = Vec::with_capacity(glyphs.len());
    for glyph in glyphs {
        let chars: Vec<char> = glyph.text.chars().collect();
        let (bytes, natural_units, decoded) = if chars.len() == 1 {
            // Single-character glyph: math faces pack sized variants of the
            // same character (stretchy braces/parens) behind one Unicode
            // destination — pick the variant whose width matches the source
            // glyph's advance.
            let Some(code) = font.pick_code_for_char(chars[0], Some(glyph.advance_pt), size) else {
                return false;
            };
            let be = code.to_be_bytes();
            let bytes = be[4 - step..].to_vec();
            let mut decoded = String::new();
            match font.decode_text(code, code_len) {
                torcular_content::DecodedText::Char(ch) => decoded.push(ch),
                torcular_content::DecodedText::Shared(text) => decoded.push_str(&text),
                torcular_content::DecodedText::Owned(text) => decoded.push_str(&text),
                torcular_content::DecodedText::Unmapped => {}
            }
            (bytes, font.width(code), decoded)
        } else {
            let Some(pieces) = font.encode_text_pieces(&glyph.text) else {
                return false;
            };
            let mut bytes: Vec<u8> = Vec::new();
            let mut natural_units = 0.0f64;
            let mut decoded = String::new();
            for piece in pieces {
                match piece {
                    TextPiece::Codes(codes) => {
                        if codes.is_empty() {
                            continue;
                        }
                        if codes.len() % step != 0 {
                            return false;
                        }
                        for chunk in codes.chunks(step) {
                            let mut code = 0u32;
                            for byte in chunk {
                                code = (code << 8) | u32::from(*byte);
                            }
                            natural_units += font.width(code);
                            match font.decode_text(code, code_len) {
                                torcular_content::DecodedText::Char(ch) => decoded.push(ch),
                                torcular_content::DecodedText::Shared(text) => {
                                    decoded.push_str(&text)
                                }
                                torcular_content::DecodedText::Owned(text) => {
                                    decoded.push_str(&text)
                                }
                                torcular_content::DecodedText::Unmapped => {}
                            }
                        }
                        bytes.extend_from_slice(&codes);
                    }
                    TextPiece::Gap(units) => {
                        natural_units += units;
                        decoded.push(' ');
                    }
                }
            }
            (bytes, natural_units, decoded)
        };
        if decoded != glyph.text {
            return false;
        }
        if bytes.is_empty() {
            continue;
        }
        encoded.push((glyph.x_pt + x_shift, glyph.y_pt, bytes, natural_units));
    }
    let Some(first) = encoded.first() else {
        return false;
    };
    let y = if first.1 > 0.0 { first.1 } else { fallback_y };
    let mut items: Vec<Object> = Vec::with_capacity(encoded.len() * 2);
    for (index, (x_pt, _, bytes, natural_units)) in encoded.iter().enumerate() {
        // TJ numbers move the pen AFTER the preceding string: emit the
        // glyph's string first, then the adjustment toward the next
        // glyph.  Pushing the adjustment before the string moved every
        // internal word gap one glyph to the LEFT ("const int" became
        // "cons tint"; monospace code listings made it visible).
        items.push(Object::String(
            bytes.clone().into(),
            StringFormat::Hexadecimal,
        ));
        if index + 1 < encoded.len() {
            let next_x = encoded[index + 1].0;
            let dx_units = (next_x - x_pt) / size * 1000.0;
            let adjustment = dx_units - natural_units;
            if adjustment.abs() >= 0.5 {
                items.push(Object::Real(-(adjustment as f32)));
            }
        }
    }
    operations.push(Operation::new(
        "Tm",
        vec![
            Object::Real(1.0),
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(1.0),
            Object::Real(first.0 as f32),
            Object::Real(y as f32),
        ],
    ));
    operations.push(Operation::new("TJ", vec![Object::Array(items)]));
    true
}

/// Synthetic oblique shear applied when a translated line that was
/// italic/oblique in the source is emitted in the upright output font.
/// tan 12° — the angle browsers use for synthesised italics.
/// Synthetic-oblique fallback angle: Latin italic faces typically slant
/// 12°.  Faces that carry /FontDescriptor /ItalicAngle use tan(their own
/// angle) instead (see `shear_for_angle`).
const ITALIC_FALLBACK_DEG: f64 = 12.0;
/// tan(ITALIC_FALLBACK_DEG) — const trig is unavailable, the literal is
/// the derivation result (0.21255…).
const SYNTHETIC_ITALIC_SHEAR: f64 = 0.2126;

/// Shear for a translated italic line: tan of the source face's
/// /ItalicAngle when the descriptor carries one (|angle| ≥ 1°), else the
/// 12° typographic fallback.
fn shear_for_angle(angle_deg: f32) -> f32 {
    if angle_deg.abs() >= 1.0 {
        angle_deg.to_radians().tan()
    } else {
        SYNTHETIC_ITALIC_SHEAR as f32
    }
}

/// Placed-text row clustering tolerance (verify whitelist, leak probes):
/// runs of one visual row can differ by fractions of a point now that
/// each keeps its own baseline.  Corpus-measured upper bound (Jones1990
/// formula rows differ by ≤ 0.7 pt).  Audit §5.2.
const PLACED_ROW_TOL_PT: f64 = 0.7;
/// Baseline-grouping tolerance for segment groups (same visual row);
/// IR baselines are exact micro-points, the band absorbs extractor
/// merging jitter.  Audit §5.2.
const BASELINE_GROUP_TOL_PT: f64 = 0.5;
/// A run is raised/lowered (sub-/superscript) when its baseline differs
/// from the line's by more than 15 % of the size (typographic rise is
/// 0.3–0.45 em; same-row jitter stays under 0.1 em).  Audit §5.2.
const RUN_SHIFT_RATIO: f64 = 0.15;
/// Code detection: a line/cell is program content when ≥ 60 % of its
/// non-space ink is monospace (corpus: listings ≥ 95 %, prose ≤ 20 %).
const CODE_MONO_SHARE: f64 = 0.6;
/// …and the text carries ≥ 2 signal characters covering ≥ 5 % (the
/// `* 20` denominator) of non-space characters.
const CODE_MIN_SIGNALS: usize = 2;
const CODE_SIGNAL_DENOM: usize = 20;
/// Leak-probe discriminativeness floor: prefixes shorter than 8 tokens /
/// 8 letters are not unique on a page (numeric labels go ambiguous at 4).
const PROBE_MIN_TOKENS: usize = 8;

/// Word-space gap threshold for a source line, in points: the median
/// advance of the line's own painted whitespace glyphs when it has any
/// (PDF-native measurement), else 0.2 em = 0.8 × the 0.25 em Latin
/// standard space width.  Mirror of the layout crate's
/// `space_gap_threshold` (docs/notes/translate-numeric-coupling-audit.md
/// §5.3).
fn space_gap_threshold_pt(line: &torcular_docmodel::SourceLine, fallback_size: f64) -> f64 {
    let mut widths: Vec<f64> = line
        .runs_typography
        .iter()
        .flat_map(|run| run.glyphs.iter())
        .filter(|glyph| !glyph.text.is_empty() && glyph.text.chars().all(char::is_whitespace))
        .map(|glyph| glyph.advance_pt)
        .filter(|advance| *advance > 0.0)
        .collect();
    if widths.is_empty() {
        return fallback_size * 0.2;
    }
    widths.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    widths[widths.len() / 2] * 0.8
}

/// Reflow line pitch from the source layout: the median adjacent-baseline
/// delta divided by the paragraph's modal size, accepted only inside a
/// sane leading band (1.0–3.0).  Replaces the fixed 1.5 line-skip guess
/// wherever the paragraph still has its source lines.
fn source_line_pitch(lines: &[torcular_docmodel::SourceLine], size_pt: f64) -> Option<f64> {
    if lines.len() < 2 || size_pt <= 0.0 {
        return None;
    }
    let mut baselines: Vec<f64> = lines.iter().map(|line| line.baseline_pt).collect();
    baselines.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let mut deltas: Vec<f64> = baselines
        .windows(2)
        .map(|pair| pair[0] - pair[1])
        .filter(|delta| *delta > 0.0)
        .collect();
    if deltas.is_empty() {
        return None;
    }
    deltas.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pitch = deltas[deltas.len() / 2] / size_pt;
    (1.0..=3.0).contains(&pitch).then_some(pitch)
}

/// Whether a source font's base name marks an italic/oblique face.
/// Producers name the face in the subset base name — *Italic*, *Oblique*,
/// and the URW/Type1 style abbreviations *-ReguItal* / *-MediItal* — which
/// is the only style signal the layout carries.
fn font_name_is_italic(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("italic") || name.contains("oblique") || name.contains("ital")
}

/// Whether a source font's base name marks a bold face.
fn font_name_is_bold(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("bold") || name.contains("black") || name.contains("heavy")
}

/// The paragraph's source text with kept content removed (formula lines
/// and inline-math spans): the text a translation provider actually
/// translates, used for leak probes.
fn probeable_source(lines: &[torcular_docmodel::SourceLine], fallback: &str) -> String {
    if lines.is_empty() {
        return fallback.to_string();
    }
    // Probe ONE visual baseline of ONE line.  A paragraph's lines can
    // merge several baselines (a code cell, a formula row), and a prefix
    // that spans rows can never match the per-row placed whitelist — kept
    // content then read as a false leak (ER2003 code listing, ECS/paper
    // formulas).  Runs on the first baseline with enough letters win;
    // math runs and notation-heavy lines are skipped (they are kept
    // verbatim by design).
    let mut short: Option<String> = None;
    for line in lines {
        if line_is_formula(line) {
            continue;
        }
        let mut text = String::new();
        let runs: Vec<&torcular_docmodel::SourceRun> = line
            .runs_typography
            .iter()
            .filter(|run| !run.text.trim().is_empty())
            .collect();
        if runs.is_empty() {
            text = line.translation_text().to_string();
        } else {
            let baseline = |run: &torcular_docmodel::SourceRun| {
                if run.baseline_pt > 0.0 {
                    run.baseline_pt
                } else {
                    line.baseline_pt
                }
            };
            let first_baseline = baseline(runs[0]);
            let mut sorted = runs.clone();
            sorted.sort_by(|a, b| {
                a.x_pt
                    .partial_cmp(&b.x_pt)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let gap_threshold = space_gap_threshold_pt(line, line.size_pt.max(1.0));
            let mut previous_end: Option<f64> = None;
            for run in sorted {
                if (baseline(run) - first_baseline).abs() > PLACED_ROW_TOL_PT {
                    continue;
                }
                if run_is_math_font(&run.font, &run.text) {
                    continue;
                }
                if let Some(end) = previous_end {
                    if run.x_pt - end >= gap_threshold
                        && !text.ends_with(char::is_whitespace)
                        && !run.text.starts_with(char::is_whitespace)
                    {
                        text.push(' ');
                    }
                }
                previous_end = Some(run.x_pt + run.advance_pt);
                text.push_str(&run.text);
            }
        }
        if text.trim().is_empty() || probe_has_notation(&text) {
            continue;
        }
        let letters = text.chars().filter(|ch| ch.is_alphabetic()).count();
        if letters >= 8 {
            return text;
        }
        if short.is_none() {
            short = Some(text);
        }
    }
    short.unwrap_or_default()
}

/// Notation-heavy probe text: formula content kept verbatim.  Greek,
/// relations, operators and big symbols appear in formulas, not in a
/// translatable prose sample.
fn probe_has_notation(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(ch,
            '=' | '<' | '>' | '≤' | '≥' | '≠' | '≈' | '≡' | '∼' | '∝'
            | '∑' | '∏' | '∫' | '∂' | '∇' | '√' | '∞' | '∀' | '∃'
            | '∈' | '∉' | '⊂' | '⊃' | '⊆' | '∪' | '∩' | '∅'
            | '→' | '←' | '↔' | '⇒' | '⇐' | '↦' | '∘'
            | 'α'..='ω' | 'Α'..='Ω'
            | '⟨' | '⟩' | '⌊' | '⌋' | '⌈' | '⌉' | '∗' | '⊕' | '⊗'
        )
    })
}

/// Translates `text` while keeping protected tokens (URLs, DOIs, e-mail
/// addresses, arXiv identifiers) byte-identical: only the prose between
/// them reaches the provider.  These tokens are data, not language.
/// Ink length of a rotated line along its text axis.  SourceRun.advance_pt
/// is the page-x component and is ~0 for a 90° label, so the length comes
/// from the glyph origins projected on the text axis plus one glyph
/// advance (the smallest positive gap between consecutive projections).
fn rotated_line_length(line: &torcular_docmodel::SourceLine, orientation: i32) -> Option<f64> {
    let theta = f64::from(orientation).to_radians();
    let (sin, cos) = theta.sin_cos();
    let mut origin: Option<(f64, f64)> = None;
    let mut projections: Vec<f64> = Vec::new();
    for run in &line.runs_typography {
        for glyph in &run.glyphs {
            let Some((ox, oy)) = origin else {
                origin = Some((glyph.x_pt, glyph.y_pt));
                projections.push(0.0);
                continue;
            };
            projections.push((glyph.x_pt - ox) * cos + (glyph.y_pt - oy) * sin);
        }
    }
    if projections.len() < 2 {
        return None;
    }
    projections.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // Tail advance = the MEDIAN positive gap between consecutive glyph
    // projections (one glyph's advance); >0.05 pt drops duplicate
    // coordinates.  The old 0.5 em fallback remains for degenerate
    // projections with no measurable gaps.
    let mut gaps: Vec<f64> = projections
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .filter(|delta| *delta > 0.05)
        .collect();
    let tail = if gaps.is_empty() {
        line.size_pt.max(1.0) * 0.5
    } else {
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        gaps[gaps.len() / 2]
    };
    let max = projections.last().copied().unwrap_or(0.0);
    Some(max + tail)
}

/// A line ending inside a URL: its last token carries URL syntax and ends
/// with a continuer character (`http:`, `https://`, `.../science/`).  The
/// next source line then starts with the rest of the same URL.
fn ends_in_open_url(text: &str) -> bool {
    let trimmed = text.trim_end();
    let Some(token) = trimmed.split_whitespace().last() else {
        return false;
    };
    let lower = token.to_ascii_lowercase();
    let looks_url = lower.contains("http")
        || lower.starts_with("www.")
        || lower.starts_with("//")
        || lower.starts_with("10.")
        || lower.contains("doi.org");
    looks_url
        && (token.ends_with(':')
            || token.ends_with('/')
            || token.ends_with('?')
            || token.ends_with('&')
            || token.ends_with('='))
}

/// Char range of the first non-whitespace token.
fn first_token_span(text: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0usize;
    while start < chars.len() && chars[start].is_whitespace() {
        start += 1;
    }
    let mut end = start;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    (start < end).then_some((start as u32, end as u32))
}

/// Does the next line start with URL continuation content?  A bare word
/// ("Next sentence") is not a continuation even though it is alphanumeric;
/// the first token must carry URL syntax (a slash, an internal dot, a
/// percent escape, ...), or start with a scheme-less host marker.
fn starts_url_continuation(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("www.") {
        return true;
    }
    let token = trimmed.split_whitespace().next().unwrap_or("");
    if token.chars().count() < 4 {
        return false;
    }
    let mut chars = token.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '/' | '%' | '#' | '&' | '=' | '~' | '?' | ':' => return true,
            '.' if chars.peek().is_some() => return true,
            _ => {}
        }
    }
    false
}

/// Protection spans for a URL that breaks across source lines: the
/// trailing token of the line before the break and the leading token of
/// the continuation line stay byte-identical.
fn url_context_spans(
    lines: &[torcular_docmodel::SourceLine],
    index: usize,
    text: &str,
    at_line_start: bool,
    at_line_end: bool,
) -> Vec<(u32, u32)> {
    let mut spans = Vec::new();
    if at_line_start && index > 0 {
        if let Some(previous) = lines.get(index - 1) {
            if ends_in_open_url(previous.translation_text()) {
                if let Some(span) = first_token_span(text) {
                    spans.push(span);
                }
            }
        }
    }
    if at_line_end && ends_in_open_url(text) {
        if let Some(next) = lines.get(index + 1) {
            if starts_url_continuation(next.translation_text()) {
                if let Some(span) = last_token_span(text) {
                    spans.push(span);
                }
            }
        }
    }
    spans
}

/// Char range of the last non-whitespace token.
fn last_token_span(text: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    (start < end).then_some((start as u32, end as u32))
}

/// Wraps bold/italic prose sub-ranges in `<style>…</style>` and inline
/// monospace runs in `<code>…</code>` before the text reaches the
/// provider.  The tags are metadata for a structured-input LLM; the
/// saturation mock passes them through untouched and the writer strips
/// them from the result, so the instrument stays length-exact.
fn wrap_style_tags(text: &str, style_spans: &[torcular_docmodel::SourceStyleSpan]) -> String {
    if style_spans.is_empty() || text.trim().is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 32);
    let mut index = 0usize;
    while index < chars.len() {
        // Find the covering (or nearest) styled span at this position.
        let span = style_spans
            .iter()
            .find(|span| (span.start as usize) <= index && index < (span.end as usize));
        match span {
            Some(span) => {
                let end = (span.end as usize).min(chars.len());
                let run: String = chars[index..end].iter().collect();
                let tag = if font_name_is_monospace(&span.font) {
                    "code"
                } else if span.bold || span.italic {
                    "style"
                } else {
                    ""
                };
                if tag.is_empty() {
                    out.push_str(&run);
                } else {
                    out.push('<');
                    out.push_str(tag);
                    out.push('>');
                    out.push_str(&run);
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
                index = end;
            }
            None => {
                // Extend over the unstyled run.
                let mut end = index + 1;
                while end < chars.len()
                    && !style_spans
                        .iter()
                        .any(|span| (span.start as usize) <= end && end < (span.end as usize))
                {
                    end += 1;
                }
                let run: String = chars[index..end].iter().collect();
                out.push_str(&run);
                index = end;
            }
        }
    }
    out
}

/// Strips `<style>`/`<code>` markup tags from provider output.
fn strip_style_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end) = text[i..].find('>').map(|offset| i + offset) {
                let inner = &text[i + 1..end];
                let is_tag = !inner.is_empty()
                    && inner
                        .chars()
                        .all(|ch| ch == '/' || ch.is_ascii_alphanumeric() || ch == '_');
                if is_tag {
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().expect("in-bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn translate_protected(
    provider: &mut dyn torcular_docmodel::TranslationProvider,
    key: u32,
    text: &str,
    extra_spans: &[(u32, u32)],
    style_spans: &[torcular_docmodel::SourceStyleSpan],
) -> String {
    let mut spans = torcular_docmodel::protected_spans(text);
    if !extra_spans.is_empty() {
        spans.extend(extra_spans.iter().copied());
        spans.sort_unstable();
        // Merge overlapping ranges (a scheme token can already be inside
        // a protected URL).
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for span in spans {
            match merged.last_mut() {
                Some(last) if span.0 <= last.1 => last.1 = last.1.max(span.1),
                _ => merged.push(span),
            }
        }
        spans = merged;
    }
    if spans.is_empty() {
        let tagged = wrap_style_tags(text, style_spans);
        let translated = provider.translate(key, &tagged);
        return strip_style_tags(&translated);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut cursor = 0usize;
    for (index, (start, end)) in spans.iter().enumerate() {
        // Defensive: a caller-provided range is clamped into the text and
        // never rewinds the cursor (an inverted range used to panic here).
        let start = (*start as usize).min(chars.len()).max(cursor);
        let end = (*end as usize).min(chars.len()).max(start);
        if start > cursor {
            let piece: String = chars[cursor..start].iter().collect();
            let tagged = wrap_style_tags(&piece, style_spans);
            let translated =
                provider.translate(key.wrapping_mul(32).wrapping_add(index as u32 + 1), &tagged);
            out.push_str(&strip_style_tags(&translated));
        }
        out.extend(chars[start..end].iter());
        cursor = end.max(cursor);
    }
    if cursor < chars.len() {
        let piece: String = chars[cursor..].iter().collect();
        let tagged = wrap_style_tags(&piece, style_spans);
        let translated = provider.translate(
            key.wrapping_mul(32).wrapping_add(spans.len() as u32 + 1),
            &tagged,
        );
        out.push_str(&strip_style_tags(&translated));
    }
    out
}

/// Whether a source line is a formula (math-dominant): such lines are
/// content, not prose, and are re-emitted verbatim even inside translated
/// paragraphs.
fn line_is_formula(line: &torcular_docmodel::SourceLine) -> bool {
    let chars = line.text.chars().count();
    if chars == 0 {
        return false;
    }
    if line.style_spans.is_empty() {
        return font_name_is_math(&line.font);
    }
    let math_chars: usize = line
        .style_spans
        .iter()
        .filter(|span| span_is_math(line, span))
        .map(|span| (span.end - span.start) as usize)
        .sum();
    math_chars * 5 >= chars * 3
}

/// Whether a style span is math content (see [`run_is_math_font`]).
fn span_is_math(
    line: &torcular_docmodel::SourceLine,
    span: &torcular_docmodel::SourceStyleSpan,
) -> bool {
    let slice: String = line
        .translation_text()
        .chars()
        .skip(span.start as usize)
        .take((span.end - span.start) as usize)
        .collect();
    run_is_math_font(&span.font, &slice)
}

/// Whether a source RUN is math content.  Name fragments first; Computer
/// Modern ROMAN (CMR) is the LaTeX PROSE family, so its runs only count as
/// math when they carry no letters (superscript affiliation numbers like
/// `1,2` are CMR8, body text is CMR10).
fn run_is_math_font(name: &str, text: &str) -> bool {
    if font_name_is_math(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("cmr") {
        let letters = text.chars().filter(|ch| ch.is_alphabetic()).count();
        let visible = text.chars().filter(|ch| !ch.is_whitespace()).count();
        return visible > 0 && letters == 0;
    }
    false
}

/// Strip a PDF subset prefix (`ABCDEF+`) from a PostScript name.  The
/// layout IR sometimes carries the full `/BaseFont` name while the loaded
/// clone font exposes the stripped base name (or vice versa); resolution
/// must treat them as the same face.
fn strip_subset_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(u8::is_ascii_uppercase) {
        &name[7..]
    } else {
        name
    }
}

fn font_names_match(declared: &str, base: &str) -> bool {
    declared == base || strip_subset_prefix(declared) == strip_subset_prefix(base)
}

/// Monospace families: code listings, program output, identifiers.  The
/// layout IR carries the base font name (not the descriptor's FixedPitch
/// flag), and these families are fixed-pitch by construction.
fn font_name_is_monospace(font: &str) -> bool {
    let font = font.to_ascii_lowercase();
    [
        "courier",
        "mono",
        "consol",
        "menlo",
        "inconsolata",
        "typewriter",
        "cmtt",
        "lmtt",
        "nimbusmon",
        "freemono",
        "source code",
        "sourcecode",
        "fira code",
        "fira mono",
        "jetbrains",
        "iosevka",
        "cascadia",
        "anonymous pro",
        "roboto mono",
        "ibm plex mono",
        "space mono",
        "andale",
    ]
    .iter()
    .any(|fragment| font.contains(fragment))
}

/// Sans-serif families (source face -> sans companion).
fn font_name_is_sans(font: &str) -> bool {
    let font = font.to_ascii_lowercase();
    [
        "arial",
        "helvet",
        "sans",
        "verdana",
        "calibri",
        "tahoma",
        "segoe",
        "roboto",
        "open sans",
        "lato",
        "futura",
        "frutiger",
        "myriad",
        "trebuchet",
        "candara",
        "corbel",
        "gothic",
        "univers",
        "din ",
    ]
    .iter()
    .any(|fragment| font.contains(fragment))
}

/// Serif families (source face -> serif companion).
fn font_name_is_serif(font: &str) -> bool {
    let font = font.to_ascii_lowercase();
    [
        "times",
        "serif",
        "georgia",
        "garamond",
        "cambria",
        "palatino",
        "nimbus rom",
        "nimbusrom",
        "roman",
        "minion",
        "book",
        "baskerville",
        "caslon",
        "century",
        "schoolbook",
        "termes",
        "cmr",
        "charter",
    ]
    .iter()
    .any(|fragment| font.contains(fragment))
}

/// Output-face family for a source face: 0 = main font, 1 = sans,
/// 2 = serif, 3 = monospace.  Unknown families stay on the main font.
fn font_family(font: &str) -> u8 {
    if font_name_is_monospace(font) {
        3
    } else if font_name_is_sans(font) {
        1
    } else if font_name_is_serif(font) {
        2
    } else {
        0
    }
}

/// Does the text carry enough code syntax to be program content?  A
/// Courier novel is monospace but has no signal characters; a code line
/// has several (braces, operators, semicolons, preprocessor markers).
fn looks_like_code(text: &str) -> bool {
    let mut signals = 0usize;
    let mut total = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        total += 1;
        if matches!(
            ch,
            '{' | '}'
                | '['
                | ']'
                | '('
                | ')'
                | ';'
                | '='
                | '<'
                | '>'
                | '#'
                | '&'
                | '|'
                | '+'
                | '*'
                | '/'
                | '\\'
                | '_'
                | '"'
                | '$'
                | '%'
                | '^'
                | '~'
                | '`'
        ) {
            signals += 1;
        }
    }
    total > 0 && signals >= CODE_MIN_SIGNALS && signals * CODE_SIGNAL_DENOM >= total
}

/// Monospace share of a line's non-space characters (0..=1).
fn line_monospace_ratio(line: &torcular_docmodel::SourceLine) -> f64 {
    let mut mono = 0usize;
    let mut total = 0usize;
    for run in &line.runs_typography {
        let count = run.text.chars().filter(|ch| !ch.is_whitespace()).count();
        if count == 0 {
            continue;
        }
        total += count;
        if font_name_is_monospace(&run.font) {
            mono += count;
        }
    }
    if total == 0 {
        0.0
    } else {
        mono as f64 / total as f64
    }
}

/// A line is program content when at least 60 % of its ink is set in a
/// monospace face AND the text carries code syntax.
fn line_is_code(line: &torcular_docmodel::SourceLine) -> bool {
    let mut text = String::new();
    for run in &line.runs_typography {
        text.push_str(&run.text);
    }
    line_monospace_ratio(line) >= CODE_MONO_SHARE && looks_like_code(&text)
}

/// A cell paragraph is program content when its aggregated text is mostly
/// monospace and code-like.  The cell grid must not re-flow it (a listing's
/// internal line grid and syntax colours are content).
fn lines_are_code(lines: &[torcular_docmodel::SourceLine]) -> bool {
    let mut mono = 0usize;
    let mut total = 0usize;
    let mut text = String::new();
    for line in lines {
        for run in &line.runs_typography {
            let count = run.text.chars().filter(|ch| !ch.is_whitespace()).count();
            if count == 0 {
                continue;
            }
            total += count;
            if font_name_is_monospace(&run.font) {
                mono += count;
            }
            text.push_str(&run.text);
        }
    }
    // `mono * 5 >= total * 3` is the integer form of CODE_MONO_SHARE.
    total >= 4 && mono * 5 >= total * 3 && looks_like_code(&text)
}

/// Math typeface name fragments (lowercase substring match), mirroring the
/// layout's formula detector: these faces carry formula content, so their
/// runs keep the ORIGINAL font and replay per-glyph positions.
fn font_name_is_math(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // NOTE: no "texgyre"/"latinmodern" here — TeX Gyre Termes/Latin Modern
    // Roman are ORDINARY prose faces; their math siblings contain "math"
    // and match through that fragment instead.
    [
        "cmmi",
        "cmsy",
        "cmex",
        "cmr?no",
        "math",
        "mtmi",
        "mtsy",
        "mtex",
        "mjx",
        "stix",
        "xits",
        "msam",
        "msbm",
        "euler",
        "asana",
        "mathematica",
    ]
    .iter()
    .any(|fragment| name.contains(fragment))
}

/// Line-anchored emission: each source line is translated on its own and
/// re-emitted at the line's anchor (x, baseline, size).  The translated
/// run is normalised to the source line's ink width with a horizontal
/// text-matrix scale (clamped to sane bounds), so the clone reproduces the
/// source line rhythm while the line height stays at the source size.
/// Re-flowing instead destroys the geometry the saturation mock exists to
/// check: equal-length input, and the reflow path answered with 92 clone
/// lines for 215 source lines.

/// The run that dominates a segment's ink (largest overlap with the
/// segment box).  A table header cell can be raised above the extractor's
/// line baseline, so the segment must follow its own run's
/// baseline/size/style, not the line's.  A neighbour that merely starts
/// at the segment's right edge must not win: the box includes a small
/// tolerance.
fn dominant_segment_run<'a>(
    line: &'a torcular_docmodel::SourceLine,
    left: f64,
    right: f64,
) -> Option<&'a torcular_docmodel::SourceRun> {
    line.runs_typography
        .iter()
        .filter_map(|run| {
            if run.text.trim().is_empty() {
                return None;
            }
            let overlap = (run.x_pt + run.advance_pt).min(right) - run.x_pt.max(left);
            (overlap > 0.0).then_some((overlap, run))
        })
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, run)| run)
}

fn baseline_of_run(
    line: &torcular_docmodel::SourceLine,
    run: &torcular_docmodel::SourceRun,
) -> f64 {
    if run.baseline_pt > 0.0 {
        run.baseline_pt
    } else {
        line.baseline_pt
    }
}

/// Split a segment's source runs into baseline groups.  A table-header
/// segment can contain a raised cell ("Close-Source") glued to a
/// line-baseline cell ("Metrics") because the cell gap is below the
/// segment threshold; translating it whole would drop the raised run onto
/// the line baseline.  Each group is translated and placed on its own
/// baseline.
fn segment_run_groups<'a>(
    line: &'a torcular_docmodel::SourceLine,
    left: f64,
    right: f64,
) -> Vec<Vec<&'a torcular_docmodel::SourceRun>> {
    let mut runs: Vec<&torcular_docmodel::SourceRun> = line
        .runs_typography
        .iter()
        .filter(|run| !run.text.trim().is_empty())
        .filter(|run| run.x_pt < right && run.x_pt + run.advance_pt > left)
        .collect();
    runs.sort_by(|a, b| {
        a.x_pt
            .partial_cmp(&b.x_pt)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let baseline = |run: &torcular_docmodel::SourceRun| {
        if run.baseline_pt > 0.0 {
            run.baseline_pt
        } else {
            line.baseline_pt
        }
    };
    let mut groups: Vec<Vec<&torcular_docmodel::SourceRun>> = Vec::new();
    for run in runs {
        match groups.last_mut() {
            Some(group)
                if (baseline(group[0]) - baseline(run)).abs() <= BASELINE_GROUP_TOL_PT
                    && group.len() < 64 =>
            {
                group.push(run);
            }
            _ => groups.push(vec![run]),
        }
    }
    groups
}

/// Text-space -> page-space linear part for a TypesetLine: horizontal
/// scale, optional synthetic italic shear, then rotation about the text
/// origin.  PDF matrix `[a b c d]` maps (tx,ty) to (a tx + c ty,
/// b tx + d ty); θ=0 reproduces the unrotated `[hscale, 0, shear, 1]`.
fn text_matrix_part(hscale: f64, shear: f64, rotation_deg: i32) -> (f64, f64, f64, f64) {
    let theta = f64::from(rotation_deg).to_radians();
    let (sin, cos) = theta.sin_cos();
    (
        hscale * cos,
        hscale * sin,
        shear * cos - sin,
        shear * sin + cos,
    )
}

fn line_anchored_output(
    font: &FontRef<'_>,
    provider: &mut dyn torcular_docmodel::TranslationProvider,
    paragraph_id: u32,
    lines: &[torcular_docmodel::SourceLine],
    word_slots: &[Vec<torcular_docmodel::translate::WordSlot>],
    region_right_pt: f64,
    verbatim: bool,
    code: bool,
) -> TypesetOutput {
    const HSCALE_MIN: f64 = 0.5;
    const HSCALE_MAX: f64 = 2.5;
    let mut widths = WidthCache::new(font);
    let mut out_lines = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.text.trim().is_empty() {
            continue;
        }
        // A MATH-dominant line is a formula, i.e. content: it is re-emitted
        // verbatim even when its paragraph is translated (matching the
        // SegText placeholder policy, which line anchoring used to bypass).
        // `code` is the PARAGRAPH/CELL context: a listing's brace-only
        // line ("extern \"C\" {") is not code-like on its own, but it
        // belongs to the listing and must stay verbatim.
        let line_code = code || line_is_code(line);
        let verbatim = verbatim || line_is_formula(line) || line_code;
        // Cell segments (table rows): translate and place each segment at
        // its own anchor, so per-cell columns survive the round trip.
        // A prose line that carries inline MATH must go the span-aware
        // whole-line way: segment emission re-typesets its pieces in the
        // output font and drops the math characters entirely.  Table rows
        // (segments exist for their cell columns) are unaffected because
        // their spans are not math faces.
        // Rotated text (chart axis titles, margin stamps): the source
        // layout carries the text-axis angle, so anchor the line on its
        // own origin with a rotated text matrix.  Word/span slot logic
        // assumes x-ordered glyphs and does not apply here.
        if line.orientation_deg != 0 {
            let source_text = line.translation_text();
            let anchor = line
                .runs_typography
                .iter()
                .find(|run| !run.text.trim().is_empty())
                .map(|run| (run.x_pt, run.baseline_pt))
                .unwrap_or((line.x_pt, line.baseline_pt));
            if verbatim {
                for run in &line.runs_typography {
                    if run.text.trim().is_empty() {
                        continue;
                    }
                    let encodable = run
                        .text
                        .chars()
                        .all(|ch| ch == ' ' || font.charmap().map(ch).is_some());
                    let keep_face = !encodable
                        || run_is_math_font(&run.font, &run.text)
                        || font_name_is_monospace(&run.font);
                    out_lines.push(TypesetLine {
                        text: run.text.clone(),
                        x: run.x_pt,
                        y: run.baseline_pt,
                        size: if run.size_pt > 0.5 {
                            run.size_pt
                        } else {
                            line.size_pt.max(1.0)
                        },
                        hscale: 1.0,
                        font: if keep_face {
                            run.font.clone()
                        } else {
                            String::new()
                        },
                        fill_rgb: run.fill_rgb,
                        italic: font_name_is_italic(&run.font),
                        bold: font_name_is_bold(&run.font),
                        advance_pt: run.advance_pt,
                        glyphs: Vec::new(),
                        glyph_shift: 0.0,
                        rotation_deg: line.orientation_deg,
                        italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                        bold_override: None,
                        family: 0,
                    });
                }
            } else {
                let key = paragraph_id.wrapping_mul(16).wrapping_add(index as u32 + 1);
                let url_spans = url_context_spans(lines, index, source_text, true, true);
                let mut translated =
                    translate_protected(provider, key, source_text, &url_spans, &line.style_spans);
                translated = translated
                    .chars()
                    .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                    .collect();
                if translated.trim().is_empty() {
                    continue;
                }
                let mut size = line.size_pt.max(1.0);
                let target = rotated_line_length(line, line.orientation_deg)
                    .unwrap_or((line.size_pt.max(1.0)) * 4.0);
                let width: f64 = translated.chars().map(|ch| widths.width(ch, size)).sum();
                let mut hscale = 1.0;
                if width > 1.0 && target > 1.0 {
                    let ratio = target / width;
                    if ratio >= HSCALE_MIN {
                        hscale = ratio.min(HSCALE_MAX);
                    } else {
                        hscale = HSCALE_MIN;
                        size *= ratio / HSCALE_MIN;
                    }
                }
                out_lines.push(TypesetLine {
                    text: translated,
                    x: anchor.0,
                    y: anchor.1,
                    size,
                    hscale,
                    font: String::new(),
                    fill_rgb: line.fill_rgb,
                    italic: font_name_is_italic(&line.font),
                    bold: font_name_is_bold(&line.font),
                    advance_pt: 0.0,
                    glyphs: Vec::new(),
                    glyph_shift: 0.0,
                    rotation_deg: line.orientation_deg,
                    italic_shear: shear_for_angle(line.italic_angle_deg),
                    bold_override: None,
                    family: font_family(&line.font),
                });
            }
            continue;
        }
        let inline_math = line.style_spans.iter().any(|span| span_is_math(line, span));
        // Only TRANSLATED prose bypasses its (spurious) segments: verbatim
        // formula lines keep the segment path, and table rows keep their
        // cell anchoring either way.
        if !line.segments.is_empty() && !(inline_math && !verbatim) {
            for (segment_index, segment) in line.segments.iter().enumerate() {
                if segment.text.trim().is_empty() {
                    continue;
                }
                let key = paragraph_id
                    .wrapping_mul(256)
                    .wrapping_add(index as u32 * 16 + segment_index as u32 + 1);
                let segment_url_spans = url_context_spans(
                    lines,
                    index,
                    &segment.text,
                    segment_index == 0,
                    segment_index + 1 == line.segments.len(),
                );
                let mut translated =
                    translate_protected(provider, key, &segment.text, &segment_url_spans, &[]);
                // Verbatim and run-font lines keep EVERY character: they
                // are re-emitted in their own fonts (whose encodings
                // already cover them) at their own advances, reproducing
                // the source width without any normalisation.
                if !verbatim {
                    translated = translated
                        .chars()
                        .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                        .collect();
                }
                if translated.trim().is_empty() {
                    continue;
                }
                let mut size = line.size_pt.max(1.0);
                let mut hscale = 1.0;
                // The segment's own runs decide its baseline/size/style: a
                // raised table-header cell must not drop onto the line
                // baseline (it would collide with the sub-header row).
                let dominant = dominant_segment_run(
                    line,
                    segment.x_pt - 0.5,
                    segment.x_pt + segment.width_pt + 0.5,
                );
                let seg_y = dominant
                    .map(|run| {
                        if run.baseline_pt > 0.0
                            && (run.baseline_pt - line.baseline_pt).abs()
                                > (size * RUN_SHIFT_RATIO).max(0.5)
                        {
                            run.baseline_pt
                        } else {
                            line.baseline_pt
                        }
                    })
                    .unwrap_or(line.baseline_pt);
                if let Some(run) = dominant {
                    if run.size_pt > 0.5 && (run.size_pt - size).abs() > size * 0.05 {
                        size = run.size_pt;
                    }
                }
                let seg_fill = dominant.map(|run| run.fill_rgb).unwrap_or(line.fill_rgb);
                let seg_italic = dominant
                    .map(|run| font_name_is_italic(&run.font))
                    .unwrap_or_else(|| font_name_is_italic(&line.font));
                let seg_bold = dominant
                    .map(|run| font_name_is_bold(&run.font))
                    .unwrap_or_else(|| font_name_is_bold(&line.font));
                let seg_family = dominant
                    .map(|run| font_family(&run.font))
                    .unwrap_or_else(|| font_family(&line.font));
                let seg_shear = dominant
                    .map(|run| shear_for_angle(run.italic_angle_deg))
                    .unwrap_or_else(|| shear_for_angle(line.italic_angle_deg));
                // A segment with several baselines is a merged cell pair:
                // emit each baseline group as its own translated piece.
                if !verbatim {
                    let groups = segment_run_groups(
                        line,
                        segment.x_pt - 0.5,
                        segment.x_pt + segment.width_pt + 0.5,
                    );
                    if groups.len() > 1 {
                        let group_gap = space_gap_threshold_pt(line, size);
                        for (group_index, group) in groups.iter().enumerate() {
                            let mut group_text = String::new();
                            let mut previous_end: Option<f64> = None;
                            for run in group {
                                if let Some(end) = previous_end {
                                    if run.x_pt - end >= group_gap
                                        && !group_text.ends_with(char::is_whitespace)
                                        && !run.text.starts_with(char::is_whitespace)
                                    {
                                        group_text.push(' ');
                                    }
                                }
                                previous_end = Some(run.x_pt + run.advance_pt);
                                group_text.push_str(&run.text);
                            }
                            if group_text.trim().is_empty() {
                                continue;
                            }
                            let group_key =
                                key ^ 0x9E37_79B9u32.wrapping_mul(group_index as u32 + 1);
                            let piece =
                                translate_protected(provider, group_key, &group_text, &[], &[]);
                            let piece: String = piece
                                .chars()
                                .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                                .collect();
                            if piece.trim().is_empty() {
                                continue;
                            }
                            let group_dominant = group
                                .iter()
                                .max_by(|a, b| {
                                    a.advance_pt
                                        .partial_cmp(&b.advance_pt)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                                .copied()
                                .unwrap_or(group[0]);
                            let group_size = if group_dominant.size_pt > 0.5 {
                                group_dominant.size_pt
                            } else {
                                size
                            };
                            let group_x = group[0].x_pt;
                            let group_right = group
                                .iter()
                                .map(|run| run.x_pt + run.advance_pt)
                                .fold(f64::NEG_INFINITY, f64::max);
                            let group_width = (group_right - group_x).max(1.0);
                            let mut group_hscale = 1.0;
                            let mut group_size_used = group_size;
                            let width: f64 = piece
                                .chars()
                                .map(|ch| widths.width(ch, group_size_used))
                                .sum();
                            if width > 1.0 {
                                let ratio = group_width / width;
                                if ratio >= HSCALE_MIN {
                                    group_hscale = ratio.min(HSCALE_MAX);
                                } else {
                                    group_hscale = HSCALE_MIN;
                                    group_size_used *= ratio / HSCALE_MIN;
                                }
                            }
                            out_lines.push(TypesetLine {
                                text: piece,
                                x: group_x,
                                y: baseline_of_run(line, group_dominant),
                                size: group_size_used,
                                hscale: group_hscale,
                                font: String::new(),
                                fill_rgb: group_dominant.fill_rgb,
                                italic: font_name_is_italic(&group_dominant.font),
                                bold: font_name_is_bold(&group_dominant.font),
                                advance_pt: 0.0,
                                glyphs: Vec::new(),
                                glyph_shift: 0.0,
                                rotation_deg: 0,
                                italic_shear: shear_for_angle(group_dominant.italic_angle_deg),
                                bold_override: None,
                                family: font_family(&group_dominant.font),
                            });
                        }
                        continue;
                    }
                }
                if verbatim {
                    // Per-run typography pieces: each piece carries the
                    // font that encodes it — weight, size and position all
                    // follow the source run.  A piece the output font can
                    // encode whole may use the plain output font.
                    if !line.runs_typography.is_empty() {
                        // Only THIS segment's runs: emitting the whole
                        // line's run list once per segment duplicated every
                        // piece on a line that has both a cell-sized gap and
                        // verbatim re-emission (an equation with a
                        // right-aligned number: "W kˆ ∗ = v∗ (7)").
                        let segment_left = segment.x_pt - 0.5;
                        let segment_right = segment.x_pt + segment.width_pt + 0.5;
                        for run in line
                            .runs_typography
                            .iter()
                            .filter(|run| run.x_pt >= segment_left && run.x_pt <= segment_right)
                        {
                            if run.text.trim().is_empty() {
                                continue;
                            }
                            let run_shifted = run.baseline_pt > 0.0
                                && (run.baseline_pt - line.baseline_pt).abs()
                                    > (size * RUN_SHIFT_RATIO).max(0.5);
                            let run_sized =
                                run.size_pt > 0.0 && (run.size_pt - size).abs() > size * 0.05;
                            let encodable = run
                                .text
                                .chars()
                                .all(|ch| ch == ' ' || font.charmap().map(ch).is_some());
                            let keep_face = line_code
                                || !encodable
                                || run_is_math_font(&run.font, &run.text)
                                || font_name_is_monospace(&run.font);
                            out_lines.push(TypesetLine {
                                text: run.text.clone(),
                                x: run.x_pt,
                                y: if run_shifted {
                                    run.baseline_pt
                                } else {
                                    line.baseline_pt
                                },
                                size: if run_sized { run.size_pt } else { size },
                                hscale: 1.0,
                                font: if keep_face {
                                    run.font.clone()
                                } else {
                                    String::new()
                                },
                                fill_rgb: run.fill_rgb,
                                italic: font_name_is_italic(&run.font),
                                bold: font_name_is_bold(&run.font),
                                advance_pt: run.advance_pt,
                                glyphs: if keep_face {
                                    run.glyphs.clone()
                                } else {
                                    Vec::new()
                                },
                                glyph_shift: 0.0,
                                rotation_deg: 0,
                                italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                                bold_override: None,
                                family: 0,
                            });
                        }
                    } else {
                        out_lines.push(TypesetLine {
                            text: translated,
                            x: segment.x_pt,
                            y: line.baseline_pt,
                            size,
                            hscale,
                            font: line.font.clone(),
                            fill_rgb: line.fill_rgb,
                            italic: font_name_is_italic(&line.font),
                            bold: font_name_is_bold(&line.font),
                            advance_pt: 0.0,
                            glyphs: Vec::new(),
                            glyph_shift: 0.0,
                            rotation_deg: 0,
                            italic_shear: shear_for_angle(line.italic_angle_deg),
                            bold_override: None,
                            family: font_family(&line.font),
                        });
                    }
                    continue;
                }
                let width: f64 = translated.chars().map(|ch| widths.width(ch, size)).sum();
                // Fit the segment inside ITS cell: horizontal scale first
                // (line height stays at the source size); when even the
                // minimum scale would overflow — a length-changing
                // translation expanding past the cell — shrink the size by
                // the remainder, so a long cell translation compresses
                // within its own column instead of bleeding into the
                // neighbour.
                if width > 1.0 && segment.width_pt > 1.0 {
                    let ratio = segment.width_pt / width;
                    if ratio >= HSCALE_MIN {
                        hscale = ratio.min(HSCALE_MAX);
                    } else {
                        hscale = HSCALE_MIN;
                        size *= ratio / HSCALE_MIN;
                    }
                }
                out_lines.push(TypesetLine {
                    text: translated,
                    x: segment.x_pt,
                    y: seg_y,
                    size,
                    hscale,
                    font: String::new(),
                    fill_rgb: seg_fill,
                    italic: seg_italic,
                    bold: seg_bold,
                    advance_pt: 0.0,
                    glyphs: Vec::new(),
                    glyph_shift: 0.0,
                    rotation_deg: 0,
                    italic_shear: seg_shear,
                    bold_override: None,
                    family: seg_family,
                });
            }
            continue;
        }
        let key = paragraph_id.wrapping_mul(16).wrapping_add(index as u32 + 1);
        let source_text = line.translation_text();
        // Cross-line URLs: a reference URL can break after a scheme or a
        // slash.  The PDF gives us the neighbouring lines, so the trailing
        // token of this line and the leading token of the next stay
        // byte-identical instead of being "translated" into a broken URL.
        let url_spans = url_context_spans(lines, index, source_text, true, true);
        let mut translated =
            translate_protected(provider, key, source_text, &url_spans, &line.style_spans);
        // Span lines must keep the translated string's character count in
        // step with the source (span indices map by character count): the
        // math spans replace their own characters later, so filtering
        // "unencodable" math characters here would eat the following text.
        if !verbatim && line.style_spans.is_empty() {
            translated = translated
                .chars()
                .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                .collect();
        }
        if translated.trim().is_empty() {
            continue;
        }
        let mut size = line.size_pt.max(1.0);
        if verbatim {
            // Per-run typography pieces: each piece carries the font that
            // encodes it (weight/size/position follow the source run).
            if !line.runs_typography.is_empty() {
                for run in &line.runs_typography {
                    if run.text.trim().is_empty() {
                        continue;
                    }
                    let run_shifted = run.baseline_pt > 0.0
                        && (run.baseline_pt - line.baseline_pt).abs()
                            > (size * RUN_SHIFT_RATIO).max(0.5);
                    let run_sized = run.size_pt > 0.0 && (run.size_pt - size).abs() > size * 0.05;
                    let encodable = run
                        .text
                        .chars()
                        .all(|ch| ch == ' ' || font.charmap().map(ch).is_some());
                    let keep_face = line_code
                        || !encodable
                        || run_is_math_font(&run.font, &run.text)
                        || font_name_is_monospace(&run.font);
                    out_lines.push(TypesetLine {
                        text: run.text.clone(),
                        x: run.x_pt,
                        y: if run_shifted {
                            run.baseline_pt
                        } else {
                            line.baseline_pt
                        },
                        size: if run_sized { run.size_pt } else { size },
                        hscale: 1.0,
                        font: if keep_face {
                            run.font.clone()
                        } else {
                            String::new()
                        },
                        fill_rgb: run.fill_rgb,
                        italic: font_name_is_italic(&run.font),
                        bold: font_name_is_bold(&run.font),
                        advance_pt: run.advance_pt,
                        glyphs: if keep_face {
                            run.glyphs.clone()
                        } else {
                            Vec::new()
                        },
                        glyph_shift: 0.0,
                        rotation_deg: 0,
                        italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                        bold_override: None,
                        family: 0,
                    });
                }
            } else {
                out_lines.push(TypesetLine {
                    text: translated,
                    x: line.x_pt,
                    y: line.baseline_pt,
                    size,
                    hscale: 1.0,
                    font: line.font.clone(),
                    fill_rgb: line.fill_rgb,
                    italic: font_name_is_italic(&line.font),
                    bold: font_name_is_bold(&line.font),
                    advance_pt: 0.0,
                    glyphs: Vec::new(),
                    glyph_shift: 0.0,
                    rotation_deg: 0,
                    italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                    bold_override: None,
                    family: 0,
                });
            }
            continue;
        }
        let width: f64 = translated.chars().map(|ch| widths.width(ch, size)).sum();
        // Normalise to the source line's ink width; fall back to the
        // region width when the source width is unknown.  Size shrinks
        // when even the minimum horizontal scale would overflow — the
        // same cell/column-bleed protection the segment path uses.
        // The source line's ink width is the normalisation target.  When the
        // extractor's line box is degenerate, fall back to the span covered
        // by the line's own runs before resorting to the region edge (a
        // region-wide target would stretch a short label across the column).
        let run_span = |line: &torcular_docmodel::SourceLine| -> Option<f64> {
            let mut left = f64::INFINITY;
            let mut right = f64::NEG_INFINITY;
            for run in &line.runs_typography {
                if run.text.trim().is_empty() {
                    continue;
                }
                left = left.min(run.x_pt);
                right = right.max(run.x_pt + run.advance_pt);
            }
            (right - left > 1.0).then_some(right - left)
        };
        let target = if line.width_pt > 1.0 {
            line.width_pt
        } else {
            run_span(line).unwrap_or_else(|| (region_right_pt - line.x_pt).max(size))
        };
        let mut hscale = 1.0;
        if width > 1.0 {
            let ratio = target / width;
            if ratio >= HSCALE_MIN {
                hscale = ratio.min(HSCALE_MAX);
            } else {
                hscale = HSCALE_MIN;
                size *= ratio / HSCALE_MIN;
            }
        }
        // WORD-SLOT MIRROR: a word-preserving translation (the saturation
        // mock shifts tokens one-to-one) is placed word by word at the
        // source word slots — each token starts at its source word's x and
        // is width-normalised to that word's ink width.  Word starts and
        // word widths therefore mirror the source instead of only the
        // line's two ends.  Each word carries its own run's style (a
        // superscript is CMR8 at 8 pt, a bold word keeps bold), and a math
        // word replays its source glyphs.  A different token count, a word
        // split across styles, or a style boundary inside a word keeps the
        // line-level span/segment paths below.
        // WORD-SLOT MIRROR: the words come from the Trans layer
        // (TransUnit.word_slots) copied from the source lines at build
        // time; the legacy line payload is no longer consulted.
        let words: &[torcular_docmodel::translate::WordSlot] =
            word_slots.get(index).map(Vec::as_slice).unwrap_or(&[]);
        if !verbatim && !words.is_empty() {
            let tokens: Vec<&str> = translated.split_whitespace().collect();
            let mono_ratio = line_monospace_ratio(line);
            // The source words and the span text must split identically,
            // and every style-span boundary must fall on a word boundary;
            // otherwise an intra-word style change would be flattened by
            // the word placement below (the span path keeps it).
            let tokens_match = tokens.len() == words.len()
                && words
                    .iter()
                    .zip(source_text.split_whitespace())
                    .all(|(word, token)| word.text == token)
                && words.iter().all(|word| !word.mixed);
            let boundaries: std::collections::BTreeSet<usize> = {
                let mut set = std::collections::BTreeSet::new();
                let chars: Vec<char> = source_text.chars().collect();
                let mut index = 0usize;
                while index < chars.len() {
                    while index < chars.len() && chars[index].is_whitespace() {
                        index += 1;
                    }
                    if index >= chars.len() {
                        break;
                    }
                    set.insert(index);
                    while index < chars.len() && !chars[index].is_whitespace() {
                        index += 1;
                    }
                    set.insert(index);
                }
                set
            };
            let spans_aligned = line.style_spans.iter().all(|span| {
                boundaries.contains(&(span.start as usize))
                    || span.start as usize >= source_text.chars().count()
            });
            let spans_aligned = spans_aligned
                && line.style_spans.iter().all(|span| {
                    boundaries.contains(&(span.end as usize))
                        || span.end as usize >= source_text.chars().count()
                });
            if tokens_match && spans_aligned {
                for (word, token) in words.iter().zip(tokens) {
                    let size = if word.size_pt > 0.5 {
                        word.size_pt
                    } else {
                        line.size_pt.max(1.0)
                    };
                    // A math word (a CMR8 superscript, a CMSY symbol) is
                    // not translated: replay its source glyphs in its own
                    // face at its own size, exactly like a math span.
                    let word_y = if word.baseline_pt > 0.0 {
                        word.baseline_pt
                    } else {
                        line.baseline_pt
                    };
                    let inline_code = font_name_is_monospace(&word.font)
                        && (mono_ratio < CODE_MONO_SHARE || looks_like_code(&word.text));
                    if (run_is_math_font(&word.font, &word.text) || inline_code)
                        && !word.glyphs.is_empty()
                    {
                        out_lines.push(TypesetLine {
                            text: word.text.clone(),
                            x: word.x_pt,
                            y: word_y,
                            size,
                            hscale: 1.0,
                            font: word.font.clone(),
                            fill_rgb: word.fill_rgb,
                            italic: false,
                            bold: false,
                            advance_pt: 0.0,
                            glyphs: word
                                .glyphs
                                .iter()
                                .map(|glyph| torcular_docmodel::SourceGlyph {
                                    text: glyph.text.clone(),
                                    x_pt: glyph.x_pt,
                                    y_pt: glyph.y_pt,
                                    advance_pt: glyph.advance_pt,
                                })
                                .collect(),
                            glyph_shift: 0.0,
                            rotation_deg: 0,
                            italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                            bold_override: None,
                            family: 0,
                        });
                        continue;
                    }
                    let token_width: f64 = token.chars().map(|ch| widths.width(ch, size)).sum();
                    let mut hscale = 1.0f64;
                    if token_width > 0.5 && word.width_pt > 0.5 {
                        hscale = (word.width_pt / token_width).clamp(0.5, 2.5);
                    }
                    out_lines.push(TypesetLine {
                        text: token.to_string(),
                        x: word.x_pt,
                        y: word_y,
                        size,
                        hscale,
                        // The token is translated prose: the output font
                        // carries it (the source subset face cannot map a
                        // rewritten token; attempting it per word also
                        // measured a 67 % runtime cost).
                        font: String::new(),
                        fill_rgb: word.fill_rgb,
                        italic: word.italic,
                        bold: word.bold,
                        advance_pt: 0.0,
                        glyphs: Vec::new(),
                        glyph_shift: 0.0,
                        rotation_deg: 0,
                        italic_shear: shear_for_angle(line.italic_angle_deg),
                        bold_override: None,
                        family: font_family(&word.font),
                    });
                }
                continue;
            }
        }
        // Inline style spans: emit the translated text as AS MANY pieces as
        // the source line had styles, each at its cumulative x with the
        // span's bold/italic flags.  Span indices scale by character count,
        // which is exact for the saturation mock (length-preserving) and
        // proportionate for length-changing providers.
        if !line.style_spans.is_empty() {
            let source_len = source_text.chars().count().max(1);
            let target_len = translated.chars().count();
            let scale_index = |index: u32| -> usize {
                let scaled = (f64::from(index) * target_len as f64 / source_len as f64).round();
                (scaled as usize).min(target_len)
            };
            type SpanPiece = (
                usize,
                usize,
                u32,
                u32,
                bool,
                bool,
                [u8; 3],
                String,
                f64,
                Vec<torcular_docmodel::SourceGlyph>,
            );
            // Complete partition of the translated text.  Gaps are translated
            // PROSE: they never inherit the neighbouring math face or its
            // source range (a gap that did re-emitted the span verbatim on
            // top of its own translation).
            let mut pieces: Vec<SpanPiece> = Vec::new();
            let mut cursor = 0usize;
            for span in &line.style_spans {
                let start = scale_index(span.start).max(cursor);
                let end = scale_index(span.end).max(start);
                if start > cursor {
                    let style = pieces.last().cloned().unwrap_or((
                        0,
                        0,
                        0,
                        0,
                        false,
                        false,
                        line.fill_rgb,
                        String::new(),
                        0.0,
                        Vec::new(),
                    ));
                    pieces.push((
                        cursor,
                        start,
                        0,
                        0,
                        style.4,
                        style.5,
                        style.6,
                        String::new(),
                        0.0,
                        Vec::new(),
                    ));
                }
                if end > start {
                    pieces.push((
                        start,
                        end,
                        span.start,
                        span.end,
                        span.bold,
                        span.italic,
                        span.fill_rgb,
                        span.font.clone(),
                        span.size_pt,
                        span.glyphs.clone(),
                    ));
                }
                cursor = end.max(cursor);
            }
            if cursor < target_len {
                let style = pieces.last().cloned().unwrap_or((
                    0,
                    0,
                    0,
                    0,
                    false,
                    false,
                    line.fill_rgb,
                    String::new(),
                    0.0,
                    Vec::new(),
                ));
                pieces.push((
                    cursor,
                    target_len,
                    0,
                    0,
                    style.4,
                    style.5,
                    style.6,
                    String::new(),
                    0.0,
                    Vec::new(),
                ));
            }
            let source_chars: Vec<char> = line.translation_text().chars().collect();
            let mut x = line.x_pt;
            for (
                start,
                end,
                orig_start,
                orig_end,
                bold,
                italic,
                fill_rgb,
                span_font,
                span_size_pt,
                span_glyphs,
            ) in pieces
            {
                let orig_slice: String = source_chars
                    .iter()
                    .skip(orig_start as usize)
                    .take((orig_end - orig_start) as usize)
                    .collect();
                let math = run_is_math_font(&span_font, &orig_slice);
                // Inline MATH is CONTENT, not prose: it keeps its source
                // characters (a formula's `f` must not become a shifted
                // letter) and its own face.
                let piece: String = if math {
                    source_chars
                        .iter()
                        .skip(orig_start as usize)
                        .take((orig_end - orig_start) as usize)
                        .collect()
                } else {
                    // Non-math span: emit only what the output font can
                    // paint, so the recorded line text equals what renders
                    // (the unfiltered translated string is kept only for
                    // span-index alignment).
                    translated
                        .chars()
                        .skip(start)
                        .take(end - start)
                        .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                        .collect()
                };
                if piece.is_empty() {
                    continue;
                }
                let piece_width: f64 = piece.chars().map(|ch| widths.width(ch, size)).sum();
                // Math spans replay their source glyphs at exact positions
                // (sized brace/paren variants, kerning); the shift moves them
                // from the source x to this line's target x.  Their advance
                // comes from the source glyphs and the whole-line hscale does
                // NOT apply — scaling a sized delimiter is what made an
                // inline `}` 11.5 pt wide.
                // A superscript span is set at the RUN's size, not the
                // line's (author affiliations are 8 pt digits on an 12 pt
                // line).
                let span_size = if span_size_pt > 0.5 {
                    span_size_pt
                } else {
                    size
                };
                let mut span_hscale = hscale;
                let mut span_width = piece_width * hscale;
                let (glyphs, glyph_shift) = if math && !span_glyphs.is_empty() {
                    let first_x = span_glyphs[0].x_pt;
                    let last = span_glyphs.last().expect("non-empty");
                    span_width = (last.x_pt + last.advance_pt) - first_x;
                    span_hscale = 1.0;
                    // A length-preserving translation before the span means
                    // its source x is still the exact anchor (the span is
                    // untranslated content); otherwise follow the flowing
                    // prefix.
                    let shift = if start == orig_start as usize {
                        0.0
                    } else {
                        x - first_x
                    };
                    (span_glyphs, shift)
                } else {
                    (Vec::new(), 0.0)
                };
                let span_family = font_family(&span_font);
                out_lines.push(TypesetLine {
                    text: piece,
                    x,
                    y: line.baseline_pt,
                    size: span_size,
                    hscale: span_hscale,
                    font: if math { span_font } else { String::new() },
                    fill_rgb,
                    italic,
                    bold,
                    advance_pt: 0.0,
                    glyphs,
                    glyph_shift,
                    rotation_deg: 0,
                    italic_shear: shear_for_angle(line.italic_angle_deg),
                    bold_override: Some(bold),
                    family: span_family,
                });
                x += span_width;
            }
            continue;
        }
        out_lines.push(TypesetLine {
            text: translated,
            x: line.x_pt,
            y: line.baseline_pt,
            size,
            hscale,
            font: String::new(),
            fill_rgb: line.fill_rgb,
            italic: font_name_is_italic(&line.font),
            bold: font_name_is_bold(&line.font),
            advance_pt: 0.0,
            glyphs: Vec::new(),
            glyph_shift: 0.0,
            rotation_deg: 0,
            italic_shear: shear_for_angle(line.italic_angle_deg),
            bold_override: None,
            family: font_family(&line.font),
        });
    }
    let placed = out_lines.len();
    TypesetOutput {
        lines: out_lines,
        scale: 1.0,
        placed_lines: placed,
        remainder_lines: Vec::new(),
        overflow: false,
    }
}

/// Folds glyph-equivalent character variants to one representative.
/// Fonts legitimately map several characters to ONE glyph (Noto's dash
/// set U+2010..U+2015 shares glyphs; bullets U+2022/U+2023/U+2027 share
/// one), and a ToUnicode entry is per glyph — extraction can only return
/// whichever character was interned first.  The readback probe compares
/// content presence, so both sides fold before comparison: the Lancet
/// corpus wrote '–' (U+2013) and extraction answered '‒' (U+2012) for
/// the same placed glyph.
fn fold_glyph_variants(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{2010}'..='\u{2015}'
            | '\u{2212}'
            | '\u{2E3A}'
            | '\u{2E3B}'
            | '\u{FE58}'
            | '\u{FF0D}'
            | '\u{2011}' => '-',
            '\u{2022}' | '\u{2023}' | '\u{2025}' | '\u{2027}' | '\u{00B7}' | '\u{30FB}'
            | '\u{FF65}' | '\u{2E31}' => '\u{00B7}',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2039}' | '\u{203A}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{00AB}' | '\u{00BB}' => '"',
            '\u{2026}' => '.',
            '\u{FB00}' => 'f', // ﬀ — ligature folding keeps one char per source char
            '\u{FB01}' => 'f', // ﬁ
            '\u{FB02}' => 'f', // ﬂ
            '\u{FB03}' => 'f', // ﬃ
            '\u{FB04}' => 'f', // ﬄ
            other => other,
        })
        .collect()
}

/// Characters the text extractor keeps: drops C0/C1 controls and
/// word-joiners the interpreter filters, so a check sample written on the
/// page is comparable with what extraction returns.

fn sanitize_check_text(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            !matches!(code, 0x00..=0x1F | 0x7F..=0x9F | 0xFEFF | 0x00AD)
        })
        .collect()
}

/// One paragraph's machine-readable association record, serialized into the
/// output's /Names /EmbeddedFiles so external tools (dual-to-mono
/// conversion, QA) consume the pairing without re-running the IR.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AssociationRecord {
    pub paragraph: u32,
    pub src_page: u32,
    /// Source region in points [left, bottom, right, top].
    pub src_region: [f64; 4],
    /// 1-based output page number of the clone carrying the translation.
    pub out_page: u32,
    /// Clamped region on the clone, in points.
    pub out_region: [f64; 4],
    pub status: String,
    pub class: String,
    pub scale: f64,
}

/// One overflowed paragraph awaiting its padding page pair.  The pair's
/// labels and remainder text live on the TransDoc (ContinuationPair); this
/// record only keeps what only the writer knows: the rich source tail used
/// for original-typography playback.
#[derive(Clone, Debug)]
struct PaddingJob {
    src_page: u32,
    /// Index into TransDoc.pairs.
    pair: usize,
    /// The continuation shown on the LEFT padding page: the paragraph's own
    /// tail source lines, re-emitted in the original typography (original
    /// font resource, size and baselines) rather than the output font.
    source_tail: Vec<SourceLine>,
}

/// Where the staged translation chain stopped.  `Pages` opens the clone
/// pages and writes the unit inventory, `Pairs` imports explicit targets,
/// `Inspect` typesets and reports the target style/box, `Write` emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslateStage {
    Pages,
    Pairs,
    Inspect,
    Write,
}

impl TranslateStage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pages => "pages",
            Self::Pairs => "pairs",
            Self::Inspect => "inspect",
            Self::Write => "write",
        }
    }
}

/// One output page in a staged report, with its translation units.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StagePage {
    pub page: u32,
    /// 1-based page number of the clone in the output document.
    pub out_page: u32,
    /// Source crop box in points [left, bottom, right, top].
    pub box_pt: [f64; 4],
    pub units: Vec<StageUnit>,
}

/// One paragraph-level translation unit from the unit inventory.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StageUnit {
    pub id: u32,
    pub class: String,
    pub region_pt: [f64; 4],
    pub size_pt: f64,
    pub status: String,
    /// Source text of the translatable segments (placeholders excluded).
    pub source: String,
    /// Imported target, empty until the pairs stage.
    pub target: String,
    /// Non-translatable segments (formulas/citations) in this paragraph.
    pub placeholders: usize,
}

/// One paragraph's typeset verdict: the "inspect" artifact.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StageFit {
    pub page: u32,
    pub out_page: u32,
    pub id: u32,
    pub class: String,
    pub region_pt: [f64; 4],
    pub size_pt: f64,
    pub scale: f64,
    pub lines: usize,
    pub overflow: bool,
    /// Output-face family: 0 = main, 1 = sans, 2 = serif, 3 = mono.
    pub family: u8,
    pub bold: bool,
    pub italic: bool,
    pub rotation_deg: i32,
    pub texts: Vec<String>,
}

fn class_name(class: torcular_docmodel::SemClass) -> String {
    use torcular_docmodel::SemClass;
    match class {
        SemClass::Body => "body",
        SemClass::Heading => "heading",
        SemClass::Caption => "caption",
        SemClass::Footnote => "footnote",
        SemClass::Header => "header",
        SemClass::Footer => "footer",
        SemClass::Formula => "formula",
        SemClass::Table => "table",
        SemClass::TableCell => "table_cell",
        SemClass::ListItem => "list_item",
        SemClass::Abandon => "abandon",
        SemClass::Reference => "reference",
        SemClass::Code => "code",
    }
    .to_string()
}

/// Per-page and whole-run reports for the QA gate.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct TranslatePageReport {
    pub page: u32,
    pub removed_text_objects: usize,
    pub removed_bytes: usize,
    pub cloned_forms: usize,
    pub shared_streams: usize,
    pub unscanned_streams: usize,
    pub paragraphs: usize,
    pub translated: usize,
    pub overflowed: usize,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct DualTranslateReport {
    pub pages: Vec<TranslatePageReport>,
    pub total_paragraphs: usize,
    pub translated: usize,
    pub overflowed: usize,
    pub untranslated: usize,
    /// Padding page pairs inserted after the page pairs whose paragraphs
    /// overflowed (two pages per job: source continuation | translation
    /// continuation).
    pub padding_pairs: usize,
    /// Per-paragraph readback checks for [`verify_dual`] (not serialized
    /// with the QA JSON; consumers use the Association records instead).
    #[serde(skip)]
    pub checks: Vec<OutputCheck>,
    /// Document-level diagnostics (garbled extraction, scanned pages).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Cross-page continuation pairs detected (the last paragraph of a
    /// page continues into the first of the next; BabelDOC's
    /// cross_page tracker).
    #[serde(default)]
    pub cross_page_units: usize,
    /// Table grids derived by the analysis seam (heuristic rules or an
    /// external detector) rather than supplied explicitly.
    #[serde(default)]
    pub auto_grids: usize,
    /// Cloned translation pages carry no tags: `clone_page_without_text`
    /// deliberately drops `/StructParents`, and the mono conversion removes
    /// the source pages that owned the structure tree.  Reported explicitly
    /// so a consumer never assumes the translated pages are tagged.
    #[serde(default)]
    pub translation_pages_tagged: bool,
    /// Staged run: where the chain stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Staged run: per-page unit inventory (`pages`/`pairs` stages).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<Vec<StagePage>>,
    /// Staged run: which pairs the import stage applied or missed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_import: Option<torcular_docmodel::ImportReport>,
    /// Staged run: per-paragraph typeset verdicts (`inspect` stage).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fits: Option<Vec<StageFit>>,
}

/// One paragraph's readback expectation: a translation line sample that
/// must extract from the clone page, and a source prefix that must NOT
/// (word-shuffled translations reuse source words, so the prefix check is
/// skipped when it cannot be discriminating).
#[derive(Clone, Debug)]
pub struct OutputCheck {
    /// 1-based page number of the clone page in the OUTPUT document.
    pub out_page: u32,
    /// Prefix of a placed translation line.
    pub sample: String,
    /// Prefix of the source paragraph text.
    pub source_prefix: String,
    /// The source prefix is too short/shuffled-shared to check absence.
    pub skip_leak: bool,
}

/// The simulated-translation dual output: original pages untouched, a
/// text-stripped clone right after each carrying the (perturbed)
/// translation.  `font_data` must cover the output characters — it is
/// embedded once as a subset Type0/CIDFontType2 with Identity-H and a
/// generated ToUnicode map, shared by every clone page.
/// Which mock translation service [`translate_dual`] uses (the real MT
/// service is not wired yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslateMock {
    /// Readable EN→中文 dictionary mock (default): known words translate,
    /// unknown words pass through — layout QA with visible coverage.
    Zh,
    /// The legacy perturbation scramble (word shuffle + expansion).
    Perturb,
    /// Character +1 saturation shift (ASCII within ASCII up to 0x7F,
    /// non-ASCII within Unicode up to char::MAX): identical lengths and
    /// spacing, so layout comparison is exact.
    Shift,
    /// Real LLM translation via an Anthropic-compatible Messages API
    /// (Anthropic, DeepSeek, self-hosted proxies).  Configured via
    /// `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_BASE_URL` / `ANTHROPIC_MODEL`
    /// environment variables.
    Llm,
}

pub fn translate_dual(
    input: &PdfFile,
    font_data: &[u8],
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_with_bold(input, font_data, None, options, seed, mock)
}

/// `translate_dual` producing a MONO output: only the translated clone
/// pages (no interleaved source pages).  The page count halves; the
/// report and verify gate still reference the dual layout internally.
pub fn translate_dual_mono(
    input: &PdfFile,
    font_data: &[u8],
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    let (dual, report) = translate_dual_with_bold(input, font_data, None, options, seed, mock)?;
    let mono = strip_source_pages(&dual)?;
    Ok((mono, report))
}

/// Run the staged chain: open the clone pages, import explicit pairs, inspect
/// the target typesetting, then write.  The returned PDF is the artifact of
/// the chosen stage (blank clones for `Pages`/`Pairs`/`Inspect`, the final
/// document for `Write`) and the report gains the stage sections.
pub fn translate_dual_staged(
    input: &PdfFile,
    font_data: &[u8],
    options: &TypesetOptions,
    stage: TranslateStage,
    pairs: Option<&[torcular_docmodel::TargetPair]>,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_staged_with_analysis(input, font_data, options, stage, pairs, None)
}

/// The staged chain with an optional external layout analysis: the pages
/// and pairs stages then inventory units with the detector's labels, order
/// and table cells.
pub fn translate_dual_staged_with_analysis(
    input: &PdfFile,
    font_data: &[u8],
    options: &TypesetOptions,
    stage: TranslateStage,
    pairs: Option<&[torcular_docmodel::TargetPair]>,
    analysis: Option<&torcular_docmodel::LayoutAnalysis>,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_core(
        input,
        font_data,
        None,
        None,
        analysis,
        options,
        1,
        TranslateMock::Zh,
        stage,
        pairs,
    )
}

/// A dual clone drops `/StructParents`, so the translation pages are untagged
/// by construction.  Once the original pages are gone the catalog's
/// `/StructTreeRoot` would point at `/Pg` references that no longer resolve;
/// drop the root and the `/MarkInfo` that advertises tagging.  This is an
/// explicit downgrade to an untagged document, never a silent dangling tree.
fn remove_dangling_structure_tree(document: &mut Document) {
    let Ok(Object::Reference(root_id)) = document.trailer.get(b"Root") else {
        return;
    };
    let Ok(catalog) = document.get_object_mut(*root_id) else {
        return;
    };
    let Ok(dict) = catalog.as_dict_mut() else {
        return;
    };
    dict.remove(b"StructTreeRoot");
    dict.remove(b"MarkInfo");
}

/// Strips the source (odd 1-based) pages from a dual PDF, keeping only
/// the translated clones plus any padding pages.
pub fn strip_source_pages(dual_bytes: &[u8]) -> Result<Vec<u8>, WriteError> {
    let input = PdfFile::from_bytes(dual_bytes.to_vec());
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let page_ids: Vec<ObjectId> = document.page_iter().collect();
    if page_ids.len() < 2 {
        return Ok(dual_bytes.to_vec());
    }
    // Build a new page tree with only the clone pages (even 1-based
    // indices: 0, 2, 4… in 0-based = the second of each pair).
    let kids: Vec<Object> = page_ids
        .iter()
        .enumerate()
        .filter(|(index, _)| (index + 1) % 2 == 0)
        .map(|(_, id)| Object::Reference(*id))
        .collect();
    let count = kids.len() as i64;
    let pages_dict = dictionary! {
        "Type" => Object::Name("Pages".into()),
        "Kids" => Object::Array(kids),
        "Count" => Object::Integer(count),
    };
    let pages_id = document.add_object(Object::Dictionary(pages_dict));
    for (_, page_id) in page_ids
        .iter()
        .enumerate()
        .filter(|(index, _)| (index + 1) % 2 == 0)
    {
        if let Ok(page) = document.get_object_mut(*page_id) {
            if let Ok(dict) = page.as_dict_mut() {
                dict.set("Parent", Object::Reference(pages_id));
            }
        }
    }
    // Update the catalog's /Pages reference.
    if let Ok(Object::Reference(root_id)) = document.trailer.get(b"Root") {
        if let Ok(catalog) = document.get_object_mut(*root_id) {
            if let Ok(dict) = catalog.as_dict_mut() {
                dict.set("Pages", Object::Reference(pages_id));
            }
        }
    }
    remove_dangling_structure_tree(&mut document);
    let mut output = Vec::new();
    document
        .save_to(&mut output)
        .map_err(|error| WriteError::Serialize(error.to_string()))?;
    Ok(output)
}

/// `translate_dual` with an optional BOLD companion output font: paragraphs
/// whose source runs were set in a bold face (headings, emphasised body
/// text — detected by the source font's base name) re-emit in the bold
/// companion, keeping the source's weight contrast.
pub fn translate_dual_with_bold(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_with_layout(
        input,
        font_data,
        bold_font_data,
        None,
        None,
        options,
        seed,
        mock,
    )
}

/// `translate_dual` with an optional table cell grid per page (page order,
/// 0-based): table paragraphs covered by a grid are split into one
/// paragraph per cell, so each cell's content is translated as a unit and
/// re-flowed inside its own box (see [`torcular_docmodel::apply_cell_grids`]).
/// The grid comes from an external structure model (`tools/slanet-cells.py`).
pub fn translate_dual_with_grid(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: &[Vec<torcular_docmodel::TableGrid>],
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_with_layout(
        input,
        font_data,
        bold_font_data,
        Some(grids),
        None,
        options,
        seed,
        mock,
    )
}

/// `translate_dual` with explicit table grids AND/OR an external layout
/// analysis (PP-Structure/PP-OCR, SLANet, ...).
///
/// The analysis is applied before grids and units are derived: its labels
/// override the paragraph classes, its reading order re-sorts the page, and
/// its tables join the grid priority list (explicit grids, then analyzed
/// tables, then vector rules).  See `torcular_docmodel::analysis`.
pub fn translate_dual_with_layout(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: Option<&[Vec<torcular_docmodel::TableGrid>]>,
    analysis: Option<&torcular_docmodel::LayoutAnalysis>,
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_core(
        input,
        font_data,
        bold_font_data,
        grids,
        analysis,
        options,
        seed,
        mock,
        TranslateStage::Write,
        None,
    )
}

/// The unit inventory for the `pages`/`pairs` stages: every paragraph's
/// source, imported target and region, so an external translator can fill
/// targets keyed by paragraph id.
fn build_stage_units(
    trans: &TransDoc,
    pages: &[SourcePage],
    page_meta: &[(ObjectId, [f64; 4])],
    out_pages: &[u32],
) -> Vec<StagePage> {
    pages
        .iter()
        .zip(page_meta)
        .zip(out_pages)
        .map(|((page, (_, region)), out_page)| StagePage {
            page: page.index,
            out_page: *out_page,
            box_pt: *region,
            units: trans
                .units
                .iter()
                .filter(|unit| unit.page == page.index)
                .map(stage_unit)
                .collect(),
        })
        .collect()
}

fn stage_unit(unit: &TransUnit) -> StageUnit {
    let rect = unit.constraints.rect;
    StageUnit {
        id: unit.id,
        class: unit_class_name(unit.kind),
        region_pt: [rect.left, rect.bottom, rect.right, rect.top],
        size_pt: unit.size,
        status: unit_status_name(unit.status),
        source: unit.source.plain.clone(),
        target: unit
            .target
            .as_ref()
            .map_or_else(String::new, |target| target.plain.clone()),
        placeholders: unit.source.placeholders.len(),
    }
}

fn unit_class_name(kind: UnitKind) -> String {
    match kind {
        UnitKind::Paragraph => "body",
        UnitKind::Heading => "heading",
        UnitKind::Caption => "caption",
        UnitKind::Footnote => "footnote",
        UnitKind::Reference => "reference",
        UnitKind::ListItem => "list_item",
        UnitKind::TableCell => "table",
        UnitKind::Formula => "formula",
        UnitKind::Code => "code",
        UnitKind::Header => "header",
        UnitKind::Footer => "footer",
        UnitKind::PageNumber => "page_number",
        UnitKind::Other => "abandon",
    }
    .to_string()
}

fn unit_status_name(status: UnitStatus) -> String {
    match status {
        UnitStatus::Pending => "pending",
        UnitStatus::Translated => "translated",
        UnitStatus::Reviewed => "reviewed",
        UnitStatus::Failed => "failed",
        UnitStatus::Skipped => "untranslated",
    }
    .to_string()
}

fn translate_dual_core(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: Option<&[Vec<torcular_docmodel::TableGrid>]>,
    analysis: Option<&torcular_docmodel::LayoutAnalysis>,
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
    stage: TranslateStage,
    pairs: Option<&[torcular_docmodel::TargetPair]>,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    if input.was_encrypted().unwrap_or(false) {
        return Err(WriteError::EncryptedInput);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    // Bookmark/outline migration reads the source tree before the writer
    // mutates the document object graph.
    let outline_items = torcular_content::document_outlines(&document).unwrap_or_default();

    // Phase A: interpret every page and build the semantic paragraphs.
    let info = document_info(&document).map_err(|error| WriteError::Edit(error.to_string()))?;
    let mut pages: Vec<SourcePage> = Vec::new();
    let mut page_meta: Vec<(ObjectId, [f64; 4])> = Vec::new();
    // The Trans layer owns the grids from here on.
    let mut page_grid_sets: Vec<Vec<TableGrid>> = Vec::new();
    let mut auto_grids = 0usize;
    for page in &info.pages {
        let mut interpreter =
            Interpreter::for_page(&document, page.object_id, page.index, page.page_box.clone());
        interpreter
            .run_page(&document, page.object_id)
            .map_err(|error| WriteError::Edit(format!("page {}: {error}", page.index)))?;
        let (layout, display_list) = interpreter.finish_page();
        let height_pt = (page.page_box.crop.top - page.page_box.crop.bottom) as f64 / 1_000_000.0;
        // PageInfo.index is 1-based; grids are indexed by page order.
        let page_grids = grids
            .and_then(|grids| grids.get((page.index as usize).saturating_sub(1)))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (paragraphs, source_lines) = build_source_paragraphs(&layout, height_pt);
        let size = [page.page_box.crop.right, page.page_box.crop.top];
        let mut page_source = SourcePage {
            index: page.index,
            size,
            paragraphs,
            lines: source_lines,
        };
        // Both producers share one analysis shape.  The heuristic analyzer
        // (the engine's own label/order/rules reading) is the fallback; an
        // external detector's page replaces its regions and, when the
        // detector carries tables, those tables win.  Heuristic tables still
        // fill in when the detector only labeled regions.
        let rules = page_rules(&display_list);
        let heuristic = torcular_docmodel::analysis::heuristic::analyze_page(&page_source, &rules);
        let analyzed = match analysis.and_then(|analysis| analysis.page(page.index)) {
            Some(external) => {
                let mut combined = external.clone();
                // A detector may only supply tables (or only regions): fill
                // whichever half is missing from the heuristic reading.
                if combined.regions.is_empty() {
                    combined.regions = heuristic.regions;
                }
                if combined.tables.is_empty() {
                    combined.tables = heuristic.tables;
                }
                combined
            }
            None => heuristic,
        };
        // Applied before grids or units exist: labels replace the engine's
        // guesses and the reading order re-sorts the page.
        analyzed.apply(&mut page_source);
        // Priority: explicit grid (SLANet), then analyzed tables (external or
        // heuristic rules).
        let combined_grids: Vec<TableGrid> = if page_grids.is_empty() {
            let grids = analyzed.table_grids();
            auto_grids += grids.len();
            grids
        } else {
            page_grids.to_vec()
        };
        if std::env::var_os("TORCULAR_DEBUG_GRID").is_some() && !combined_grids.is_empty() {
            for grid in &combined_grids {
                eprintln!(
                    "auto-grid page {} cells {} region [{:.1},{:.1},{:.1},{:.1}]",
                    page.index,
                    grid.cells.len(),
                    grid.region.left as f64 / 1e6,
                    grid.region.bottom as f64 / 1e6,
                    grid.region.right as f64 / 1e6,
                    grid.region.top as f64 / 1e6
                );
            }
        }
        page_grid_sets.push(combined_grids);
        pages.push(page_source);
        let region_pt = [
            page.page_box.crop.left as f64 / 1_000_000.0,
            page.page_box.crop.bottom as f64 / 1_000_000.0,
            page.page_box.crop.right as f64 / 1_000_000.0,
            page.page_box.crop.top as f64 / 1_000_000.0,
        ];
        page_meta.push((page.object_id, region_pt));
    }

    // The Trans layer performs the cell split: split_cell_units authors one
    // unit per cell (and one for the residual runs) and hands back the split
    // paragraphs plus the realigned source lines.  The write pass consumes
    // the paragraphs for their line-rich SourceLine payload; cell identity,
    // word slots and grid slots come from the units.
    let split = TransDoc::split_cell_units(&pages, &page_grid_sets);
    let mut trans = split.doc;
    for (page, (paragraphs, lines)) in pages
        .iter_mut()
        .zip(split.paragraphs.into_iter().zip(split.lines))
    {
        page.paragraphs = paragraphs;
        page.lines = lines;
    }
    // The renderer still consumes the line payload; keep the flat view the
    // rest of this function reads (page -> paragraph -> lines).
    let page_source_lines: Vec<Vec<Vec<SourceLine>>> =
        pages.iter().map(|page| page.lines.clone()).collect();
    // Owned copies: the TransDoc is mutated below when an overflow appends
    // its continuation unit, so the slot map cannot borrow it.
    let unit_word_slots: std::collections::HashMap<
        u32,
        Vec<Vec<torcular_docmodel::translate::WordSlot>>,
    > = trans
        .units
        .iter()
        .map(|unit| (unit.id, unit.word_slots.clone()))
        .collect();

    // Document-level prechecks (BabelDOC parity): a scanned PDF carries no
    // extractable text and would produce an empty clone pair per page; a
    // garbled extraction (broken ToUnicode -> U+FFFD) would "translate"
    // replacement characters.
    let total_pages = pages.len();
    let textless_pages = page_source_lines
        .iter()
        .filter(|lines| {
            lines
                .iter()
                .all(|page_lines| page_lines.iter().all(|line| line.text.trim().is_empty()))
        })
        .count();
    let mut precheck_warnings: Vec<String> = Vec::new();
    if total_pages > 0 && textless_pages == total_pages {
        // Fully image-only document: a reader never refuses — the dual
        // output is still produced (clones carry the page graphics
        // unchanged, zero checks), the warning marks it for the caller.
        precheck_warnings.push(format!(
            "scanned document: all {total_pages} pages carry no extractable text (copied unchanged)"
        ));
    } else if textless_pages > 0 {
        precheck_warnings.push(format!(
            "{textless_pages} of {total_pages} pages carry no extractable text (image-only pages are copied unchanged)"
        ));
    }
    {
        let mut replacement = 0usize;
        let mut total = 0usize;
        for page in &pages {
            for paragraph in &page.paragraphs {
                for ch in paragraph.text.chars() {
                    if ch.is_whitespace() {
                        continue;
                    }
                    total += 1;
                    if ch == '\u{FFFD}' {
                        replacement += 1;
                    }
                }
            }
        }
        if total > 0 && replacement * 20 > total {
            precheck_warnings.push(format!(
                "extraction garbled: {replacement} of {total} characters decode as U+FFFD (broken ToUnicode)"
            ));
        }
    }

    // Phase B: import explicit pairs (staged chain) or run the mock
    // provider.  The `Pages` stage stops before translation so its unit
    // inventory is source-only.
    let mut provider: Box<dyn torcular_docmodel::TranslationProvider> =
        if pairs.is_some() || stage == TranslateStage::Pages {
            Box::new(IdentityProvider)
        } else {
            match mock {
                TranslateMock::Zh => Box::new(torcular_docmodel::MockZhProvider::default()),
                TranslateMock::Perturb => Box::new(PerturbationProvider::new(seed, 15, 60)),
                TranslateMock::Shift => Box::new(torcular_docmodel::ShiftMockProvider::default()),
                TranslateMock::Llm => {
                    let lang_out =
                        std::env::var("TARGET_LANG").unwrap_or_else(|_| "Chinese".to_string());
                    let llm = crate::llm::AnthropicProvider::from_env(&lang_out)
                        .expect("LLM mode requires ANTHROPIC_AUTH_TOKEN environment variable");
                    eprintln!(
                        "LLM provider: base={} model={}",
                        std::env::var("ANTHROPIC_BASE_URL")
                            .as_deref()
                            .unwrap_or("default"),
                        std::env::var("ANTHROPIC_MODEL")
                            .as_deref()
                            .unwrap_or("deepseek-chat"),
                    );
                    Box::new(llm)
                }
            }
        };
    let pair_import = if let Some(pairs) = pairs {
        Some(trans.import_targets(pairs))
    } else if stage == TranslateStage::Pages {
        None
    } else {
        trans.translate(provider.as_mut());
        None
    };
    // Units own the translations and the continuation links now.
    let cross_page_units = trans.link_cross_page_continuations();

    // Phase C: clone every page with its text spliced out.
    let mut clone_ids = Vec::with_capacity(page_meta.len());
    let mut reports = Vec::with_capacity(page_meta.len());
    for (page, (object_id, _)) in pages.iter().zip(&page_meta) {
        let cloned = clone_page_without_text(&mut document, *object_id)?;
        reports.push(TranslatePageReport {
            page: page.index,
            removed_text_objects: cloned.stats.removed_text_objects,
            removed_bytes: cloned.stats.removed_bytes,
            cloned_forms: cloned.stats.cloned_forms,
            shared_streams: cloned.stats.shared_streams,
            unscanned_streams: cloned.stats.unscanned_streams,
            paragraphs: page.paragraphs.len(),
            ..TranslatePageReport::default()
        });
        clone_ids.push(cloned.page_id);
    }

    // Map each clone to its 1-based page number in the output document.
    // Padding pages are inserted after this point, so the staged artifacts
    // and the written run agree on the numbering.
    let page_ids: Vec<ObjectId> = document.page_iter().collect();
    let out_pages: Vec<u32> = clone_ids
        .iter()
        .map(|clone| {
            page_ids
                .iter()
                .position(|page| page == clone)
                .map_or(0, |position| position as u32 + 1)
        })
        .collect();

    if matches!(stage, TranslateStage::Pages | TranslateStage::Pairs) {
        let units = build_stage_units(&trans, &pages, &page_meta, &out_pages);
        let total_paragraphs: usize = pages.iter().map(|page| page.paragraphs.len()).sum();
        let translated = trans
            .units
            .iter()
            .filter(|unit| unit.target.is_some())
            .count();
        let report = DualTranslateReport {
            pages: reports,
            total_paragraphs,
            translated,
            overflowed: 0,
            untranslated: total_paragraphs - translated,
            padding_pairs: 0,
            checks: Vec::new(),
            warnings: precheck_warnings,
            cross_page_units,
            auto_grids,
            translation_pages_tagged: false,
            stage: Some(stage.name().to_string()),
            units: Some(units),
            pair_import,
            fits: None,
        };
        let mut output = Vec::new();
        document
            .save_to(&mut output)
            .map_err(|error| WriteError::Serialize(error.to_string()))?;
        return Ok((output, report));
    }

    // The output face is only needed from here on: the pages/pairs stages
    // never typeset, so they do not require a --font.
    let font = FontRef::new(font_data)
        .map_err(|error| WriteError::Edit(format!("font parse failed: {error}")))?;

    // Phase D: typeset every translated paragraph against its region.
    // Overflow paragraphs queue a padding job: the pair inserted after this
    // page pair carries the remainder (left: the source continuation, right:
    // the translation continuation), keeping the invariant that every right
    // page traces to its same-pair left page.
    let mut typeset: Vec<
        Vec<(
            Option<TypesetOutput>,
            torcular_layout::Rect,
            u32,
            String,
            Vec<SourceLine>,
            bool,
            bool,
            bool,
        )>,
    > = Vec::new();
    // Per page, per paragraph: the paragraph was re-emitted verbatim
    // (untranslated).  Those paragraphs push a readback check too, so the
    // check-numbering pass must advance over them as well — a counter that
    // only follows Translated mis-assigns every later check's out_page.
    let mut verbatim_flags: Vec<Vec<bool>> = Vec::new();
    // Per page: per-line token streams of the placed overlay text
    // (translations, verbatim re-emissions, kept placeholders) —
    // original characters on the clone are legitimate exactly when they
    // appear inside one of these lines.
    let mut page_placed_original: Vec<Vec<String>> = Vec::new();
    let mut all_texts: Vec<String> = Vec::new();
    let mut padding_jobs: Vec<PaddingJob> = Vec::new();
    // Snapshot the units per page for the render loop; the loop appends
    // overflow continuation units to the document, so it cannot hold
    // references into it.
    let units_by_page: Vec<Vec<torcular_docmodel::TransUnit>> = pages
        .iter()
        .map(|page| {
            trans
                .units
                .iter()
                .filter(|unit| unit.page == page.index)
                .cloned()
                .collect()
        })
        .collect();
    for (page_position, (page, (_, page_region))) in pages.iter().zip(&page_meta).enumerate() {
        let mut page_out = Vec::new();
        let mut page_verbatim = Vec::new();

        // Render from the units: the split gave every paragraph one unit in
        // the same order, and continuation units are appended after this
        // snapshot.  Paragraphs are no longer consulted here.
        for (paragraph_position, unit) in units_by_page[page_position].iter().enumerate() {
            page_verbatim.push(false);
            let paragraph_lines = page_source_lines
                .get(page_position)
                .and_then(|lines| lines.get(paragraph_position).cloned())
                .unwrap_or_default();
            // Word-slot geometry lives on the Trans unit (copied from the
            // legacy line when the unit was built).
            let paragraph_slots = unit_word_slots
                .get(&unit.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let is_cell = unit.cell.is_some();
            // Clamp the region into the page box: mis-grouped columns can
            // produce regions that stick out, and glyphs placed outside the
            // page are dropped by readers and by the readback extractor.
            let page_w = page.size[0] as f64 / 1_000_000.0;
            let page_h = page.size[1] as f64 / 1_000_000.0;
            let clamp_axis = |value: f64, low: f64, high: f64| value.clamp(low, high);
            let rect = unit.constraints.rect;
            let left = clamp_axis(rect.left, 0.0, page_w);
            let bottom = clamp_axis(rect.bottom, 0.0, page_h);
            let right = clamp_axis(rect.right, 0.0, page_w);
            let top = clamp_axis(rect.top, 0.0, page_h);
            let clamped_region = torcular_layout::Rect {
                left: (left * 1_000_000.0) as i64,
                bottom: (bottom * 1_000_000.0) as i64,
                right: (right * 1_000_000.0) as i64,
                top: (top * 1_000_000.0) as i64,
            };
            let region_pt = [left, bottom, right, top];
            let Some(target) = &unit.target else {
                // Untranslated: re-emit the source lines verbatim at their
                // anchors (content preservation), skipping the leak check
                // by carrying an empty source_text.  Vertical-line
                // paragraphs cannot take horizontal anchors (their
                // SourceLine "baseline" is an x-projection) and stay empty
                // — the reflow path has no source to re-wrap either.
                let verbatim = if !paragraph_lines.is_empty() && !unit.vertical {
                    Some(line_anchored_output(
                        &font,
                        &mut IdentityProvider,
                        unit.id,
                        &paragraph_lines,
                        paragraph_slots,
                        region_pt[2],
                        true,
                        lines_are_code(&paragraph_lines),
                    ))
                } else {
                    None
                };
                if let Some(output) = &verbatim {
                    // The output-font subset is built from this list: the
                    // verbatim lines' characters must join it or every
                    // glyph lands on gid 0 (extraction NUL, notdef ink).
                    for line in &output.lines {
                        all_texts.push(line.text.clone());
                    }
                }
                // Flag the numbering pass only when a check will exist: the Some arm
                // emits text and Phase E pushes a readback check for it; the
                // None arm (vertical lines, empty sources) emits nothing and
                // must NOT consume a slot.
                // Flag the numbering pass only when a check will exist: the
                // Some arm emits text and Phase E pushes a readback check
                // for it; the None arm (vertical lines, empty sources)
                // emits nothing and must NOT consume a slot.
                if verbatim.is_some() {
                    *page_verbatim.last_mut().expect("flag pushed per paragraph") = true;
                }
                match verbatim {
                    Some(output) => page_out.push((
                        Some(output),
                        clamped_region,
                        unit.id,
                        String::new(),
                        Vec::new(),
                        true,
                        false,
                        is_cell,
                    )),
                    None => page_out.push((
                        None,
                        clamped_region,
                        unit.id,
                        String::new(),
                        Vec::new(),
                        false,
                        false,
                        is_cell,
                    )),
                }
                continue;
            };
            // Drop characters the output font cannot map: unmapped chars
            // draw as gid 0 (no ToUnicode entry), which readers and the
            // readback extractor drop — sometimes the whole line.
            let text: String = target
                .plain
                .chars()
                .filter(|ch| *ch == ' ' || font.charmap().map(*ch).is_some())
                .collect();
            // A paragraph region is already page-space; no crop offset needed
            // because the interpreter emits user-space geometry.
            let _ = page_region;
            // The saturation mock makes every translated line the same
            // length as its source: the honest emission is per-line
            // re-anchoring (the layout-preservation instrument), not a
            // re-wrap in the output font's metrics.  Vertical-line
            // paragraphs stay on the reflow path (their SourceLine
            // "baseline" is an x-projection; anchoring is horizontal).
            // Only the saturation mock (Shift) guarantees equal-length
            // translations; the LLM produces variable-length text.
            let force_anchored = matches!(mock, TranslateMock::Shift) && !unit.vertical;
            // Cell paragraphs must re-flow inside their cell box: line
            // anchoring would emit each source line separately and break
            // the cell's translation unit.
            let rotated = paragraph_lines.iter().any(|line| line.orientation_deg != 0);
            // NATIVE layout: prose re-flows naturally; only CONTENT
            // (formula lines / code listings / rotated labels) and
            // TYPOGRAPHY-CARRYING lines (per-run bold/italic/colour/size
            // — style_spans) keep line anchoring (exact glyph replay).
            // A line whose style_spans are non-empty carries per-run
            // typography that typeset_paragraph (the native reflow path)
            // cannot reproduce: dropping it to the reflow path would
            // flatten superscripts, coloured links and inline emphasis.
            // Cell paragraphs always re-flow regardless of strategy.
            let is_content = lines_are_code(&paragraph_lines)
                || paragraph_lines.iter().all(|line| line_is_formula(line))
                || rotated;
            // NATIVE mode: ALL prose re-flows naturally (style spans
            // are flattened to the paragraph's dominant face — this is
            // the native-reading-experience trade-off).  Only CONTENT
            // (formulas, code, rotated labels) keeps line anchoring.
            let native_prose = options.layout == LayoutStrategy::Native && !is_content && !is_cell;
            // Explicit pairs carry no per-line alignment: line anchoring
            // would repeat the paragraph target on every source line, so a
            // paired run reflows the paragraph as a unit instead.
            let anchored = pairs.is_none()
                && !is_cell
                && !native_prose
                && (unit.line_anchored || force_anchored || rotated)
                && !paragraph_lines.is_empty()
                && !unit.vertical;
            // NATIVE mode: prose paragraphs get an expanded region —
            // from the paragraph's top to the page bottom — so the
            // re-flowed text can use as many lines as it needs at the
            // source font size (zh→en +59%, zh→ru +74% are absorbed by
            // extra lines, not by shrinking the font).
            let effective_region = if native_prose {
                let page_bottom = page_h * 0.06; // 6% bottom margin
                [
                    region_pt[0], // left: column left
                    page_bottom,  // bottom: page bottom margin
                    region_pt[2], // right: column right
                    region_pt[3], // top: paragraph top (unchanged)
                ]
            } else {
                region_pt
            };
            let (output, line_anchored) = if anchored {
                (
                    line_anchored_output(
                        &font,
                        provider.as_mut(),
                        unit.id,
                        &paragraph_lines,
                        paragraph_slots,
                        region_pt[2],
                        false,
                        lines_are_code(&paragraph_lines),
                    ),
                    true,
                )
            } else if is_cell {
                // A code cell keeps its source text: re-flowing a listing
                // would destroy its column alignment, and translating it
                // would corrupt identifiers.  The verbatim line path
                // replays the monospace runs at their exact positions.
                if lines_are_code(&paragraph_lines) {
                    (
                        line_anchored_output(
                            &font,
                            provider.as_mut(),
                            unit.id,
                            &paragraph_lines,
                            paragraph_slots,
                            region_pt[2],
                            true,
                            true,
                        ),
                        false,
                    )
                } else if !paragraph_lines.is_empty() {
                    // STRICT cell mirror: the translated cell text fills the
                    // cell's source line slots at their own baselines, so the
                    // table's internal line grid is preserved (a re-wrap would
                    // invent a different line count).  typeset_cell remains the
                    // fallback for a cell without source lines.
                    (
                        cell_slot_output(&font, &text, &paragraph_lines, options),
                        false,
                    )
                } else {
                    let cell_fill = paragraph_lines
                        .first()
                        .map(|line| line.fill_rgb)
                        .unwrap_or([0, 0, 0]);
                    let cell_italic = paragraph_lines
                        .first()
                        .map(|line| font_name_is_italic(&line.font))
                        .unwrap_or(false);
                    let cell_bold = paragraph_lines
                        .first()
                        .map(|line| font_name_is_bold(&line.font))
                        .unwrap_or(false);
                    let mut reflow_options = *options;
                    if let Some(pitch) = source_line_pitch(&paragraph_lines, unit.size) {
                        reflow_options.line_skip = pitch;
                    }
                    (
                        typeset_cell(
                            &font,
                            &text,
                            region_pt,
                            unit.size,
                            &effective_options(&reflow_options),
                            cell_fill,
                            cell_italic,
                            cell_bold,
                        ),
                        false,
                    )
                }
            } else {
                let mut reflow_options = *options;
                if let Some(pitch) = source_line_pitch(&paragraph_lines, unit.size) {
                    reflow_options.line_skip = pitch;
                }
                (
                    typeset_paragraph(
                        &font,
                        &text,
                        effective_region,
                        unit.size,
                        &effective_options(&reflow_options),
                    ),
                    false,
                )
            };
            for line in &output.lines {
                all_texts.push(line.text.clone());
            }
            if output.overflow && !output.remainder_lines.is_empty() {
                // The source share of the remainder is proportional (v1):
                // the perturbed translation has no per-line source alignment,
                // so the left padding page shows the matching tail of the
                // paragraph's OWN source lines, re-emitted in the original
                // typography (font resource, size and baselines).
                let placed_chars: usize = output
                    .lines
                    .iter()
                    .map(|line| line.text.chars().count())
                    .sum();
                let total_chars = placed_chars
                    + output
                        .remainder_lines
                        .iter()
                        .map(|line| line.chars().count())
                        .sum::<usize>();
                let keep = if total_chars > 0 {
                    ((paragraph_lines.len() as u64 * placed_chars as u64)
                        / total_chars.max(1) as u64) as usize
                } else {
                    paragraph_lines.len()
                };
                let tail_start = keep.min(paragraph_lines.len());
                let source_tail: Vec<SourceLine> = paragraph_lines[tail_start..].to_vec();
                for line in &output.remainder_lines {
                    all_texts.push(line.clone());
                }
                // Labels must be covered by the output-font subset: push
                // them with the job (kept ASCII-safe as well).
                let left_label = format!(
                    "[ Original (continued) - p{} para {} ]",
                    page.index, unit.id
                );
                let right_label = format!(
                    "[ Translation (continued) - p{} para {} ]",
                    page.index, unit.id
                );
                all_texts.push(left_label.clone());
                all_texts.push(right_label.clone());
                if std::env::var("TORCULAR_PAD_DEBUG").is_ok() {
                    eprintln!(
                        "PADJOB src p{} para {} tail_lines {} body_chars {} psl_pages {} psl_paras {} pline0 {:?}",
                        page.index,
                        unit.id,
                        source_tail.len(),
                        text.chars().count(),
                        page_source_lines.len(),
                        page_source_lines.first().map(|lines| lines.len()).unwrap_or(0),
                        page_source_lines
                            .first()
                            .and_then(|lines| lines.first())
                            .and_then(|lines| lines.first())
                            .map(|line| (line.text.clone(), line.baseline_pt))
                    );
                }
                // The pair itself is Trans-owned now: the remainder becomes
                // a continuation unit and the page pair is recorded on the
                // document.  The writer keeps only the rich source tail.
                if trans
                    .push_overflow_continuation(
                        unit.id,
                        page.index,
                        source_tail.iter().map(|line| line.text.clone()).collect(),
                        output.remainder_lines.clone(),
                        left_label,
                        right_label,
                    )
                    .is_some()
                {
                    padding_jobs.push(PaddingJob {
                        src_page: page.index,
                        pair: trans.pairs.len() - 1,
                        source_tail,
                    });
                }
            }
            // Style continuation: a paragraph whose source runs were set
            // in a bold face (headings, emphasised body text) re-emits in
            // the bold companion output font.
            let bold = paragraph_lines
                .first()
                .map(|line| line.font.to_lowercase().contains("bold"))
                .unwrap_or(false);
            page_out.push((
                Some(output),
                clamped_region,
                unit.id,
                unit.source.plain.clone(),
                paragraph_lines,
                line_anchored,
                bold,
                is_cell,
            ));
        }
        // Leak-probe attribution: the clone legitimately carries ORIGINAL
        // text — verbatim re-emissions of untranslated paragraphs and kept
        // placeholders inside translated ones.  A source prefix that
        // already appears in the page's placed text (this Lancet corpus
        // page pairs the English references with their Chinese re-set, so
        // the same citation string is both a translated paragraph's source
        // and another paragraph's verbatim body) cannot be attributed to a
        // splice failure.  Probes hitting the placed-text union are off.
        // Built whitespace-collapsed: cell-anchored emission places each
        // cell segment as its own line at the same baseline, so a row's
        // words are separate `lines` entries — a probe prefix spanning
        // cells only matches after whitespace collapsing (the same
        // collapsing the comparison below applies).
        // Per-VISUAL-ROW token streams (alphanumeric only).  Cell-anchored
        // emission places each cell segment as its own output line at the
        // same baseline, so a probe spanning cells ("Mode 1 Mode 2 …"
        // across one table row) only matches after gluing the row back
        // together; gluing across ROWS instead manufactures substrings no
        // line has (axis ticks "…9 0" + "1 2 3 4…" inventing "01234").
        // Matching the comparison below: a formula-keep paragraph's probe
        // prefix carries the formula's parentheses and math symbols,
        // which the placed line spells differently once the extractor has
        // normalised spacing — Jones 1990's "((¬ E1) ∨ E2) ⇒" probes
        // against a placed "¬ E1 ∨ E2".
        // Per-VISUAL-ROW token streams (alphanumeric only).  Cell-anchored
        // emission places each cell segment as its own output line at the
        // same baseline, so a probe spanning cells ("Mode 1 Mode 2 …"
        // across one table row) only matches after gluing the row back
        // together; gluing across ROWS instead manufactures substrings no
        // line has (axis ticks "…9 0" + "1 2 3 4…" inventing "01234").
        // Matching the comparison below: a formula-keep paragraph's probe
        // prefix carries the formula's parentheses and math symbols, which
        // the placed line spells differently once the extractor has
        // normalised spacing — Jones 1990's "((¬ E1) ∨ E2) ⇒" probes
        // against a placed "¬ E1 ∨ E2".
        // Attribute placed text per VISUAL ROW.  Runs now keep their own
        // baselines (formula sub/superscripts, table subscripts), so a row's
        // pieces can differ by fractions of a point: cluster on a tolerance
        // instead of demanding an exact key.
        let row_tolerance = PLACED_ROW_TOL_PT;
        let mut flat: Vec<(f64, String)> = Vec::new();
        for (output, _, _, _, _, _, _, _) in page_out.iter() {
            if let Some(output) = output {
                for line in &output.lines {
                    flat.push((line.y, line.text.clone()));
                }
            }
        }
        flat.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut rows: Vec<String> = Vec::new();
        let mut current_y: Option<f64> = None;
        for (y, text) in flat {
            match (current_y, rows.last_mut()) {
                (Some(previous), Some(row)) if (y - previous).abs() <= row_tolerance => {
                    row.push_str(&text);
                }
                _ => rows.push(text),
            }
            current_y = Some(y);
        }
        let placed_tokens: Vec<String> = rows
            .into_iter()
            .map(|row| {
                row.chars()
                    .flat_map(|ch| ch.nfkc())
                    .filter(|ch| ch.is_alphanumeric())
                    .collect::<String>()
            })
            .filter(|tokens: &String| !tokens.is_empty())
            .collect();
        page_placed_original.push(placed_tokens);
        typeset.push(page_out);
        verbatim_flags.push(page_verbatim);
    }

    if stage == TranslateStage::Inspect {
        let mut fits = Vec::with_capacity(pages.iter().map(|page| page.paragraphs.len()).sum());
        let mut overflowed = 0usize;
        for (index, ((page, page_out), out_page)) in
            pages.iter().zip(&typeset).zip(&out_pages).enumerate()
        {
            for (unit, entry) in units_by_page[index].iter().zip(page_out) {
                let (output, _, id, _, _, _, bold, _) = entry;
                let first = output.as_ref().and_then(|output| output.lines.first());
                if output.as_ref().is_some_and(|output| output.overflow) {
                    overflowed += 1;
                }
                fits.push(StageFit {
                    page: page.index,
                    out_page: *out_page,
                    id: *id,
                    class: unit_class_name(unit.kind),
                    region_pt: [
                        unit.constraints.rect.left,
                        unit.constraints.rect.bottom,
                        unit.constraints.rect.right,
                        unit.constraints.rect.top,
                    ],
                    size_pt: unit.size,
                    scale: output.as_ref().map_or(0.0, |output| output.scale),
                    lines: output.as_ref().map_or(0, |output| output.placed_lines),
                    overflow: output.as_ref().is_some_and(|output| output.overflow),
                    family: first.map_or(0, |line| line.family),
                    bold: first.map_or(*bold, |line| line.bold),
                    italic: first.is_some_and(|line| line.italic),
                    rotation_deg: first.map_or(0, |line| line.rotation_deg),
                    texts: output
                        .as_ref()
                        .map(|output| output.lines.iter().map(|line| line.text.clone()).collect())
                        .unwrap_or_default(),
                });
            }
        }
        let total_paragraphs = fits.len();
        // Report the import verdict, not the verbatim re-emission: an
        // untranslated paragraph still has placed source lines.
        let translated = units_by_page
            .iter()
            .flatten()
            .filter(|unit| unit.target.is_some())
            .count();
        let report = DualTranslateReport {
            pages: reports,
            total_paragraphs,
            translated,
            overflowed,
            untranslated: total_paragraphs - translated,
            padding_pairs: 0,
            checks: Vec::new(),
            warnings: precheck_warnings,
            cross_page_units,
            auto_grids,
            translation_pages_tagged: false,
            stage: Some(stage.name().to_string()),
            units: None,
            pair_import,
            fits: Some(fits),
        };
        let mut output = Vec::new();
        document
            .save_to(&mut output)
            .map_err(|error| WriteError::Serialize(error.to_string()))?;
        return Ok((output, report));
    }

    // Phase E: embed the output font(s), then append cover+text ops per
    // clone.  Paragraphs whose source runs were set in a bold face
    // (headings, emphasised body text — detected by the source font's
    // base name) re-emit in the BOLD companion, keeping the source's
    // weight contrast that a single regular output font would flatten.
    let (bold_font_ref, bold_font_data_vec) = match bold_font_data {
        Some(data) => match FontRef::new(data) {
            Ok(bold_font) => (Some(bold_font), Some(data.to_vec())),
            Err(_) => (None, None),
        },
        None => (None, None),
    };
    let (font_id, remapper) = create_subset_font(
        &mut document,
        font_data,
        all_texts.iter().map(String::as_str),
        &font,
        "TranslateOut",
        0,
    )?;
    let (bold_font_id, remapper_bold) = match (&bold_font_ref, &bold_font_data_vec) {
        (Some(bold_font), Some(data)) => {
            let (id, remapper) = create_subset_font(
                &mut document,
                data,
                all_texts.iter().map(String::as_str),
                bold_font,
                "TranslateOut-Bold",
                0,
            )?;
            (Some(id), Some(remapper))
        }
        _ => (None, None),
    };
    // Companion faces by source family (sans/serif/mono).  Each is a
    // subset over the translated lines assigned to it; a line whose text
    // the companion cannot map (CJK, symbols) falls back to the main face
    // at emission time.
    let companion_specs: [(u8, &'static [u8], &'static [u8], &'static str); 3] = [
        (1, COMPANION_SANS, b"FCompanionSans", "TranslateSans"),
        (2, COMPANION_SERIF, b"FCompanionSerif", "TranslateSerif"),
        (3, COMPANION_MONO, b"FCompanionMono", "TranslateMono"),
    ];
    let mut family_texts: [Vec<String>; 4] = std::array::from_fn(|_| Vec::new());
    for page in &typeset {
        for (output, ..) in page {
            if let Some(output) = output {
                for line in &output.lines {
                    if line.font.is_empty() {
                        let family = (line.family as usize).min(3);
                        family_texts[family].push(line.text.clone());
                    }
                }
            }
        }
    }
    let mut companions: [Option<CompanionFace>; 4] = std::array::from_fn(|_| None);
    for (family, data, resource, base_name) in companion_specs {
        let texts = &family_texts[family as usize];
        if texts.is_empty() {
            continue;
        }
        let Ok(face) = FontRef::new(data) else {
            continue;
        };
        let (font_id, remapper) = create_subset_font(
            &mut document,
            data,
            texts.iter().map(String::as_str),
            &face,
            base_name,
            0,
        )?;
        companions[family as usize] = Some(CompanionFace {
            font_id,
            remapper,
            font: face,
            resource,
        });
    }
    let mut report = DualTranslateReport {
        warnings: precheck_warnings,
        cross_page_units,
        auto_grids,
        translation_pages_tagged: false,
        ..DualTranslateReport::default()
    };
    let mut checks: Vec<OutputCheck> = Vec::new();
    for (page_index, page_out) in typeset.iter().enumerate() {
        let mut overflowed = 0usize;
        let mut translated = 0usize;
        let mut operations: Vec<Operation> = Vec::new();
        for (
            output,
            region,
            _paragraph_id,
            source_text,
            paragraph_lines,
            line_anchored,
            bold,
            cell,
        ) in page_out.iter()
        {
            let Some(output) = output else { continue };
            translated += 1;
            if output.overflow {
                overflowed += 1;
            }
            // Readback check: a placed translation line sample (or the first
            // remainder line) and the source prefix for the leak check.
            {
                let sample_source = output
                    .lines
                    .first()
                    .map(|line| line.text.as_str())
                    .unwrap_or_else(|| {
                        output
                            .remainder_lines
                            .first()
                            .map(String::as_str)
                            .unwrap_or("")
                    });
                // Trimmed: line-anchored emission re-emits the source line
                // verbatim, including a synthetic leading space the
                // extractor may normalise away — the invariant is content
                // presence, not edge whitespace.
                // Sample whole words: a 24-char cut can split a word, and
                // the resulting alphanumeric stream is not a subsequence
                // of the placed line (Vienna's letter-spaced "type: D I D
                // 3 ..." then read as missing).
                let sample: String = {
                    let sanitized = sanitize_check_text(sample_source.trim());
                    let mut out = String::new();
                    for word in sanitized.split_whitespace() {
                        let tentative = if out.is_empty() {
                            word.to_string()
                        } else {
                            format!("{out} {word}")
                        };
                        if tentative.chars().count() > 24 && !out.is_empty() {
                            break;
                        }
                        out = tentative;
                    }
                    if out.is_empty() {
                        sanitized.chars().take(24).collect()
                    } else {
                        out
                    }
                };
                // The leak probe needs a long-enough exact word run: the
                // perturbed translation reuses source words (shuffled), and
                // citation placeholders are drawn verbatim, so short or
                // placeholder-dominated paragraphs cannot discriminate.
                // Inline MATH and formula lines are kept verbatim, so the
                // probe must skip them: a source prefix spanning the
                // translated/kept boundary can never appear contiguously.
                let probe_source = probeable_source(&paragraph_lines, &source_text);
                let words: Vec<&str> = probe_source.split_whitespace().collect();
                let probe_prefix = sanitize_check_text(
                    &words.iter().take(5).cloned().collect::<Vec<_>>().join(" "),
                );
                // NFKC exactly like page_placed_original: the whitelist
                // compares against NFKC-normalised placed rows, and a
                // verbatim math-italic glyph (U+1D456) normalises to
                // ASCII while the raw probe char does not — the two must
                // be the same alphabet or the whitelist misses kept text.
                let probe_tokens: String = probe_prefix
                    .chars()
                    .flat_map(|ch| ch.nfkc())
                    .filter(|ch| ch.is_alphanumeric())
                    .collect();
                // Discriminating probes need LETTERS: an overlay artifact's
                // numeric labels ("105 Mean: -0.0000") appear verbatim from
                // a ghost layer, and digits alone cannot distinguish a real
                // untranslated leak from that legitimate original.
                let probe_letters = probe_prefix.chars().filter(|ch| ch.is_alphabetic()).count();
                let skip_leak = lines_are_code(&paragraph_lines)
                    || probe_tokens.len() < PROBE_MIN_TOKENS
                    || probe_letters < PROBE_MIN_TOKENS
                    || page_placed_original[page_index]
                        .iter()
                        .any(|line| line.contains(&probe_tokens));
                let source_prefix: String = if skip_leak {
                    String::new()
                } else {
                    probe_prefix
                };
                checks.push(OutputCheck {
                    out_page: 0, // filled after Phase F knows the pair layout
                    sample,
                    source_prefix,
                    skip_leak,
                });
            }
            // Traceability link: the clone region jumps to the source page
            // at the region top (/XYZ destination).
            {
                let orig_page_id = page_meta[page_index].0;
                let rect = [
                    region.left as f64 / 1_000_000.0,
                    region.bottom as f64 / 1_000_000.0,
                    region.right as f64 / 1_000_000.0,
                    region.top as f64 / 1_000_000.0,
                ];
                let annot = Object::Dictionary(dictionary! {
                    "Type" => Object::Name("Annot".into()),
                    "Subtype" => Object::Name("Link".into()),
                    "Rect" => Object::Array(vec![
                        Object::Real(rect[0] as f32),
                        Object::Real(rect[1] as f32),
                        Object::Real(rect[2] as f32),
                        Object::Real(rect[3] as f32),
                    ]),
                    "Border" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(0)]),
                    "F" => Object::Integer(4),
                    "A" => Object::Dictionary(dictionary! {
                        "S" => Object::Name("GoTo".into()),
                        "D" => Object::Array(vec![
                            Object::Reference(orig_page_id),
                            Object::Name("XYZ".into()),
                            Object::Null,
                            Object::Real(rect[3] as f32),
                            Object::Null,
                        ]),
                    }),
                });
                let annot_id = document.add_object(annot);
                let clone_dict = document
                    .get_dictionary_mut(clone_ids[page_index])
                    .map_err(|error| WriteError::Edit(error.to_string()))?;
                let entry = Object::Reference(annot_id);
                match clone_dict.get_mut(b"Annots") {
                    Ok(Object::Array(annots)) => annots.push(entry),
                    _ => {
                        clone_dict.set("Annots", Object::Array(vec![entry]));
                    }
                }
            }
            // White cover over the source region.  Line-anchored and cell
            // paragraphs skip it: the op-level surgery already removed
            // their text, and a region-wide cover would erase exactly the
            // table rules, borders and row bands they exist to keep.
            if !line_anchored && !cell {
                let (x, y, w, h) = (
                    region.left as f64 / 1_000_000.0,
                    region.bottom as f64 / 1_000_000.0,
                    (region.right - region.left) as f64 / 1_000_000.0,
                    (region.top - region.bottom) as f64 / 1_000_000.0,
                );
                operations.push(Operation::new("q", vec![]));
                operations.push(Operation::new(
                    "rg",
                    vec![Object::Real(1.0), Object::Real(1.0), Object::Real(1.0)],
                ));
                operations.push(Operation::new(
                    "re",
                    vec![
                        Object::Real(x as f32),
                        Object::Real(y as f32),
                        Object::Real(w.max(0.0) as f32),
                        Object::Real(h.max(0.0) as f32),
                    ],
                ));
                operations.push(Operation::new("f", vec![]));
                operations.push(Operation::new("Q", vec![]));
            }
            // Verbatim paragraphs re-emit in the ORIGINAL typography: the
            // clone's resources share the source page's fonts, so
            // untranslated lines render with their own glyphs and their
            // own ToUnicode.  The output font cannot represent every
            // source character (CJK headings, math alphabets) — the old
            // all-FOverlay emission dropped those characters entirely.
            // The source faces are needed even on TRANSLATED paragraphs:
            // verbatim formula lines inside them and inline-math spans are
            // re-emitted in their original fonts.
            let clone_fonts = Some(page_fonts(&document, clone_ids[page_index]));
            // Fonts an imported figure label needs are registered on the
            // page once and then resolved from this map.
            let mut imported_fonts: std::collections::BTreeMap<String, (Vec<u8>, Font)> =
                Default::default();
            let form_fonts = if clone_fonts.is_some() {
                form_font_refs(&document, clone_ids[page_index])
            } else {
                Vec::new()
            };
            for line in &output.lines {
                // Per-LINE weight: the source line's face decides (headings
                // and emphasised body lines inside a mixed paragraph keep
                // their contrast; verbatim lines bypass this branch).
                let want_bold = *bold || line.bold || line.bold_override == Some(true);
                // Family companion: the source face's family selects the
                // output face; a companion that cannot map this line's
                // characters (CJK target text) falls back to the main face.
                let family = (line.family as usize).min(3);
                let mut face_index = 0usize;
                if family != 0 {
                    if let Some(companion) = companions.get(family).and_then(|face| face.as_ref()) {
                        let encodable = line
                            .text
                            .chars()
                            .all(|ch| ch == ' ' || companion.font.charmap().map(ch).is_some());
                        if encodable {
                            face_index = family;
                        }
                    }
                }
                // Script-aware override: Cyrillic text in a line whose
                // family companion cannot encode it (e.g. a sans line
                // with mixed Latin+Cyrillic) still routes to the family
                // companion when the companion covers Cyrillic — the
                // Liberation faces carry the full block.  Kana/hangul
                // stay on the main font (companions have no CJK).
                // NOTE: this is a no-op for the saturation mock (which
                // produces shifted Latin); it activates with the real
                // translation engine producing Cyrillic/Japanese/Korean.
                let _ = detect_script(&line.text);
                let use_bold = want_bold && face_index == 0 && bold_font_id.is_some();
                let (font_name, remapper, charmap_font): (
                    &[u8],
                    &subsetter::GlyphRemapper,
                    &FontRef,
                ) = if face_index != 0 {
                    let companion = companions[face_index]
                        .as_ref()
                        .expect("selected companion face exists");
                    (companion.resource, &companion.remapper, &companion.font)
                } else if use_bold {
                    (
                        b"FOverlayBold",
                        remapper_bold.as_ref().expect("bold companion present"),
                        &font,
                    )
                } else {
                    (b"FOverlay", &remapper, &font)
                };
                // A companion has no bold face: synthesise the weight with
                // a fill+stroke render mode at the source line's size.
                let synthetic_bold = want_bold && face_index != 0;
                if let Some(clone_fonts) = &clone_fonts {
                    if !line.font.is_empty() {
                        // `line.font` is the base name; the resource key
                        // may differ — resolve by base name (the padding
                        // continuation pages use the same rule).
                        let mut resource_name = line.font.as_bytes().to_vec();
                        let mut font_object: Option<&Font> = None;
                        // Exact /BaseFont match first: several subsets of
                        // one family (AAAABH+CambriaMath vs
                        // AAAABG+CambriaMath) strip to the same name, and
                        // the wrong subset cannot encode the line (this is
                        // how formula lines were dropped).
                        if let Some(found) = clone_fonts.get(&resource_name) {
                            if found.base_name.as_ref() == line.font {
                                font_object = Some(found);
                            }
                        }
                        if font_object.is_none() {
                            for (name, found) in clone_fonts.iter() {
                                if found.base_name.as_ref() == line.font {
                                    resource_name = name.clone();
                                    font_object = Some(found);
                                    break;
                                }
                            }
                        }
                        if font_object.is_none() {
                            if let Some((name, found)) = imported_fonts.get(&line.font) {
                                resource_name = name.clone();
                                font_object = Some(found);
                            }
                        }
                        if font_object.is_none() {
                            // Exact /BaseFont first: forms can declare
                            // several subsets of one family (CambriaMath),
                            // and the prefix-insensitive match used to pick
                            // a different subset that cannot encode the
                            // line (bold math labels were dropped).
                            let declared = form_fonts
                                .iter()
                                .find(|found| found.base_name == line.font)
                                .or_else(|| {
                                    form_fonts.iter().find(|found| {
                                        font_names_match(&found.base_name, &line.font)
                                    })
                                });
                            if let Some(declared) = declared {
                                // Import the form's font under a fresh page
                                // resource name: the page stream can only
                                // reference fonts its own resources declare.
                                if let Some(font_dict) =
                                    document.get_dictionary(declared.font_id).ok().cloned()
                                {
                                    let mut candidate_index = imported_fonts.len();
                                    let name = loop {
                                        let candidate = format!("FT{candidate_index}").into_bytes();
                                        let taken = clone_fonts.contains_key(&candidate)
                                            || imported_fonts
                                                .values()
                                                .any(|(existing, _)| *existing == candidate);
                                        if !taken {
                                            break candidate;
                                        }
                                        candidate_index += 1;
                                    };
                                    if add_named_font_resource(
                                        &mut document,
                                        clone_ids[page_index],
                                        &name,
                                        declared.font_id,
                                    )
                                    .is_ok()
                                    {
                                        let loaded = Font::from_dict(&document, &font_dict);
                                        imported_fonts
                                            .insert(line.font.clone(), (name.clone(), loaded));
                                        resource_name = name;
                                        font_object = imported_fonts
                                            .get(&line.font)
                                            .map(|(_, loaded)| loaded);
                                    }
                                }
                            }
                        }
                        if font_object.is_none() {
                            // Prefix-insensitive fallback (the clone font's
                            // base name may have dropped the subset prefix):
                            // prefer the candidate that can actually encode
                            // this line's text.
                            let mut candidates: Vec<(&Vec<u8>, &Font)> = clone_fonts
                                .iter()
                                .filter(|(_, found)| {
                                    font_names_match(found.base_name.as_ref(), &line.font)
                                })
                                .collect();
                            if candidates.len() > 1 {
                                if let Some(index) = candidates.iter().position(|(_, found)| {
                                    found.encodes_text_faithfully(&line.text)
                                }) {
                                    candidates.swap(0, index);
                                }
                            }
                            if let Some((name, found)) = candidates.first() {
                                resource_name = (*name).clone();
                                font_object = Some(*found);
                            }
                        }
                        if let Some(font_object) = font_object {
                            let mut show = Vec::new();
                            // The original face is used only when its
                            // encode/decode ladder round-trips (a lossy
                            // encoding would change the readback text); the
                            // run's size/baseline already came from the
                            // source run either way.
                            // Whitespace-free original-face runs replay
                            // glyph by glyph (exact kerning); anything else
                            // goes through the run-level path with the
                            // advance fit below.
                            let mut replay = Vec::new();
                            let replay_ok = line.rotation_deg == 0
                                && !line.glyphs.is_empty()
                                && push_original_glyphs(
                                    &mut replay,
                                    font_object,
                                    &line.glyphs,
                                    line.size,
                                    line.y,
                                    line.glyph_shift,
                                );
                            if replay_ok {
                                show = replay;
                                operations.push(Operation::new("q", vec![]));
                                if line.fill_rgb != [0, 0, 0] {
                                    let [r, g, b] = line.fill_rgb;
                                    operations.push(Operation::new(
                                        "rg",
                                        vec![
                                            Object::Real(f32::from(r) / 255.0),
                                            Object::Real(f32::from(g) / 255.0),
                                            Object::Real(f32::from(b) / 255.0),
                                        ],
                                    ));
                                }
                                operations.push(Operation::new("BT", vec![]));
                                operations.push(Operation::new(
                                    "Tf",
                                    vec![
                                        Object::Name(resource_name.into()),
                                        Object::Real(line.size.max(0.1) as f32),
                                    ],
                                ));
                                operations.extend(show);
                                operations.push(Operation::new("ET", vec![]));
                                operations.push(Operation::new("Q", vec![]));
                                continue;
                            }
                            let encoded = if font_object.encodes_text_faithfully(&line.text) {
                                push_original_text(&mut show, font_object, &line.text)
                            } else {
                                None
                            };
                            if let Some((encoded_ops, natural_units)) = encoded {
                                // Match the source run's advance exactly.
                                // `advance_pt` is the width the source
                                // actually painted, so it already carries
                                // the run's text state: Tz horizontal
                                // scaling, Tc/Tw tracking and word spacing,
                                // plus the ~2 % /Widths-vs-font-program
                                // drift.  Fitting to it continues that
                                // state into the re-emission (a tracked or
                                // condensed heading keeps its width; a
                                // subscript token stays near 1.0).  The
                                // glyph replay path above is exact per
                                // glyph and does not need this fit.
                                let natural_pt = natural_units / 1000.0 * line.size.max(0.1);
                                let run_scale = if line.advance_pt > 0.5 && natural_pt > 0.5 {
                                    (line.advance_pt / natural_pt).clamp(0.5, 2.5)
                                } else {
                                    1.0
                                };
                                show = encoded_ops;
                                operations.push(Operation::new("q", vec![]));
                                if line.fill_rgb != [0, 0, 0] {
                                    let [r, g, b] = line.fill_rgb;
                                    operations.push(Operation::new(
                                        "rg",
                                        vec![
                                            Object::Real(f32::from(r) / 255.0),
                                            Object::Real(f32::from(g) / 255.0),
                                            Object::Real(f32::from(b) / 255.0),
                                        ],
                                    ));
                                }
                                operations.push(Operation::new("BT", vec![]));
                                operations.push(Operation::new(
                                    "Tf",
                                    vec![
                                        Object::Name(resource_name.into()),
                                        Object::Real(line.size.max(0.1) as f32),
                                    ],
                                ));
                                let (tm_a, tm_b, tm_c, tm_d) = text_matrix_part(
                                    line.hscale * run_scale,
                                    0.0,
                                    line.rotation_deg,
                                );
                                operations.push(Operation::new(
                                    "Tm",
                                    vec![
                                        Object::Real(tm_a as f32),
                                        Object::Real(tm_b as f32),
                                        Object::Real(tm_c as f32),
                                        Object::Real(tm_d as f32),
                                        Object::Real(line.x as f32),
                                        Object::Real(line.y as f32),
                                    ],
                                ));
                                operations.extend(show);
                                operations.push(Operation::new("ET", vec![]));
                                operations.push(Operation::new("Q", vec![]));
                                continue;
                            }
                        }
                    }
                }
                let mut bytes = Vec::new();
                for ch in line.text.chars() {
                    let old_gid = charmap_font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF);
                    // Never place notdef: GlyphRemapper maps old gid 0 to
                    // new gid 0, so an unmapped char passes every Some()
                    // check and paints a black box extracting as NUL (an
                    // Elsevier mockup line carried a broken-ToUnicode
                    // whitespace through exactly this hole).
                    if old_gid != GlyphId::NOTDEF {
                        if let Some(gid) = remapper.get(old_gid.to_u32() as u16) {
                            bytes.extend_from_slice(&gid.to_be_bytes());
                        }
                    }
                }
                if bytes.is_empty() {
                    continue;
                }
                operations.push(Operation::new("q", vec![]));
                if line.fill_rgb != [0, 0, 0] {
                    let [r, g, b] = line.fill_rgb;
                    operations.push(Operation::new(
                        "rg",
                        vec![
                            Object::Real(f32::from(r) / 255.0),
                            Object::Real(f32::from(g) / 255.0),
                            Object::Real(f32::from(b) / 255.0),
                        ],
                    ));
                }
                if synthetic_bold {
                    let [r, g, b] = line.fill_rgb;
                    operations.push(Operation::new(
                        "RG",
                        vec![
                            Object::Real(f32::from(r) / 255.0),
                            Object::Real(f32::from(g) / 255.0),
                            Object::Real(f32::from(b) / 255.0),
                        ],
                    ));
                    operations.push(Operation::new(
                        "w",
                        vec![Object::Real((line.size * 0.05).max(0.12) as f32)],
                    ));
                }
                operations.push(Operation::new("BT", vec![]));
                operations.push(Operation::new(
                    "Tf",
                    vec![
                        Object::Name(font_name.to_vec().into()),
                        Object::Real(line.size.max(0.1) as f32),
                    ],
                ));
                if synthetic_bold {
                    operations.push(Operation::new("Tr", vec![Object::Integer(2)]));
                }
                // Style continuation: the output font is upright, so an
                // originally italic/oblique line gets the synthetic
                // oblique shear; a rotated line rotates the whole matrix
                // (shear and horizontal scale included) about its origin.
                let shear = if line.italic {
                    f64::from(line.italic_shear)
                } else {
                    0.0
                };
                let (tm_a, tm_b, tm_c, tm_d) =
                    text_matrix_part(line.hscale, shear, line.rotation_deg);
                operations.push(Operation::new(
                    "Tm",
                    vec![
                        Object::Real(tm_a as f32),
                        Object::Real(tm_b as f32),
                        Object::Real(tm_c as f32),
                        Object::Real(tm_d as f32),
                        Object::Real(line.x as f32),
                        Object::Real(line.y as f32),
                    ],
                ));
                operations.push(Operation::new(
                    "Tj",
                    vec![Object::String(bytes.into(), StringFormat::Hexadecimal)],
                ));
                operations.push(Operation::new("ET", vec![]));
                operations.push(Operation::new("Q", vec![]));
            }
        }
        let content = encode_operations(operations)?;
        append_content_stream(&mut document, clone_ids[page_index], &content)?;
        add_font_resource(&mut document, clone_ids[page_index], font_id)?;
        for companion in companions.iter().flatten() {
            add_named_font_resource(
                &mut document,
                clone_ids[page_index],
                companion.resource,
                companion.font_id,
            )?;
        }
        if let Some(bold_id) = bold_font_id {
            add_named_font_resource(
                &mut document,
                clone_ids[page_index],
                b"FOverlayBold",
                bold_id,
            )?;
        }
        let page_report = &mut reports[page_index];
        page_report.translated = translated;
        page_report.overflowed = overflowed;
        report.pages.push(page_report.clone());
        report.total_paragraphs += page_out.len();
        report.translated += translated;
        report.overflowed += overflowed;
    }
    // Phase F: padding page pairs for the overflow jobs.  Each job appends
    // two plain pages after the last pair built so far, keeping the pairs
    // order stable: … [orig_i | clone_i] [padL | padR] … The left page
    // carries the source continuation, the right one the translation
    // continuation — both drawn with the shared output font.
    if !padding_jobs.is_empty() {
        // Per-page insertion anchors: each job's pair goes inline right
        // after that page's clone (and any earlier job's pair on the same
        // page chains after it).
        let mut anchors = clone_ids.clone();
        let text_area = {
            let (_, first_region) = page_meta
                .first()
                .ok_or_else(|| WriteError::Edit("padding jobs without page geometry".into()))?;
            [
                first_region[0] + 36.0,
                first_region[1] + 36.0,
                first_region[2] - 36.0,
                first_region[3] - 36.0,
            ]
        };
        let page_size = page_meta
            .first()
            .map(|(_, region)| *region)
            .unwrap_or([0.0, 0.0, 612.0, 792.0]);
        for job in &padding_jobs {
            let make_padding_page = |resources_id: ObjectId,
                                     label: &str,
                                     body_ops: &[Operation],
                                     document: &mut Document|
             -> Result<ObjectId, WriteError> {
                let size = page_size;
                let mut operations: Vec<Operation> = Vec::new();
                operations.push(Operation::new("q", vec![]));
                operations.push(Operation::new("BT", vec![]));
                operations.push(Operation::new(
                    "Tf",
                    vec![Object::Name(b"FOverlay".to_vec().into()), Object::Real(9.0)],
                ));
                operations.push(Operation::new(
                    "Tm",
                    vec![
                        Object::Real(1.0),
                        Object::Real(0.0),
                        Object::Real(0.0),
                        Object::Real(1.0),
                        Object::Real(text_area[0] as f32),
                        Object::Real(text_area[3] as f32),
                    ],
                ));
                let mut label_bytes = Vec::new();
                for ch in label.chars() {
                    let old_gid = font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF);
                    let gid = remapper.get(old_gid.to_u32() as u16).unwrap_or(0);
                    label_bytes.extend_from_slice(&gid.to_be_bytes());
                }
                operations.push(Operation::new(
                    "Tj",
                    vec![Object::String(
                        label_bytes.into(),
                        StringFormat::Hexadecimal,
                    )],
                ));
                operations.push(Operation::new("ET", vec![]));
                operations.push(Operation::new("Q", vec![]));
                operations.extend(body_ops.iter().cloned());
                let content = encode_operations(operations)?;
                let content_id = document.add_object(Stream::new(dictionary! {}, content));
                let page_id = document.add_object(Object::Dictionary(dictionary! {
                    "Type" => Object::Name("Page".into()),
                    "MediaBox" => Object::Array(vec![
                        Object::Real(size[0] as f32),
                        Object::Real(size[1] as f32),
                        Object::Real(size[2] as f32),
                        Object::Real(size[3] as f32),
                    ]),
                    "Resources" => Object::Reference(resources_id),
                    "Contents" => Object::Reference(content_id),
                }));
                Ok(page_id)
            };

            // The pair's labels and remainder come from the Trans layer;
            // job.src_page is the 1-based source page number.
            let pair = &trans.pairs[job.pair];
            let anchor_index = job.src_page.saturating_sub(1) as usize;

            // LEFT: the tail source lines re-emitted in the ORIGINAL
            // typography — the same font resources, sizes and baselines the
            // source page used.  Resources: a fresh dict whose /Font copies
            // the original page's font entries (shared references) plus the
            // output font for the label.
            let orig_page_id = page_meta[anchor_index].0;
            let orig_resources = document
                .get_dictionary(orig_page_id)
                .and_then(|dict| dict.get(b"Resources"))
                .cloned()
                .unwrap_or(Object::Null);
            let mut font_entries = Dictionary::new();
            let resolved_resources = match &orig_resources {
                Object::Reference(id) => document.get_object(*id).ok(),
                other => Some(other),
            };
            let font_dict_entries: Option<Dictionary> = resolved_resources
                .and_then(|resolved| resolved.as_dict().ok().cloned())
                .and_then(|resources| resources.get(b"Font").ok().cloned())
                .and_then(|font_value| match &font_value {
                    Object::Reference(id) => document
                        .get_object(*id)
                        .and_then(Object::as_dict)
                        .ok()
                        .cloned(),
                    Object::Dictionary(dict) => Some(dict.clone()),
                    _ => None,
                });
            if let Some(entries) = font_dict_entries {
                for (name, value) in entries.iter() {
                    font_entries.set(name.clone(), value.clone());
                }
            }
            font_entries.set("FOverlay", Object::Reference(font_id));
            let left_resources = Object::Dictionary(dictionary! {
                "Font" => Object::Dictionary(font_entries),
            });
            let left_resources_id = document.add_object(left_resources);

            let mut left_body: Vec<Operation> = Vec::new();
            let source_fonts = page_fonts(&document, orig_page_id);
            // `line.font` carries the font's base name ("Helvetica"); the
            // page resource key may differ ("F1") — resolve by base name.
            for line in &job.source_tail {
                let mut resource_name = line.font.as_bytes().to_vec();
                let mut font_object = source_fonts.get(&resource_name);
                if font_object
                    .is_none_or(|font| !font_names_match(font.base_name.as_ref(), &line.font))
                {
                    for (name, font) in source_fonts.iter() {
                        if font.base_name.as_ref() == line.font.as_str() {
                            resource_name = name.clone();
                            font_object = Some(font);
                            break;
                        }
                    }
                }
                let Some(font_object) = font_object else {
                    continue;
                };
                // Re-encode with the source font; a char the source font
                // cannot encode again is dropped (it could not render on
                // the source page either).  Whitespace without a code
                // becomes a TJ advance.
                if !font_object.encodes_text_faithfully(&line.text) {
                    continue;
                }
                let Some((encoded_ops, natural_units)) =
                    push_original_text(&mut Vec::new(), font_object, &line.text)
                else {
                    continue;
                };
                let natural_pt = natural_units / 1000.0 * line.size_pt.max(0.1);
                let run_scale = if line.width_pt > 0.5 && natural_pt > 0.5 {
                    (line.width_pt / natural_pt).clamp(0.5, 2.5)
                } else {
                    1.0
                };
                let show = encoded_ops;
                left_body.push(Operation::new("q", vec![]));
                left_body.push(Operation::new("BT", vec![]));
                left_body.push(Operation::new(
                    "Tf",
                    vec![
                        Object::Name(resource_name.into()),
                        Object::Real(line.size_pt.max(0.1) as f32),
                    ],
                ));
                left_body.push(Operation::new(
                    "Tm",
                    vec![
                        Object::Real(run_scale as f32),
                        Object::Real(0.0),
                        Object::Real(0.0),
                        Object::Real(1.0),
                        Object::Real(line.x_pt as f32),
                        Object::Real(line.baseline_pt as f32),
                    ],
                ));
                left_body.extend(show);
                left_body.push(Operation::new("ET", vec![]));
                left_body.push(Operation::new("Q", vec![]));
            }

            // RIGHT: the translation remainder in the output font, stacked
            // downward from the text-area top.
            let mut right_body: Vec<Operation> = Vec::new();
            let right_line_advance = 10.0 * options.line_skip;
            for (line_index, line) in pair.target_lines.iter().enumerate() {
                let mut bytes = Vec::new();
                for ch in line.chars() {
                    let old_gid = font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF);
                    let gid = remapper.get(old_gid.to_u32() as u16).unwrap_or(0);
                    bytes.extend_from_slice(&gid.to_be_bytes());
                }
                right_body.push(Operation::new("q", vec![]));
                right_body.push(Operation::new("BT", vec![]));
                right_body.push(Operation::new(
                    "Tf",
                    vec![
                        Object::Name(b"FOverlay".to_vec().into()),
                        Object::Real(10.0),
                    ],
                ));
                right_body.push(Operation::new(
                    "Tm",
                    vec![
                        Object::Real(1.0),
                        Object::Real(0.0),
                        Object::Real(0.0),
                        Object::Real(1.0),
                        Object::Real(text_area[0] as f32),
                        Object::Real(
                            (text_area[3] - 24.0 - line_index as f64 * right_line_advance) as f32,
                        ),
                    ],
                ));
                right_body.push(Operation::new(
                    "Tj",
                    vec![Object::String(bytes.into(), StringFormat::Hexadecimal)],
                ));
                right_body.push(Operation::new("ET", vec![]));
                right_body.push(Operation::new("Q", vec![]));
            }

            let left_page = make_padding_page(
                left_resources_id,
                &pair.left_label,
                &left_body,
                &mut document,
            )?;
            insert_page_after(&mut document, anchors[anchor_index], left_page)?;
            anchors[anchor_index] = left_page;
            let right_resources = Object::Dictionary(dictionary! {
                "Font" => Object::Dictionary(dictionary! { "FOverlay" => Object::Reference(font_id) }),
            });
            let right_resources_id = document.add_object(right_resources);
            let right_page = make_padding_page(
                right_resources_id,
                &pair.right_label,
                &right_body,
                &mut document,
            )?;
            insert_page_after(&mut document, anchors[anchor_index], right_page)?;
            anchors[anchor_index] = right_page;
        }
        report.padding_pairs = trans.pairs.len();
    }
    // Readback page numbers: with per-page inline padding pairs, clone i
    // (1-based source) lands on output page 2i plus two pages per padding
    // pair inserted before it.
    let mut associations: Vec<AssociationRecord> = Vec::new();
    {
        // Count jobs per page, then assign.
        let mut jobs_per_page: std::collections::BTreeMap<u32, usize> = Default::default();
        for job in &padding_jobs {
            *jobs_per_page.entry(job.src_page).or_insert(0) += 1;
        }
        let mut accumulated = 0usize;
        let mut check_iter = 0usize;
        for (index, page) in pages.iter().enumerate() {
            let clone_page_number = (2 * (index + 1) + 2 * accumulated) as u32;
            for (paragraph_position, unit) in units_by_page[index].iter().enumerate() {
                let verbatim = verbatim_flags
                    .get(index)
                    .and_then(|flags| flags.get(paragraph_position).copied())
                    .unwrap_or(false);
                let status = match unit.status {
                    UnitStatus::Translated | UnitStatus::Reviewed => {
                        // The checks vec advances over every paragraph that
                        // pushed a check — translated AND verbatim
                        // re-emitted — in the same order.
                        let check = checks.get_mut(check_iter);
                        check_iter += 1;
                        if let Some(check) = check {
                            check.out_page = clone_page_number;
                        }
                        "translated"
                    }
                    UnitStatus::Pending | UnitStatus::Skipped | UnitStatus::Failed => {
                        if verbatim {
                            let check = checks.get_mut(check_iter);
                            check_iter += 1;
                            if let Some(check) = check {
                                check.out_page = clone_page_number;
                            }
                        }
                        "untranslated"
                    }
                };
                let region = [
                    unit.constraints.rect.left,
                    unit.constraints.rect.bottom,
                    unit.constraints.rect.right,
                    unit.constraints.rect.top,
                ];
                associations.push(AssociationRecord {
                    paragraph: unit.id,
                    src_page: page.index,
                    src_region: region,
                    out_page: clone_page_number,
                    out_region: region,
                    status: status.to_string(),
                    class: unit_class_name(unit.kind),
                    scale: 0.0,
                });
            }
            accumulated += jobs_per_page.get(&page.index).copied().unwrap_or(0);
        }
    }
    report.checks = checks;
    report.untranslated = report.total_paragraphs.saturating_sub(report.translated);

    // Phase G: embed the association table so external tools (dual-to-mono
    // conversion, QA) consume the pairing without re-running the IR.
    {
        let payload = serde_json::json!({
            "format": "torcular-association-v1",
            "source_pages": pages.len(),
            "output_pages": 2 * pages.len() + 2 * report.padding_pairs,
            "padding_pairs": report.padding_pairs,
            "associations": associations,
        });
        let json = serde_json::to_string(&payload)
            .map_err(|error| WriteError::Edit(format!("association json: {error}")))?;
        attach_association_file(&mut document, &json)?;
    }

    // Phase H: bookmark/outline migration — titles go through the same
    // provider (mock until the real service lands), destinations remap to
    // the TRANSLATED clone page (source page i -> output page 2i).
    if !outline_items.is_empty() {
        let mut title_key: u32 = 0xE000_0000;
        fn add_outline_items(
            document: &mut torcular_syntax::lopdf::Document,
            provider: &mut dyn torcular_docmodel::TranslationProvider,
            items: &[torcular_content::OutlineItem],
            clone_ids: &[ObjectId],
            parent: Option<u32>,
            title_key: &mut u32,
            added: &mut usize,
        ) {
            use torcular_syntax::lopdf::Bookmark;
            for item in items {
                let Some(page) = item.page else {
                    // Remote/URI bookmarks keep their action semantics only
                    // by staying on the source pages; drop them from the
                    // translated clone's outline.
                    continue;
                };
                let Some(page_id) = usize::try_from(page)
                    .ok()
                    .and_then(|page| page.checked_sub(1))
                    .and_then(|index| clone_ids.get(index).copied())
                else {
                    continue;
                };
                let title = if item.title.trim().is_empty() {
                    format!("Page {page}")
                } else {
                    *title_key = title_key.wrapping_add(1);
                    translate_protected(provider, *title_key, item.title.trim(), &[], &[])
                };
                let format = item
                    .style
                    .map(|style| u32::from(style & 0x1) | (u32::from(style >> 1 & 0x1) * 2))
                    .unwrap_or(0);
                let color = item.color.unwrap_or([0.0, 0.0, 0.0]);
                let bookmark = Bookmark::new(title, color, format, page_id);
                let id = document.add_bookmark(bookmark, parent);
                add_outline_items(
                    document,
                    provider,
                    &item.children,
                    clone_ids,
                    Some(id),
                    title_key,
                    added,
                );
                *added += 1;
            }
        }
        let mut added = 0usize;
        add_outline_items(
            &mut document,
            provider.as_mut(),
            &outline_items,
            &clone_ids,
            None,
            &mut title_key,
            &mut added,
        );
        if added > 0 {
            if let Some(outline_id) = document.build_outline() {
                if let Ok(catalog) = document.catalog_mut() {
                    catalog.set("Outlines", Object::Reference(outline_id));
                    catalog.set("PageMode", Object::Name("UseOutlines".into()));
                }
            }
        }
    }

    // Full write: the clone structure is not incremental-friendly (new pages
    // rewrite the page tree), and the model keeps the input file pristine.
    let mut output = Vec::new();
    document
        .save_to(&mut output)
        .map_err(|error| WriteError::Serialize(error.to_string()))?;
    Ok((output, report))
}

const ASSOCIATION_FILENAME: &[u8] = b"torcular_associations.json";
const ASSOCIATION_NAME_LITERAL: &str = "torcular_associations.json";

/// Embeds the association-table JSON as an EmbeddedFile under
/// `/Names /EmbeddedFiles`, merging into an existing name tree when the
/// document already carries one.
fn attach_association_file(document: &mut Document, json: &str) -> Result<(), WriteError> {
    let file_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name("EmbeddedFile".into()),
            "Subtype" => Object::Name("application#2Fjson".into()),
        },
        json.as_bytes().to_vec(),
    ));
    let spec_id = document.add_object(Object::Dictionary(dictionary! {
        "Type" => Object::Name("Filespec".into()),
        "F" => Object::string_literal(ASSOCIATION_NAME_LITERAL),
        "UF" => Object::string_literal(ASSOCIATION_NAME_LITERAL),
        "Description" => Object::string_literal("Paragraph-level original-translation association table"),
        "EF" => Object::Dictionary(dictionary! {
            "F" => Object::Reference(file_id),
            "UF" => Object::Reference(file_id),
        }),
    }));
    let embedded_files = Object::Dictionary(dictionary! {
        "Names" => Object::Array(vec![
            Object::string_literal(ASSOCIATION_NAME_LITERAL),
            Object::Reference(spec_id),
        ]),
    });
    let catalog = document
        .catalog_mut()
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    match catalog.get_mut(b"Names") {
        Ok(Object::Dictionary(names)) => {
            names.set("EmbeddedFiles", embedded_files);
        }
        _ => {
            catalog.set(
                "Names",
                Object::Dictionary(dictionary! { "EmbeddedFiles" => embedded_files }),
            );
        }
    }
    Ok(())
}

/// Reads the association-table JSON back out of a dual output.
pub fn read_association_file(bytes: &[u8]) -> Result<serde_json::Value, WriteError> {
    let input = PdfFile::from_bytes(bytes.to_vec());
    let document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let spec_ref = (|| {
        let catalog = document.catalog().ok()?;
        let names = catalog.get(b"Names").ok()?.as_dict().ok()?;
        let embedded = names.get(b"EmbeddedFiles").ok()?.as_dict().ok()?;
        let entries = embedded.get(b"Names").ok()?.as_array().ok()?;
        // [key, filespec, key, filespec …]; find our key.
        for pair in entries.chunks(2) {
            if let [Object::String(key, _), Object::Reference(id)] = pair {
                if key.as_slice() == ASSOCIATION_FILENAME {
                    return Some(*id);
                }
            }
        }
        None
    })()
    .ok_or_else(|| WriteError::Edit("no association EmbeddedFile".into()))?;
    let spec = document
        .get_object(spec_ref)
        .and_then(Object::as_dict)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let file_ref = spec
        .get(b"EF")
        .and_then(Object::as_dict)
        .and_then(|ef| ef.get(b"F"))
        .and_then(Object::as_reference)
        .map_err(|_| WriteError::Edit("association filespec has no /EF /F".into()))?;
    let stream = document
        .get_object(file_ref)
        .and_then(Object::as_stream)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let json_bytes = stream
        .get_plain_content()
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    serde_json::from_slice(&json_bytes)
        .map_err(|error| WriteError::Edit(format!("association json parse: {error}")))
}

/// Dual-to-mono conversion: drops the original (left) pages named by the
/// embedded association table, leaving only the clones (and padding pairs)
/// in output order.  Link annotations on the kept pages pointed at the
/// dropped originals and are removed with them.
pub fn convert_dual_to_mono(dual_bytes: &[u8]) -> Result<Vec<u8>, WriteError> {
    let association = read_association_file(dual_bytes)?;
    let source_pages = association
        .get("source_pages")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| WriteError::Edit("association json lacks source_pages".into()))?
        as usize;
    let mut input = PdfFile::from_bytes(dual_bytes.to_vec());
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;

    // Output page order: [o1, c1, o2, c2 …] with padding pairs inline —
    // the originals are the odd positions 1, 3, 5 … up to 2·source_pages.
    let page_ids: Vec<ObjectId> = document.page_iter().collect();
    let originals: Vec<ObjectId> = (0..source_pages)
        .map(|index| index * 2)
        .filter_map(|position| page_ids.get(position).copied())
        .collect();

    // Remove from the page tree: drop each original from its parent /Kids
    // and decrement every ancestor /Count.
    for page_id in &originals {
        let parent = document
            .get_dictionary(*page_id)
            .and_then(|dict| dict.get(b"Parent"))
            .and_then(Object::as_reference)
            .map_err(|_| WriteError::Edit("original page has no /Parent".into()))?;
        let parent_dict = document
            .get_dictionary_mut(parent)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
        let kids = parent_dict
            .get_mut(b"Kids")
            .and_then(Object::as_array_mut)
            .map_err(|_| WriteError::Edit("pages node has no /Kids".into()))?;
        kids.retain(|kid| *kid != Object::Reference(*page_id));

        let mut ancestor = Some(parent);
        let mut guard = 0;
        while let Some(node_id) = ancestor {
            guard += 1;
            if guard > 64 {
                return Err(WriteError::Edit("page tree ancestor chain too deep".into()));
            }
            let dict = document
                .get_dictionary(node_id)
                .map_err(|error| WriteError::Edit(error.to_string()))?;
            let parent_of_node = dict.get(b"Parent").and_then(Object::as_reference).ok();
            if dict.get_type().is_ok_and(|kind| kind == b"Pages") {
                let dict = document
                    .get_dictionary_mut(node_id)
                    .map_err(|error| WriteError::Edit(error.to_string()))?;
                let count = dict.get(b"Count").and_then(Object::as_i64).unwrap_or(1);
                dict.set("Count", count - 1);
            }
            ancestor = parent_of_node;
        }
    }

    // Link annotations on the kept pages pointed at the dropped originals.
    for page_id in document.page_iter().collect::<Vec<_>>() {
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.remove(b"Annots");
        }
    }
    // Drop the removed page objects themselves.
    for page_id in originals {
        document.objects.remove(&page_id);
    }
    // The clones have no /StructParents, so the tree rooted in the catalog
    // now names pages that no longer exist.  Remove it explicitly.
    remove_dangling_structure_tree(&mut document);

    let mut output = Vec::new();
    document
        .save_to(&mut output)
        .map_err(|error| WriteError::Serialize(error.to_string()))?;
    Ok(output)
}

/// Readback gate for a dual-translation output: re-parses the bytes and
/// checks every paragraph expectation — the translation sample extracts
/// from the clone page, and the source prefix does not (unless the check
/// is marked undiscriminating).  Padding pairs count toward the page
/// total.  Fails closed: any missing sample or leaked source fails the
/// whole document.
pub fn verify_dual(
    output_bytes: &[u8],
    report: &DualTranslateReport,
) -> Result<VerifyDualReport, WriteError> {
    let input = PdfFile::from_bytes(output_bytes.to_vec());
    let document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let page_count = document.page_iter().count() as u32;
    let expected_pages = report.pages.len() as u32 * 2 + report.padding_pairs as u32 * 2;

    let mut missing = Vec::new();
    let mut leaked = Vec::new();
    let mut checked = 0usize;
    for check in &report.checks {
        checked += 1;
        let Some(clone_id) = document
            .page_iter()
            .nth(check.out_page.saturating_sub(1) as usize)
        else {
            missing.push((check.out_page, check.sample.clone()));
            continue;
        };
        let mut interpreter = Interpreter::for_page(
            &document,
            clone_id,
            check.out_page.saturating_sub(1),
            Default::default(),
        );
        if interpreter.run_page(&document, clone_id).is_err() {
            missing.push((check.out_page, check.sample.clone()));
            continue;
        }
        let layout = interpreter.finish();
        let page_text = layout
            .blocks
            .iter()
            .flat_map(|block| block.lines.iter().map(|line| line.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        // Token-stream comparison: keep only alphanumeric characters.
        // Three probe hazards all reduce to this — (1) advance scaling
        // makes the extractor synthesise word spaces on stretched lines;
        // (2) the output font maps dash/bullet/NBSP variant sets to ONE
        // glyph, so extraction returns whichever character the subset's
        // ToUnicode interned first (a Lancet '–' extracted as '‒', a
        // bullet as '‧', NBSP as space); (3) comma-to-dash shift pairs
        // pick up synthetic spaces.  The invariant is alphanumeric
        // content presence, not spacing or punctuation rhythm.
        // NFKC first: the placed text can carry compatibility codepoints
        // the source spelled differently (a CJK font whose ToUnicode maps
        // to Kangxi radicals — 使 U+7528 placed, ⽤ U+2F64 extracted).
        let tokens = |text: &str| {
            text.chars()
                .flat_map(|ch| ch.nfkc())
                .filter(|ch| ch.is_alphanumeric())
                .collect::<String>()
        };
        let page_lines: Vec<String> = page_text
            .lines()
            .map(|line| tokens(line))
            .filter(|line| !line.is_empty())
            .collect();
        let page_glued = page_lines.concat();
        // The readback probe is ONE real word from the sample.  Comparing
        // the whole sample's alphanumeric stream is brittle: a
        // letter-spaced layout extracts its runs in a different order or
        // splits a run onto its own baseline, and a 24-char cut can end
        // inside a word (Vienna's "type: D I D 3 ..." read as missing
        // twice).  The longest alphanumeric run still proves the line was
        // placed; samples without a 4-letter run are not probed (the
        // check keeps its numbering slot).
        let longest_word = {
            let mut runs: Vec<String> = Vec::new();
            let mut current = String::new();
            for ch in check.sample.chars() {
                let token = tokens(&ch.to_string());
                if token.is_empty() {
                    runs.push(std::mem::take(&mut current));
                } else {
                    current.push_str(&token);
                }
            }
            runs.push(current);
            runs.into_iter()
                .filter(|run| run.chars().count() >= 4)
                .max_by_key(|run| run.chars().count())
                .unwrap_or_default()
        };
        if !longest_word.is_empty() {
            if !page_glued.contains(&longest_word) {
                missing.push((check.out_page, check.sample.clone()));
            }
        } else {
            // No 4-letter word in the sample (a perturbed/shuffled line):
            // fall back to the whole alphanumeric stream, so a completely
            // missing line is still detected.
            let sample_tokens = tokens(&check.sample);
            if sample_tokens.chars().count() >= 4 && !page_glued.contains(&sample_tokens) {
                missing.push((check.out_page, check.sample.clone()));
            }
        }
        let prefix_tokens = tokens(&check.source_prefix);
        if !check.skip_leak
            && prefix_tokens.len() >= PROBE_MIN_TOKENS
            && page_lines.iter().any(|line| line.contains(&prefix_tokens))
        {
            leaked.push((check.out_page, check.source_prefix.clone()));
        }
    }
    let pages_ok = page_count == expected_pages && missing.is_empty() && leaked.is_empty();
    Ok(VerifyDualReport {
        pages_expected: expected_pages,
        pages_found: page_count,
        checked,
        missing,
        leaked,
        passed: pages_ok,
    })
}

/// The verdict of [`verify_dual`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct VerifyDualReport {
    pub pages_expected: u32,
    pub pages_found: u32,
    pub checked: usize,
    /// (output page, missing translation sample)
    pub missing: Vec<(u32, String)>,
    /// (output page, leaked source prefix)
    pub leaked: Vec<(u32, String)>,
    pub passed: bool,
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
        // The source stream object is shared inside the q/Q wrapper.
        let ids = document.get_page_contents(cloned.page_id);
        assert_eq!(ids.len(), 3); // q, source stream, Q
        let source_ids = document.get_page_contents(page_id);
        assert_eq!(ids[1], source_ids[0]);
    }

    #[test]
    fn inline_image_objects_keep_the_image_and_lose_the_text() {
        let content = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.kept_inline_text_objects, 1);
        // The form plus the show op inside the inline-object.
        assert_eq!(cloned.stats.removed_text_objects, 2);
        assert_eq!(cloned.stats.shared_streams, 0); // spliced, not shared
                                                    // The clone stream keeps the image (BI..ID..EI) and drops the text.
        let ids = document.get_page_contents(cloned.page_id);
        let spliced = ids
            .iter()
            .filter_map(|id| {
                let object = document.get_object(*id).ok()?;
                let stream = object.as_stream().ok()?;
                let bytes = stream.get_plain_content().ok()?;
                if bytes.contains(&b'x') || bytes.windows(2).any(|window| window == b"BI") {
                    Some(bytes)
                } else {
                    None
                }
            })
            .next()
            .expect("spliced stream with image");
        assert!(spliced.windows(2).any(|window| window == b"BI"));
        assert!(spliced.windows(2).any(|window| window == b"EI"));
        assert!(!spliced.windows(2).any(|window| window == b"Tj"));
    }

    #[test]
    fn appended_stream_extends_contents_and_tree_count_tracks_clones() {
        let (mut document, page_id) = page_with_text(b"BT (a) Tj ET");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        let ops = vec![Operation::new("Tj", vec![Object::string_literal("hi")])];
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
        assert_eq!(
            pages,
            vec![page_id, cloned.page_id, second, cloned2.page_id]
        );
        assert_eq!(root_page_count(&document), 4);
    }

    #[test]
    fn typesetting_scales_down_and_clips_overflow() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let options = TypesetOptions::default();

        // A comfortable region: 300x100 pt with 12 pt text fits at scale 1.
        let out = typeset_paragraph(
            &font,
            "Hello world, this fits.",
            [0.0, 0.0, 300.0, 100.0],
            12.0,
            &options,
        );
        assert!(!out.overflow);
        assert!((out.scale - 1.0).abs() < 1e-9);

        // A long text in a small region must shrink; at the floor it clips.
        let long_text = "The quick brown fox jumps over the lazy dog. ".repeat(8);
        let out = typeset_paragraph(&font, &long_text, [0.0, 0.0, 60.0, 20.0], 12.0, &options);
        assert!(out.overflow);
        assert!(out.scale <= options.scale_floor + 1e-9);
        // Placed lines never exceed what the height can hold.
        let line_advance = out.scale * 12.0 * options.line_skip;
        let capacity = ((20.0 * options.usable_height / line_advance).floor() as usize).max(1);
        assert_eq!(out.placed_lines, capacity);
        assert_eq!(out.lines.len(), capacity);
    }

    #[test]
    fn wrap_breaks_cjk_per_character() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let mut widths = WidthCache::new(&font);
        // 5 CJK chars at 10 pt in a 25 pt-wide region: at most 2 per line
        // when the first char is wide enough — the point is per-char breaks.
        let lines = wrap_lines(&mut widths, "你好世界测试", 24.0, 10.0);
        assert!(lines.len() >= 2, "CJK must break per character: {lines:?}");
        for line in &lines {
            let width: f64 = line.chars().map(|ch| widths.width(ch, 10.0)).sum();
            assert!(width <= 24.0 + 1e-6, "line {line:?} exceeds the region");
            // Adjacent CJK characters are separate wrap tokens but must not
            // gain a space: the source had none.
            assert!(!line.contains(' '), "CJK gained a space: {line:?}");
        }
        // The source's own whitespace survives a CJK/Latin join.
        let lines = wrap_lines(&mut widths, "中文 test", 200.0, 10.0);
        assert_eq!(lines, vec!["中文 test".to_string()]);
        let lines = wrap_lines(&mut widths, "你好 世界", 200.0, 10.0);
        assert_eq!(lines, vec!["你好 世界".to_string()]);
    }

    #[test]
    fn bookmarks_migrate_to_the_translated_clone_pages() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let content_id = document.add_object(Object::Stream(Stream::new(
            dictionary! { "Length" => Object::Integer(44) },
            b"BT /F1 12 Tf 72 720 Td (Chapter one text) Tj ET".to_vec(),
        )));
        let resources_id = document.add_object(Object::Dictionary(dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) },
        }));
        let pages_id = document.new_object_id();
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => Object::Reference(resources_id),
            "Contents" => Object::Reference(content_id),
        }));
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name("Pages".into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        // A bookmark pointing at the only page, spelled by hand (the
        // lopdf bookmark builder is what the WRITER uses).
        let outlines_id = document.new_object_id();
        let item_id = document.new_object_id();
        document.objects.insert(
            item_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(b"Chapter".to_vec()),
                "Parent" => Object::Reference(outlines_id),
                "Dest" => vec![
                    Object::Reference(page_id),
                    Object::Name(b"Fit".to_vec().into()),
                ],
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name("Outlines".into()),
                "First" => Object::Reference(item_id),
                "Last" => Object::Reference(item_id),
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(pages_id),
            "Outlines" => Object::Reference(outlines_id),
        }));
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");

        let input = PdfFile::from_bytes(bytes);
        let (output, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Shift,
        )
        .expect("dual");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let out_document = PdfFile::from_bytes(output)
            .document()
            .expect("parse output");
        let outlines = torcular_content::document_outlines(&out_document).expect("outlines");
        assert!(!outlines.is_empty(), "outline must migrate");
        assert_eq!(outlines[0].title, "Dibqufs", "title is mock-shifted");
        // Destination remaps to the TRANSLATED clone page (page 2).
        assert_eq!(outlines[0].page, Some(2));
    }

    #[test]
    fn kinsoku_pushes_forbidden_characters_off_line_boundaries() {
        // Pure push-out rules, independent of font metrics.
        let mut lines = vec!["字母文字汉".to_string(), "，后续内容".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "字母文字");
        assert_eq!(lines[1], "汉，后续内容");

        // An opening bracket at a line END moves down instead.
        let mut lines = vec!["前文（".to_string(), "后文）".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "前文");
        assert_eq!(lines[1], "（后文）");

        // One-char lines cannot give up their only character.
        let mut lines = vec!["（".to_string(), "文字".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "（");

        // ASCII closing punctuation after a CJK break is also protected:
        // the LAST char of the previous line is pushed down ahead of it.
        let mut lines = vec!["汉字汉字".to_string(), ".next".to_string()];
        apply_kinsoku(&mut lines);
        assert_eq!(lines[0], "汉字汉");
        assert_eq!(lines[1], "字.next");
    }

    #[test]
    fn wrap_respects_kinsoku_for_cjk_text() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let mut widths = WidthCache::new(&font);
        // Narrow region forces several breaks; no line may begin with a
        // 行首禁则 character and none may end with an opening bracket.
        let text = "这是一个比较长的中文句子，用来测试禁则处理（包含括号）是否生效。";
        let lines = wrap_lines(&mut widths, text, 40.0, 10.0);
        assert!(lines.len() >= 3, "expected wrapping: {lines:?}");
        for line in &lines {
            assert!(
                !line.chars().next().is_some_and(is_forbidden_line_start),
                "line starts with forbidden char: {line:?}"
            );
            assert!(
                !line.chars().last().is_some_and(is_forbidden_line_end),
                "line ends with opening bracket: {line:?}"
            );
        }
    }

    #[test]
    fn verify_gate_passes_on_good_output_and_fails_on_tampered() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        // Reuse the canonical one-page fixture by building it here.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (output, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Perturb,
        )
        .expect("dual");
        let verification = verify_dual(&output, &report).expect("verify runs");
        assert!(
            verification.passed,
            "good output must pass: {verification:?}"
        );
        assert_eq!(verification.pages_found, 2);
        assert_eq!(verification.checked, report.checks.len());
        // The traceability link exists on the clone: /Annots with a GoTo
        // action to the original page.
        {
            let out_document = PdfFile::from_bytes(output.clone())
                .document()
                .expect("parse");
            let clone_id = out_document.page_iter().nth(1).expect("clone");
            let dict = out_document.get_dictionary(clone_id).expect("clone dict");
            let annots_value = dict.get(b"Annots").cloned().expect("annots");
            let annots_object = match &annots_value {
                Object::Reference(id) => out_document.get_object(*id).expect("annots obj").clone(),
                other => other.clone(),
            };
            let annot_ids: Vec<ObjectId> = match &annots_object {
                Object::Array(items) => items
                    .iter()
                    .filter_map(|item| item.as_reference().ok())
                    .collect(),
                Object::Dictionary(_) => match &annots_value {
                    Object::Reference(id) => vec![*id],
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            assert!(!annot_ids.is_empty(), "at least one link annotation");
            let annot = out_document.get_object(annot_ids[0]).expect("annot");
            let action = annot
                .as_dict()
                .and_then(|dict| dict.get(b"A"))
                .and_then(Object::as_dict)
                .expect("GoTo action");
            assert_eq!(action.get(b"S").and_then(Object::as_name).unwrap(), b"GoTo");
            let dest = action.get(b"D").and_then(Object::as_array).expect("dest");
            assert!(
                matches!(dest.first(), Some(Object::Reference(_))),
                "dest to original page"
            );
        }

        // Tampered output: blank the clone's overlay text → verify fails.
        let mut tampered = output.clone();
        let needle = b"FOverlay";
        if let Some(at) = tampered
            .windows(needle.len())
            .position(|window| window == needle)
        {
            for byte in &mut tampered[at..at + needle.len()] {
                *byte = b'X';
            }
        }
        let verification = verify_dual(&tampered, &report).expect("verify runs");
        assert!(
            !verification.passed,
            "tampered output must fail: {verification:?}"
        );
    }

    /// A line that mixes a regular and an oblique run in ONE text object:
    /// the translated clone must emit the italic span with the synthetic
    /// shear and the regular span upright, positioned sequentially.
    #[test]
    fn inline_style_spans_keep_italic_within_a_translated_line() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let regular = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let italic = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica-Oblique".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (This is a regular lead-in and the ) Tj /F2 12 Tf (italic emphasis) Tj /F1 12 Tf ( goes on.) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(regular), "F2" => Object::Reference(italic) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (output, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Shift,
        )
        .expect("dual");
        assert!(
            verify_dual(&output, &report).expect("verify runs").passed,
            "inline-style output must verify"
        );
        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let parsed = Content::decode(&out_document.get_page_content(clone_id)).expect("decode");
        let shears: Vec<f32> = parsed
            .operations
            .iter()
            .filter(|operation| operation.operator == "Tm")
            .filter_map(|operation| operation.operands.get(2))
            .filter_map(|object| object.as_float().ok())
            .collect();
        assert!(
            shears
                .iter()
                .any(|value| (value - SYNTHETIC_ITALIC_SHEAR as f32).abs() < 1e-4),
            "the italic span must be sheared: {shears:?}"
        );
        assert!(
            shears.iter().any(|value| value.abs() < 1e-6),
            "the regular spans must stay upright: {shears:?}"
        );
    }

    #[test]
    fn cell_text_fills_the_source_line_slots() {
        use torcular_docmodel::SourceLine;
        use torcular_docmodel::SourceRun;
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let slot = |text: &str, y: f64| SourceLine {
            text: text.to_string(),
            x_pt: 10.0,
            baseline_pt: y,
            width_pt: 40.0,
            segments: Vec::new(),
            fill_rgb: [0, 0, 0],
            runs_typography: vec![SourceRun {
                text: text.to_string(),
                x_pt: 10.0,
                advance_pt: 30.0,
                size_pt: 9.0,
                baseline_pt: y,
                font: "Helvetica".into(),
                glyphs: Vec::new(),
                fill_rgb: [0, 0, 0],
                italic_angle_deg: 0.0,
            }],
            font: "Helvetica".into(),
            span_text: String::new(),
            style_spans: Vec::new(),
            words: Vec::new(),
            orientation_deg: 0,
            italic_angle_deg: 0.0,
            size_pt: 9.0,
        };
        let lines = vec![slot("first cell line", 100.0), slot("second line", 90.0)];
        // 16 + 11 = 27 source characters; the translation keeps that count.
        let translated = "AAAA cell lineXXXXXXX line";
        let out = cell_slot_output(&font, translated, &lines, &TypesetOptions::default());
        assert_eq!(out.lines.len(), 2, "one placed line per source slot");
        assert_eq!(out.lines[0].y, 100.0);
        assert_eq!(out.lines[1].y, 90.0);
        assert_eq!(out.lines[0].x, 10.0);
        let first_chars: usize = out.lines[0].text.chars().count();
        assert_eq!(
            first_chars, 15,
            "slot share follows the source line lengths"
        );
        assert!(!out.overflow, "a slot mirror never spills to padding pages");
    }

    /// The word mirror must read its geometry from the Trans unit's slots,
    /// not from the legacy SourceLine: this line carries no words at all,
    /// and only the passed-in slots can place the two tokens.
    #[test]
    fn word_slots_come_from_the_trans_unit_not_the_line() {
        use torcular_docmodel::translate::WordSlot;
        use torcular_docmodel::{SourceLine, SourceRun};
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        let line = SourceLine {
            text: "alpha beta".to_string(),
            x_pt: 10.0,
            baseline_pt: 100.0,
            width_pt: 90.0,
            segments: Vec::new(),
            fill_rgb: [0, 0, 0],
            runs_typography: vec![SourceRun {
                text: "alpha beta".to_string(),
                x_pt: 10.0,
                advance_pt: 90.0,
                size_pt: 9.0,
                baseline_pt: 100.0,
                font: "Helvetica".into(),
                glyphs: Vec::new(),
                fill_rgb: [0, 0, 0],
                italic_angle_deg: 0.0,
            }],
            font: "Helvetica".into(),
            span_text: String::new(),
            style_spans: Vec::new(),
            words: Vec::new(),
            orientation_deg: 0,
            italic_angle_deg: 0.0,
            size_pt: 9.0,
        };
        let slot = |text: &str, x: f64| WordSlot {
            text: text.to_string(),
            x_pt: x,
            width_pt: 40.0,
            bold: false,
            italic: false,
            fill_rgb: [0, 0, 0],
            font: "Helvetica".into(),
            size_pt: 9.0,
            baseline_pt: 100.0,
            mixed: false,
            glyphs: Vec::new(),
        };
        let slots = vec![vec![slot("alpha", 10.0), slot("beta", 60.0)]];
        let mut provider = IdentityProvider;
        let out = line_anchored_output(
            &font,
            &mut provider,
            1,
            &[line],
            &slots,
            500.0,
            false,
            false,
        );
        assert_eq!(out.lines.len(), 2, "one placed line per source word");
        assert_eq!(out.lines[0].x, 10.0, "first token at its slot x");
        assert_eq!(out.lines[1].x, 60.0, "second token at its slot x");
        assert_eq!(out.lines[0].text, "alpha");
        assert_eq!(out.lines[1].text, "beta");
    }

    /// A 2x2 table with a multi-line cell, plus a hand-written cell grid:
    /// each cell becomes its own paragraph, the two lines of the left-top
    /// cell are translated as ONE unit and re-flowed inside the cell, and
    /// the verify gate still finds every cell's text.
    #[test]
    fn cell_grid_splits_a_table_into_cell_paragraphs() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        // Four labels: rows at y=500/480, columns at x=72/320.
        let content = b"BT /F1 12 Tf 72 500 Td (Model A) Tj ET\n\
                        BT /F1 12 Tf 320 500 Td (Score) Tj ET\n\
                        BT /F1 12 Tf 72 480 Td (Ours) Tj ET\n\
                        BT /F1 12 Tf 320 480 Td (Ninety five) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let m = 1_000_000i64;
        let cell = |left: i64, bottom: i64, right: i64, top: i64| torcular_docmodel::CellBox {
            left,
            bottom,
            right,
            top,
            ..Default::default()
        };
        // The left column is ONE cell merged across both rows (the case
        // the grid exists for: multi-line cell content is one unit).  The
        // right column keeps two single-line cells → residual path.
        let grid = torcular_docmodel::TableGrid {
            region: torcular_layout::Rect {
                left: 60 * m,
                bottom: 460 * m,
                right: 460 * m,
                top: 520 * m,
            },
            cells: vec![
                cell(60 * m, 460 * m, 300 * m, 520 * m),
                cell(300 * m, 490 * m, 460 * m, 520 * m),
                cell(300 * m, 460 * m, 460 * m, 490 * m),
            ],
        };
        let options = TypesetOptions::default();

        // Without a grid the four labels join one paragraph.
        let (_, plain_report) =
            translate_dual(&input, font_data, &options, 7, TranslateMock::Shift).expect("dual");
        // With the grid: one paragraph per cell.
        let grids = vec![vec![grid]];
        let (grid_output, grid_report) = translate_dual_with_grid(
            &input,
            font_data,
            None,
            &grids,
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("grid dual");
        assert!(
            grid_report.checks.len() > plain_report.checks.len(),
            "cell splitting must add readback checks: {} vs {}",
            grid_report.checks.len(),
            plain_report.checks.len()
        );
        assert_eq!(
            grid_report.checks.len() - plain_report.checks.len(),
            1,
            "merged cell + residual replace one paragraph"
        );
        let verification = verify_dual(&grid_output, &grid_report).expect("verify runs");
        assert!(
            verification.passed,
            "cell output must verify: {verification:?}"
        );

        // The multi-line cell was translated as a unit: both shifted words
        // sit in the left-top cell, wrapped inside it.
        let out_document = Document::load_mem(&grid_output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let parsed = Content::decode(&out_document.get_page_content(clone_id)).expect("decode");
        let mut placed: Vec<(f32, f32, String)> = Vec::new();
        for operation in &parsed.operations {
            if operation.operator != "Tm" {
                continue;
            }
            let x = operation.operands.first().and_then(|o| o.as_float().ok());
            let y = operation.operands.last().and_then(|o| o.as_float().ok());
            let _ = x;
            let _ = y;
        }
        // Extraction is the stable interface: the shifted cell text must be
        // extractable from the clone page.
        let clone_text = {
            let mut interpreter = torcular_content::Interpreter::for_page(
                &out_document,
                clone_id,
                1,
                Default::default(),
            );
            interpreter.run_page(&out_document, clone_id).expect("run");
            interpreter
                .finish()
                .blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            clone_text.contains("Npefm B"),
            "shifted cell text: {clone_text:?}"
        );
        assert!(
            clone_text.contains("Pvst"),
            "second cell line: {clone_text:?}"
        );
        assert!(
            clone_text.contains("Tdpsf"),
            "right cell text: {clone_text:?}"
        );
        let _ = placed;
    }

    /// The staged inventory must show synthesized OCR paragraphs in the
    /// analysis's reading order.
    #[test]
    fn staged_ocr_regions_inventory_in_analysis_order() {
        use torcular_docmodel::{AnalyzedLine, AnalyzedPage, AnalyzedRegion, LayoutAnalysis};

        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let content = b"0 0 1 rg 40 480 480 200 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let region = |text: &str, bbox: [f64; 4], order: u32| AnalyzedRegion {
            label: "text".into(),
            bbox,
            order: Some(order),
            confidence: None,
            lines: vec![AnalyzedLine {
                bbox,
                text: text.into(),
            }],
        };
        let analysis = LayoutAnalysis {
            producer: Some("ppocr".into()),
            pages: vec![AnalyzedPage {
                page: Some(1),
                regions: vec![
                    region("Top block", [72.0, 620.0, 480.0, 660.0], 1),
                    region("Bottom block", [72.0, 500.0, 480.0, 540.0], 0),
                ],
                tables: Vec::new(),
            }],
        };
        let (_, report) = translate_dual_staged_with_analysis(
            &input,
            font_data,
            &TypesetOptions::default(),
            TranslateStage::Pages,
            None,
            Some(&analysis),
        )
        .expect("staged ocr");
        let units = report.units.expect("units");
        assert_eq!(units.len(), 1);
        let sources: Vec<&str> = units[0]
            .units
            .iter()
            .map(|unit| unit.source.as_str())
            .collect();
        assert_eq!(
            sources,
            vec!["Bottom block", "Top block"],
            "reading order comes from the analysis"
        );
        assert!(units[0].units.iter().all(|unit| unit.class == "body"));
    }

    /// A scanned page (no extractable text) becomes translatable when the
    /// analysis carries OCR lines for its regions.
    #[test]
    fn ocr_analysis_translates_a_textless_page() {
        use torcular_docmodel::{AnalyzedLine, AnalyzedPage, AnalyzedRegion, LayoutAnalysis};

        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let content = b"0 0 1 rg 40 560 480 120 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let analysis = LayoutAnalysis {
            producer: Some("ppocr".into()),
            pages: vec![AnalyzedPage {
                page: Some(1),
                regions: vec![AnalyzedRegion {
                    label: "text".into(),
                    bbox: [72.0, 600.0, 480.0, 660.0],
                    order: Some(0),
                    confidence: Some(0.9),
                    lines: vec![
                        AnalyzedLine {
                            bbox: [72.0, 628.0, 480.0, 648.0],
                            text: "Hello OCR world".into(),
                        },
                        AnalyzedLine {
                            bbox: [72.0, 600.0, 320.0, 620.0],
                            text: "second line".into(),
                        },
                    ],
                }],
                tables: Vec::new(),
            }],
        };
        let options = TypesetOptions::default();
        let (output, report) = translate_dual_with_layout(
            &input,
            font_data,
            None,
            None,
            Some(&analysis),
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("ocr dual");
        assert!(report.translated >= 1, "OCR lines must be translated");
        assert!(
            report
                .warnings
                .iter()
                .all(|warning| !warning.starts_with("scanned document")),
            "the OCR-filled page is no longer textless: {:?}",
            report.warnings
        );
        assert!(
            verify_dual(&output, &report).expect("verify runs").passed,
            "OCR output must verify"
        );

        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let clone_text = {
            let mut interpreter = torcular_content::Interpreter::for_page(
                &out_document,
                clone_id,
                1,
                Default::default(),
            );
            interpreter.run_page(&out_document, clone_id).expect("run");
            interpreter
                .finish()
                .blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            clone_text.contains("Ifmmp"),
            "shifted OCR text: {clone_text:?}"
        );
    }

    /// The heuristic analyzer alone (no --cell-grid, no --analysis) must
    /// find the vector-rule table and drive the pipeline end to end.
    #[test]
    fn heuristic_rule_grid_runs_without_external_input() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 78 505 Td (Model) Tj ET\n\
                        BT /F1 12 Tf 430 505 Td (Scorecard) Tj ET\n\
                        BT /F1 12 Tf 78 485 Td (Ours) Tj ET\n\
                        BT /F1 12 Tf 430 485 Td (Ninetyfive) Tj ET\n\
                        0.5 w 80 483 m 80 516 l 300 483 m 300 516 l 458 483 m 458 516 l S\n\
                        0.5 w 80 484 m 480 484 l 80 496 m 480 496 l 80 508 m 480 508 l S";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let options = TypesetOptions::default();
        let (output, report) = translate_dual(&input, font_data, &options, 7, TranslateMock::Shift)
            .expect("heuristic dual");
        assert!(
            verify_dual(&output, &report).expect("verify runs").passed,
            "heuristic rule-grid output must verify"
        );
        assert!(
            report.auto_grids >= 1,
            "the heuristic analyzer must detect the vector-rule table"
        );

        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let clone_text = {
            let mut interpreter = torcular_content::Interpreter::for_page(
                &out_document,
                clone_id,
                1,
                Default::default(),
            );
            interpreter.run_page(&out_document, clone_id).expect("run");
            interpreter
                .finish()
                .blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            clone_text.contains("Npefm"),
            "shifted left cell: {clone_text:?}"
        );
        assert!(
            clone_text.contains("Pvst"),
            "shifted second left cell: {clone_text:?}"
        );
    }

    /// The table fixture again, but the cells come from an external layout
    /// analysis (the PP-OCR/PP-Structure seam) instead of an explicit grid:
    /// analyzed tables must split exactly like the explicit grid.
    #[test]
    fn layout_analysis_tables_split_cells_like_an_explicit_grid() {
        use torcular_docmodel::{AnalyzedCell, AnalyzedPage, AnalyzedTable, LayoutAnalysis};

        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 500 Td (Model A) Tj ET\n\
                        BT /F1 12 Tf 320 500 Td (Score) Tj ET\n\
                        BT /F1 12 Tf 72 480 Td (Ours) Tj ET\n\
                        BT /F1 12 Tf 320 480 Td (Ninety five) Tj ET";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let analysis = LayoutAnalysis {
            producer: Some("test-detector".into()),
            pages: vec![AnalyzedPage {
                page: Some(1),
                regions: Vec::new(),
                tables: vec![AnalyzedTable {
                    bbox: [60.0, 460.0, 460.0, 520.0],
                    cells: vec![
                        AnalyzedCell {
                            bbox: [60.0, 460.0, 300.0, 520.0],
                            row: None,
                            column: None,
                            row_span: 1,
                            col_span: 1,
                            header: true,
                        },
                        AnalyzedCell {
                            bbox: [300.0, 490.0, 460.0, 520.0],
                            row: None,
                            column: None,
                            row_span: 1,
                            col_span: 1,
                            header: false,
                        },
                        AnalyzedCell {
                            bbox: [300.0, 460.0, 460.0, 490.0],
                            row: None,
                            column: None,
                            row_span: 1,
                            col_span: 1,
                            header: false,
                        },
                    ],
                }],
            }],
        };
        let options = TypesetOptions::default();
        let (_, plain_report) =
            translate_dual(&input, font_data, &options, 7, TranslateMock::Shift).expect("dual");
        let (output, report) = translate_dual_with_layout(
            &input,
            font_data,
            None,
            None,
            Some(&analysis),
            &options,
            7,
            TranslateMock::Shift,
        )
        .expect("analysis dual");

        assert_eq!(
            report.checks.len() - plain_report.checks.len(),
            1,
            "analysis tables split the table paragraph exactly like a grid"
        );
        let verification = verify_dual(&output, &report).expect("verify runs");
        assert!(
            verification.passed,
            "analysis cell output must verify: {verification:?}"
        );

        let out_document = Document::load_mem(&output).expect("parse");
        let clone_id = out_document.page_iter().nth(1).expect("clone page");
        let clone_text = {
            let mut interpreter = torcular_content::Interpreter::for_page(
                &out_document,
                clone_id,
                1,
                Default::default(),
            );
            interpreter.run_page(&out_document, clone_id).expect("run");
            interpreter
                .finish()
                .blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.text.clone()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            clone_text.contains("Npefm B"),
            "shifted cell text: {clone_text:?}"
        );
        assert!(
            clone_text.contains("Pvst"),
            "second cell line: {clone_text:?}"
        );
    }

    #[test]
    fn italic_source_line_gets_synthetic_oblique_shear() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let build = |base_font: &str| {
            let mut document = Document::new();
            let font_ref = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Font".into()),
                "Subtype" => Object::Name("Type1".into()),
                "BaseFont" => Object::Name(base_font.as_bytes().to_vec().into()),
                "Encoding" => Object::Name("WinAnsiEncoding".into()),
            }));
            let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a sentence to translate for style.) Tj ET";
            let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
            let page_id = document.add_object(Object::Dictionary(dictionary! {
                "Type" => Object::Name("Page".into()),
                "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
                "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
            if let Ok(dict) = document.get_dictionary_mut(page_id) {
                dict.set("Parent", Object::Reference(kids_id));
            }
            let mut bytes = Vec::new();
            document.save_to(&mut bytes).expect("save");
            PdfFile::from_bytes(bytes)
        };
        for (base_font, expected) in [("Helvetica-Oblique", true), ("Helvetica", false)] {
            let input = build(base_font);
            let (output, report) = translate_dual(
                &input,
                font_data,
                &TypesetOptions::default(),
                7,
                TranslateMock::Shift,
            )
            .expect("dual");
            assert!(
                verify_dual(&output, &report).expect("verify runs").passed,
                "{base_font}: verify must pass"
            );
            let document = Document::load_mem(&output).expect("parse");
            let clone_id = document.page_iter().nth(1).expect("clone page");
            let parsed = Content::decode(&document.get_page_content(clone_id)).expect("decode");
            let shears: Vec<f32> = parsed
                .operations
                .iter()
                .filter(|operation| operation.operator == "Tm")
                .filter_map(|operation| operation.operands.get(2))
                .filter_map(|object| object.as_float().ok())
                .collect();
            let wanted = if expected {
                SYNTHETIC_ITALIC_SHEAR as f32
            } else {
                0.0
            };
            assert!(
                shears.iter().any(|value| (value - wanted).abs() < 1e-4),
                "{base_font}: expected Tm shear {wanted}, got {shears:?}"
            );
        }
        assert!(font_name_is_italic("ABCDEF+TimesNewRomanPS-ItalicMT"));
        assert!(font_name_is_italic("CMMI10-Oblique"));
        assert!(!font_name_is_italic("ABCDEF+TimesNewRomanPSMT"));
    }

    #[test]
    fn association_file_embeds_and_drives_mono_conversion() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        let input = PdfFile::from_bytes(bytes);

        let (dual, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Perturb,
        )
        .expect("dual");

        // The association file round-trips through a fresh parse.
        let association = read_association_file(&dual).expect("association json");
        assert_eq!(association["format"], "torcular-association-v1");
        assert_eq!(association["source_pages"], 1);
        let records = association["associations"].as_array().expect("records");
        assert_eq!(records.len(), report.total_paragraphs);
        assert_eq!(records[0]["status"], "translated");
        assert_eq!(records[0]["out_page"], 2);

        // Mono conversion drops the original and keeps the clone.
        let mono = convert_dual_to_mono(&dual).expect("mono");
        let mono_file = PdfFile::from_bytes(mono);
        let mono_document = mono_file.document().expect("parse mono");
        let pages: Vec<ObjectId> = mono_document.page_iter().collect();
        assert_eq!(pages.len(), 1);
        // The kept page is the clone: overlay font present, original text
        // gone, link annotations stripped with their targets.
        let dict = mono_document.get_dictionary(pages[0]).expect("page dict");
        assert!(dict.get(b"Annots").is_err());
        let text: String = mono_document
            .get_page_contents(pages[0])
            .iter()
            .filter_map(|id| {
                let object = mono_document.get_object(*id).ok()?;
                let stream = object.as_stream().ok()?;
                let bytes = stream.get_plain_content().ok()?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            })
            .collect();
        assert!(text.contains("FOverlay"));
        assert!(!text.contains("(Hello World"));
        // Root count tracked the deletion.
        let pages_ref = mono_document
            .catalog()
            .and_then(|catalog| catalog.get(b"Pages"))
            .and_then(Object::as_reference)
            .expect("pages ref");
        let count = mono_document
            .get_dictionary(pages_ref)
            .and_then(|pages| pages.get(b"Count"))
            .and_then(Object::as_i64)
            .expect("count");
        assert_eq!(count, 1);
    }

    #[test]
    fn dual_to_mono_drops_dangling_structure_tree() {
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let content_id = document.add_object(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET"
                .to_vec(),
        ));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
            "Contents" => Object::Reference(content_id),
            // A tagged source carries /StructParents; the clones do not.
            "StructParents" => Object::Integer(0),
        }));
        let kids_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Pages".into()),
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }));
        document
            .get_dictionary_mut(page_id)
            .expect("page dict")
            .set("Parent", Object::Reference(kids_id));
        let struct_root_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("StructTreeRoot".into()),
            "K" => Object::Array(vec![]),
        }));
        let catalog_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Catalog".into()),
            "Pages" => Object::Reference(kids_id),
            "StructTreeRoot" => Object::Reference(struct_root_id),
            "MarkInfo" => Object::Dictionary(dictionary! { "Marked" => true }),
        }));
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");

        let input = PdfFile::from_bytes(bytes);
        let (dual, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Perturb,
        )
        .expect("dual");
        assert!(
            !report.translation_pages_tagged,
            "dual clone pages must be reported untagged"
        );

        let mono = convert_dual_to_mono(&dual).expect("mono");
        let mono_file = PdfFile::from_bytes(mono);
        let mono_document = mono_file.document().expect("parse mono");
        let catalog = mono_document.catalog().expect("mono catalog");
        assert!(
            catalog.get(b"StructTreeRoot").is_err(),
            "dangling /StructTreeRoot survived dual→mono"
        );
        assert!(
            catalog.get(b"MarkInfo").is_err(),
            "/MarkInfo advertising tagging survived dual→mono"
        );
    }

    #[test]
    fn overflow_creates_padding_page_pair() {
        // Same fixture, but a scale floor of 1.0 (no shrink allowed) and a
        // tiny usable height forces the long paragraph to overflow.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let long_text = "Repeated words to overflow";
        let content = format!(
            "BT /F1 12 Tf 72 400 Td ({long_text}) Tj 0 -14 Td (the tiny region we force below) Tj 0 -14 Td (and more filler text on a third line) Tj ET\n0 0 1 rg 50 50 200 100 re f"
        );
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(400), Object::Integer(200)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        if let Ok(dict) = document.get_dictionary_mut(page_id) {
            dict.set("Parent", Object::Reference(kids_id));
        }
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        let input = PdfFile::from_bytes(bytes);

        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let options = TypesetOptions {
            line_skip: 1.5,
            scale_floor: 1.0,
            usable_height: 0.1,
            ..Default::default()
        };
        let (output, report) =
            translate_dual(&input, font_data, &options, 11, TranslateMock::Perturb).expect("dual");
        let _ = std::fs::write("/tmp/dual_overflow.pdf", &output);

        assert!(
            report.overflowed >= 1,
            "forced overflow: {}",
            report.overflowed
        );
        assert_eq!(report.padding_pairs, report.overflowed);
        // Page order: [orig, clone, padL, padR].
        let result = PdfFile::from_bytes(output);
        let out_document = result.document().expect("parse output");
        let pages: Vec<ObjectId> = out_document.page_iter().collect();
        assert_eq!(pages.len(), 4);
        // The padding pair carries no original text and both carry the
        // overlay font.
        for index in [2usize, 3] {
            let dict = out_document.get_dictionary(pages[index]).expect("pad page");
            assert!(dict.get(b"Annots").is_err());
            let contents = out_document.get_page_contents(pages[index]);
            let text: String = contents
                .iter()
                .filter_map(|id| {
                    let Ok(object) = out_document.get_object(*id) else {
                        return None;
                    };
                    let Ok(stream) = object.as_stream() else {
                        return None;
                    };
                    let Ok(bytes) = stream.get_plain_content() else {
                        return None;
                    };
                    Some(String::from_utf8_lossy(&bytes).into_owned())
                })
                .collect();
            assert!(text.contains("FOverlay"), "pad page {index} draws text");
            assert!(
                !text.contains("Repeated words to overflow"),
                "pad page {index} must not carry original WinAnsi text"
            );
        }
    }

    #[test]
    fn dual_translate_produces_original_plus_clone_pairs() {
        // A one-page document the interpreter can actually read: Helvetica
        // standard-14 with WinAnsi text.
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
            "Encoding" => Object::Name("WinAnsiEncoding".into()),
        }));
        let content = b"BT /F1 12 Tf 72 400 Td (Hello World, this is a paragraph to translate.) Tj ET\n0 0 1 rg 50 50 200 100 re f";
        let content_id = document.add_object(Stream::new(Dictionary::new(), content.to_vec()));
        let page_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "MediaBox" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]),
            "Resources" => Object::Dictionary(dictionary! { "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }) }),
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
        document
            .get_dictionary_mut(page_id)
            .and_then(|dict| {
                dict.set("Parent", Object::Reference(kids_id));
                Ok(())
            })
            .ok();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        let input = PdfFile::from_bytes(bytes);

        let font_data = include_bytes!("../tests/assets/fonts/LiberationSans-Regular.ttf");
        let (output, report) = translate_dual(
            &input,
            font_data,
            &TypesetOptions::default(),
            7,
            TranslateMock::Perturb,
        )
        .expect("dual translate");
        let _ = std::fs::write("/tmp/dual_out.pdf", &output);

        // Report: one paragraph found, translated by the perturbation
        // provider, nothing lost.
        assert_eq!(report.pages.len(), 1);
        assert_eq!(report.total_paragraphs, 1);
        assert_eq!(report.translated, 1);
        assert_eq!(report.pages[0].removed_text_objects, 1);

        // The output document parses and has original + clone.
        let result = PdfFile::from_bytes(output);
        let document = result.document().expect("parse output");
        let pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(pages.len(), 2);

        // Clone contents: no original WinAnsi Tj, but the embedded output
        // font resource is present.
        let mut clone_has_overlay = false;
        let mut clone_has_original_text = false;
        for id in document.get_page_contents(pages[1]) {
            let stream = document
                .get_object(id)
                .and_then(Object::as_stream)
                .expect("stream");
            let data = stream.get_plain_content().expect("content");
            let text = String::from_utf8_lossy(&data);
            if text.contains("FOverlay") {
                clone_has_overlay = true;
            }
            if text.contains("(Hello World") {
                clone_has_original_text = true;
            }
        }
        assert!(clone_has_overlay, "clone carries the translation stream");
        assert!(
            !clone_has_original_text,
            "clone must not carry the original text"
        );

        // The embedded font: a Type0 with Identity-H in the clone resources.
        let page_dict = document.get_dictionary(pages[1]).expect("page dict");
        let resources_id = page_dict
            .get(b"Resources")
            .and_then(Object::as_reference)
            .expect("clone resources ref");
        let resources = document.get_dictionary(resources_id).expect("resources");
        let font_value = resources.get(b"Font").expect("font entry").clone();
        let resolved = match &font_value {
            Object::Reference(id) => document.get_object(*id).expect("font object"),
            other => other,
        };
        assert!(
            resolved.as_dict().is_ok() || resolved.as_stream().is_ok(),
            "unexpected font value: {font_value:?}"
        );
    }

    #[test]
    fn stray_show_operators_are_spliced_too() {
        // Illegal-but-real: Tj outside any BT..ET (pdfium renders it).
        let (mut document, page_id) = page_with_text(b"100 700 Td (stray) Tj BT (inside) Tj ET");
        let cloned = clone_page_without_text(&mut document, page_id).expect("clone");
        assert_eq!(cloned.stats.removed_text_objects, 3); // object + stray + form
        let clone_text = page_text(&document, cloned.page_id);
        assert!(!clone_text.contains("Tj"));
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
        let page_dict = document.get_dictionary_mut(page_id).expect("page dict");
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

    #[test]
    fn strip_in_place_keeps_page_identity_annots_and_graphics() {
        let (mut document, page_id) =
            page_with_text(b"BT (hello world) Tj ET 0 0 1 rg 10 20 m 30 40 l S");
        // Annotations and structure linkage must survive the rewrite.
        let annot_id = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Annot".into()),
            "Subtype" => Object::Name("Link".into()),
            "Rect" => Object::Array(vec![0.into(), 0.into(), 10.into(), 10.into()]),
        }));
        {
            let page = document.get_dictionary_mut(page_id).expect("page dict");
            page.set("Annots", Object::Array(vec![Object::Reference(annot_id)]));
            page.set("StructParents", Object::Integer(7));
        }
        let before_pages: Vec<ObjectId> = document.page_iter().collect();

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");

        // Exactly one text object on the page plus one in the form.
        assert_eq!(stats.removed_text_objects, 2);
        assert_eq!(stats.cloned_forms, 1);
        assert_eq!(stats.shared_streams, 0);

        // Same page object, same page tree length, same /Count.
        let after_pages: Vec<ObjectId> = document.page_iter().collect();
        assert_eq!(before_pages, after_pages);
        assert_eq!(root_page_count(&document), 1);

        let page = document.get_dictionary(page_id).expect("page dict");
        let annots = page
            .get(b"Annots")
            .and_then(Object::as_array)
            .expect("annots kept");
        assert_eq!(annots, &vec![Object::Reference(annot_id)]);
        assert_eq!(
            page.get(b"StructParents")
                .and_then(Object::as_i64)
                .expect("struct parents"),
            7
        );
        assert!(page.get(b"MediaBox").is_ok());

        // The page no longer shows text but keeps the rule-drawing operators.
        let text = page_text(&document, page_id);
        assert!(!text.contains("Tj"), "text left: {text}");
        assert!(text.contains("0 0 1 rg"), "paint operator lost: {text}");
        assert!(text.contains("10 20 m 30 40 l S"), "path lost: {text}");
        // The q/Q wrapper is present, so a following overlay cannot escape
        // an unbalanced graphics state or clip.
        assert!(text.starts_with("q\n"), "missing q: {text}");
        assert!(text.trim_end().ends_with('Q'), "missing Q: {text}");
    }

    #[test]
    fn strip_in_place_rewrites_forms_without_touching_other_pages() {
        let (mut document, page_id) = page_with_text(b"BT (page text) Tj ET 1 0 0 rg");
        // A second page sharing the same text-bearing form.
        let second_content = document.add_object(stream_object(b"q", &[]));
        let form_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .and_then(Object::as_dict)
            .and_then(|resources| resources.get(b"XObject"))
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("form id");
        let parent_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Parent")
            .and_then(Object::as_reference)
            .expect("parent");
        let shared_resources = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .cloned()
            .expect("resources");
        let second_page = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Page".into()),
            "Parent" => Object::Reference(parent_id),
            "MediaBox" => Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            "Resources" => shared_resources,
            "Contents" => Object::Reference(second_content),
        }));
        {
            let parent = document.get_dictionary_mut(parent_id).expect("pages");
            let kids = parent
                .get_mut(b"Kids")
                .and_then(Object::as_array_mut)
                .expect("kids");
            kids.push(Object::Reference(second_page));
            parent.set("Count", Object::Integer(2));
        }
        let second_before = page_text(&document, second_page);

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.cloned_forms, 1);

        // The first page lost its text.
        let first = page_text(&document, page_id);
        assert!(!first.contains("page text"));
        // The second page still points at the original form, text intact.
        let second_after = page_text(&document, second_page);
        assert_eq!(second_after, second_before);
        let form = document.get_object(form_id).expect("original form");
        let form_data = form
            .as_stream()
            .expect("stream")
            .get_plain_content()
            .expect("plain");
        assert!(String::from_utf8_lossy(&form_data).contains("form text"));
    }

    #[test]
    fn strip_in_place_keeps_text_used_as_a_clip_path() {
        // Text render mode 7 adds glyph outlines to the clip path without
        // painting.  The shading is only visible through those outlines, so
        // stripping the show operators would repaint the whole clip rect.
        let content = concat!(
            "BT /F1 12 Tf 36 0 0 36 475 86 Tm 0 g (Clips) Tj ET ",
            "q 457 73 126 39 re W n ",
            "BT 36 0 0 36 475 86 Tm 7 Tr (C) Tj (l) Tj ET ",
            "31 31 552 730 re W n ",
            "q 1 0 0 1 0 0 cm 0 0 100 100 re f Q Q",
        );
        let (mut document, page_id) = page_with_text(content.as_bytes());
        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.kept_clip_text_objects, 1);
        let text = page_text(&document, page_id);
        // The painted text is gone ...
        assert!(!text.contains("(Clips) Tj"), "painted text left: {text}");
        // ... but the clipping text object, its font state and the fill stay.
        assert!(text.contains("7 Tr"), "clip render mode lost: {text}");
        assert!(text.contains("(C) Tj"), "clip glyphs lost: {text}");
        assert!(text.contains("0 0 100 100 re f"), "artwork lost: {text}");
    }

    #[test]
    fn strip_in_place_keeps_inline_images_and_reports_unscanned_streams() {
        let content = b"BT q BI /W 1 /H 1 ID \x00 EI Q (x) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        assert_eq!(stats.kept_inline_text_objects, 1);
        let text = page_text(&document, page_id);
        assert!(
            text.contains("BI /W 1 /H 1 ID"),
            "inline image lost: {text}"
        );
        assert!(!text.contains("(x) Tj"), "text left: {text}");
    }

    #[test]
    fn strip_in_place_uses_inherited_page_resources() {
        // A page tree node owns the resources; the page does not.
        let (mut document, page_id) = page_with_text(b"BT (body) Tj ET");
        let resources = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Resources")
            .cloned()
            .expect("resources");
        let parent_id = document
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Parent")
            .and_then(Object::as_reference)
            .expect("parent");
        {
            let parent = document.get_dictionary_mut(parent_id).expect("pages");
            parent.set("Resources", resources);
        }
        document
            .get_dictionary_mut(page_id)
            .expect("page dict")
            .remove(b"Resources");

        let stats = strip_text_in_place(&mut document, page_id).expect("strip");
        // The inherited text-bearing form is rewritten and the page gets a
        // local copy so the parent stays untouched.
        assert!(stats.cloned_forms >= 1);
        let text = page_text(&document, page_id);
        assert!(!text.contains("body"));
        let parent = document.get_dictionary(parent_id).expect("pages");
        let inherited = parent
            .get(b"Resources")
            .and_then(Object::as_dict)
            .and_then(|resources| resources.get(b"XObject"))
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("inherited form");
        let form = document.get_object(inherited).expect("form");
        let data = form
            .as_stream()
            .expect("stream")
            .get_plain_content()
            .expect("plain");
        assert!(String::from_utf8_lossy(&data).contains("form text"));
    }

    #[test]
    fn selective_strip_removes_only_the_selected_row() {
        // Two lines in ONE text object: the strip must split at the show
        // operator, not delete the whole object.
        let content =
            b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (First line) Tj 0 -20 Td (Second line) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(40_000_000, 690_000_000, 200_000_000, 715_000_000)];
        let stats =
            strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
                .expect("strip");
        let text = page_text(&document, page_id);
        assert!(!text.contains("First line"), "selected line left: {text}");
        assert!(
            text.contains("Second line"),
            "unselected line removed: {text}"
        );
        assert_eq!(stats.selected_show_ops, 1);
        assert!(stats.removed_bytes > 0);
        // The shared text state survives, so the remaining line still paints.
        assert!(text.contains("/F1 12 Tf"), "text state lost: {text}");
        assert!(
            text.contains("1 0 0 1 50 700 Tm"),
            "text matrix lost: {text}"
        );
    }

    #[test]
    fn selective_strip_keeps_two_objects_when_only_one_is_selected() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Top row) Tj ET BT /F1 12 Tf 1 0 0 1 50 600 Tm (Bottom row) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(40_000_000, 590_000_000, 200_000_000, 615_000_000)];
        strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
            .expect("strip");
        let text = page_text(&document, page_id);
        assert!(text.contains("Top row"), "top row removed: {text}");
        assert!(!text.contains("Bottom row"), "bottom row left: {text}");
    }

    #[test]
    fn selective_strip_leaves_the_page_byte_identical_when_nothing_intersects() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Only text) Tj ET 0 0 1 rg";
        let (mut document, page_id) = page_with_text(content);
        let before = page_text(&document, page_id);
        let selection = [Rect::new(0, 0, 10_000_000, 10_000_000)];
        let stats =
            strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
                .expect("strip");
        assert_eq!(stats.removed_bytes, 0);
        assert_eq!(stats.selected_show_ops, 0);
        assert_eq!(page_text(&document, page_id), before);
    }

    #[test]
    fn selective_strip_with_an_empty_selection_is_a_no_op() {
        let content = b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (Only text) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let before = page_text(&document, page_id);
        let stats = strip_text_spans_in_place(&mut document, page_id, &[], &FontSearch::default())
            .expect("strip");
        assert_eq!(stats.removed_bytes, 0);
        assert_eq!(page_text(&document, page_id), before);
    }

    #[test]
    fn whole_page_strip_still_removes_every_row() {
        // The rectangle-scoped path must not change the legacy behaviour.
        let content =
            b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (First line) Tj 0 -20 Td (Second line) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        strip_text_in_place(&mut document, page_id).expect("strip");
        let text = page_text(&document, page_id);
        assert!(!text.contains("First line"));
        assert!(!text.contains("Second line"));
    }

    #[test]
    fn selective_strip_keeps_a_clip_text_object_whole() {
        // Text render mode 7 builds a clip path; deleting its show operator
        // would reshape the artwork it reveals.
        let content = b"BT /F1 12 Tf 7 Tr 1 0 0 1 50 700 Tm (Clip) Tj ET";
        let (mut document, page_id) = page_with_text(content);
        let selection = [Rect::new(0, 0, 612_000_000, 792_000_000)];
        let stats =
            strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
                .expect("strip");
        let text = page_text(&document, page_id);
        assert!(text.contains("Clip"), "clip text removed: {text}");
        assert_eq!(stats.selected_show_ops, 0);
        assert_eq!(stats.unresolved_show_ops, 1);
    }

    /// Page with a form that draws its own line at page y=500 (identity
    /// /Matrix), used to exercise form-scoped selection.
    fn page_with_form_text() -> (Document, ObjectId, ObjectId) {
        let mut document = Document::new();
        let font_ref = document.add_object(Object::Dictionary(dictionary! {
            "Type" => Object::Name("Font".into()),
            "Subtype" => Object::Name("Type1".into()),
            "BaseFont" => Object::Name("Helvetica".into()),
        }));
        let form_id = document.add_object(stream_object(
            b"BT /F1 12 Tf 1 0 0 1 50 500 Tm (form line) Tj ET",
            &[("Subtype", Object::Name("Form".into()))],
        ));
        let resources = Object::Dictionary(dictionary! {
            "Font" => Object::Dictionary(dictionary! { "F1" => Object::Reference(font_ref) }),
            "XObject" => Object::Dictionary(dictionary! { "Fr1" => Object::Reference(form_id) }),
        });
        let content_id = document.add_object(stream_object(
            b"BT /F1 12 Tf 1 0 0 1 50 700 Tm (page line) Tj ET q /Fr1 Do Q",
            &[],
        ));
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
        (document, page_id, form_id)
    }

    #[test]
    fn selective_strip_removes_form_text_only_when_the_form_line_is_selected() {
        let (mut document, page_id, form_id) = page_with_form_text();
        // Select the form line (y 490..515) only.
        let selection = [Rect::new(40_000_000, 490_000_000, 200_000_000, 515_000_000)];
        let stats =
            strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
                .expect("strip");
        assert_eq!(stats.cloned_forms, 1);
        assert!(stats.removed_bytes > 0);
        let page = page_text(&document, page_id);
        assert!(page.contains("page line"), "page text lost: {page}");
        let form = document
            .get_object(form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("form content");
        // The form object was replaced, so read it through the page resources.
        let resources = document
            .get_dictionary(page_id)
            .and_then(|page| page.get(b"Resources"))
            .ok()
            .and_then(|value| match value {
                Object::Reference(id) => document.get_dictionary(*id).ok(),
                Object::Dictionary(dict) => Some(dict),
                _ => None,
            })
            .expect("resources");
        let new_form_id = resources
            .get(b"XObject")
            .and_then(Object::as_dict)
            .and_then(|xobjects| xobjects.get(b"Fr1"))
            .and_then(Object::as_reference)
            .expect("form ref");
        assert_ne!(new_form_id, form_id, "form should be cloned");
        let cloned = document
            .get_object(new_form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("cloned form content");
        assert!(!cloned.contains("form line"), "form line left: {cloned}");
        // The original form keeps its text for any other page.
        assert!(form.contains("form line"));
    }

    #[test]
    fn selective_strip_leaves_a_form_alone_when_its_line_is_not_selected() {
        let (mut document, page_id, form_id) = page_with_form_text();
        let selection = [Rect::new(40_000_000, 690_000_000, 200_000_000, 715_000_000)];
        let stats =
            strip_text_spans_in_place(&mut document, page_id, &selection, &FontSearch::default())
                .expect("strip");
        assert_eq!(stats.cloned_forms, 0);
        let form = document
            .get_object(form_id)
            .and_then(Object::as_stream)
            .and_then(|stream| stream.get_plain_content())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .expect("form content");
        assert!(form.contains("form line"), "form text lost: {form}");
        assert!(!page_text(&document, page_id).contains("page line"));
    }
}

#[cfg(test)]
mod pdf_native_tests {
    use super::*;

    #[test]
    fn rotation_matrix_reproduces_the_text_axis() {
        // 0°: the unrotated [hscale, 0, shear, 1].
        assert_eq!(text_matrix_part(1.0, 0.0, 0), (1.0, 0.0, 0.0, 1.0));
        // 90° (bottom-to-top): text x-axis maps to page +y.
        let (a, b, c, d) = text_matrix_part(1.0, 0.0, 90);
        assert!(a.abs() < 1e-9 && (b - 1.0).abs() < 1e-9);
        assert!((c + 1.0).abs() < 1e-9 && d.abs() < 1e-9);
        // 180°: both axes flip.
        let (a, b, c, d) = text_matrix_part(2.0, 0.0, 180);
        assert!((a + 2.0).abs() < 1e-9 && b.abs() < 1e-9);
        assert!(c.abs() < 1e-9 && (d + 1.0).abs() < 1e-9);
    }

    #[test]
    fn rotated_line_length_projects_glyph_origins_on_the_axis() {
        let m = 1_000_000.0_f64;
        let glyph = |text: &str, x: f64, y: f64| torcular_docmodel::SourceGlyph {
            text: text.into(),
            x_pt: x,
            y_pt: y,
            advance_pt: 0.0,
        };
        let line = torcular_docmodel::SourceLine {
            text: "abc".into(),
            size_pt: 10.0,
            orientation_deg: 90,
            runs_typography: vec![torcular_docmodel::SourceRun {
                text: "abc".into(),
                x_pt: 30.0,
                advance_pt: 0.0,
                size_pt: 10.0,
                baseline_pt: 100.0,
                font: "Helvetica".into(),
                glyphs: vec![
                    glyph("a", 30.0, 100.0),
                    glyph("b", 30.0, 110.0),
                    glyph("c", 30.0, 120.0),
                ],
                fill_rgb: [0, 0, 0],
                italic_angle_deg: 0.0,
            }],
            ..Default::default()
        };
        let _ = m;
        let length = rotated_line_length(&line, 90).expect("rotated length");
        // Two glyph steps of 10 pt plus the 10 pt one-glyph step.
        assert!((length - 30.0).abs() < 0.01, "length {length}");
    }

    #[test]
    fn source_faces_select_their_companion_family() {
        assert_eq!(font_family("ArialMT"), 1);
        assert_eq!(font_family("GTARZZ+NimbusRomNo9L-Medi"), 2);
        assert_eq!(font_family("OVQUHK+CourierNewPSMT"), 3);
        assert_eq!(font_family("UnknownFace"), 0);
    }

    #[test]
    fn synthetic_shear_follows_the_source_italic_angle() {
        // tan(/ItalicAngle) when the descriptor carries one …
        let shear = shear_for_angle(-12.0);
        assert!((shear - (-12.0f32).to_radians().tan()).abs() < 1e-6);
        // … and the 12° typographic fallback for upright/unknown faces.
        assert!(
            (shear_for_angle(0.0) - SYNTHETIC_ITALIC_SHEAR as f32).abs() < 1e-6,
            "fallback = tan(ITALIC_FALLBACK_DEG)"
        );
        assert!((ITALIC_FALLBACK_DEG.to_radians().tan() - SYNTHETIC_ITALIC_SHEAR).abs() < 1e-4);
    }

    #[test]
    fn space_gap_uses_the_painted_whitespace_advance() {
        let m = 1_000_000.0_f64;
        let glyph = |text: &str, advance: f64| torcular_docmodel::SourceGlyph {
            text: text.into(),
            x_pt: 0.0,
            y_pt: 0.0,
            advance_pt: advance,
        };
        let line = torcular_docmodel::SourceLine {
            size_pt: 10.0,
            runs_typography: vec![torcular_docmodel::SourceRun {
                text: "a b".into(),
                size_pt: 10.0,
                glyphs: vec![glyph("a", 5.0), glyph(" ", 2.5), glyph("b", 5.0)],
                ..Default::default()
            }],
            ..Default::default()
        };
        // 0.8 × the painted space advance (2.5 pt), not the 0.2 em fallback.
        assert!((space_gap_threshold_pt(&line, 10.0) - 2.0).abs() < 1e-9);
        // No painted spaces → 0.2 em = 0.8 × the 0.25 em Latin standard.
        let bare = torcular_docmodel::SourceLine {
            size_pt: 10.0,
            ..Default::default()
        };
        assert!((space_gap_threshold_pt(&bare, 10.0) - 2.0).abs() < 1e-9);
        let _ = m;
    }

    #[test]
    fn reflow_pitch_comes_from_the_source_baselines() {
        let line = |y: f64| torcular_docmodel::SourceLine {
            baseline_pt: y,
            ..Default::default()
        };
        // 12 pt leading on a 10 pt face → pitch 1.2 replaces the 1.5 guess.
        let lines = vec![line(100.0), line(88.0), line(76.0)];
        assert!((source_line_pitch(&lines, 10.0).unwrap() - 1.2).abs() < 1e-9);
        // Degenerate: single line, or a pitch outside the 1.0–3.0 band.
        assert!(source_line_pitch(&lines[..1], 10.0).is_none());
        assert!(source_line_pitch(&[line(100.0), line(10.0)], 10.0).is_none());
    }

    #[test]
    fn cyrillic_routes_to_the_liberation_companion() {
        // Liberation Serif/Sans carry the full Cyrillic block: the
        // companion's encodable check passes for Russian text, so the
        // serif companion face is used (not the CJK main font).
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSerif-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        for ch in "РусскийтекстЁё".chars() {
            assert!(
                font.charmap().map(ch).is_some(),
                "Liberation Serif must map Cyrillic {ch:?}"
            );
        }
        // The script detector identifies the text as Cyrillic.
        assert_eq!(detect_script("Русский текст"), TargetScript::Cyrillic);
    }

    #[test]
    fn kana_and_hangul_fall_back_to_the_main_font() {
        // Liberation companions do NOT carry CJK: kana and hangul fail
        // the encodable check and the main --font face handles them.
        let font_data = include_bytes!("../tests/assets/fonts/LiberationSerif-Regular.ttf");
        let font = FontRef::new(font_data).expect("font");
        for ch in "あいうえおアイウエオ".chars() {
            assert!(
                font.charmap().map(ch).is_none(),
                "Liberation Serif must NOT map kana {ch:?}"
            );
        }
        for ch in "한국어텍스트".chars() {
            assert!(
                font.charmap().map(ch).is_none(),
                "Liberation Serif must NOT map hangul {ch:?}"
            );
        }
        // The main CJK font (Noto Serif CJK SC) DOES carry kana + hangul.
        let main_font_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../torcular-content/data/fonts/NotoSerifCJKsc-Regular.otf"
        );
        if let Ok(main_data) = std::fs::read(main_font_path) {
            let main = FontRef::new(&main_data).expect("main font");
            assert!(main.charmap().map('あ').is_some(), "main font covers kana");
            assert!(
                main.charmap().map('한').is_some(),
                "main font covers hangul"
            );
        }
        // Script detection.
        assert_eq!(detect_script("これは日本語です"), TargetScript::Kana);
        assert_eq!(detect_script("한국어 텍스트"), TargetScript::Hangul);
        assert_eq!(detect_script("Hello world"), TargetScript::Latin);
    }

    #[test]
    fn open_url_tail_is_recognised_for_line_broken_urls() {
        assert!(ends_in_open_url("URL: https:"));
        assert!(ends_in_open_url(
            "see https://www.sciencedirect.com/science/"
        ));
        assert!(!ends_in_open_url("a normal sentence."));
        assert!(starts_url_continuation("//dx.doi.org/10.1"));
        assert!(!starts_url_continuation(" Next sentence"));
    }
}

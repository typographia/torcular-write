//! Redaction apply (T11).
//!
//! Implements ISO 32000-1 §12.5.6.23's "apply redaction" as four ordered
//! effects per region: remove the text painted under it, drop the annotations
//! that intersect it, paint an opaque fill over it, and collect the objects
//! that the edit made unreachable.
//!
//! The text removal is the translation kernel's show-operator selection
//! ([`crate::translate::strip_text_spans_in_place`] over [`crate::select`]), so
//! a redaction and a translation delete a line the same way.  Content splice
//! and save go through [`crate::content_edit`] and [`crate::edit`] — this
//! module owns no second writer.

use std::collections::{BTreeMap, BTreeSet};

use torcular_content::substitute::FontSearch;
use torcular_layout::Rect;
use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, Object, PdfFile};

use crate::content_edit::append_content_stream;
use crate::edit::{EditError, EditTransaction, SaveMode};
use crate::protect::CryptoOptions;
use crate::translate::strip_text_spans_in_place;
use crate::WriteError;

/// One rectangle to redact, in PDF user space (bottom-left origin, points).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RedactionRegion {
    /// 1-based page number.
    pub page: u32,
    /// `[left, bottom, right, top]` in points.
    pub rect: [f64; 4],
}

/// What the caller wants redacted.
#[derive(Clone, Debug, PartialEq)]
pub struct RedactionPlan {
    /// Explicit regions.  Ignored when `from_annotations` is set.
    pub regions: Vec<RedactionRegion>,
    /// Drop annotations whose `/Rect` intersects a region.  A `/Redact` mark
    /// used as the source is always dropped.
    pub remove_annotations: bool,
    /// Opaque fill painted over each region (default white).
    pub fill: [f64; 3],
    /// Build the regions from the document's `/Redact` annotations instead of
    /// `regions`.
    pub from_annotations: bool,
}

impl Default for RedactionPlan {
    fn default() -> Self {
        Self {
            regions: Vec::new(),
            remove_annotations: true,
            fill: [1.0, 1.0, 1.0],
            from_annotations: false,
        }
    }
}

/// What [`apply_redactions`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RedactionReport {
    /// Pages that carried at least one region.
    pub pages_touched: usize,
    /// Text-showing operators deleted.
    pub operations_removed: usize,
    /// Annotations dropped from `/Annots` arrays.
    pub annotations_removed: usize,
    /// Page `/Thumb` streams dropped from redacted pages (they can retain the
    /// unredacted appearance).
    pub thumbnails_removed: usize,
    /// Painted vector paths wholly inside a region (removed from page content).
    pub vector_paths_removed: usize,
    /// Painted vector paths partially intersecting a region (clipped to keep
    /// only the part outside the redaction regions).
    pub vector_paths_clipped: usize,
    /// Decoded raster image pixels cleared because a partially covered image
    /// placement intersects a redaction region.
    pub image_pixels_redacted: usize,
    /// Optional-content layers/OCGs removed from the document configuration
    /// because no surviving content, resource or annotation referenced them.
    pub layers_removed: usize,
    /// The input carried encryption and was decrypted with the supplied
    /// password.
    pub input_encrypted: bool,
    /// The output was encrypted by the requested Standard AES-256 settings.
    pub output_encrypted: bool,
    /// Objects removed because the edit made them unreachable.
    pub objects_removed: usize,
    /// `true` when the output kept the original bytes as a prefix.  Redaction
    /// currently always performs a full rewrite because it removes objects.
    pub saved_incrementally: bool,
}

/// A typed redaction failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedactionError {
    /// The input is not a PDF.
    NotPdf,
    /// The input is encrypted; write-time crypto is out of scope.
    EncryptedInput,
    /// The document could not be parsed.
    Parse,
    /// A requested 1-based page does not exist.
    PageNotFound(u32),
    /// The object graph has no `/Root` catalog.
    MissingCatalog,
    /// A content/resource edit failed.
    Write(WriteError),
    /// The transaction could not save the edited graph.
    Transaction(EditError),
}

impl std::fmt::Display for RedactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPdf => write!(f, "not a PDF file"),
            Self::EncryptedInput => write!(f, "encrypted input cannot be redacted"),
            Self::Parse => write!(f, "document parse failed"),
            Self::PageNotFound(page) => write!(f, "page {page} not found"),
            Self::MissingCatalog => write!(f, "document has no catalog"),
            Self::Write(error) => write!(f, "{error}"),
            Self::Transaction(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for RedactionError {}

impl From<WriteError> for RedactionError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<EditError> for RedactionError {
    fn from(error: EditError) -> Self {
        Self::Transaction(error)
    }
}

/// Applies a redaction plan and returns the rewritten PDF plus a report.
pub fn apply_redactions(
    document_bytes: &[u8],
    plan: &RedactionPlan,
) -> Result<(Vec<u8>, RedactionReport), RedactionError> {
    apply_redactions_with(document_bytes, plan, &CryptoOptions::default())
}

/// Applies a redaction plan, decrypting protected input with
/// [`CryptoOptions::input_password`] and optionally re-encrypting the rewritten
/// document with [`CryptoOptions::protect`] in one pass.
pub fn apply_redactions_with(
    document_bytes: &[u8],
    plan: &RedactionPlan,
    crypto: &CryptoOptions,
) -> Result<(Vec<u8>, RedactionReport), RedactionError> {
    let file = PdfFile::from_bytes(document_bytes.to_vec());
    if file.version.is_none() {
        return Err(RedactionError::NotPdf);
    }
    let input_encrypted = file.was_encrypted().unwrap_or(false);
    if input_encrypted && crypto.input_password.is_none() {
        return Err(RedactionError::EncryptedInput);
    }
    let mut document = if input_encrypted {
        file.document_with_password(crypto.input_password.as_deref())
    } else {
        file.document()
    }
    .map_err(|_| RedactionError::Parse)?;
    if document.is_encrypted() || document.get_encrypted().is_ok() {
        return if input_encrypted {
            Err(RedactionError::Parse)
        } else {
            Err(RedactionError::EncryptedInput)
        };
    }
    let base = document.clone();
    let pages = document.get_pages();

    let by_page = if plan.from_annotations {
        redact_rects_from_annotations(&document, &pages)
    } else {
        let mut by_page: BTreeMap<u32, Vec<[f64; 4]>> = BTreeMap::new();
        for region in &plan.regions {
            if !pages.contains_key(&region.page) {
                return Err(RedactionError::PageNotFound(region.page));
            }
            by_page
                .entry(region.page)
                .or_default()
                .push(normalize(region.rect));
        }
        by_page
    };

    let mut report = RedactionReport {
        pages_touched: by_page.len(),
        input_encrypted,
        ..RedactionReport::default()
    };
    let search = FontSearch::default();

    for (page, rects) in &by_page {
        let page_id = pages[page];
        let (paths_removed, paths_clipped) =
            scrub_vector_paths_in_place(&mut document, page_id, rects)?;
        report.vector_paths_removed += paths_removed;
        report.vector_paths_clipped += paths_clipped;
        let selection: Vec<Rect> = rects.iter().map(|rect| rect_micro(*rect)).collect();
        let stats = strip_text_spans_in_place(&mut document, page_id, &selection, &search)?;
        report.operations_removed += stats.selected_show_ops;

        report.annotations_removed +=
            filter_annotations(&mut document, page_id, rects, plan.remove_annotations)?;
        report.image_pixels_redacted += redact_partial_image_pixels(&mut document, page_id, rects);

        // A cached thumbnail still paints the original unredacted page in
        // viewers and file explorers, so drop it with the visible content.
        if let Ok(page) = document.get_dictionary_mut(page_id) {
            if page.remove(b"Thumb").is_some() {
                report.thumbnails_removed += 1;
            }
        }

        let paint = paint_stream(rects, plan.fill);
        append_content_stream(&mut document, page_id, &paint)?;
    }

    // Images wholly inside a region are no longer painted: prune their
    // resource entries, then let the reachability sweep delete the payload.
    let mut doomed_images: BTreeSet<ObjectId> = BTreeSet::new();
    for (page, rects) in &by_page {
        collect_images_in_regions(&document, pages[page], rects, &mut doomed_images);
    }
    if !doomed_images.is_empty() {
        let mut visited = BTreeSet::new();
        for page in by_page.keys() {
            prune_page_resources(&mut document, pages[page], &doomed_images, &mut visited);
        }
    }

    report.layers_removed = cleanup_optional_content(&mut document);
    let reachable = reachable_objects(&document).ok_or(RedactionError::MissingCatalog)?;
    let all_ids: Vec<ObjectId> = document.objects.keys().copied().collect();
    for id in all_ids {
        if !reachable.contains(&id) {
            let structural = document
                .get_object(id)
                .ok()
                .and_then(|object| object.as_stream().ok())
                .and_then(|stream| stream.dict.get(b"Type").ok())
                .and_then(|value| value.as_name().ok())
                .is_some_and(|name| name == b"XRef" || name == b"ObjStm");
            if document.remove_object(&id).is_ok() && !structural {
                report.objects_removed += 1;
            }
        }
    }

    let bytes = if let Some(protect_options) = &crypto.protect {
        let (bytes, _) =
            crate::protect::protect_document(document, document_bytes.len(), protect_options)
                .map_err(|error| RedactionError::Write(WriteError::Edit(error.to_string())))?;
        report.output_encrypted = true;
        bytes
    } else {
        let transaction = EditTransaction::from_file_with_base(&mut document, &file, Some(base));
        transaction.save(SaveMode::Full)?
    };
    report.saved_incrementally = false;
    Ok((bytes, report))
}

fn scrub_vector_paths_in_place(
    document: &mut Document,
    page_id: ObjectId,
    regions: &[[f64; 4]],
) -> Result<(usize, usize), RedactionError> {
    if regions.is_empty() {
        return Ok((0, 0));
    }
    let data = document.get_page_content(page_id);
    let Ok(content) = Content::decode(&data) else {
        return Ok((0, 0));
    };
    let mut output = Vec::with_capacity(content.operations.len());
    let mut ctm = Matrix::IDENTITY;
    let mut saved: Vec<Matrix> = Vec::new();
    let mut path_start: Option<(usize, Option<[f64; 4]>, Matrix)> = None;
    let mut clip_used = false;
    let mut marker_depth = 0usize;
    let mut removed = 0usize;
    let mut clipped_paths = 0usize;
    for operation in content.operations {
        match operation.operator.as_ref() {
            "BDC"
                if operation
                    .operands
                    .first()
                    .and_then(|value| value.as_name().ok())
                    == Some(b"TorcularRedactionClip".as_slice()) =>
            {
                marker_depth += 1;
                output.push(operation);
                continue;
            }
            "EMC" if marker_depth > 0 => {
                marker_depth -= 1;
                output.push(operation);
                continue;
            }
            _ => {}
        }
        match operation.operator.as_ref() {
            "q" => {
                saved.push(ctm);
                output.push(operation);
            }
            "Q" => {
                if let Some(matrix) = saved.pop() {
                    ctm = matrix;
                }
                output.push(operation);
            }
            "cm" => {
                if let Some(matrix) = matrix_from_numbers(&operation.operands) {
                    ctm = matrix.then(ctm);
                }
                output.push(operation);
            }
            "m" | "l" if marker_depth == 0 => {
                start_path(&mut path_start, output.len(), ctm);
                for point in number_chunks(&operation.operands, 2) {
                    grow_path(
                        path_start.as_mut().expect("path started"),
                        point_pair(point),
                        ctm,
                    );
                }
                output.push(operation);
            }
            "c" if marker_depth == 0 => {
                start_path(&mut path_start, output.len(), ctm);
                for point in number_chunks(&operation.operands, 6) {
                    for offset in [0, 2, 4] {
                        grow_path(
                            path_start.as_mut().expect("path started"),
                            (point[offset], point[offset + 1]),
                            ctm,
                        );
                    }
                }
                output.push(operation);
            }
            "v" | "y" if marker_depth == 0 => {
                start_path(&mut path_start, output.len(), ctm);
                for point in number_chunks(&operation.operands, 4) {
                    for offset in [0, 2] {
                        grow_path(
                            path_start.as_mut().expect("path started"),
                            (point[offset], point[offset + 1]),
                            ctm,
                        );
                    }
                }
                output.push(operation);
            }
            "re" if marker_depth == 0 => {
                start_path(&mut path_start, output.len(), ctm);
                for rect in number_chunks(&operation.operands, 4) {
                    let [x, y, w, h] = [rect[0], rect[1], rect[2], rect[3]];
                    for (px, py) in [(x, y), (x + w, y), (x, y + h), (x + w, y + h)] {
                        grow_path(path_start.as_mut().expect("path started"), (px, py), ctm);
                    }
                }
                output.push(operation);
            }
            "h" if marker_depth == 0 => {
                start_path(&mut path_start, output.len(), ctm);
                output.push(operation);
            }
            "W" | "W*" if marker_depth == 0 => {
                clip_used = true;
                output.push(operation);
            }
            "n" if marker_depth == 0 => {
                path_start = None;
                clip_used = false;
                output.push(operation);
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" if marker_depth == 0 => {
                let span = path_start.take();
                let clipped = std::mem::replace(&mut clip_used, false);
                if !clipped {
                    if let Some((start, Some(bbox), start_ctm)) = span {
                        if wholly_inside(bbox, regions) && !matches_region(bbox, regions) {
                            output.truncate(start);
                            removed += 1;
                            continue;
                        }
                        if !wholly_inside(bbox, regions)
                            && !matches_region(bbox, regions)
                            && path_intersects(bbox, regions)
                        {
                            if let Some(prefix) = clip_excluding_prefix(bbox, regions, start_ctm) {
                                output.splice(start..start, prefix);
                                output.push(operation);
                                output.push(Operation::new("EMC", Vec::new()));
                                output.push(Operation::new("Q", Vec::new()));
                                clipped_paths += 1;
                                continue;
                            }
                        }
                    }
                }
                output.push(operation);
            }
            _ => output.push(operation),
        }
    }
    if removed == 0 && clipped_paths == 0 {
        return Ok((0, 0));
    }
    let encoded = Content { operations: output }
        .encode()
        .map_err(|_| RedactionError::Parse)?;
    let stream_id = document.add_object(Stream::new(Dictionary::new(), encoded));
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|_| RedactionError::PageNotFound(0))?;
    page.set("Contents", Object::Reference(stream_id));
    Ok((removed, clipped_paths))
}

fn start_path(path: &mut Option<(usize, Option<[f64; 4]>, Matrix)>, start: usize, ctm: Matrix) {
    if path.is_none() {
        *path = Some((start, None, ctm));
    }
}

fn grow_path(path: &mut (usize, Option<[f64; 4]>, Matrix), point: (f64, f64), ctm: Matrix) {
    let (x, y) = ctm.apply(point.0, point.1);
    match &mut path.1 {
        Some(bbox) => {
            bbox[0] = bbox[0].min(x);
            bbox[1] = bbox[1].min(y);
            bbox[2] = bbox[2].max(x);
            bbox[3] = bbox[3].max(y);
        }
        None => path.1 = Some([x, y, x, y]),
    }
}

fn path_intersects(bbox: [f64; 4], regions: &[[f64; 4]]) -> bool {
    let bbox = normalize(bbox);
    regions.iter().any(|region| {
        let region = normalize(*region);
        bbox[0] < region[2] && region[0] < bbox[2] && bbox[1] < region[3] && region[1] < bbox[3]
    })
}

/// Builds a clipping prefix that excludes every redaction region intersecting
/// `bbox` from subsequent painting, using even-odd clip of an outer rectangle
/// minus each region rectangle in the path's user space.  The caller closes
/// the wrapper after the painting operator with `EMC Q`.
fn clip_excluding_prefix(
    bbox: [f64; 4],
    regions: &[[f64; 4]],
    ctm: Matrix,
) -> Option<Vec<Operation>> {
    let inverse = ctm.inverse()?;
    let bbox = normalize(bbox);
    let margin = (bbox[2] - bbox[0]).max(bbox[3] - bbox[1]).max(1.0) * 0.1 + 1.0;
    let outer = [
        bbox[0] - margin,
        bbox[1] - margin,
        bbox[2] + margin,
        bbox[3] + margin,
    ];
    let mut operations = Vec::new();
    operations.push(Operation::new("q", Vec::new()));
    operations.push(Operation::new(
        "BDC",
        vec![
            Object::Name(b"TorcularRedactionClip".to_vec().into()),
            Object::Dictionary(Dictionary::new()),
        ],
    ));
    let mut any = false;
    for region in regions {
        let region = normalize(*region);
        if !(bbox[0] < region[2]
            && region[0] < bbox[2]
            && bbox[1] < region[3]
            && region[1] < bbox[3])
        {
            continue;
        }
        any = true;
        emit_polygon(&mut operations, outer, inverse);
        emit_polygon(&mut operations, region, inverse);
        operations.push(Operation::new("W*", Vec::new()));
        operations.push(Operation::new("n", Vec::new()));
    }
    if !any {
        return None;
    }
    Some(operations)
}

fn emit_polygon(operations: &mut Vec<Operation>, rect: [f64; 4], inverse: Matrix) {
    let corners = [
        (rect[0], rect[1]),
        (rect[2], rect[1]),
        (rect[2], rect[3]),
        (rect[0], rect[3]),
    ];
    for (index, (x, y)) in corners.into_iter().enumerate() {
        let (px, py) = inverse.apply(x, y);
        operations.push(Operation::new(
            if index == 0 { "m" } else { "l" },
            vec![number(px), number(py)],
        ));
    }
    operations.push(Operation::new("h", Vec::new()));
}

fn number(value: f64) -> Object {
    Object::Real(value as f32)
}

fn number_chunks(operands: &[Object], width: usize) -> Vec<Vec<f64>> {
    let values: Vec<f64> = operands
        .iter()
        .filter_map(|value| match value {
            Object::Integer(number) => Some(*number as f64),
            Object::Real(number) => Some(f64::from(*number)),
            _ => None,
        })
        .collect();
    values
        .chunks_exact(width)
        .map(|chunk| chunk.to_vec())
        .collect()
}

fn point_pair(values: Vec<f64>) -> (f64, f64) {
    (values[0], values[1])
}

fn normalize(rect: [f64; 4]) -> [f64; 4] {
    [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ]
}

fn rect_micro(rect: [f64; 4]) -> Rect {
    let rect = normalize(rect);
    Rect::new(
        (rect[0] * 1_000_000.0).round() as i64,
        (rect[1] * 1_000_000.0).round() as i64,
        (rect[2] * 1_000_000.0).round() as i64,
        (rect[3] * 1_000_000.0).round() as i64,
    )
}

fn paint_stream(regions: &[[f64; 4]], fill: [f64; 3]) -> Vec<u8> {
    let mut out = String::new();
    for region in regions {
        let [left, bottom, right, top] = normalize(*region);
        out.push_str(&format!(
            "q\n{} {} {} rg\n{} {} {} {} re\nf\nQ\n",
            fill[0],
            fill[1],
            fill[2],
            left,
            bottom,
            (right - left).max(0.0),
            (top - bottom).max(0.0)
        ));
    }
    out.into_bytes()
}

/// Rectangles of every `/Redact` annotation, keyed by page.
fn redact_rects_from_annotations(
    document: &Document,
    pages: &BTreeMap<u32, ObjectId>,
) -> BTreeMap<u32, Vec<[f64; 4]>> {
    let mut by_page: BTreeMap<u32, Vec<[f64; 4]>> = BTreeMap::new();
    for (index, page_id) in pages {
        let Ok(page) = document.get_dictionary(*page_id) else {
            continue;
        };
        let Some(annots) = page.get(b"Annots").ok().cloned() else {
            continue;
        };
        let Some(array) = resolve_array(document, &annots) else {
            continue;
        };
        for entry in array {
            let Some(dict) = resolve_annotation_dict(document, entry) else {
                continue;
            };
            let is_redact = dict
                .get(b"Subtype")
                .ok()
                .and_then(|value| value.as_name().ok())
                == Some(b"Redact".as_slice());
            if !is_redact {
                continue;
            }
            if let Some(rect) = dict
                .get(b"Rect")
                .ok()
                .and_then(|value| numeric_quad(document, value))
            {
                by_page.entry(*index).or_default().push(normalize(rect));
            }
        }
    }
    by_page
}

fn filter_annotations(
    document: &mut Document,
    page_id: ObjectId,
    regions: &[[f64; 4]],
    remove_annotations: bool,
) -> Result<usize, RedactionError> {
    let page = document
        .get_dictionary(page_id)
        .map_err(|_| RedactionError::PageNotFound(0))?
        .clone();
    let Some(annots) = page.get(b"Annots").ok().cloned() else {
        return Ok(0);
    };
    let Some(array) = resolve_array(document, &annots) else {
        return Ok(0);
    };
    let mut kept = Vec::with_capacity(array.len());
    let mut removed = 0usize;
    for entry in array {
        let dict = resolve_annotation_dict(document, &entry);
        let intersects = dict
            .and_then(|dict| dict.get(b"Rect").ok())
            .and_then(|value| numeric_quad(document, value))
            .is_some_and(|rect| rect_intersects(rect, regions));
        let is_redact = dict
            .and_then(|dict| dict.get(b"Subtype").ok())
            .and_then(|value| value.as_name().ok())
            == Some(b"Redact".as_slice());
        if intersects && (is_redact || remove_annotations) {
            removed += 1;
        } else {
            kept.push(entry.clone());
        }
    }
    if removed > 0 {
        let page = document
            .get_dictionary_mut(page_id)
            .map_err(|_| RedactionError::PageNotFound(0))?;
        page.set("Annots", Object::Array(kept));
    }
    Ok(removed)
}

fn resolve_annotation_dict<'a>(
    document: &'a Document,
    entry: &'a Object,
) -> Option<&'a Dictionary> {
    match entry {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn resolve_array<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Vec<Object>> {
    match value {
        Object::Reference(id) => document.get_object(*id).ok()?.as_array().ok(),
        _ => value.as_array().ok(),
    }
}

fn numeric_quad(document: &Document, value: &Object) -> Option<[f64; 4]> {
    let array = match value {
        Object::Reference(id) => document.get_object(*id).ok()?.as_array().ok()?,
        _ => value.as_array().ok()?,
    };
    let mut numbers = Vec::with_capacity(4);
    for item in array {
        let item = match item {
            Object::Reference(id) => document.get_object(*id).ok()?,
            other => other,
        };
        let number = match item {
            Object::Integer(value) => *value as f64,
            Object::Real(value) => f64::from(*value),
            _ => return None,
        };
        numbers.push(number);
    }
    (numbers.len() >= 4).then(|| [numbers[0], numbers[1], numbers[2], numbers[3]])
}

fn rect_intersects(rect: [f64; 4], regions: &[[f64; 4]]) -> bool {
    let rect = normalize(rect);
    regions.iter().any(|region| {
        let region = normalize(*region);
        rect[0] < region[2] && region[0] < rect[2] && rect[1] < region[3] && region[1] < rect[3]
    })
}

// ---------------------------------------------------------------------------
// Image XObject collection and resource pruning.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Matrix([f64; 6]);

impl Matrix {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// `self` first, then `outer`.
    fn then(self, outer: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = outer.0;
        Self([
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ])
    }

    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    fn inverse(self) -> Option<Self> {
        let [a, b, c, d, e, f] = self.0;
        let determinant = a * d - b * c;
        if determinant.abs() < 1e-12 || !determinant.is_finite() {
            return None;
        }
        Some(Self([
            d / determinant,
            -b / determinant,
            -c / determinant,
            a / determinant,
            (c * f - d * e) / determinant,
            (b * e - a * f) / determinant,
        ]))
    }
}

fn collect_images_in_regions(
    document: &Document,
    page_id: ObjectId,
    regions: &[[f64; 4]],
    out: &mut BTreeSet<ObjectId>,
) {
    let mut partial = Vec::new();
    walk_page_images(document, page_id, regions, out, &mut partial);
}

fn walk_page_images(
    document: &Document,
    page_id: ObjectId,
    regions: &[[f64; 4]],
    out: &mut BTreeSet<ObjectId>,
    partial: &mut Vec<(ObjectId, Matrix)>,
) {
    let Ok(page) = document.get_dictionary(page_id) else {
        return;
    };
    let Some(resources) = effective_resources(document, page) else {
        return;
    };
    let mut form_stack = Vec::new();
    for stream_id in document.get_page_contents(page_id) {
        let Some(data) = document
            .get_object(stream_id)
            .ok()
            .and_then(|object| object.as_stream().ok())
            .and_then(|stream| stream.get_plain_content().ok())
        else {
            continue;
        };
        walk_do(
            document,
            &data,
            &resources,
            Matrix::IDENTITY,
            regions,
            out,
            partial,
            &mut form_stack,
            0,
        );
    }
}

fn walk_do(
    document: &Document,
    data: &[u8],
    resources: &Object,
    start: Matrix,
    regions: &[[f64; 4]],
    out: &mut BTreeSet<ObjectId>,
    partial: &mut Vec<(ObjectId, Matrix)>,
    form_stack: &mut Vec<ObjectId>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Ok(content) = Content::decode(data) else {
        return;
    };
    let mut ctm = start;
    let mut saved: Vec<Matrix> = Vec::new();
    for operation in &content.operations {
        match operation.operator.as_ref() {
            "q" => saved.push(ctm),
            "Q" => {
                if let Some(matrix) = saved.pop() {
                    ctm = matrix;
                }
            }
            "cm" => {
                if let Some(matrix) = matrix_from_numbers(&operation.operands) {
                    ctm = matrix.then(ctm);
                }
            }
            "Do" => {
                let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|value| value.as_name().ok())
                else {
                    continue;
                };
                let Some((id, stream)) = resolve_xobject(document, resources, name) else {
                    continue;
                };
                let subtype = stream
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|value| value.as_name().ok());
                match subtype {
                    Some(name) if name == b"Image" => {
                        if let Some(id) = id {
                            let bbox = unit_square(ctm);
                            if wholly_inside(bbox, regions) {
                                out.insert(id);
                            } else if path_intersects(bbox, regions) {
                                partial.push((id, ctm));
                            }
                        }
                    }
                    Some(name) if name == b"Form" => {
                        if let Some(id) = id {
                            if form_stack.contains(&id) {
                                continue;
                            }
                            form_stack.push(id);
                        }
                        let matrix = stream
                            .dict
                            .get(b"Matrix")
                            .ok()
                            .and_then(|value| matrix_object(document, value))
                            .unwrap_or(Matrix::IDENTITY);
                        let form_resources = stream
                            .dict
                            .get(b"Resources")
                            .ok()
                            .cloned()
                            .unwrap_or_else(|| resources.clone());
                        if let Ok(form_data) = stream.get_plain_content() {
                            walk_do(
                                document,
                                &form_data,
                                &form_resources,
                                matrix.then(ctm),
                                regions,
                                out,
                                partial,
                                form_stack,
                                depth + 1,
                            );
                        }
                        if id.is_some() {
                            form_stack.pop();
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn redact_partial_image_pixels(
    document: &mut Document,
    page_id: ObjectId,
    regions: &[[f64; 4]],
) -> usize {
    let mut doomed = BTreeSet::new();
    let mut placements = Vec::new();
    walk_page_images(document, page_id, regions, &mut doomed, &mut placements);
    let mut per_image: BTreeMap<ObjectId, Vec<Matrix>> = BTreeMap::new();
    for (id, matrix) in placements {
        if !doomed.contains(&id) {
            per_image.entry(id).or_default().push(matrix);
        }
    }
    let mut total = 0usize;
    for (id, matrices) in per_image {
        total += redact_image_stream(document, id, &matrices, regions);
    }
    total
}

fn redact_image_stream(
    document: &mut Document,
    id: ObjectId,
    matrices: &[Matrix],
    regions: &[[f64; 4]],
) -> usize {
    let Ok(object) = document.get_object(id) else {
        return 0;
    };
    let Ok(stream) = object.as_stream() else {
        return 0;
    };
    let dict = &stream.dict;
    if dict
        .get(b"ImageMask")
        .ok()
        .and_then(|value| value.as_bool().ok())
        .unwrap_or(false)
    {
        return 0;
    }
    if dict.has(b"Decode") || dict.has(b"DecodeParms") {
        return 0;
    }
    let width = dict
        .get(b"Width")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0);
    let height = dict
        .get(b"Height")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(0);
    if !(1..=100_000).contains(&width) || !(1..=100_000).contains(&height) {
        return 0;
    }
    let bits = dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|value| value.as_i64().ok())
        .unwrap_or(8);
    if bits != 8 {
        return 0;
    }
    let color_space = resolve_name(document, dict.get(b"ColorSpace").ok());
    let components = match color_space.as_deref() {
        Some(b"DeviceGray") => 1usize,
        Some(b"DeviceRGB") => 3,
        Some(b"DeviceCMYK") => 4,
        _ => return 0,
    };
    let filter = resolve_name(document, dict.get(b"Filter").ok());
    let flate = match filter.as_deref() {
        None => false,
        Some(b"FlateDecode") => true,
        _ => return 0,
    };
    let width = width as usize;
    let height = height as usize;
    let Some(expected) = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(components))
    else {
        return 0;
    };
    if expected > 128 * 1024 * 1024 {
        return 0;
    }
    let mut raw = if flate {
        match stream.decompressed_content_with_limit(expected) {
            Ok(raw) if raw.len() == expected => raw,
            _ => return 0,
        }
    } else if stream.content.len() == expected {
        stream.content.clone()
    } else {
        return 0;
    };
    let mut cleared = 0usize;
    let mut touched = false;
    for matrix in matrices {
        let [a, b, c, d, e, f] = matrix.0;
        if b.abs() > 1e-9 || c.abs() > 1e-9 || a.abs() < 1e-12 || d.abs() < 1e-12 {
            continue;
        }
        for region in regions {
            let region = normalize(*region);
            let u0 = (region[0] - e) / a;
            let u1 = (region[2] - e) / a;
            let v0 = (region[1] - f) / d;
            let v1 = (region[3] - f) / d;
            let (u_min, u_max) = (u0.min(u1), u0.max(u1));
            let (v_min, v_max) = (v0.min(v1), v0.max(v1));
            let px0 = (u_min * width as f64).floor().max(0.0) as usize;
            let px1 = ((u_max * width as f64).ceil()).clamp(0.0, width as f64) as usize;
            let py0 = ((1.0 - v_max) * height as f64).floor().max(0.0) as usize;
            let py1 = (((1.0 - v_min) * height as f64).ceil()).clamp(0.0, height as f64) as usize;
            if px0 >= px1 || py0 >= py1 {
                continue;
            }
            for py in py0..py1 {
                for px in px0..px1 {
                    let offset = (py * width + px) * components;
                    let slice = &mut raw[offset..offset + components];
                    if slice.iter().any(|byte| *byte != 0) {
                        cleared += 1;
                    }
                    slice.fill(0);
                }
            }
            touched = true;
        }
    }
    if !touched || cleared == 0 {
        return 0;
    }
    let Ok(object) = document.get_object_mut(id) else {
        return 0;
    };
    let Ok(stream) = object.as_stream_mut() else {
        return 0;
    };
    let content = if flate {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        if std::io::Write::write_all(&mut encoder, &raw).is_err() {
            return 0;
        }
        match encoder.finish() {
            Ok(compressed) => compressed,
            Err(_) => return 0,
        }
    } else {
        raw
    };
    stream.dict.set("Length", content.len() as i64);
    stream.content = content;
    cleared
}

fn resolve_name(document: &Document, value: Option<&Object>) -> Option<Vec<u8>> {
    let value = match value? {
        Object::Reference(id) => document.get_object(*id).ok()?,
        other => other,
    };
    value.as_name().ok().map(|name| name.to_vec())
}

fn resolve_xobject<'a>(
    document: &'a Document,
    resources: &'a Object,
    name: &[u8],
) -> Option<(Option<ObjectId>, &'a torcular_syntax::lopdf::Stream)> {
    let resources = resolve_dict_ref(document, resources)?;
    let xobjects = resources.get(b"XObject").ok()?;
    let xobjects = resolve_dict_ref(document, xobjects)?;
    let value = xobjects.get(name).ok()?;
    match value {
        Object::Reference(id) => {
            Some((Some(*id), document.get_object(*id).ok()?.as_stream().ok()?))
        }
        Object::Stream(stream) => Some((None, stream)),
        _ => None,
    }
}

fn resolve_dict_ref<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Dictionary> {
    match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }
}

fn unit_square(matrix: Matrix) -> [f64; 4] {
    let corners = [
        matrix.apply(0.0, 0.0),
        matrix.apply(1.0, 0.0),
        matrix.apply(1.0, 1.0),
        matrix.apply(0.0, 1.0),
    ];
    let mut out = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for (x, y) in corners {
        out[0] = out[0].min(x);
        out[1] = out[1].min(y);
        out[2] = out[2].max(x);
        out[3] = out[3].max(y);
    }
    out
}

fn matches_region(box_: [f64; 4], regions: &[[f64; 4]]) -> bool {
    const EPSILON: f64 = 0.5;
    regions.iter().any(|region| {
        let region = normalize(*region);
        (box_[0] - region[0]).abs() <= EPSILON
            && (box_[1] - region[1]).abs() <= EPSILON
            && (box_[2] - region[2]).abs() <= EPSILON
            && (box_[3] - region[3]).abs() <= EPSILON
    })
}

fn wholly_inside(box_: [f64; 4], regions: &[[f64; 4]]) -> bool {
    const EPSILON: f64 = 0.5;
    regions.iter().any(|region| {
        let region = normalize(*region);
        box_[0] >= region[0] - EPSILON
            && box_[1] >= region[1] - EPSILON
            && box_[2] <= region[2] + EPSILON
            && box_[3] <= region[3] + EPSILON
    })
}

fn matrix_from_numbers(operands: &[Object]) -> Option<Matrix> {
    let values: Vec<f64> = operands
        .iter()
        .filter_map(|value| match value {
            Object::Integer(number) => Some(*number as f64),
            Object::Real(number) => Some(f64::from(*number)),
            _ => None,
        })
        .collect();
    if values.len() < 6 {
        return None;
    }
    let values = &values[values.len() - 6..];
    Some(Matrix([
        values[0], values[1], values[2], values[3], values[4], values[5],
    ]))
}

fn matrix_object(document: &Document, value: &Object) -> Option<Matrix> {
    let array = match value {
        Object::Reference(id) => document.get_object(*id).ok()?.as_array().ok()?,
        _ => value.as_array().ok()?,
    };
    matrix_from_numbers(array)
}

fn prune_page_resources(
    document: &mut Document,
    page_id: ObjectId,
    remove: &BTreeSet<ObjectId>,
    visited: &mut BTreeSet<ObjectId>,
) {
    let Ok(page) = document.get_dictionary(page_id).cloned() else {
        return;
    };
    let Ok(resources) = page.get(b"Resources").cloned() else {
        return;
    };
    prune_resource_scope(document, &resources, remove, visited);
}

fn prune_resource_scope(
    document: &mut Document,
    resources: &Object,
    remove: &BTreeSet<ObjectId>,
    visited: &mut BTreeSet<ObjectId>,
) {
    let Ok(resources_id) = resources.as_reference() else {
        return;
    };
    if !visited.insert(resources_id) {
        return;
    }
    let Ok(mut dict) = document.get_dictionary(resources_id).cloned() else {
        return;
    };
    let Ok(xobject_value) = dict.get(b"XObject").cloned() else {
        return;
    };
    let (xobject_id, mut xobjects) = match &xobject_value {
        Object::Reference(id) => match document.get_dictionary(*id).cloned() {
            Ok(dict) => (Some(*id), dict),
            Err(_) => return,
        },
        _ => match xobject_value.as_dict() {
            Ok(dict) => (None, dict.clone()),
            Err(_) => return,
        },
    };

    let mut remove_names: Vec<Vec<u8>> = Vec::new();
    let mut forms: Vec<ObjectId> = Vec::new();
    for (name, value) in xobjects.iter() {
        let Ok(id) = value.as_reference() else {
            continue;
        };
        if remove.contains(&id) {
            remove_names.push(name.as_slice().to_vec());
            continue;
        }
        if document
            .get_object(id)
            .ok()
            .and_then(|object| object.as_stream().ok())
            .is_some_and(|stream| {
                stream
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|value| value.as_name().ok())
                    == Some(b"Form".as_slice())
            })
        {
            forms.push(id);
        }
    }
    for name in remove_names {
        xobjects.remove(&name);
    }
    match xobject_id {
        Some(id) => document.set_object(id, Object::Dictionary(xobjects)),
        None => {
            dict.set("XObject", Object::Dictionary(xobjects));
            document.set_object(resources_id, Object::Dictionary(dict));
        }
    }

    for form_id in forms {
        let Some(stream) = document
            .get_object(form_id)
            .ok()
            .and_then(|object| object.as_stream().ok())
            .cloned()
        else {
            continue;
        };
        if let Ok(form_resources) = stream.dict.get(b"Resources").cloned() {
            prune_resource_scope(document, &form_resources, remove, visited);
        }
    }
}

/// Removes optional-content layers (OCGs) that are no longer referenced by
/// any surviving page, resource, annotation or form content.  Only the
/// catalog `/OCProperties` configuration is pruned; `/OCProperties` itself is
/// dropped when no layers remain, so the unreachable OCG objects (names,
/// usage dictionaries, membership trees) fall out of the sweep.
fn cleanup_optional_content(document: &mut Document) -> usize {
    let Ok(catalog) = document.catalog() else {
        return 0;
    };
    let Some(ocp_value) = catalog.get(b"OCProperties").ok().cloned() else {
        return 0;
    };
    let catalog_id = document
        .trailer
        .get(b"Root")
        .ok()
        .and_then(|value| value.as_reference().ok());
    let (ocp_id, mut ocp) = match &ocp_value {
        Object::Reference(id) => match document.get_dictionary(*id) {
            Ok(dict) => (Some(*id), dict.clone()),
            Err(_) => return 0,
        },
        _ => match ocp_value.as_dict() {
            Ok(dict) => (None, dict.clone()),
            Err(_) => return 0,
        },
    };
    let Some(ocgs_value) = ocp.get(b"OCGs").ok().cloned() else {
        return 0;
    };
    let (ocgs_array_id, ocgs_entries) = match &ocgs_value {
        Object::Array(items) => (None, items.clone()),
        Object::Reference(id) => match document.get_object(*id) {
            Ok(Object::Array(items)) => (Some(*id), items.clone()),
            _ => return 0,
        },
        _ => return 0,
    };
    let candidates: BTreeSet<ObjectId> = ocgs_entries
        .iter()
        .filter_map(|item| item.as_reference().ok())
        .collect();
    if candidates.is_empty() {
        return 0;
    }

    // Walk the graph outside the `/OCProperties` subtree and mark any OCG
    // referenced by a page, resource, XObject, annotation or form.
    let mut used: BTreeSet<ObjectId> = BTreeSet::new();
    let mut pending: Vec<Object> = Vec::new();
    if let Ok(root) = document.trailer.get(b"Root") {
        pending.push(root.clone());
    }
    for key in [b"Info".as_slice(), b"Encrypt".as_slice()] {
        if let Ok(value) = document.trailer.get(key) {
            pending.push(value.clone());
        }
    }
    let mut visited: BTreeSet<ObjectId> = BTreeSet::new();
    while let Some(object) = pending.pop() {
        match object {
            Object::Reference(id) => {
                if Some(id) == ocp_id {
                    continue;
                }
                if candidates.contains(&id) {
                    used.insert(id);
                }
                if !visited.insert(id) {
                    continue;
                }
                let Ok(target) = document.get_object(id) else {
                    continue;
                };
                if Some(id) == catalog_id {
                    if let Ok(dict) = target.as_dict() {
                        for (key, value) in dict.iter() {
                            if key.as_slice() == b"OCProperties" {
                                continue;
                            }
                            pending.push(value.clone());
                        }
                    }
                } else if let Object::Stream(stream) = target {
                    for (_, value) in stream.dict.iter() {
                        pending.push(value.clone());
                    }
                } else {
                    pending.push(target.clone());
                }
            }
            Object::Array(items) => {
                for item in items {
                    pending.push(item);
                }
            }
            Object::Dictionary(dict) => {
                for (_, value) in dict.iter() {
                    pending.push(value.clone());
                }
            }
            Object::Stream(stream) => {
                for (_, value) in stream.dict.iter() {
                    pending.push(value.clone());
                }
            }
            _ => {}
        }
    }
    // A used parent OCG keeps its member OCGs.
    loop {
        let mut changed = false;
        let ids: Vec<ObjectId> = used.iter().copied().collect();
        for id in ids {
            let Ok(Object::Dictionary(dict)) = document.get_object(id) else {
                continue;
            };
            let Some(members) = dict.get(b"Members").ok().and_then(|value| value.as_array().ok())
            else {
                continue;
            };
            for item in members {
                if let Ok(member) = item.as_reference() {
                    if candidates.contains(&member) && used.insert(member) {
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let unused: BTreeSet<ObjectId> = candidates.difference(&used).copied().collect();
    if unused.is_empty() {
        return 0;
    }

    let mut remaining = 0usize;
    let keep_ocg = |item: &Object| match item.as_reference() {
        Ok(id) => !unused.contains(&id),
        Err(_) => true,
    };
    if let Some(array_id) = ocgs_array_id {
        if let Ok(Object::Array(items)) = document.get_object_mut(array_id) {
            items.retain(keep_ocg);
            remaining = items.len();
        }
    } else if let Ok(Object::Array(items)) = ocp.get_mut(b"OCGs") {
        items.retain(keep_ocg);
        remaining = items.len();
    }
    if remaining == 0 {
        if let Ok(catalog) = document.catalog_mut() {
            catalog.remove(b"OCProperties");
        }
        return unused.len();
    }
    for key in [b"D".as_slice(), b"Configs".as_slice()] {
        if let Ok(value) = ocp.get_mut(key) {
            prune_ocg_config_value(document, value, &unused);
        }
    }
    match ocp_id {
        Some(id) => document.set_object(id, Object::Dictionary(ocp)),
        None => {
            if let Ok(catalog) = document.catalog_mut() {
                catalog.set("OCProperties", Object::Dictionary(ocp));
            }
        }
    }
    unused.len()
}

fn prune_ocg_config_value(
    document: &mut Document,
    value: &mut Object,
    unused: &BTreeSet<ObjectId>,
) {
    match value {
        Object::Dictionary(dict) => prune_ocg_config_dict(dict, unused),
        Object::Reference(id) => {
            if let Ok(dict) = document.get_dictionary_mut(*id) {
                prune_ocg_config_dict(dict, unused);
            }
        }
        Object::Array(items) => {
            for item in items.iter_mut() {
                prune_ocg_config_value(document, item, unused);
            }
        }
        _ => {}
    }
}

fn prune_ocg_config_dict(config: &mut Dictionary, unused: &BTreeSet<ObjectId>) {
    for key in [
        b"Order".as_slice(),
        b"ON".as_slice(),
        b"OFF".as_slice(),
        b"Locked".as_slice(),
        b"RBGroups".as_slice(),
    ] {
        if let Ok(value) = config.get_mut(key) {
            prune_ocg_array_tree(value, unused);
        }
    }
    if let Ok(Object::Array(entries)) = config.get_mut(b"AS") {
        for entry in entries.iter_mut() {
            if let Object::Dictionary(dict) = entry {
                if let Ok(value) = dict.get_mut(b"OCGs") {
                    prune_ocg_array_tree(value, unused);
                }
            }
        }
        entries.retain(|entry| match entry {
            Object::Dictionary(dict) => dict
                .get(b"OCGs")
                .ok()
                .and_then(|value| value.as_array().ok())
                .is_none_or(|items| !items.is_empty()),
            _ => true,
        });
    }
}

fn prune_ocg_array_tree(value: &mut Object, unused: &BTreeSet<ObjectId>) {
    let Object::Array(items) = value else {
        return;
    };
    items.retain(|item| match item {
        Object::Reference(id) => !unused.contains(id),
        _ => true,
    });
    for item in items.iter_mut() {
        if matches!(item, Object::Array(_)) {
            prune_ocg_array_tree(item, unused);
        } else if let Object::Dictionary(dict) = item {
            if let Ok(value) = dict.get_mut(b"OCGs") {
                prune_ocg_array_tree(value, unused);
            }
        }
    }
    items.retain(|item| match item {
        Object::Array(inner) => !inner.is_empty(),
        _ => true,
    });
}

// ---------------------------------------------------------------------------
// Reachability sweep.
// ---------------------------------------------------------------------------

fn reachable_objects(document: &Document) -> Option<BTreeSet<ObjectId>> {
    let root = document.trailer.get(b"Root").ok()?;
    let mut stack = Vec::new();
    collect_refs(root, &mut stack);
    for key in [b"Info".as_slice(), b"Encrypt"] {
        if let Ok(value) = document.trailer.get(key) {
            collect_refs(value, &mut stack);
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Ok(object) = document.get_object(id) else {
            continue;
        };
        collect_refs(object, &mut stack);
    }
    Some(seen)
}

fn collect_refs(object: &Object, out: &mut Vec<ObjectId>) {
    match object {
        Object::Reference(id) => out.push(*id),
        Object::Array(array) => {
            for item in array {
                collect_refs(item, out);
            }
        }
        Object::Dictionary(dict) => {
            for (_key, value) in dict.iter() {
                collect_refs(value, out);
            }
        }
        Object::Stream(stream) => {
            for (_key, value) in stream.dict.iter() {
                collect_refs(value, out);
            }
        }
        _ => {}
    }
}

fn effective_resources(document: &Document, page: &Dictionary) -> Option<Object> {
    let mut current = Some(page.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_content::substitute::FontSearch;
    use torcular_syntax::lopdf::{dictionary, Dictionary, Stream};

    fn sample_pdf() -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            vec![0, 0, 0],
        ));
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "XObject" => dictionary! { "Im1" => image_id },
        });
        let content = b"q 0.2 0.4 0.9 rg 20 20 572 752 re f Q\n\
q 1 0 0 1 100 300 cm BT /F1 12 Tf 0 0 Td (SECRET) Tj ET Q\n\
BT /F1 12 Tf 100 500 Td (PUBLIC) Tj ET\n\
q 100 0 0 100 100 170 cm /Im1 Do Q"
            .to_vec();
        let content_id = document.add_object(Stream::new(dictionary! {}, content));
        let redact_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Redact",
            "Rect" => vec![90.into(), 280.into(), 220.into(), 320.into()],
        });
        let highlight_in = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Highlight",
            "Rect" => vec![100.into(), 200.into(), 180.into(), 260.into()],
        });
        let highlight_out = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Highlight",
            "Rect" => vec![100.into(), 600.into(), 180.into(), 650.into()],
        });
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
            "Annots" => vec![
                Object::Reference(redact_id),
                Object::Reference(highlight_in),
                Object::Reference(highlight_out),
            ],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn plan() -> RedactionPlan {
        RedactionPlan {
            regions: vec![RedactionRegion {
                page: 1,
                rect: [80.0, 150.0, 260.0, 330.0],
            }],
            remove_annotations: true,
            fill: [1.0, 1.0, 1.0],
            from_annotations: false,
        }
    }

    fn page_text(bytes: &[u8]) -> String {
        let document = Document::load_mem(bytes).unwrap();
        let info = torcular_content::document_info(&document).unwrap();
        let page = &info.pages[0];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            &FontSearch::default(),
        );
        interpreter.run_page(&document, page.object_id).unwrap();
        let (layout, _) = interpreter.finish_page();
        layout
            .build_pdfium_text_page()
            .lines
            .iter()
            .map(|line| line.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn raster(bytes: &[u8]) -> (Vec<u8>, u32, u32) {
        let document = Document::load_mem(bytes).unwrap();
        let info = torcular_content::document_info(&document).unwrap();
        let page = &info.pages[0];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            &FontSearch::default(),
        );
        interpreter.run_page(&document, page.object_id).unwrap();
        let (_, display) = interpreter.finish_page();
        let viewport =
            torcular_render::Viewport::from_page_box(&torcular_layout::PageBox::default(), 72.0);
        let pixmap = torcular_render::render(&display, &viewport).unwrap();
        (
            pixmap.data().to_vec(),
            viewport.pixel_width(),
            viewport.pixel_height(),
        )
    }

    fn pixel(data: &[u8], width: u32, height: u32, x: u32, page_y: f64) -> [u8; 3] {
        let py = (height as f64 - page_y) as u32;
        let index = ((py * width + x) * 4) as usize;
        [data[index], data[index + 1], data[index + 2]]
    }

    #[test]
    fn text_under_the_region_is_removed_from_the_text_layer() {
        let (output, report) = apply_redactions(&sample_pdf(), &plan()).unwrap();
        let text = page_text(&output);
        assert!(
            !text.contains("SECRET"),
            "text layer still holds SECRET: {text}"
        );
        assert!(text.contains("PUBLIC"), "text layer lost PUBLIC: {text}");
        assert!(report.operations_removed >= 1);
    }

    #[test]
    fn intersecting_annotations_are_dropped_and_outsiders_survive() {
        let (output, report) = apply_redactions(&sample_pdf(), &plan()).unwrap();
        let document = Document::load_mem(&output).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let page = document.get_dictionary(page_id).unwrap();
        let annots = page.get(b"Annots").unwrap().as_array().unwrap();
        assert_eq!(annots.len(), 1, "expected only the outside highlight");
        let kept = document
            .get_dictionary(annots[0].as_reference().unwrap())
            .unwrap();
        assert_eq!(
            kept.get(b"Subtype").unwrap().as_name().unwrap(),
            b"Highlight"
        );
        assert_eq!(report.annotations_removed, 2);
    }

    #[test]
    fn the_painted_region_is_opaque_white_over_a_coloured_background() {
        let (output, _) = apply_redactions(&sample_pdf(), &plan()).unwrap();
        let (data, width, height) = raster(&output);
        let inside = pixel(&data, width, height, 170, 240.0);
        assert_eq!(inside, [255, 255, 255], "redacted box is not paper-white");
        let outside = pixel(&data, width, height, 500, 700.0);
        assert_ne!(
            outside,
            [255, 255, 255],
            "background outside the box lost its colour"
        );
    }

    #[test]
    fn an_image_wholly_inside_the_region_leaves_the_object_store() {
        let (output, report) = apply_redactions(&sample_pdf(), &plan()).unwrap();
        let document = Document::load_mem(&output).unwrap();
        let has_image = document.objects.values().any(|object| {
            object
                .as_stream()
                .ok()
                .and_then(|stream| stream.dict.get(b"Subtype").ok())
                .and_then(|value| value.as_name().ok())
                == Some(b"Image".as_slice())
        });
        assert!(!has_image, "image XObject survived the redaction");
        assert!(report.objects_removed >= 1);
    }

    #[test]
    fn redaction_removes_page_thumbnails_that_could_leak_the_original() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let thumb_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 7,
                "Height" => 5,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            vec![10, 20, 30],
        ));
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Thumb", Object::Reference(thumb_id));
        let mut input = Vec::new();
        document.save_to(&mut input).unwrap();

        let (output, report) = apply_redactions(&input, &plan()).unwrap();
        assert_eq!(report.thumbnails_removed, 1, "{report:?}");
        let parsed = Document::load_mem(&output).unwrap();
        let page_id = *parsed.get_pages().get(&1).unwrap();
        assert!(parsed
            .get_dictionary(page_id)
            .unwrap()
            .get(b"Thumb")
            .is_err());
        let survives = parsed.objects.values().any(|object| {
            object.as_stream().ok().is_some_and(|stream| {
                stream.dict.get(b"Width").and_then(Object::as_i64).ok() == Some(7)
                    && stream.dict.get(b"Height").and_then(Object::as_i64).ok() == Some(5)
            })
        });
        assert!(!survives, "thumbnail stream survived redaction");
    }

    #[test]
    fn partially_covered_image_pixels_inside_region_are_cleared() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let resources_id = document
            .get_dictionary(page_id)
            .unwrap()
            .get(b"Resources")
            .unwrap()
            .as_reference()
            .unwrap();
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 4,
                "Height" => 4,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            [255u8, 0, 0].repeat(16),
        ));
        let resources = document.get_dictionary_mut(resources_id).unwrap();
        let mut xobjects = resources
            .get(b"XObject")
            .ok()
            .and_then(|value| value.as_dict().ok().cloned())
            .unwrap_or_default();
        xobjects.set("Im2", Object::Reference(image_id));
        resources.set("XObject", Object::Dictionary(xobjects));
        let content = document.get_page_content(page_id);
        let mut updated = content.clone();
        updated.extend_from_slice(b"\nq 100 0 0 100 240 200 cm /Im2 Do Q\n");
        let stream_id = document.add_object(Stream::new(dictionary! {}, updated));
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Contents", Object::Reference(stream_id));
        let mut input = Vec::new();
        document.save_to(&mut input).unwrap();
        let (output, report) = apply_redactions(&input, &plan()).unwrap();
        assert_eq!(report.image_pixels_redacted, 4, "{report:?}");
        let parsed = Document::load_mem(&output).unwrap();
        let image = parsed
            .objects
            .values()
            .filter_map(|object| object.as_stream().ok())
            .find(|stream| {
                stream
                    .dict
                    .get(b"Width")
                    .and_then(|value| value.as_i64())
                    .ok()
                    == Some(4)
                    && stream
                        .dict
                        .get(b"Height")
                        .and_then(|value| value.as_i64())
                        .ok()
                        == Some(4)
            })
            .expect("partially redacted image stream");
        let raw = image.content.clone();
        assert_eq!(raw.len(), 48);
        for row in 0..4 {
            let left = (row * 4) * 3;
            assert_eq!(&raw[left..left + 3], &[0, 0, 0], "covered column");
            for col in 1..4 {
                let offset = (row * 4 + col) * 3;
                assert_eq!(&raw[offset..offset + 3], &[255, 0, 0], "outside column");
            }
        }
        let (second, second_report) = apply_redactions(&output, &plan()).unwrap();
        assert_eq!(second_report.image_pixels_redacted, 0, "{second_report:?}");
        assert!(!second.is_empty());
    }

    #[test]
    fn vector_paths_wholly_inside_a_region_are_removed() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let mut updated = content.clone();
        updated.extend_from_slice(
            b"\n0.8 0.1 0.1 rg 120 200 40 40 re f\n0.1 0.8 0.1 rg 300 600 20 20 re f\n",
        );
        let stream_id = document.add_object(Stream::new(dictionary! {}, updated));
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Contents", Object::Reference(stream_id));
        let mut input = Vec::new();
        document.save_to(&mut input).unwrap();
        let (output, report) = apply_redactions(&input, &plan()).unwrap();
        assert_eq!(report.vector_paths_removed, 1, "{report:?}");
        let parsed = Document::load_mem(&output).unwrap();
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let page_content = String::from_utf8_lossy(&parsed.get_page_content(page_id)).to_string();
        assert!(page_content.contains("300 600 20 20 re"), "{page_content}");
        assert!(!page_content.contains("120 200 40 40 re"), "{page_content}");
    }

    #[test]
    fn vector_paths_crossing_a_region_boundary_are_clipped_outside_it() {
        let mut document = Document::load_mem(&sample_pdf()).unwrap();
        let page_id = *document.get_pages().get(&1).unwrap();
        let content = document.get_page_content(page_id);
        let mut updated = content.clone();
        updated.extend_from_slice(b"\n0.9 0.1 0.1 rg 220 200 80 40 re f\n");
        let stream_id = document.add_object(Stream::new(dictionary! {}, updated));
        document
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Contents", Object::Reference(stream_id));
        let mut input = Vec::new();
        document.save_to(&mut input).unwrap();
        let (output, report) = apply_redactions(&input, &plan()).unwrap();
        assert_eq!(report.vector_paths_clipped, 2, "{report:?}");
        assert_eq!(report.vector_paths_removed, 0, "{report:?}");
        let parsed = Document::load_mem(&output).unwrap();
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let page_content = String::from_utf8_lossy(&parsed.get_page_content(page_id)).to_string();
        assert!(page_content.contains("220 200 80 40 re"), "{page_content}");
        assert!(
            page_content.contains("TorcularRedactionClip"),
            "{page_content}"
        );
        let (data, width, height) = raster(&output);
        let outside = pixel(&data, width, height, 280, 220.0);
        assert!(
            outside[0] > 180 && outside[1] < 80 && outside[2] < 80,
            "outside half lost its red fill: {outside:?}"
        );
        let inside = pixel(&data, width, height, 240, 220.0);
        assert_eq!(inside, [255, 255, 255]);
        let (second, second_report) = apply_redactions(&output, &plan()).unwrap();
        assert_eq!(second_report.vector_paths_clipped, 0, "{second_report:?}");
        assert_eq!(second_report.vector_paths_removed, 0, "{second_report:?}");
        let (second_data, second_width, second_height) = raster(&second);
        assert_eq!(
            pixel(&second_data, second_width, second_height, 280, 220.0),
            outside
        );
    }

    #[test]
    fn applying_the_same_plan_twice_changes_nothing_the_second_time() {
        let (first, first_report) = apply_redactions(&sample_pdf(), &plan()).unwrap();
        let (second, second_report) = apply_redactions(&first, &plan()).unwrap();
        assert!(first_report.operations_removed >= 1);
        assert_eq!(second_report.operations_removed, 0);
        assert_eq!(second_report.annotations_removed, 0);
        assert_eq!(second_report.objects_removed, 0);
        assert_eq!(page_text(&first), page_text(&second));
    }

    #[test]
    fn regions_built_from_redact_annotations_match_the_mark() {
        let mut plan = plan();
        plan.regions.clear();
        plan.from_annotations = true;
        let (output, report) = apply_redactions(&sample_pdf(), &plan).unwrap();
        assert_eq!(report.pages_touched, 1);
        assert!(report.operations_removed >= 1);
        assert!(!page_text(&output).contains("SECRET"));
        assert!(report.annotations_removed >= 1);
    }
    fn ocg_fixture(reference_unused_in_resources: bool, include_used: bool) -> Vec<u8> {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let ocg_used = document.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => "Visible layer",
        });
        let ocg_unused = document.add_object(dictionary! {
            "Type" => "OCG",
            "Name" => "Removed layer",
        });
        let mut properties = dictionary! {};
        let mut ocgs = Vec::new();
        if include_used {
            properties.set("MC0", Object::Reference(ocg_used));
            ocgs.push(Object::Reference(ocg_used));
        }
        if reference_unused_in_resources {
            properties.set("MC1", Object::Reference(ocg_unused));
        }
        ocgs.push(Object::Reference(ocg_unused));
        let resources_id = document.add_object(dictionary! {
            "Properties" => Object::Dictionary(properties),
        });
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"/OC /MC0 BDC BT /F1 12 Tf 10 10 Td (PUBLIC) Tj ET EMC".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => Object::Reference(resources_id),
            "Contents" => Object::Reference(content_id),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let mut order = Vec::new();
        let mut on = Vec::new();
        if include_used {
            order.push(Object::Reference(ocg_used));
            on.push(Object::Reference(ocg_used));
        }
        order.push(Object::Reference(ocg_unused));
        on.push(Object::Reference(ocg_unused));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "OCProperties" => dictionary! {
                "OCGs" => Object::Array(ocgs),
                "D" => dictionary! {
                    "Order" => Object::Array(order),
                    "ON" => Object::Array(on.clone()),
                    "OFF" => Object::Array(vec![Object::Reference(ocg_unused)]),
                },
            },
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let mut maybe = bytes;
        maybe.push(b'\n');
        maybe
    }

    fn empty_redaction_plan() -> RedactionPlan {
        RedactionPlan {
            regions: vec![RedactionRegion {
                page: 1,
                rect: [0.0, 0.0, 5.0, 5.0],
            }],
            remove_annotations: false,
            fill: [1.0, 1.0, 1.0],
            from_annotations: false,
        }
    }

    #[test]
    fn redaction_removes_unused_optional_content_layers() {
        let bytes = ocg_fixture(false, true);
        let (output, report) = apply_redactions(&bytes, &empty_redaction_plan()).expect("redact");
        assert_eq!(report.layers_removed, 1, "{report:?}");
        let parsed = Document::load_mem(&output).expect("output parses");
        let catalog = parsed.catalog().expect("catalog");
        let ocp = catalog
            .get(b"OCProperties")
            .ok()
            .and_then(|value| value.as_dict().ok())
            .expect("OCProperties kept while one layer remains");
        let ocgs = ocp
            .get(b"OCGs")
            .ok()
            .and_then(|value| value.as_array().ok())
            .expect("OCGs");
        assert_eq!(ocgs.len(), 1, "unused layer left in OCGs: {ocgs:?}");
        let names: Vec<String> = parsed
            .objects
            .values()
            .filter_map(|object| object.as_dict().ok())
            .filter_map(|dict| dict.get(b"Name").ok())
            .filter_map(|name| name.as_name().ok())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect();
        assert!(names.iter().any(|name| name == "Visible layer"));
        assert!(!names.iter().any(|name| name == "Removed layer"));
        let default = ocp.get(b"D").ok().and_then(|value| value.as_dict().ok()).expect("D");
        for key in [b"Order".as_slice(), b"ON".as_slice(), b"OFF".as_slice()] {
            let array = default.get(key).ok().and_then(|value| value.as_array().ok()).expect("array");
            assert!(
                array.iter().all(|item| item.as_reference().is_ok_and(|id| parsed.get_object(id).is_ok())),
                "{key:?} references a pruned object: {array:?}"
            );
        }
        let off = default.get(b"OFF").ok().and_then(|value| value.as_array().ok()).unwrap();
        assert!(off.is_empty(), "OFF still lists the removed layer: {off:?}");
    }

    #[test]
    fn redaction_drops_ocg_configuration_when_no_layers_survive() {
        let bytes = ocg_fixture(false, false);
        let (output, report) = apply_redactions(&bytes, &empty_redaction_plan()).expect("redact");
        assert_eq!(report.layers_removed, 1, "{report:?}");
        let parsed = Document::load_mem(&output).expect("output parses");
        let catalog = parsed.catalog().expect("catalog");
        assert!(
            catalog.get(b"OCProperties").is_err(),
            "empty OCProperties survived: {:?}",
            catalog.get(b"OCProperties")
        );
        assert!(report.objects_removed >= 1, "{report:?}");
    }

    #[test]
    fn referenced_ocg_in_resources_is_kept() {
        let bytes = ocg_fixture(true, true);
        let (output, report) = apply_redactions(&bytes, &empty_redaction_plan()).expect("redact");
        assert_eq!(report.layers_removed, 0, "{report:?}");
        let parsed = Document::load_mem(&output).expect("output parses");
        let ocp = parsed.catalog().unwrap().get(b"OCProperties").ok().and_then(|v| v.as_dict().ok()).unwrap();
        assert_eq!(ocp.get(b"OCGs").ok().and_then(|v| v.as_array().ok()).unwrap().len(), 2);
    }
    #[test]
    fn redaction_decrypts_and_reencrypts_in_one_call() {
        use crate::protect::{protect, ProtectOptions};
        let protected = protect(
            &PdfFile::from_bytes(sample_pdf()),
            &ProtectOptions {
                user_password: "old".to_string(),
                ..ProtectOptions::default()
            },
        )
        .expect("protect fixture")
        .0;
        let crypto = CryptoOptions {
            input_password: Some("old".to_string()),
            protect: Some(ProtectOptions {
                user_password: "new".to_string(),
                ..ProtectOptions::default()
            }),
        };
        let (output, report) =
            apply_redactions_with(&protected, &plan(), &crypto).expect("redact");
        assert!(report.input_encrypted);
        assert!(report.output_encrypted);
        assert!(report.operations_removed > 0);
        let out_file = PdfFile::from_bytes(output);
        assert!(out_file.document_with_password(Some("old")).is_err());
        let opened = out_file
            .document_with_password(Some("new"))
            .expect("new password");
        let content = opened.get_page_content(*opened.get_pages().get(&1).unwrap());
        assert!(!String::from_utf8_lossy(&content).contains("SECRET"));
        let error = apply_redactions(&protected, &plan()).unwrap_err();
        assert!(matches!(error, RedactionError::EncryptedInput), "{error:?}");
    }
}

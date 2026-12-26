//! Report and staging types, the public translate entry points and stage-unit building.

use super::*;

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

/// One overflowed paragraph awaiting its padding page pair.
#[derive(Clone, Debug)]
pub(crate) struct PaddingJob {
    pub(crate) src_page: u32,
    pub(crate) paragraph_id: u32,
    pub(crate) left_label: String,
    pub(crate) right_label: String,
    /// The continuation shown on the LEFT padding page: the paragraph's own
    /// tail source lines, re-emitted in the original typography (original
    /// font resource, size and baselines) rather than the output font.
    pub(crate) source_tail: Vec<SourceLine>,
    /// Wrapped translation lines for the RIGHT padding page.
    pub(crate) translation_remainder: Vec<String>,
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

pub(crate) fn class_name(class: torcular_layout::SemClass) -> String {
    use torcular_layout::SemClass;
    match class {
        SemClass::Body => "body",
        SemClass::Heading => "heading",
        SemClass::Caption => "caption",
        SemClass::Footnote => "footnote",
        SemClass::Header => "header",
        SemClass::Footer => "footer",
        SemClass::Formula => "formula",
        SemClass::Table => "table",
        SemClass::ListItem => "list_item",
        SemClass::Abandon => "abandon",
        SemClass::Reference => "reference",
        SemClass::Code => "code",
    }
    .to_string()
}

pub(crate) fn status_name(status: torcular_layout::ParagraphStatus) -> String {
    use torcular_layout::ParagraphStatus;
    match status {
        ParagraphStatus::Pending => "pending",
        ParagraphStatus::Translated => "translated",
        ParagraphStatus::OverflowContinued => "overflow_continued",
        ParagraphStatus::Untranslated => "untranslated",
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
    pub pair_import: Option<torcular_layout::PairImportReport>,
    /// Staged run: per-paragraph typeset verdicts (`inspect` stage).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fits: Option<Vec<StageFit>>,
    /// The per-paragraph decision log (`translate_decisions.jsonl`) when the
    /// run asked for one: one JSON line per paragraph, in reading order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decisions: Option<String>,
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
    let (dual, report) =
        translate_dual_with_bold(input, font_data, None, options, seed, mock)?;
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
    pairs: Option<&[torcular_layout::ParagraphPair]>,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_core(
        input,
        font_data,
        None,
        None,
        None,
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
pub(crate) fn remove_dangling_structure_tree(document: &mut Document) {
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
    translate_dual_core(
        input,
        font_data,
        bold_font_data,
        None,
        None,
        options,
        seed,
        mock,
        TranslateStage::Write,
        None,
    )
}

/// `translate_dual` with an optional table cell grid per page (page order,
/// 0-based): table paragraphs covered by a grid are split into one
/// paragraph per cell, so each cell's content is translated as a unit and
/// re-flowed inside its own box (see [`torcular_layout::apply_cell_grids`]).
/// The grid comes from an external structure model (`tools/slanet-cells.py`).
pub fn translate_dual_with_grid(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: &[Vec<torcular_layout::TableGrid>],
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
) -> Result<(Vec<u8>, DualTranslateReport), WriteError> {
    translate_dual_core(
        input,
        font_data,
        bold_font_data,
        Some(grids),
        None,
        options,
        seed,
        mock,
        TranslateStage::Write,
        None,
    )
}

/// Run the staged chain with an optional external layout analysis.  This is
/// the OCR/layout-detector seam: the analysis can add OCR lines to textless
/// pages, override paragraph labels and supply reading order/table cells.
pub fn translate_dual_staged_with_analysis(
    input: &PdfFile,
    font_data: &[u8],
    options: &TypesetOptions,
    stage: TranslateStage,
    pairs: Option<&[torcular_layout::ParagraphPair]>,
    analysis: Option<&torcular_layout::doc_ir::LayoutAnalysis>,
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

/// `translate_dual` with explicit table grids AND/OR an external layout
/// analysis (PP-Structure/PP-OCR, SLANet, ...).
///
/// The analysis is applied before grids and units are derived: its labels
/// override the paragraph classes, its reading order re-sorts the page, and
/// its tables join the grid priority list (explicit grids, then analyzed
/// tables, then vector rules).
pub fn translate_dual_with_layout(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: Option<&[Vec<torcular_layout::TableGrid>]>,
    analysis: Option<&torcular_layout::doc_ir::LayoutAnalysis>,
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
pub(crate) fn build_stage_units(
    ir: &DocIr,
    page_meta: &[(ObjectId, [f64; 4])],
    out_pages: &[u32],
) -> Vec<StagePage> {
    ir.pages
        .iter()
        .zip(page_meta)
        .zip(out_pages)
        .map(|((page, (_, region)), out_page)| StagePage {
            page: page.index,
            out_page: *out_page,
            box_pt: *region,
            units: page
                .paragraphs
                .iter()
                .map(|paragraph| StageUnit {
                    id: paragraph.id,
                    class: class_name(paragraph.class),
                    region_pt: [
                        paragraph.region.left as f64 / 1_000_000.0,
                        paragraph.region.bottom as f64 / 1_000_000.0,
                        paragraph.region.right as f64 / 1_000_000.0,
                        paragraph.region.top as f64 / 1_000_000.0,
                    ],
                    size_pt: paragraph.size_pt,
                    status: status_name(paragraph.status),
                    source: paragraph.text.translatable_text(),
                    target: paragraph
                        .translation
                        .as_ref()
                        .map(|translation| translation.translatable_text())
                        .unwrap_or_default(),
                    placeholders: paragraph
                        .text
                        .segments
                        .iter()
                        .filter(|segment| matches!(segment, torcular_layout::Seg::Placeholder(_)))
                        .count(),
                })
                .collect(),
        })
        .collect()
}

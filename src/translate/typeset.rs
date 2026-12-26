//! Text setting: options, script detection, CJK wrapping, cell and paragraph fitting.

use super::*;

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
use torcular_layout::{
    apply_cell_grids, build_paragraphs, build_paragraphs_full, grid_from_rules_and_text, DocIr,
    PageRules,
    ParagraphStatus, PerturbationProvider, SemClass, SourceLine, TableGrid,
    TranslationProvider,
};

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
    /// * `XyCut` — natural reflow like `Native`, but the page's paragraphs are
    ///   ordered by XY-Cut++ (columns after the full-width bands above them)
    ///   instead of the per-column heuristic.  Intended for multi-column
    ///   academic pages.
    /// * `Native` — the default mode: prose re-flows naturally at the
    ///   source font size within the paragraph region (column width ×
    ///   available height), with target-language typography (CJK kinsoku,
    ///   Latin hyphenation).  Formulas/figures/tables/code keep exact
    ///   glyph-level preservation either way.
    pub layout: LayoutStrategy,
    /// Emit the per-paragraph decision log (`translate_decisions.jsonl`)
    /// into the report.  Off by default: the log is an inspection artifact.
    pub decisions: bool,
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
    /// `Native` typography with XY-Cut++ paragraph ordering.
    XyCut,
}

impl LayoutStrategy {
    /// The name the decision log records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Native => "native",
            Self::XyCut => "xycut",
        }
    }
}

impl Default for TypesetOptions {
    fn default() -> Self {
        Self {
            line_skip: 1.5,
            scale_floor: 0.3,
            usable_height: 0.92,
            layout: LayoutStrategy::Exact,
            decisions: false,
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
pub(crate) const COMPANION_SANS: &[u8] =
    include_bytes!("../../tests/assets/fonts/LiberationSans-Regular.ttf");
pub(crate) const COMPANION_SERIF: &[u8] =
    include_bytes!("../../tests/assets/fonts/LiberationSerif-Regular.ttf");
pub(crate) const COMPANION_MONO: &[u8] =
    include_bytes!("../../tests/assets/fonts/LiberationMono-Regular.ttf");

pub(crate) struct CompanionFace {
    pub(crate) font_id: ObjectId,
    pub(crate) remapper: subsetter::GlyphRemapper,
    pub(crate) font: FontRef<'static>,
    pub(crate) resource: &'static [u8],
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
    pub glyphs: Vec<torcular_layout::SourceGlyph>,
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
    pub(crate) font: &'a FontRef<'a>,
    pub(crate) cache: std::collections::HashMap<char, f64>,
}

impl<'a> WidthCache<'a> {
    pub fn new(font: &'a FontRef<'a>) -> Self {
        Self { font, cache: std::collections::HashMap::new() }
    }

    /// Advance width of one character at `size` points.
    pub fn width(&mut self, ch: char, size: f64) -> f64 {
        let units = *self
            .cache
            .entry(ch)
            .or_insert_with(|| {
                let gid = self.font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF);
                self.font
                    .glyph_metrics(Size::new(1000.0), LocationRef::default())
                    .advance_width(gid)
                    .unwrap_or(1000.0) as f64
            });
        units / 1000.0 * size
    }
}

pub(crate) fn is_cjk_breakable(ch: char) -> bool {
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
pub(crate) fn is_forbidden_line_start(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '、' | '；' | '：' | '？' | '！' | '）' | '］' | '｝'
            | '〉' | '》' | '」' | '』' | '】' | '〕' | '”' | '’' | '…' | '‥'
            | '‰' | '°' | '′' | '″' | '℃' | '¢' | '·' | '．' | '，' | '、'
            | '々' | 'ゝ' | 'ゞ' | '〆' | 'ヾ' | 'ー' | 'ぁ' | 'ぃ' | 'ぅ'
            | 'ぇ' | 'ぉ' | 'っ' | 'ゃ' | 'ゅ' | 'ょ' | 'ゎ' | 'ァ' | 'ィ'
            | 'ゥ' | 'ェ' | 'ォ' | 'ッ' | 'ャ' | 'ュ' | 'ョ' | 'ヮ' | 'ヵ'
            | 'ヶ' | '.' | ',' | ';' | ':' | '?' | '!' | ')' | ']' | '}'
            | '%'
    )
}

/// 行末禁则（不得出现在行末）：开启括号/引号。
pub(crate) fn is_forbidden_line_end(ch: char) -> bool {
    matches!(
        ch,
        '（' | '［' | '｛' | '〈' | '《' | '「' | '『' | '【' | '〔' | '“' | '‘'
            | '(' | '[' | '{'
    )
}

/// 对折行结果应用 CJK 禁则（追い出し/push-out）：下一行以行首禁则字符
/// 开头时，把当前行最后一个字符推到下一行；当前行以开启括号结尾时，
/// 把该括号移到下一行。行宽只减不增（不做悬挂标点——那会超出框宽）。
pub(crate) fn apply_kinsoku(lines: &mut [String]) {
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
pub(crate) fn wrap_tokens(text: &str) -> Vec<(String, bool)> {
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
pub(crate) fn wrap_lines(widths: &mut WidthCache<'_>, text: &str, max_width: f64, size: f64) -> Vec<String> {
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
        let space_width = if needs_space { widths.width(' ', size) } else { 0.0 };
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
    lines: &[torcular_layout::SourceLine],
    options: &TypesetOptions,
) -> TypesetOutput {
    const HSCALE_MIN: f64 = 0.5;
    const HSCALE_MAX: f64 = 2.5;
    let mut widths = WidthCache::new(font);
    let slots: Vec<&torcular_layout::SourceLine> = lines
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
        boundaries.push(boundary.min(target_total).max(*boundaries.last().expect("non-empty")));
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
        LayoutStrategy::Native | LayoutStrategy::XyCut => TypesetOptions {
            // The prose font never shrinks below 85 % of the source size:
            // the expansion mechanism is MORE LINES, not smaller text.
            scale_floor: options.scale_floor.max(0.85),
            // Match the source page's effective text area — using the
            // full region height packs text tighter than the source,
            // which reads as cramped (紧缩).
            usable_height: 0.92,
            line_skip: options.line_skip,
            layout: options.layout,
            decisions: options.decisions,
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

/// Bounding box, in page points, of the text a [`TypesetOutput`] actually
/// paints.  Used to backfill the association table's `out_region` with the
/// real translated box instead of the source paragraph rectangle.  Replays
/// the same text-matrix rules the writer uses (horizontal scale, synthetic
/// shear and rotation); glyph-replay runs use their absolute glyph boxes.
pub(crate) fn output_lines_bbox(
    lines: &[TypesetLine],
    font: &FontRef<'_>,
) -> Option<torcular_layout::Rect> {
    if lines.is_empty() {
        return None;
    }
    let mut widths = WidthCache::new(font);
    let mut left = f64::INFINITY;
    let mut bottom = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut top = f64::NEG_INFINITY;
    for line in lines {
        if line.text.trim().is_empty() {
            continue;
        }
        let size = line.size.max(0.05);
        if !line.font.is_empty() && !line.glyphs.is_empty() {
            let baseline = line
                .glyphs
                .first()
                .filter(|glyph| glyph.y_pt > 0.0)
                .map(|glyph| glyph.y_pt)
                .unwrap_or(line.y);
            for glyph in &line.glyphs {
                let x = glyph.x_pt + line.glyph_shift;
                left = left.min(x);
                right = right.max(x + glyph.advance_pt.max(0.0));
            }
            bottom = bottom.min(baseline - size * 0.25);
            top = top.max(baseline + size * 0.85);
            continue;
        }
        let effective_width = if !line.font.is_empty() && line.advance_pt > 0.5 {
            line.advance_pt * line.hscale.max(0.0)
        } else if line.font.is_empty()
            || line
                .text
                .chars()
                .all(|ch| ch == ' ' || font.charmap().map(ch).is_some())
        {
            line.text
                .chars()
                .map(|ch| widths.width(ch, size))
                .sum::<f64>()
                * line.hscale.max(0.0)
        } else {
            line.text.chars().count() as f64 * size * 0.5 * line.hscale.max(0.0)
        }
        .max(0.5);
        let descent = size * 0.25;
        let ascent = size * 0.85;
        let shear = if line.italic {
            f64::from(line.italic_shear)
        } else {
            0.0
        };
        let (a, b, c, d) = text_matrix_part(1.0, shear, line.rotation_deg);
        for (tx, ty) in [
            (0.0, -descent),
            (effective_width, -descent),
            (0.0, ascent),
            (effective_width, ascent),
        ] {
            let px = line.x + a * tx + c * ty;
            let py = line.y + b * tx + d * ty;
            left = left.min(px);
            right = right.max(px);
            bottom = bottom.min(py);
            top = top.max(py);
        }
    }
    if !left.is_finite() || right <= left || top <= bottom {
        return None;
    }
    let to_micro = |value: f64| (value * 1_000_000.0).round() as i64;
    Some(torcular_layout::Rect::new(
        to_micro(left),
        to_micro(bottom),
        to_micro(right),
        to_micro(top),
    ))
}

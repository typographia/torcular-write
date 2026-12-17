//! Source-line analysis: font families, math/code detection, URL and continuation heuristics.

use super::*;

/// The identity "translation": untranslated paragraphs (Header/Footer
/// policy skips, formula-only paragraphs) re-emit their source lines
/// verbatim — the clone must never lose content it carried.
pub(crate) struct IdentityProvider;
impl torcular_layout::TranslationProvider for IdentityProvider {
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
pub(crate) fn push_original_text(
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
pub(crate) fn push_original_glyphs(
    operations: &mut Vec<Operation>,
    font: &Font,
    glyphs: &[torcular_layout::SourceGlyph],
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
            let Some(code) = font.pick_code_for_char(
                chars[0],
                Some(glyph.advance_pt),
                size,
            ) else {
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
pub(crate) const ITALIC_FALLBACK_DEG: f64 = 12.0;
/// tan(ITALIC_FALLBACK_DEG) — const trig is unavailable, the literal is
/// the derivation result (0.21255…).
pub(crate) const SYNTHETIC_ITALIC_SHEAR: f64 = 0.2126;

/// Shear for a translated italic line: tan of the source face's
/// /ItalicAngle when the descriptor carries one (|angle| ≥ 1°), else the
/// 12° typographic fallback.
pub(crate) fn shear_for_angle(angle_deg: f32) -> f32 {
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
pub(crate) const PLACED_ROW_TOL_PT: f64 = 0.7;
/// Baseline-grouping tolerance for segment groups (same visual row);
/// IR baselines are exact micro-points, the band absorbs extractor
/// merging jitter.  Audit §5.2.
pub(crate) const BASELINE_GROUP_TOL_PT: f64 = 0.5;
/// A run is raised/lowered (sub-/superscript) when its baseline differs
/// from the line's by more than 15 % of the size (typographic rise is
/// 0.3–0.45 em; same-row jitter stays under 0.1 em).  Audit §5.2.
pub(crate) const RUN_SHIFT_RATIO: f64 = 0.15;
/// Code detection: a line/cell is program content when ≥ 60 % of its
/// non-space ink is monospace (corpus: listings ≥ 95 %, prose ≤ 20 %).
pub(crate) const CODE_MONO_SHARE: f64 = 0.6;
/// …and the text carries ≥ 2 signal characters covering ≥ 5 % (the
/// `* 20` denominator) of non-space characters.
pub(crate) const CODE_MIN_SIGNALS: usize = 2;
pub(crate) const CODE_SIGNAL_DENOM: usize = 20;
/// Leak-probe discriminativeness floor: prefixes shorter than 8 tokens /
/// 8 letters are not unique on a page (numeric labels go ambiguous at 4).
pub(crate) const PROBE_MIN_TOKENS: usize = 8;

/// Word-space gap threshold for a source line, in points: the median
/// advance of the line's own painted whitespace glyphs when it has any
/// (PDF-native measurement), else 0.2 em = 0.8 × the 0.25 em Latin
/// standard space width.  Mirror of the layout crate's
/// `space_gap_threshold` (docs/notes/translate-numeric-coupling-audit.md
/// §5.3).
pub(crate) fn space_gap_threshold_pt(
    line: &torcular_layout::SourceLine,
    fallback_size: f64,
) -> f64 {
    let mut widths: Vec<f64> = line
        .runs_typography
        .iter()
        .flat_map(|run| run.glyphs.iter())
        .filter(|glyph| {
            !glyph.text.is_empty() && glyph.text.chars().all(char::is_whitespace)
        })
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
pub(crate) fn source_line_pitch(
    lines: &[torcular_layout::SourceLine],
    size_pt: f64,
) -> Option<f64> {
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
pub(crate) fn font_name_is_italic(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("italic") || name.contains("oblique") || name.contains("ital")
}

/// Whether a source font's base name marks a bold face.
pub(crate) fn font_name_is_bold(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("bold") || name.contains("black") || name.contains("heavy")
}

/// The paragraph's source text with kept content removed (formula lines
/// and inline-math spans): the text a translation provider actually
/// translates, used for leak probes.
pub(crate) fn probeable_source(lines: &[torcular_layout::SourceLine], fallback: &str) -> String {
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
        let runs: Vec<&torcular_layout::SourceRun> = line
            .runs_typography
            .iter()
            .filter(|run| !run.text.trim().is_empty())
            .collect();
        if runs.is_empty() {
            text = line.translation_text().to_string();
        } else {
            let baseline = |run: &torcular_layout::SourceRun| {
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
pub(crate) fn probe_has_notation(text: &str) -> bool {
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
pub(crate) fn rotated_line_length(
    line: &torcular_layout::SourceLine,
    orientation: i32,
) -> Option<f64> {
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
pub(crate) fn ends_in_open_url(text: &str) -> bool {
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
pub(crate) fn first_token_span(text: &str) -> Option<(u32, u32)> {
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
pub(crate) fn starts_url_continuation(text: &str) -> bool {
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
pub(crate) fn url_context_spans(
    lines: &[torcular_layout::SourceLine],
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
pub(crate) fn last_token_span(text: &str) -> Option<(u32, u32)> {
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
pub(crate) fn wrap_style_tags(
    text: &str,
    style_spans: &[torcular_layout::SourceStyleSpan],
) -> String {
    if style_spans.is_empty() || text.trim().is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 32);
    let mut index = 0usize;
    while index < chars.len() {
        // Find the covering (or nearest) styled span at this position.
        let span = style_spans.iter().find(|span| {
            (span.start as usize) <= index && index < (span.end as usize)
        });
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
                    && !style_spans.iter().any(|span| {
                        (span.start as usize) <= end && end < (span.end as usize)
                    })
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
pub(crate) fn strip_style_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end) = text[i..].find('>').map(|offset| i + offset) {
                let inner = &text[i + 1..end];
                let is_tag = !inner.is_empty()
                    && inner.chars().all(|ch| {
                        ch == '/' || ch.is_ascii_alphanumeric() || ch == '_'
                    });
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

/// Terminal punctuation: a paragraph whose last prose char carries one
/// of these does NOT continue on the next page.
pub(crate) fn ends_open(text: &str) -> bool {
    text.chars()
        .rev()
        .find(|ch| !ch.is_whitespace())
        .is_none_or(|ch| {
            !matches!(
                ch,
                '.' | '!' | '?' | ':' | ';' | '。' | '！' | '？' | '：' | '；' | '…' | '”' | '」' | '』'
            )
        })
}

/// A continuation starts lowercase / with a digit or an opening bracket;
/// a fresh paragraph starts with a capital, a heading or a bullet.
pub(crate) fn starts_continuation(text: &str) -> bool {
    text.chars().next().is_some_and(|ch| {
        ch.is_lowercase()
            || ch.is_numeric()
            || matches!(ch, '(' | '[' | '{' | '（' | '【' | '「')
            || (ch as u32) >= 0x4E00
    })
}

/// One detected cross-page continuation: the last eligible paragraph of
/// page N and the first eligible paragraph of page N+1 form one sentence.
pub(crate) struct CrossPagePair {
    pub prev_page: usize,
    pub prev_index: usize,
    pub next_index: usize,
}

/// Detects cross-page continuation pairs: the LAST translatable
/// paragraph of page N ends mid-sentence and the FIRST translatable
/// paragraph of page N+1 starts as a continuation.  Headings, cells,
/// formulas and code listings never join, and a paragraph carrying a
/// placeholder (citation/formula fragment) is left alone because the
/// provider would lose the placeholder's position.
pub(crate) fn cross_page_pairs(ir: &torcular_layout::DocIr) -> Vec<CrossPagePair> {
    let eligible = |paragraph: &torcular_layout::Paragraph| {
        paragraph.is_translatable()
            && !paragraph.cell
            && !paragraph.has_vertical_line
            && !paragraph.text.segments.iter().any(|segment| {
                matches!(segment, torcular_layout::Seg::Placeholder(_))
            })
            && !paragraph.text.translatable_text().trim().is_empty()
    };
    let mut pairs = Vec::new();
    for page_index in 0..ir.pages.len().saturating_sub(1) {
        let prev = ir.pages[page_index]
            .paragraphs
            .iter()
            .enumerate()
            .rev()
            .find(|(_, paragraph)| eligible(paragraph));
        let next = ir.pages[page_index + 1]
            .paragraphs
            .iter()
            .enumerate()
            .find(|(_, paragraph)| eligible(paragraph));
        let (Some((prev_index, prev)), Some((next_index, next))) = (prev, next) else {
            continue;
        };
        let prev_text = prev.text.translatable_text();
        let next_text = next.text.translatable_text();
        if looks_like_code(&prev_text) || looks_like_code(&next_text) {
            continue;
        }
        if ends_open(&prev_text) && starts_continuation(&next_text) {
            pairs.push(CrossPagePair {
                prev_page: page_index,
                prev_index,
                next_index,
            });
        }
    }
    pairs
}

/// How many cross-page continuations the document has.
pub(crate) fn count_cross_page_units(ir: &torcular_layout::DocIr) -> usize {
    cross_page_pairs(ir).len()
}

/// Splits a merged translation back at the page break.  The split point is
/// the character offset proportional to the source halves, snapped to the
/// nearest sentence end or word boundary within 40 % of the offset, so both
/// halves read as whole words/clauses.  Returns None when the translation
/// is too short to split meaningfully (the paragraphs then translate
/// separately, as before).
pub(crate) fn split_translation(
    translated: &str,
    source_prev: &str,
    source_next: &str,
) -> Option<(String, String)> {
    let chars: Vec<char> = translated.chars().collect();
    let prev_len = source_prev.chars().count();
    let next_len = source_next.chars().count();
    if chars.len() < 2 || prev_len == 0 || next_len == 0 {
        return None;
    }
    let ratio = prev_len as f64 / (prev_len + next_len) as f64;
    let target = ((chars.len() as f64) * ratio).round() as usize;
    let target = target.clamp(1, chars.len() - 1);
    let window = ((chars.len() as f64) * 0.4).round() as usize;
    let lo = target.saturating_sub(window).max(1);
    let hi = (target + window).min(chars.len() - 1);
    let mut best: Option<(usize, bool)> = None;
    for (index, ch) in chars.iter().enumerate().take(hi + 1).skip(lo) {
        let is_sentence = matches!(
            ch,
            '.' | '!' | '?' | ';' | '。' | '！' | '？' | '；' | '…' | '，' | ','
        );
        let is_space = ch.is_whitespace();
        if !is_sentence && !is_space {
            continue;
        }
        let score = (index as i64 - target as i64).unsigned_abs();
        match best {
            None => best = Some((index, is_sentence)),
            Some((best_index, best_sentence)) => {
                let better = score < (best_index as i64 - target as i64).unsigned_abs()
                    || (score == (best_index as i64 - target as i64).unsigned_abs()
                        && is_sentence
                        && !best_sentence);
                if better {
                    best = Some((index, is_sentence));
                }
            }
        }
    }
    let split = best.map_or(target, |(index, _)| index + 1);
    if split == 0 || split >= chars.len() {
        return None;
    }
    let left: String = chars[..split].iter().collect::<String>().trim().to_string();
    let right: String = chars[split..].iter().collect::<String>().trim().to_string();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

/// Translates every cross-page continuation once (the provider sees the
/// joined sentence) and splits the translation back at the page break.
/// Paragraphs that already carry a translation are left alone.  Returns the
/// number of merged pairs.
pub(crate) fn merge_cross_page_units(
    ir: &mut torcular_layout::DocIr,
    provider: &mut dyn torcular_layout::TranslationProvider,
) -> usize {
    let pairs = cross_page_pairs(ir);
    let mut merged = 0usize;
    for pair in pairs {
        let prev = &ir.pages[pair.prev_page].paragraphs[pair.prev_index];
        if prev.status != torcular_layout::ParagraphStatus::Pending {
            continue;
        }
        let next = &ir.pages[pair.prev_page + 1].paragraphs[pair.next_index];
        if next.status != torcular_layout::ParagraphStatus::Pending {
            continue;
        }
        let prev_source = prev.text.translatable_text();
        let next_source = next.text.translatable_text();
        let joined = format!("{} {}", prev_source.trim_end(), next_source.trim_start());
        let key = prev.id.rotate_left(16) ^ next.id;
        let translated = provider.translate(key, &joined);
        if translated.trim().is_empty() {
            continue;
        }
        let Some((left, right)) = split_translation(&translated, &prev_source, &next_source)
        else {
            continue;
        };
        let prev = &mut ir.pages[pair.prev_page].paragraphs[pair.prev_index];
        prev.translation = Some(torcular_layout::SegText::plain(left));
        prev.status = torcular_layout::ParagraphStatus::Translated;
        prev.merged = true;
        let next = &mut ir.pages[pair.prev_page + 1].paragraphs[pair.next_index];
        next.translation = Some(torcular_layout::SegText::plain(right));
        next.status = torcular_layout::ParagraphStatus::Translated;
        next.merged = true;
        merged += 1;
    }
    merged
}
pub(crate) fn translate_protected(
    provider: &mut dyn torcular_layout::TranslationProvider,
    key: u32,
    text: &str,
    extra_spans: &[(u32, u32)],
    style_spans: &[torcular_layout::SourceStyleSpan],
) -> String {
    let mut spans = torcular_layout::protected_spans(text);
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
            let translated = provider.translate(
                key.wrapping_mul(32).wrapping_add(index as u32 + 1),
                &tagged,
            );
            out.push_str(&strip_style_tags(&translated));
        }
        out.extend(chars[start..end].iter());
        cursor = end.max(cursor);
    }
    if cursor < chars.len() {
        let piece: String = chars[cursor..].iter().collect();
        let tagged = wrap_style_tags(&piece, style_spans);
        let translated = provider.translate(
            key.wrapping_mul(32)
                .wrapping_add(spans.len() as u32 + 1),
            &tagged,
        );
        out.push_str(&strip_style_tags(&translated));
    }
    out
}

/// Whether a source line is a formula (math-dominant): such lines are
/// content, not prose, and are re-emitted verbatim even inside translated
/// paragraphs.
pub(crate) fn line_is_formula(line: &torcular_layout::SourceLine) -> bool {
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
pub(crate) fn span_is_math(
    line: &torcular_layout::SourceLine,
    span: &torcular_layout::SourceStyleSpan,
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
pub(crate) fn run_is_math_font(name: &str, text: &str) -> bool {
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
pub(crate) fn strip_subset_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() > 7
        && bytes[6] == b'+'
        && bytes[..6].iter().all(u8::is_ascii_uppercase)
    {
        &name[7..]
    } else {
        name
    }
}

pub(crate) fn font_names_match(declared: &str, base: &str) -> bool {
    declared == base || strip_subset_prefix(declared) == strip_subset_prefix(base)
}

/// Monospace families: code listings, program output, identifiers.  The
/// layout IR carries the base font name (not the descriptor's FixedPitch
/// flag), and these families are fixed-pitch by construction.
pub(crate) fn font_name_is_monospace(font: &str) -> bool {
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
pub(crate) fn font_name_is_sans(font: &str) -> bool {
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
pub(crate) fn font_name_is_serif(font: &str) -> bool {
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
pub(crate) fn font_family(font: &str) -> u8 {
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
pub(crate) fn looks_like_code(text: &str) -> bool {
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
    total > 0
        && signals >= CODE_MIN_SIGNALS
        && signals * CODE_SIGNAL_DENOM >= total
}

/// Monospace share of a line's non-space characters (0..=1).
pub(crate) fn line_monospace_ratio(line: &torcular_layout::SourceLine) -> f64 {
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
pub(crate) fn line_is_code(line: &torcular_layout::SourceLine) -> bool {
    let mut text = String::new();
    for run in &line.runs_typography {
        text.push_str(&run.text);
    }
    line_monospace_ratio(line) >= CODE_MONO_SHARE && looks_like_code(&text)
}

/// A cell paragraph is program content when its aggregated text is mostly
/// monospace and code-like.  The cell grid must not re-flow it (a listing's
/// internal line grid and syntax colours are content).
pub(crate) fn lines_are_code(lines: &[torcular_layout::SourceLine]) -> bool {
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
pub(crate) fn font_name_is_math(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // NOTE: no "texgyre"/"latinmodern" here — TeX Gyre Termes/Latin Modern
    // Roman are ORDINARY prose faces; their math siblings contain "math"
    // and match through that fragment instead.
    [
        "cmmi", "cmsy", "cmex", "cmr?no", "math", "mtmi", "mtsy", "mtex", "mjx",
        "stix", "xits", "msam", "msbm", "euler", "asana", "mathematica",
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
pub(crate) fn dominant_segment_run<'a>(
    line: &'a torcular_layout::SourceLine,
    left: f64,
    right: f64,
) -> Option<&'a torcular_layout::SourceRun> {
    line.runs_typography
        .iter()
        .filter_map(|run| {
            if run.text.trim().is_empty() {
                return None;
            }
            let overlap =
                (run.x_pt + run.advance_pt).min(right) - run.x_pt.max(left);
            (overlap > 0.0).then_some((overlap, run))
        })
        .max_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(_, run)| run)
}

pub(crate) fn baseline_of_run(line: &torcular_layout::SourceLine, run: &torcular_layout::SourceRun) -> f64 {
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
pub(crate) fn segment_run_groups<'a>(
    line: &'a torcular_layout::SourceLine,
    left: f64,
    right: f64,
) -> Vec<Vec<&'a torcular_layout::SourceRun>> {
    let mut runs: Vec<&torcular_layout::SourceRun> = line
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
    let baseline = |run: &torcular_layout::SourceRun| {
        if run.baseline_pt > 0.0 {
            run.baseline_pt
        } else {
            line.baseline_pt
        }
    };
    let mut groups: Vec<Vec<&torcular_layout::SourceRun>> = Vec::new();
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
pub(crate) fn text_matrix_part(hscale: f64, shear: f64, rotation_deg: i32) -> (f64, f64, f64, f64) {
    let theta = f64::from(rotation_deg).to_radians();
    let (sin, cos) = theta.sin_cos();
    (
        hscale * cos,
        hscale * sin,
        shear * cos - sin,
        shear * sin + cos,
    )
}

#[cfg(test)]
mod cross_page_tests {
    use super::*;
    use torcular_layout::{
        DocIr, Paragraph, ParagraphStatus, Rect, SegText, SemClass, SemPage,
    };

    struct RecordingProvider {
        calls: Vec<String>,
        output: String,
    }

    impl torcular_layout::TranslationProvider for RecordingProvider {
        fn translate(&mut self, _paragraph_id: u32, text: &str) -> String {
            self.calls.push(text.to_string());
            self.output.clone()
        }
    }

    fn paragraph(id: u32, page: u32, text: &str) -> Paragraph {
        Paragraph {
            id,
            src_page: page,
            blocks: vec![id as usize],
            region: Rect::new(72_000_000, 700_000_000, 500_000_000, 720_000_000),
            size_pt: 10.0,
            style_id: 0,
            class: SemClass::Body,
            text: SegText::plain(text.to_string()),
            translation: None,
            fit: None,
            status: ParagraphStatus::Pending,
            line_anchored: false,
            has_vertical_line: false,
            cell: false,
            merged: false,
        }
    }

    fn two_pages(prev: &str, next: &str) -> DocIr {
        DocIr {
            pages: vec![
                SemPage {
                    index: 1,
                    size: [612_000_000, 792_000_000],
                    paragraphs: vec![paragraph(0, 1, prev)],
                },
                SemPage {
                    index: 2,
                    size: [612_000_000, 792_000_000],
                    paragraphs: vec![paragraph(1, 2, next)],
                },
            ],
            styles: Vec::new(),
        }
    }

    #[test]
    fn split_snaps_to_the_nearest_sentence_end() {
        let (left, right) = split_translation("你好。世界。", "a", "b").expect("split");
        assert_eq!(left, "你好。");
        assert_eq!(right, "世界。");
    }

    #[test]
    fn split_keeps_every_character_and_both_halves() {
        let translated = "The quick brown fox jumps over the lazy dog and keeps running.";
        let (left, right) =
            split_translation(translated, "The quick brown fox jumps over ", "the lazy dog and keeps running.")
                .expect("split");
        assert!(!left.is_empty() && !right.is_empty());
        let rejoined = format!("{} {}", left, right);
        assert_eq!(
            rejoined.split_whitespace().collect::<String>(),
            translated.split_whitespace().collect::<String>()
        );
    }

    #[test]
    fn split_declines_when_the_translation_is_too_short() {
        assert!(split_translation("x", "a", "b").is_none());
        assert!(split_translation("", "a", "b").is_none());
    }

    #[test]
    fn cross_page_merge_translates_once_and_splits_back() {
        let mut ir = two_pages("This sentence is unfin", "ished on the next page.");
        assert_eq!(cross_page_pairs(&ir).len(), 1);
        let mut provider = RecordingProvider {
            calls: Vec::new(),
            output: "Cette phrase se termine sur la page suivante.".to_string(),
        };
        assert_eq!(merge_cross_page_units(&mut ir, &mut provider), 1);
        assert_eq!(provider.calls.len(), 1);
        assert_eq!(
            provider.calls[0],
            "This sentence is unfin ished on the next page."
        );
        let prev = &ir.pages[0].paragraphs[0];
        let next = &ir.pages[1].paragraphs[0];
        assert!(prev.merged && next.merged);
        assert_eq!(prev.status, ParagraphStatus::Translated);
        assert_eq!(next.status, ParagraphStatus::Translated);
        let left = prev.translation.as_ref().expect("left").translatable_text();
        let right = next.translation.as_ref().expect("right").translatable_text();
        assert!(!left.is_empty() && !right.is_empty());
        assert_eq!(format!("{left} {right}").trim(), provider.output);
        // A second pass has nothing left to merge.
        let mut again = RecordingProvider {
            calls: Vec::new(),
            output: String::new(),
        };
        assert_eq!(merge_cross_page_units(&mut ir, &mut again), 0);
        assert!(again.calls.is_empty());
    }

    #[test]
    fn a_finished_sentence_is_not_a_cross_page_pair() {
        let ir = two_pages("This sentence is finished.", "ished on the next page.");
        assert!(cross_page_pairs(&ir).is_empty());
    }
}
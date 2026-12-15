//! Anchored line output: synthetic italic, baseline groups, style tags, glyph folding.

use super::*;

pub(crate) fn line_anchored_output(
    font: &FontRef<'_>,
    provider: &mut dyn torcular_layout::TranslationProvider,
    paragraph_id: u32,
    lines: &[torcular_layout::SourceLine],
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
                    let encodable = run.text.chars().all(|ch| {
                        ch == ' ' || font.charmap().map(ch).is_some()
                    });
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
                let key = paragraph_id
                    .wrapping_mul(16)
                    .wrapping_add(index as u32 + 1);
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
                let width: f64 =
                    translated.chars().map(|ch| widths.width(ch, size)).sum();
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
        let inline_math = line
            .style_spans
            .iter()
            .any(|span| span_is_math(line, span));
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
                            let group_key = key ^ 0x9E37_79B9u32.wrapping_mul(
                                group_index as u32 + 1,
                            );
                            let piece = translate_protected(provider, group_key, &group_text, &[], &[]);
                            let piece: String = piece
                                .chars()
                                .filter(|ch| {
                                    *ch == ' ' || font.charmap().map(*ch).is_some()
                                })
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
                        for run in line.runs_typography.iter().filter(|run| {
                            run.x_pt >= segment_left && run.x_pt <= segment_right
                        }) {
                            if run.text.trim().is_empty() {
                                continue;
                            }
                            let run_shifted = run.baseline_pt > 0.0
                                && (run.baseline_pt - line.baseline_pt).abs()
                                    > (size * RUN_SHIFT_RATIO).max(0.5);
                            let run_sized = run.size_pt > 0.0
                                && (run.size_pt - size).abs() > size * 0.05;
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
        let key = paragraph_id
            .wrapping_mul(16)
            .wrapping_add(index as u32 + 1);
        let source_text = line.translation_text();
        // Cross-line URLs: a reference URL can break after a scheme or a
        // slash.  The PDF gives us the neighbouring lines, so the trailing
        // token of this line and the leading token of the next stay
        // byte-identical instead of being "translated" into a broken URL.
        let url_spans = url_context_spans(lines, index, source_text, true, true);
        let mut translated = translate_protected(provider, key, source_text, &url_spans, &line.style_spans);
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
                    let run_sized = run.size_pt > 0.0
                        && (run.size_pt - size).abs() > size * 0.05;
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
        let run_span = |line: &torcular_layout::SourceLine| -> Option<f64> {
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
        if !verbatim && !line.words.is_empty() {
            let tokens: Vec<&str> = translated.split_whitespace().collect();
            let mono_ratio = line_monospace_ratio(line);
            // The source words and the span text must split identically,
            // and every style-span boundary must fall on a word boundary;
            // otherwise an intra-word style change would be flattened by
            // the word placement below (the span path keeps it).
            let tokens_match = tokens.len() == line.words.len()
                && line
                    .words
                    .iter()
                    .zip(source_text.split_whitespace())
                    .all(|(word, token)| word.text == token)
                && line.words.iter().all(|word| !word.mixed);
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
            let spans_aligned = line
                .style_spans
                .iter()
                .all(|span| {
                    boundaries.contains(&(span.start as usize))
                        || span.start as usize >= source_text.chars().count()
                });
            let spans_aligned = spans_aligned
                && line.style_spans.iter().all(|span| {
                    boundaries.contains(&(span.end as usize))
                        || span.end as usize >= source_text.chars().count()
                });
            if tokens_match && spans_aligned {
                for (word, token) in line.words.iter().zip(tokens) {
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
                            glyphs: word.glyphs.clone(),
                            glyph_shift: 0.0,
                            rotation_deg: 0,
                            italic_shear: SYNTHETIC_ITALIC_SHEAR as f32,
                            bold_override: None,
                            family: 0,
                        });
                        continue;
                    }
                    let token_width: f64 =
                        token.chars().map(|ch| widths.width(ch, size)).sum();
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
                Vec<torcular_layout::SourceGlyph>,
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
                let span_size = if span_size_pt > 0.5 { span_size_pt } else { size };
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
pub(crate) fn fold_glyph_variants(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{2E3A}' | '\u{2E3B}' | '\u{FE58}'
            | '\u{FF0D}' | '\u{2011}' => '-',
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

pub(crate) fn sanitize_check_text(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            !matches!(code, 0x00..=0x1F | 0x7F..=0x9F | 0xFEFF | 0x00AD)
        })
        .collect()
}

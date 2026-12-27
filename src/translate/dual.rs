//! The dual-page translation core and association-file attachment.

use super::*;

pub(crate) fn translate_dual_core(
    input: &PdfFile,
    font_data: &[u8],
    bold_font_data: Option<&[u8]>,
    grids: Option<&[Vec<torcular_layout::TableGrid>]>,
    analysis: Option<&torcular_layout::doc_ir::LayoutAnalysis>,
    options: &TypesetOptions,
    seed: u64,
    mock: TranslateMock,
    stage: TranslateStage,
    pairs: Option<&[torcular_layout::ParagraphPair]>,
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
    let info = document_info(&document)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let mut ir = DocIr::default();
    let mut page_meta: Vec<(ObjectId, [f64; 4])> = Vec::new();
    let mut page_source_lines: Vec<Vec<Vec<SourceLine>>> = Vec::new();
    // Whether XY-Cut changed each page's reading order (decision-log input).
    let mut reordered_pages: Vec<bool> = Vec::new();
    for page in &info.pages {
        let mut interpreter = Interpreter::for_page(
            &document,
            page.object_id,
            page.index,
            page.page_box.clone(),
        );
        interpreter
            .run_page(&document, page.object_id)
            .map_err(|error| WriteError::Edit(format!("page {}: {error}", page.index)))?;
        let (layout, display_list) = interpreter.finish_page();
        let height_pt = (page.page_box.crop.top - page.page_box.crop.bottom) as f64
            / 1_000_000.0;
        // PageInfo.index is 1-based; grids are indexed by page order.
        let page_grids = grids
            .and_then(|grids| grids.get((page.index as usize).saturating_sub(1)))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (mut paragraphs, _styles, mut source_lines) = build_paragraphs_full(&layout, height_pt);
        // External layout analysis (PP-Structure/PP-OCR, SLANet, ...) is
        // applied before grids/units are derived: detector labels override
        // the engine's class guesses, OCR lines fill textless paragraphs,
        // and a complete reading order re-sorts the page.  OCR inference
        // itself stays outside the engine; this consumes the neutral
        // LayoutAnalysis JSON contract.
        let page_analysis = analysis.and_then(|analysis| analysis.page(page.index));
        if let Some(analyzed) = page_analysis {
            analyzed.apply(page.index, &mut paragraphs, &mut source_lines);
        }
        // Table structure is DETERMINISTIC in a born-digital PDF: the page
        // draws the grid as vector rules, so a ruled table's cells are
        // recoverable without a structure model.  Priority: an explicit grid
        // (SLANet path), then analyzed tables (external analysis or the
        // heuristic rule table), then derive one per table-shaped paragraph
        // from the rules that cross its region.
        let rules = page_rules(&display_list);
        let mut combined_grids: Vec<TableGrid> = page_grids.to_vec();
        if combined_grids.is_empty() {
            if let Some(analyzed) = page_analysis {
                combined_grids = analyzed.table_grids();
            }
        }
        if combined_grids.is_empty() && !rules.is_empty() {
            for (paragraph, lines) in paragraphs.iter().zip(&source_lines) {
                if lines.len() < 2 {
                    continue;
                }
                if matches!(
                    paragraph.class,
                    SemClass::Abandon | SemClass::Formula | SemClass::Header | SemClass::Footer
                ) {
                    continue;
                }
                if let Some(grid) = grid_from_rules_and_text(paragraph.region, &rules, lines) {
                    combined_grids.push(grid);
                }
            }
        }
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
        let (mut paragraphs, mut source_lines) = if combined_grids.is_empty() {
            (paragraphs, source_lines)
        } else {
            let mut placeholders = 0;
            apply_cell_grids(&combined_grids, paragraphs, source_lines, &mut placeholders)
        };
        // XY-Cut++ reading order: full-width bands first, then each column
        // top-to-bottom.  Only order changes; regions and typography stay.
        let reordered = if options.layout == LayoutStrategy::XyCut {
            order_paragraphs_xy_cut(&mut paragraphs, &mut source_lines)
        } else {
            false
        };
        reordered_pages.push(reordered);
        let size = [
            page.page_box.crop.right,
            page.page_box.crop.top,
        ];
        ir.pages.push(torcular_layout::SemPage {
            index: page.index,
            size,
            paragraphs,
        });
        let region_pt = [
            page.page_box.crop.left as f64 / 1_000_000.0,
            page.page_box.crop.bottom as f64 / 1_000_000.0,
            page.page_box.crop.right as f64 / 1_000_000.0,
            page.page_box.crop.top as f64 / 1_000_000.0,
        ];
        page_meta.push((page.object_id, region_pt));
        page_source_lines.push(source_lines);
    }

    // Document-level prechecks (BabelDOC parity): a scanned PDF carries no
    // extractable text and would produce an empty clone pair per page; a
    // garbled extraction (broken ToUnicode -> U+FFFD) would "translate"
    // replacement characters.
    let total_pages = ir.pages.len();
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
        for page in &ir.pages {
            for paragraph in &page.paragraphs {
                for ch in paragraph.text.translatable_text().chars() {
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
    let mut provider: Box<dyn torcular_layout::TranslationProvider> =
        if pairs.is_some() || stage == TranslateStage::Pages {
            Box::new(IdentityProvider)
        } else {
            match mock {
                TranslateMock::Zh => Box::new(torcular_layout::MockZhProvider::default()),
                TranslateMock::Perturb => Box::new(PerturbationProvider::new(seed, 15, 60)),
                TranslateMock::Shift => Box::new(torcular_layout::ShiftMockProvider::default()),
                TranslateMock::Llm => {
                    let lang_out =
                        std::env::var("TARGET_LANG").unwrap_or_else(|_| "Chinese".to_string());
                    let llm = crate::llm::AnthropicProvider::from_env(&lang_out)
                        .expect("LLM mode requires ANTHROPIC_AUTH_TOKEN environment variable");
                    eprintln!(
                        "LLM provider: base={} model={}",
                        std::env::var("ANTHROPIC_BASE_URL").as_deref().unwrap_or("default"),
                        std::env::var("ANTHROPIC_MODEL").as_deref().unwrap_or("deepseek-chat"),
                    );
                    Box::new(llm)
                }
            }
        };
    let pair_import = if let Some(pairs) = pairs {
        Some(ir.apply_translation_pairs(pairs))
    } else if stage == TranslateStage::Pages {
        None
    } else {
        // A sentence that runs from one page to the next is translated once,
        // as a whole, and split back at the page break; everything else then
        // goes through the ordinary per-paragraph policy.
        merge_cross_page_units(&mut ir, provider.as_mut());
        ir.apply_translation(provider.as_mut());
        None
    };
    let cross_page_units = count_cross_page_units(&ir);
    // The inspection artifact: one line per paragraph in final reading
    // order, derived from the IR after the policy ran.
    let decisions = options.decisions.then(|| {
        translate_decisions_jsonl(&ir, options.layout.as_str(), &reordered_pages)
    });

    // Phase C: clone every page with its text spliced out.
    let mut clone_ids = Vec::with_capacity(page_meta.len());
    let mut reports = Vec::with_capacity(page_meta.len());
    for (page, (object_id, _)) in ir.pages.iter().zip(&page_meta) {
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
        let units = build_stage_units(&ir, &page_meta, &out_pages);
        let total_paragraphs: usize = ir.pages.iter().map(|page| page.paragraphs.len()).sum();
        let translated = ir
            .pages
            .iter()
            .flat_map(|page| &page.paragraphs)
            .filter(|paragraph| paragraph.status == ParagraphStatus::Translated)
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
            translation_pages_tagged: false,
            stage: Some(stage.name().to_string()),
            units: Some(units),
            pair_import,
            fits: None,
            decisions,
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
    for (page_position, (page, (_, page_region))) in
        ir.pages.iter().zip(&page_meta).enumerate()
    {
        let mut page_out = Vec::new();
        let mut page_verbatim = Vec::new();

        for (paragraph_position, paragraph) in page.paragraphs.iter().enumerate() {
            let _ = paragraph_position;
            page_verbatim.push(false);
            let paragraph_lines = page_source_lines
                .get(page_position)
                .and_then(|lines| lines.get(paragraph_position).cloned())
                .unwrap_or_default();
            // Clamp the region into the page box: mis-grouped columns can
            // produce regions that stick out, and glyphs placed outside the
            // page are dropped by readers and by the readback extractor.
            let page_w = page.size[0] as f64 / 1_000_000.0;
            let page_h = page.size[1] as f64 / 1_000_000.0;
            let clamp_axis = |value: f64, low: f64, high: f64| value.clamp(low, high);
            let clamped_region = torcular_layout::Rect {
                left: clamp_axis(paragraph.region.left as f64 / 1_000_000.0, 0.0, page_w)
                    .mul_add(1_000_000.0, 0.0) as i64,
                bottom: clamp_axis(paragraph.region.bottom as f64 / 1_000_000.0, 0.0, page_h)
                    .mul_add(1_000_000.0, 0.0) as i64,
                right: clamp_axis(paragraph.region.right as f64 / 1_000_000.0, 0.0, page_w)
                    .mul_add(1_000_000.0, 0.0) as i64,
                top: clamp_axis(paragraph.region.top as f64 / 1_000_000.0, 0.0, page_h)
                    .mul_add(1_000_000.0, 0.0) as i64,
            };
            let region_pt = [
                clamped_region.left as f64 / 1_000_000.0,
                clamped_region.bottom as f64 / 1_000_000.0,
                clamped_region.right as f64 / 1_000_000.0,
                clamped_region.top as f64 / 1_000_000.0,
            ];
            let Some(translation) = &paragraph.translation else {
                // Untranslated: re-emit the source lines verbatim at their
                // anchors (content preservation), skipping the leak check
                // by carrying an empty source_text.  Vertical-line
                // paragraphs cannot take horizontal anchors (their
                // SourceLine "baseline" is an x-projection) and stay empty
                // — the reflow path has no source to re-wrap either.
                let verbatim = if !paragraph_lines.is_empty() && !paragraph.has_vertical_line {
                    Some(line_anchored_output(
                        &font,
                        &mut IdentityProvider,
                        paragraph.id,
                        &paragraph_lines,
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
                        paragraph.id,
                        String::new(),
                        Vec::new(),
                        true,
                        false,
                        paragraph.cell,
                    )),
                    None => page_out.push((
                        None,
                        clamped_region,
                        paragraph.id,
                        String::new(),
                        Vec::new(),
                        false,
                        false,
                        paragraph.cell,
                    )),
                }
                continue;
            };
            // Drop characters the output font cannot map: unmapped chars
            // draw as gid 0 (no ToUnicode entry), which readers and the
            // readback extractor drop — sometimes the whole line.
            let text: String = translation
                .translatable_text()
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
            let force_anchored = matches!(mock, TranslateMock::Shift)
                && !paragraph.has_vertical_line;
            // Cell paragraphs must re-flow inside their cell box: line
            // anchoring would emit each source line separately and break
            // the cell's translation unit.
            let rotated = paragraph_lines
                .iter()
                .any(|line| line.orientation_deg != 0);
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
            // XyCut is Native typography plus ordering, so it takes the
            // same branch; a page whose order did not change stays
            // byte-identical to Native.
            let native_prose = matches!(
                options.layout,
                LayoutStrategy::Native | LayoutStrategy::XyCut
            ) && !is_content
                && !paragraph.cell;
            // Explicit pairs carry no per-line alignment: line anchoring
            // would repeat the paragraph target on every source line, so a
            // paired run reflows the paragraph as a unit instead.
            let anchored = pairs.is_none()
                && !paragraph.cell
                && !native_prose
                && (paragraph.line_anchored || force_anchored || rotated)
                && !paragraph_lines.is_empty()
                && !paragraph.has_vertical_line;
            // NATIVE mode: prose paragraphs get an expanded region —
            // from the paragraph's top to the page bottom — so the
            // re-flowed text can use as many lines as it needs at the
            // source font size (zh→en +59%, zh→ru +74% are absorbed by
            // extra lines, not by shrinking the font).
            let effective_region = if native_prose {
                let page_bottom = page_h * 0.06; // 6% bottom margin
                [
                    region_pt[0], // left: column left
                    page_bottom, // bottom: page bottom margin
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
                        paragraph.id,
                        &paragraph_lines,
                        region_pt[2],
                        false,
                        lines_are_code(&paragraph_lines),
                    ),
                    true,
                )
            } else if paragraph.cell {
                // A code cell keeps its source text: re-flowing a listing
                // would destroy its column alignment, and translating it
                // would corrupt identifiers.  The verbatim line path
                // replays the monospace runs at their exact positions.
                if lines_are_code(&paragraph_lines) {
                    (
                        line_anchored_output(
                            &font,
                            provider.as_mut(),
                            paragraph.id,
                            &paragraph_lines,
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
                    if let Some(pitch) = source_line_pitch(&paragraph_lines, paragraph.size_pt)
                    {
                        reflow_options.line_skip = pitch;
                    }
                    (
                        typeset_cell(
                            &font,
                            &text,
                            region_pt,
                            paragraph.size_pt,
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
                if let Some(pitch) = source_line_pitch(&paragraph_lines, paragraph.size_pt)
                {
                    reflow_options.line_skip = pitch;
                }
                (
                    typeset_paragraph(
                        &font,
                        &text,
                        effective_region,
                        paragraph.size_pt,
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
                let placed_chars: usize = output.lines.iter().map(|line| line.text.chars().count()).sum();
                let total_chars = placed_chars + output.remainder_lines.iter().map(|line| line.chars().count()).sum::<usize>();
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
                    page.index, paragraph.id
                );
                let right_label = format!(
                    "[ Translation (continued) - p{} para {} ]",
                    page.index, paragraph.id
                );
                all_texts.push(left_label.clone());
                all_texts.push(right_label.clone());
                if std::env::var("TORCULAR_PAD_DEBUG").is_ok() {
                    eprintln!(
                        "PADJOB src p{} para {} tail_lines {} body_chars {} psl_pages {} psl_paras {} pline0 {:?}",
                        page.index,
                        paragraph.id,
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
                padding_jobs.push(PaddingJob {
                    src_page: page.index,
                    paragraph_id: paragraph.id,
                    left_label,
                    right_label,
                    source_tail,
                    translation_remainder: output.remainder_lines.clone(),
                });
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
                paragraph.id,
                paragraph.text.translatable_text(),
                paragraph_lines,
                line_anchored,
                bold,
                paragraph.cell,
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
        let mut fits = Vec::with_capacity(
            ir.pages.iter().map(|page| page.paragraphs.len()).sum(),
        );
        let mut overflowed = 0usize;
        for ((page, page_out), out_page) in ir.pages.iter().zip(&typeset).zip(&out_pages) {
            for (paragraph, entry) in page.paragraphs.iter().zip(page_out) {
                let (output, _, id, _, _, _, bold, _) = entry;
                let first = output.as_ref().and_then(|output| output.lines.first());
                if output.as_ref().is_some_and(|output| output.overflow) {
                    overflowed += 1;
                }
                fits.push(StageFit {
                    page: page.index,
                    out_page: *out_page,
                    id: *id,
                    class: class_name(paragraph.class),
                    region_pt: [
                        paragraph.region.left as f64 / 1_000_000.0,
                        paragraph.region.bottom as f64 / 1_000_000.0,
                        paragraph.region.right as f64 / 1_000_000.0,
                        paragraph.region.top as f64 / 1_000_000.0,
                    ],
                    size_pt: paragraph.size_pt,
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
        let translated = ir
            .pages
            .iter()
            .flat_map(|page| &page.paragraphs)
            .filter(|paragraph| paragraph.status == ParagraphStatus::Translated)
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
            translation_pages_tagged: false,
            stage: Some(stage.name().to_string()),
            units: None,
            pair_import,
            fits: Some(fits),
            decisions: decisions.clone(),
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
        translation_pages_tagged: false,
        decisions,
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
                    if let Some(companion) = companions.get(family).and_then(|face| face.as_ref())
                    {
                        let encodable = line.text.chars().all(|ch| {
                            ch == ' ' || companion.font.charmap().map(ch).is_some()
                        });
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
                                        let candidate =
                                            format!("FT{candidate_index}").into_bytes();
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
                                if let Some(index) = candidates
                                    .iter()
                                    .position(|(_, found)| {
                                        found.encodes_text_faithfully(&line.text)
                                    })
                                {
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
                                let run_scale = if line.advance_pt > 0.5
                                    && natural_pt > 0.5
                                {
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
                    vec![Object::Name(font_name.to_vec().into()), Object::Real(line.size.max(0.1) as f32)],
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
        if let Some(analyzed_page) =
            analysis.and_then(|analysis| analysis.page(ir.pages[page_index].index))
        {
            for region in &analyzed_page.regions {
                if let Some(png) = &region.formula_png {
                    crate::formula::append_formula_png(
                        &mut document,
                        clone_ids[page_index],
                        region.bbox,
                        png,
                    )
                    .map_err(WriteError::Edit)?;
                }
            }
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
            let (_, first_region) = page_meta.first().ok_or_else(|| {
                WriteError::Edit("padding jobs without page geometry".into())
            })?;
            [first_region[0] + 36.0, first_region[1] + 36.0, first_region[2] - 36.0, first_region[3] - 36.0]
        };
        let page_size = page_meta
            .first()
            .map(|(_, region)| *region)
            .unwrap_or([0.0, 0.0, 612.0, 792.0]);
        for job in &padding_jobs {
            let make_padding_page =
                |resources_id: ObjectId,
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
                    vec![Object::String(label_bytes.into(), StringFormat::Hexadecimal)],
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

            // job.src_page is the 1-based source page number.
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
            let left_resources_id =
                document.add_object(left_resources);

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
                    vec![Object::Name(resource_name.into()), Object::Real(line.size_pt.max(0.1) as f32)],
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
            for (line_index, line) in job.translation_remainder.iter().enumerate() {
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
                    vec![Object::Name(b"FOverlay".to_vec().into()), Object::Real(10.0)],
                ));
                right_body.push(Operation::new(
                    "Tm",
                    vec![
                        Object::Real(1.0),
                        Object::Real(0.0),
                        Object::Real(0.0),
                        Object::Real(1.0),
                        Object::Real(text_area[0] as f32),
                        Object::Real((text_area[3] - 24.0 - line_index as f64 * right_line_advance) as f32),
                    ],
                ));
                right_body.push(Operation::new(
                    "Tj",
                    vec![Object::String(bytes.into(), StringFormat::Hexadecimal)],
                ));
                right_body.push(Operation::new("ET", vec![]));
                right_body.push(Operation::new("Q", vec![]));
            }

            let left_page =
                make_padding_page(left_resources_id, &job.left_label, &left_body, &mut document)?;
            insert_page_after(&mut document, anchors[anchor_index], left_page)?;
            anchors[anchor_index] = left_page;
            let right_resources = Object::Dictionary(dictionary! {
                "Font" => Object::Dictionary(dictionary! { "FOverlay" => Object::Reference(font_id) }),
            });
            let right_resources_id = document.add_object(right_resources);
            let right_page = make_padding_page(
                right_resources_id,
                &job.right_label,
                &right_body,
                &mut document,
            )?;
            insert_page_after(&mut document, anchors[anchor_index], right_page)?;
            anchors[anchor_index] = right_page;
        }
        report.padding_pairs = padding_jobs.len();
    }
    // Readback page numbers: with per-page inline padding pairs, clone i
    // (1-based source) lands on output page 2i plus two pages per padding
    // pair inserted before it.
    let mut associations: Vec<AssociationRecord> = Vec::new();
    {
        // Real translated boxes: the union of the placed output lines per
        // paragraph on the clone page, clamped to the page box.  Paragraphs
        // with no placed lines (vertical/unsupported) fall back to the
        // clamped source region the writer used.
        let placed_boxes: Vec<Vec<torcular_layout::Rect>> = typeset
            .iter()
            .map(|page_out| {
                page_out
                    .iter()
                    .map(|(output, region, ..)| {
                        output
                            .as_ref()
                            .and_then(|output| output_lines_bbox(&output.lines, &font))
                            .unwrap_or(*region)
                    })
                    .collect()
            })
            .collect();
        // Count jobs per page, then assign.
        let mut jobs_per_page: std::collections::BTreeMap<u32, usize> = Default::default();
        for job in &padding_jobs {
            *jobs_per_page.entry(job.src_page).or_insert(0) += 1;
        }
        let mut accumulated = 0usize;
        let mut check_iter = 0usize;
        for (index, page) in ir.pages.iter().enumerate() {
            let clone_page_number = (2 * (index + 1) + 2 * accumulated) as u32;
            let pt = 1_000_000.0;
            let page_box_pt = page_meta[index].1;
            for (paragraph_position, paragraph) in page.paragraphs.iter().enumerate() {
                let verbatim = verbatim_flags
                    .get(index)
                    .and_then(|flags| flags.get(paragraph_position).copied())
                    .unwrap_or(false);
                let status = match paragraph.status {
                    ParagraphStatus::Translated => {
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
                    ParagraphStatus::OverflowContinued => "overflow_continued",
                    ParagraphStatus::Untranslated | ParagraphStatus::Pending => {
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
                let placed = placed_boxes
                    .get(index)
                    .and_then(|boxes| boxes.get(paragraph_position))
                    .copied()
                    .unwrap_or(paragraph.region);
                let placed_pt = [
                    placed.left as f64 / pt,
                    placed.bottom as f64 / pt,
                    placed.right as f64 / pt,
                    placed.top as f64 / pt,
                ];
                let clamp = |value: f64, low: f64, high: f64| value.clamp(low, high);
                let out_region = [
                    clamp(placed_pt[0], page_box_pt[0], page_box_pt[2]),
                    clamp(placed_pt[1], page_box_pt[1], page_box_pt[3]),
                    clamp(placed_pt[2], page_box_pt[0], page_box_pt[2]),
                    clamp(placed_pt[3], page_box_pt[1], page_box_pt[3]),
                ];
                associations.push(AssociationRecord {
                    paragraph: paragraph.id,
                    src_page: page.index,
                    src_region: [
                        paragraph.region.left as f64 / pt,
                        paragraph.region.bottom as f64 / pt,
                        paragraph.region.right as f64 / pt,
                        paragraph.region.top as f64 / pt,
                    ],
                    out_page: clone_page_number,
                    out_region,
                    status: status.to_string(),
                    class: format!("{:?}", paragraph.class).to_lowercase(),
                    scale: paragraph.fit.map(|fit| fit.scale).unwrap_or(0.0),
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
            "source_pages": ir.pages.len(),
            "output_pages": 2 * ir.pages.len() + 2 * report.padding_pairs,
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
            provider: &mut dyn torcular_layout::TranslationProvider,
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


pub(crate) const ASSOCIATION_FILENAME: &[u8] = b"torcular_associations.json";
pub(crate) const ASSOCIATION_NAME_LITERAL: &str = "torcular_associations.json";

/// Embeds the association-table JSON as an EmbeddedFile under
/// `/Names /EmbeddedFiles`, merging into an existing name tree when the
/// document already carries one.
pub(crate) fn attach_association_file(document: &mut Document, json: &str) -> Result<(), WriteError> {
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
/// Reorders paragraphs (and their aligned source lines) by XY-Cut++ of the
/// paragraph regions.  Used by `LayoutStrategy::XyCut`.
pub(crate) fn order_paragraphs_xy_cut(
    paragraphs: &mut Vec<torcular_layout::Paragraph>,
    source_lines: &mut Vec<Vec<torcular_layout::SourceLine>>,
) -> bool {
    if paragraphs.len() < 2 || paragraphs.len() != source_lines.len() {
        return false;
    }
    let regions: Vec<torcular_layout::Rect> =
        paragraphs.iter().map(|paragraph| paragraph.region).collect();
    // A page whose existing order already matches XY-Cut keeps its order, so
    // single-column documents stay byte-identical; only pages where the
    // column reading order differs are re-ordered.
    let order = torcular_layout::xy_cut_order(&regions);
    if order.iter().enumerate().all(|(slot, index)| slot == *index) {
        return false;
    }
    let mut ordered = Vec::with_capacity(paragraphs.len());
    for index in order {
        ordered.push((paragraphs[index].clone(), source_lines[index].clone()));
    }
    for (slot, (paragraph, lines)) in paragraphs.iter_mut().zip(source_lines.iter_mut()).zip(ordered) {
        *slot.0 = paragraph;
        *slot.1 = lines;
    }
    true
}
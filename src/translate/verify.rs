//! Association reading, dual-to-mono conversion and dual verification.

use super::*;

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
        let Some(clone_id) = document.page_iter().nth(check.out_page.saturating_sub(1) as usize) else {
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

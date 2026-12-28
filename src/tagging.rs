//! Tagged-PDF structure element editing: alternative text (`/Alt`).

use torcular_syntax::lopdf::content::{Content, Operation};
use torcular_syntax::lopdf::{Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, Object, PdfFile};

use crate::WriteError;

/// One `/Alt` edit addressed by 1-based page and marked-content id (MCID).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AltTextEdit {
    /// 1-based page number.
    pub page: u32,
    /// Marked-content id on that page.
    pub mcid: u32,
    /// New alternative text; `None` removes `/Alt`.
    pub alt: Option<String>,
}

/// What [`apply_alt_text_edits`] changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AltTextReport {
    /// Structure elements updated (added, replaced, or removed).
    pub updated: usize,
}

fn deref<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    match object {
        Object::Reference(id) => document.get_object(*id).ok(),
        other => Some(other),
    }
}

fn integer(value: &Object) -> Option<i64> {
    match value {
        Object::Integer(number) => Some(*number),
        Object::Real(number) => Some((*number as f64) as i64),
        _ => None,
    }
}

fn as_array<'a>(document: &'a Document, value: &'a Object) -> Option<&'a [Object]> {
    deref(document, value)?.as_array().ok().map(Vec::as_slice)
}

fn as_dict<'a>(document: &'a Document, value: &'a Object) -> Option<&'a Dictionary> {
    deref(document, value)?.as_dict().ok()
}

/// Resolves the structure element referenced by the page's parent tree for
/// `mcid`.
fn element_for_mcid(document: &Document, page_id: ObjectId, mcid: u32) -> Result<ObjectId, String> {
    let page = document
        .get_dictionary(page_id)
        .map_err(|_| format!("page object {} is not a dictionary", page_id.0))?;
    let struct_parents = page
        .get(b"StructParents")
        .ok()
        .and_then(integer)
        .ok_or_else(|| "page has no /StructParents entry".to_string())?;
    let catalog = document
        .catalog()
        .map_err(|error| format!("document has no catalog: {error}"))?;
    let root = catalog
        .get(b"StructTreeRoot")
        .map_err(|_| "document has no /StructTreeRoot".to_string())?;
    let root =
        as_dict(document, root).ok_or_else(|| "/StructTreeRoot is not a dictionary".to_string())?;
    let parent_tree = root
        .get(b"ParentTree")
        .map_err(|_| "structure root has no /ParentTree".to_string())?;
    let parent_tree = as_dict(document, parent_tree)
        .ok_or_else(|| "/ParentTree is not a dictionary".to_string())?;
    let nums = parent_tree
        .get(b"Nums")
        .map_err(|_| "/ParentTree has no /Nums array".to_string())?;
    let nums =
        as_array(document, nums).ok_or_else(|| "/ParentTree /Nums is not an array".to_string())?;
    let mut entry = None;
    for pair in nums.chunks_exact(2) {
        if integer(&pair[0]) == Some(struct_parents) {
            entry = Some(&pair[1]);
            break;
        }
    }
    let entry = entry
        .ok_or_else(|| format!("parent tree has no entry for /StructParents {struct_parents}"))?;
    let tree =
        as_array(document, entry).ok_or_else(|| "parent tree entry is not an array".to_string())?;
    let slot = tree.get(mcid as usize).ok_or_else(|| {
        format!("MCID {mcid} is out of range for /StructParents {struct_parents}")
    })?;
    match slot {
        Object::Reference(id) => Ok(*id),
        _ => Err(format!(
            "MCID {mcid} does not reference a structure element"
        )),
    }
}

/// Applies `/Alt` edits in order.  Each edit must resolve to a structure
/// element; any failure aborts without saving.
pub fn apply_alt_text_edits(
    document: &mut Document,
    edits: &[AltTextEdit],
) -> Result<AltTextReport, String> {
    let pages = document.get_pages();
    let mut resolved = Vec::with_capacity(edits.len());
    for edit in edits {
        let page_id = pages
            .get(&edit.page)
            .copied()
            .ok_or_else(|| format!("page {} is out of range", edit.page))?;
        let element_id = element_for_mcid(document, page_id, edit.mcid)
            .map_err(|error| format!("page {} MCID {}: {error}", edit.page, edit.mcid))?;
        resolved.push((element_id, edit.alt.as_deref()));
    }
    let mut report = AltTextReport::default();
    for (element_id, alt) in resolved {
        let dict = document
            .get_dictionary_mut(element_id)
            .map_err(|_| format!("structure element {} is not a dictionary", element_id.0))?;
        match alt {
            Some(text) => {
                dict.set("Alt", crate::metadata::text_object(text));
            }
            None => {
                dict.remove(b"Alt");
            }
        }
        report.updated += 1;
    }
    Ok(report)
}

/// What [`apply_auto_tag`] added to an untagged document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoTagReport {
    /// Pages wrapped in a marked-content span and linked to a structure
    /// element.
    pub pages_tagged: usize,
    /// New structure elements created (Document, per-page elements, text
    /// blocks and annotation elements).
    pub elements_created: usize,
}

fn page_content_entries(document: &Document, page: &Dictionary) -> Vec<Object> {
    match page.get(b"Contents") {
        Ok(Object::Reference(id)) => match document.get_object(*id) {
            Ok(Object::Array(items)) => items.clone(),
            _ => vec![Object::Reference(*id)],
        },
        Ok(Object::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TableCell {
    table: u32,
    row: u32,
    column: u32,
    header: bool,
}

#[derive(Clone, Debug)]
struct TextBlockPlan {
    role: &'static [u8],
    mcid: u32,
    list_item: bool,
    table: Option<TableCell>,
}

fn append_pdf_string(bytes: &[u8], out: &mut String) {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        for pair in bytes[2..].chunks_exact(2) {
            let code = u16::from_be_bytes([pair[0], pair[1]]);
            if let Some(character) = char::from_u32(u32::from(code)) {
                out.push(character);
            }
        }
    } else {
        for byte in bytes {
            out.push(char::from(*byte));
        }
    }
}

fn text_block_content(operations: &[Operation]) -> String {
    let mut out = String::new();
    for operation in operations {
        let operand = match operation.operator.as_ref() {
            "TJ" => {
                if let Some(Object::Array(items)) = operation.operands.first() {
                    for item in items {
                        if let Object::String(bytes, _) = item {
                            append_pdf_string(bytes, &mut out);
                        }
                    }
                }
                None
            }
            "Tj" | "'" | "\"" => operation.operands.last(),
            _ => None,
        };
        if let Some(Object::String(bytes, _)) = operand {
            append_pdf_string(bytes, &mut out);
        }
    }
    out
}

fn is_list_item_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with(|character: char| {
        matches!(
            character,
            '\u{2022}'
                | '\u{2023}'
                | '\u{25E6}'
                | '\u{25AA}'
                | '\u{25CF}'
                | '\u{25CB}'
                | '\u{2013}'
                | '\u{2014}'
        )
    }) {
        return true;
    }
    if let Some(rest) = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('*'))
    {
        return rest.is_empty() || rest.starts_with(char::is_whitespace);
    }
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return false;
    }
    let rest = &trimmed[digits.len()..];
    if let Some(after) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')) {
        return after.is_empty() || after.starts_with(char::is_whitespace);
    }
    false
}

fn object_number(value: &Object) -> Option<f32> {
    match value {
        Object::Integer(number) => Some(*number as f32),
        Object::Real(number) => Some(*number),
        _ => None,
    }
}

/// Finds `BT ... ET` text blocks with at least one show operator, assigns a
/// heading/paragraph role from the font size relative to the document body
/// size, and rewrites the page content with one marked-content span per
/// block.  Returns `None` when the page has no text blocks.
/// Names of `/Resources /XObject` entries with `/Subtype /Image` on a page.
fn page_image_names(document: &Document, page_id: ObjectId) -> Vec<Vec<u8>> {
    let Some(page) = document.get_dictionary(page_id).ok() else {
        return Vec::new();
    };
    let Some(resources) = page.get(b"Resources").ok().and_then(|value| match value {
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        Object::Dictionary(dict) => Some(dict),
        _ => None,
    }) else {
        return Vec::new();
    };
    let Some(xobjects) = resources
        .get(b"XObject")
        .ok()
        .and_then(|value| match value {
            Object::Reference(id) => document.get_dictionary(*id).ok(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        })
    else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (name, value) in xobjects.iter() {
        let subtype = match value {
            Object::Reference(id) => document
                .get_dictionary(*id)
                .ok()
                .and_then(|dict| dict.get(b"Subtype").ok())
                .and_then(|value| value.as_name().ok()),
            Object::Dictionary(dict) => dict
                .get(b"Subtype")
                .ok()
                .and_then(|value| value.as_name().ok()),
            _ => None,
        };
        if subtype == Some(b"Image".as_slice()) {
            names.push(name.as_ref().to_vec());
        }
    }
    names
}

fn rewrite_text_blocks(
    document: &Document,
    page_id: ObjectId,
) -> Option<(Vec<u8>, Vec<TextBlockPlan>)> {
    let data = document.get_page_content(page_id);
    let content = Content::decode(&data).ok()?;
    let operations = &content.operations;
    let mut current_size = 12.0f32;
    let mut line_x = 0.0f32;
    let mut line_y = 0.0f32;
    let mut leading = 0.0f32;
    let mut in_bt = false;
    let mut block_start = 0usize;
    let mut block_has_show = false;
    let mut block_max_size = 0.0f32;
    let mut block_x = 0.0f32;
    let mut block_y = 0.0f32;
    let mut blocks: Vec<(usize, usize, f32, String, f32, f32)> = Vec::new();
    let image_names = page_image_names(document, page_id);
    let mut image_ops: Vec<usize> = Vec::new();
    let mut show_sizes: Vec<(i32, usize)> = Vec::new();
    for (index, operation) in operations.iter().enumerate() {
        match operation.operator.as_ref() {
            "BT" => {
                in_bt = true;
                block_start = index;
                block_has_show = false;
                block_max_size = 0.0;
                line_x = 0.0;
                line_y = 0.0;
                leading = 0.0;
            }
            "ET" if in_bt => {
                if block_has_show {
                    let text = text_block_content(&operations[block_start..=index]);
                    blocks.push((
                        block_start,
                        index + 1,
                        block_max_size,
                        text,
                        block_x,
                        block_y,
                    ));
                }
                in_bt = false;
            }
            "TL" => {
                if let Some(value) = operation.operands.first().and_then(object_number) {
                    leading = value;
                }
            }
            "Td" | "TD" => {
                if let (Some(tx), Some(ty)) = (
                    operation.operands.first().and_then(object_number),
                    operation.operands.get(1).and_then(object_number),
                ) {
                    line_x += tx;
                    line_y += ty;
                    if operation.operator.as_ref() == "TD" {
                        leading = -(ty);
                    }
                }
            }
            "Tm" => {
                if let (Some(e), Some(f)) = (
                    operation.operands.get(4).and_then(object_number),
                    operation.operands.get(5).and_then(object_number),
                ) {
                    line_x = e;
                    line_y = f;
                }
            }
            "T*" => line_y -= leading,
            "'" => line_y -= leading,
            "\"" => line_y -= leading,
            "Tf" => {
                if let Some(size) = operation.operands.get(1).and_then(object_number) {
                    if size.is_finite() && size > 0.0 {
                        current_size = size;
                    }
                }
            }
            "BI" => image_ops.push(index),
            "Do" => {
                if let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|value| value.as_name().ok())
                {
                    if image_names
                        .iter()
                        .any(|candidate| candidate.as_slice() == name)
                    {
                        image_ops.push(index);
                    }
                }
            }
            "Tj" | "TJ" | "'" | "\"" if in_bt => {
                if !block_has_show {
                    block_x = line_x;
                    block_y = line_y;
                }
                block_has_show = true;
                block_max_size = block_max_size.max(current_size);
                let key = (current_size * 10.0).round() as i32;
                if let Some(entry) = show_sizes.iter_mut().find(|(size, _)| *size == key) {
                    entry.1 += 1;
                } else {
                    show_sizes.push((key, 1));
                }
            }
            _ => {}
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let body_key = show_sizes
        .iter()
        .max_by_key(|(size, count)| (*count, std::cmp::Reverse(*size)))
        .map(|(size, _)| *size)
        .unwrap_or(120);
    let body_size = body_key as f32 / 10.0;
    let mut table_marks: Vec<Option<TableCell>> = vec![None; blocks.len()];
    let mut rows: Vec<(usize, usize, f32)> = Vec::new();
    let mut row_start = 0usize;
    while row_start < blocks.len() {
        let y = blocks[row_start].5;
        let mut row_end = row_start + 1;
        while row_end < blocks.len() && (blocks[row_end].5 - y).abs() <= 2.5 {
            row_end += 1;
        }
        rows.push((row_start, row_end, y));
        row_start = row_end;
    }
    let row_columns = |row: &(usize, usize, f32),
                       blocks: &[(usize, usize, f32, String, f32, f32)]|
     -> Vec<usize> {
        let mut indexes: Vec<usize> = (row.0..row.1).collect();
        indexes.sort_by(|a, b| blocks[*a].4.total_cmp(&blocks[*b].4));
        indexes
    };
    let rows_aligned = |left: &(usize, usize, f32),
                        right: &(usize, usize, f32),
                        blocks: &[(usize, usize, f32, String, f32, f32)]|
     -> bool {
        if left.1 - left.0 < 2 || right.1 - right.0 < 2 {
            return false;
        }
        let left_columns = row_columns(left, blocks);
        let right_columns = row_columns(right, blocks);
        let mut matches = 0usize;
        for left_index in &left_columns {
            let left_x = blocks[*left_index].4;
            if right_columns
                .iter()
                .any(|right_index| (blocks[*right_index].4 - left_x).abs() <= 8.0)
            {
                matches += 1;
            }
        }
        matches >= 2
    };
    let mut table_count = 0u32;
    let mut row_index = 0usize;
    while row_index < rows.len() {
        if rows[row_index].1 - rows[row_index].0 < 2 {
            row_index += 1;
            continue;
        }
        let mut run_end = row_index + 1;
        while run_end < rows.len()
            && rows[run_end].1 - rows[run_end].0 >= 2
            && rows_aligned(&rows[run_end - 1], &rows[run_end], &blocks)
        {
            run_end += 1;
        }
        if run_end - row_index >= 2 {
            let table = table_count;
            table_count += 1;
            for (run_row, row) in rows[row_index..run_end].iter().enumerate() {
                let columns = row_columns(row, &blocks);
                for (column, block_index) in columns.into_iter().enumerate() {
                    table_marks[block_index] = Some(TableCell {
                        table,
                        row: run_row as u32,
                        column: column as u32,
                        header: run_row == 0,
                    });
                }
            }
        }
        row_index = run_end.max(row_index + 1);
    }
    let mut segments: Vec<(usize, usize, &'static [u8], bool, Option<TableCell>)> =
        Vec::with_capacity(blocks.len() + image_ops.len());
    for (block_index, (start, end, size, text, _, _)) in blocks.into_iter().enumerate() {
        let table = table_marks[block_index];
        let list_item = table.is_none() && is_list_item_text(&text);
        let ratio = if body_size > 0.0 {
            size / body_size
        } else {
            1.0
        };
        let role: &'static [u8] = if let Some(cell) = table {
            if cell.header {
                b"TH"
            } else {
                b"TD"
            }
        } else if list_item {
            b"LBody"
        } else if ratio >= 1.8 {
            b"H1"
        } else if ratio >= 1.5 {
            b"H2"
        } else if ratio >= 1.25 {
            b"H3"
        } else {
            b"P"
        };
        segments.push((start, end, role, list_item, table));
    }
    for index in image_ops {
        if segments
            .iter()
            .any(|(start, end, _, _, _)| index >= *start && index < *end)
        {
            continue;
        }
        segments.push((index, index + 1, b"Figure", false, None));
    }
    segments.sort_by_key(|(start, _, _, _, _)| *start);
    let mut plans = Vec::with_capacity(segments.len());
    let mut rewritten = Vec::with_capacity(operations.len() + segments.len() * 2);
    let mut cursor = 0usize;
    for (start, end, role, list_item, table) in segments {
        if start < cursor {
            continue;
        }
        rewritten.extend_from_slice(&operations[cursor..start]);
        let mcid = plans.len() as u32;
        let mut properties = Dictionary::new();
        properties.set("MCID", Object::Integer(i64::from(mcid)));
        rewritten.push(Operation::new(
            "BDC",
            vec![
                Object::Name(role.to_vec().into()),
                Object::Dictionary(properties),
            ],
        ));
        rewritten.extend_from_slice(&operations[start..end]);
        rewritten.push(Operation::new("EMC", Vec::new()));
        plans.push(TextBlockPlan {
            role,
            mcid,
            list_item,
            table,
        });
        cursor = end;
    }
    rewritten.extend_from_slice(&operations[cursor..]);
    let encoded = Content {
        operations: rewritten,
    }
    .encode()
    .ok()?;
    Some((encoded, plans))
}

fn page_annotations(document: &Document, page: &Dictionary) -> Vec<(ObjectId, &'static [u8])> {
    let array = match page.get(b"Annots") {
        Ok(Object::Reference(id)) => document
            .get_object(*id)
            .ok()
            .and_then(|object| object.as_array().ok()),
        Ok(Object::Array(items)) => Some(items),
        _ => None,
    };
    let Some(array) = array else {
        return Vec::new();
    };
    let mut annotations = Vec::new();
    for item in array {
        let Object::Reference(id) = item else {
            continue;
        };
        let Ok(dict) = document.get_dictionary(*id) else {
            continue;
        };
        let Ok(subtype) = dict.get(b"Subtype").and_then(Object::as_name) else {
            continue;
        };
        let role: &'static [u8] = match subtype {
            b"Widget" => b"Form",
            b"Link" => b"Link",
            _ => b"Annot",
        };
        annotations.push((*id, role));
    }
    annotations
}

fn page_text_and_image(document: &Document, page_id: ObjectId) -> (bool, bool) {
    let data = document.get_page_content(page_id);
    let Ok(content) = Content::decode(&data) else {
        return (false, false);
    };
    let xobjects: Option<Dictionary> = document
        .get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"Resources").ok())
        .and_then(|value| match value {
            Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
            Object::Dictionary(dict) => Some(dict.clone()),
            _ => None,
        })
        .and_then(|resources| resources.get(b"XObject").ok().cloned())
        .and_then(|value| match value {
            Object::Reference(id) => document.get_dictionary(id).ok().cloned(),
            Object::Dictionary(dict) => Some(dict),
            _ => None,
        });
    let mut has_text = false;
    let mut has_image = false;
    for operation in &content.operations {
        match operation.operator.as_ref() {
            "Tj" | "TJ" | "'" | "\"" => has_text = true,
            "BI" => has_image = true,
            "Do" => {
                let Some(name) = operation
                    .operands
                    .first()
                    .and_then(|value| value.as_name().ok())
                else {
                    continue;
                };
                let Some(value) = xobjects.as_ref().and_then(|dict| dict.get(name).ok()) else {
                    continue;
                };
                let subtype = match value {
                    Object::Reference(id) => document
                        .get_dictionary(*id)
                        .ok()
                        .and_then(|dict| dict.get(b"Subtype").ok())
                        .and_then(|value| value.as_name().ok()),
                    Object::Dictionary(dict) => dict
                        .get(b"Subtype")
                        .ok()
                        .and_then(|value| value.as_name().ok()),
                    _ => None,
                };
                if subtype == Some(b"Image".as_slice()) {
                    has_image = true;
                }
            }
            _ => {}
        }
    }
    (has_text, has_image)
}

/// Adds a coarse deterministic structure tree to an untagged document: one
/// `/Document` element containing one `/P` per page, with the whole page
/// content wrapped in a `/Document <</MCID 0>> BDC ... EMC` marked-content
/// span (prefix/suffix streams keep every original content stream intact).
/// Documents that already have a `/StructTreeRoot` are left unchanged.
pub fn apply_auto_tag(document: &mut Document) -> Result<AutoTagReport, String> {
    let catalog = document
        .catalog()
        .map_err(|error| format!("document has no catalog: {error}"))?;
    if catalog.get(b"StructTreeRoot").is_ok() {
        return Ok(AutoTagReport::default());
    }
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err("document has no pages to tag".to_string());
    }
    let root_id = document.new_object_id();
    let document_elem_id = document.new_object_id();
    let mut p_elements = Vec::with_capacity(pages.len());
    let mut parent_nums: Vec<Object> = Vec::with_capacity(pages.len() * 2);
    let mut pages_tagged = 0usize;
    let mut annotation_elements = 0usize;
    let mut blocks_total = 0usize;
    let mut next_key = pages.keys().next_back().copied().unwrap_or(0) as i64;
    for (number, page_id) in pages {
        let key = (number - 1) as i64;
        let page = document
            .get_dictionary(page_id)
            .map_err(|_| format!("page {number} is not a dictionary"))?
            .clone();
        if page.get(b"StructParents").is_ok() {
            return Err(format!("page {number} already has /StructParents"));
        }
        let mut entries = page_content_entries(document, &page);
        let text_blocks = rewrite_text_blocks(document, page_id);
        let contents = if let Some((rewritten, _)) = &text_blocks {
            let stream_id = document.add_object(Stream::new(Dictionary::new(), rewritten.clone()));
            vec![Object::Reference(stream_id)]
        } else {
            let mut contents = Vec::with_capacity(entries.len() + 2);
            let prefix_id = document.add_object(Stream::new(
                Dictionary::new(),
                b"/Document <</MCID 0>> BDC\n".to_vec(),
            ));
            let suffix_id =
                document.add_object(Stream::new(Dictionary::new(), b"\nEMC\n".to_vec()));
            contents.push(Object::Reference(prefix_id));
            contents.append(&mut entries);
            contents.push(Object::Reference(suffix_id));
            contents
        };
        {
            let page_dict = document
                .get_dictionary_mut(page_id)
                .map_err(|_| format!("page {number} is not a dictionary"))?;
            page_dict.set("Contents", Object::Array(contents));
            page_dict.set("StructParents", Object::Integer(key));
        }
        let mcr = Dictionary::new();
        let mut mcr = mcr;
        mcr.set("Type", Object::Name(b"MCR".to_vec().into()));
        mcr.set("Pg", Object::Reference(page_id));
        mcr.set("MCID", Object::Integer(0));
        let (has_text, has_image) = page_text_and_image(document, page_id);
        let role: &[u8] = if !has_text && has_image {
            b"Figure"
        } else {
            b"P"
        };
        let p_id = document.new_object_id();
        let mut elem = Dictionary::new();
        elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
        elem.set("S", Object::Name(role.to_vec().into()));
        elem.set("P", Object::Reference(document_elem_id));
        elem.set("Pg", Object::Reference(page_id));
        elem.set("K", Object::Dictionary(mcr.clone()));
        document.objects.insert(p_id, Object::Dictionary(elem));
        let blocks = text_blocks.map(|(_, plans)| plans).unwrap_or_default();
        let mut created_blocks = 0usize;
        let mut parent_entries: Vec<Object> = Vec::with_capacity(blocks.len());
        let mut structure_kids: Vec<Object> = Vec::new();
        let mut index = 0usize;
        while index < blocks.len() {
            let block = &blocks[index];
            let mut block_mcr = Dictionary::new();
            block_mcr.set("Type", Object::Name(b"MCR".to_vec().into()));
            block_mcr.set("Pg", Object::Reference(page_id));
            block_mcr.set("MCID", Object::Integer(i64::from(block.mcid)));
            if let Some(cell) = block.table {
                let table_number = cell.table;
                let table_id = document.new_object_id();
                structure_kids.push(Object::Reference(table_id));
                let mut row_refs = Vec::new();
                while index < blocks.len() {
                    let Some(first_cell) = blocks[index].table else {
                        break;
                    };
                    if first_cell.table != table_number {
                        break;
                    }
                    let row_number = first_cell.row;
                    let row_id = document.new_object_id();
                    let mut cell_refs = Vec::new();
                    while index < blocks.len() {
                        let Some(current) = blocks[index].table else {
                            break;
                        };
                        if current.table != table_number || current.row != row_number {
                            break;
                        }
                        let cell = &blocks[index];
                        let mut cell_mcr = Dictionary::new();
                        cell_mcr.set("Type", Object::Name(b"MCR".to_vec().into()));
                        cell_mcr.set("Pg", Object::Reference(page_id));
                        cell_mcr.set("MCID", Object::Integer(i64::from(cell.mcid)));
                        let cell_id = document.new_object_id();
                        let mut cell_elem = Dictionary::new();
                        cell_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
                        cell_elem.set("S", Object::Name(cell.role.to_vec().into()));
                        cell_elem.set("P", Object::Reference(row_id));
                        cell_elem.set("Pg", Object::Reference(page_id));
                        cell_elem.set("K", Object::Dictionary(cell_mcr));
                        document
                            .objects
                            .insert(cell_id, Object::Dictionary(cell_elem));
                        cell_refs.push(Object::Reference(cell_id));
                        parent_entries.push(Object::Reference(cell_id));
                        created_blocks += 1;
                        index += 1;
                    }
                    let mut row_elem = Dictionary::new();
                    row_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
                    row_elem.set("S", Object::Name(b"TR".to_vec().into()));
                    row_elem.set("P", Object::Reference(table_id));
                    row_elem.set("Pg", Object::Reference(page_id));
                    row_elem.set("K", Object::Array(cell_refs));
                    document
                        .objects
                        .insert(row_id, Object::Dictionary(row_elem));
                    row_refs.push(Object::Reference(row_id));
                    created_blocks += 1;
                }
                let mut attributes = Dictionary::new();
                attributes.set("O", Object::Name(b"Table".to_vec().into()));
                attributes.set("Summary", crate::metadata::text_object("Auto-tagged table"));
                let mut table_elem = Dictionary::new();
                table_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
                table_elem.set("S", Object::Name(b"Table".to_vec().into()));
                table_elem.set("P", Object::Reference(p_id));
                table_elem.set("Pg", Object::Reference(page_id));
                table_elem.set("K", Object::Array(row_refs));
                table_elem.set("A", Object::Dictionary(attributes));
                document
                    .objects
                    .insert(table_id, Object::Dictionary(table_elem));
                created_blocks += 1;
                continue;
            }
            if block.list_item {
                let list_id = document.new_object_id();
                structure_kids.push(Object::Reference(list_id));
                let mut items = Vec::new();
                while index < blocks.len() && blocks[index].list_item {
                    let item = &blocks[index];
                    let mut item_mcr = Dictionary::new();
                    item_mcr.set("Type", Object::Name(b"MCR".to_vec().into()));
                    item_mcr.set("Pg", Object::Reference(page_id));
                    item_mcr.set("MCID", Object::Integer(i64::from(item.mcid)));
                    let item_list_id = list_id;
                    let li_id = document.new_object_id();
                    let lbody_id = document.new_object_id();
                    let mut lbody = Dictionary::new();
                    lbody.set("Type", Object::Name(b"StructElem".to_vec().into()));
                    lbody.set("S", Object::Name(b"LBody".to_vec().into()));
                    lbody.set("P", Object::Reference(li_id));
                    lbody.set("Pg", Object::Reference(page_id));
                    lbody.set("K", Object::Dictionary(item_mcr));
                    document.objects.insert(lbody_id, Object::Dictionary(lbody));
                    let mut li = Dictionary::new();
                    li.set("Type", Object::Name(b"StructElem".to_vec().into()));
                    li.set("S", Object::Name(b"LI".to_vec().into()));
                    li.set("P", Object::Reference(item_list_id));
                    li.set("Pg", Object::Reference(page_id));
                    li.set("K", Object::Array(vec![Object::Reference(lbody_id)]));
                    document.objects.insert(li_id, Object::Dictionary(li));
                    items.push(Object::Reference(li_id));
                    parent_entries.push(Object::Reference(lbody_id));
                    created_blocks += 2;
                    index += 1;
                }
                created_blocks += 1;
                let mut list = Dictionary::new();
                list.set("Type", Object::Name(b"StructElem".to_vec().into()));
                list.set("S", Object::Name(b"L".to_vec().into()));
                list.set("P", Object::Reference(p_id));
                list.set("Pg", Object::Reference(page_id));
                list.set("K", Object::Array(items));
                document.objects.insert(list_id, Object::Dictionary(list));
                continue;
            }
            let block_id = document.new_object_id();
            let mut block_elem = Dictionary::new();
            block_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
            block_elem.set("S", Object::Name(block.role.to_vec().into()));
            block_elem.set("P", Object::Reference(p_id));
            block_elem.set("Pg", Object::Reference(page_id));
            block_elem.set("K", Object::Dictionary(block_mcr));
            document
                .objects
                .insert(block_id, Object::Dictionary(block_elem));
            structure_kids.push(Object::Reference(block_id));
            parent_entries.push(Object::Reference(block_id));
            created_blocks += 1;
            index += 1;
        }
        blocks_total += created_blocks;
        let annotations = page_annotations(document, &page);
        if !annotations.is_empty() || !structure_kids.is_empty() {
            let mut kids = if structure_kids.is_empty() {
                vec![Object::Dictionary(mcr)]
            } else {
                structure_kids.clone()
            };
            for (annot_id, role) in annotations {
                let key = next_key;
                next_key += 1;
                let annot_elem_id = document.new_object_id();
                let mut objr = Dictionary::new();
                objr.set("Type", Object::Name(b"OBJR".to_vec().into()));
                objr.set("Obj", Object::Reference(annot_id));
                objr.set("Pg", Object::Reference(page_id));
                let mut annot_elem = Dictionary::new();
                annot_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
                annot_elem.set("S", Object::Name(role.to_vec().into()));
                annot_elem.set("P", Object::Reference(p_id));
                annot_elem.set("Pg", Object::Reference(page_id));
                annot_elem.set("K", Object::Dictionary(objr));
                document
                    .objects
                    .insert(annot_elem_id, Object::Dictionary(annot_elem));
                document
                    .get_dictionary_mut(annot_id)
                    .map_err(|_| format!("annotation object {} is not a dictionary", annot_id.0))?
                    .set("StructParent", Object::Integer(key));
                parent_nums.push(Object::Integer(key));
                parent_nums.push(Object::Reference(annot_elem_id));
                kids.push(Object::Reference(annot_elem_id));
                annotation_elements += 1;
            }
            document
                .get_dictionary_mut(p_id)
                .map_err(|_| "new page structure element is not a dictionary".to_string())?
                .set("K", Object::Array(kids));
        } else if !structure_kids.is_empty() {
            document
                .get_dictionary_mut(p_id)
                .map_err(|_| "new page structure element is not a dictionary".to_string())?
                .set("K", Object::Array(structure_kids));
        }
        p_elements.push(Object::Reference(p_id));
        parent_nums.push(Object::Integer(key));
        if blocks.is_empty() {
            parent_nums.push(Object::Array(vec![Object::Reference(p_id)]));
        } else {
            parent_nums.push(Object::Array(parent_entries));
        }
        pages_tagged += 1;
    }
    let mut document_elem = Dictionary::new();
    document_elem.set("Type", Object::Name(b"StructElem".to_vec().into()));
    document_elem.set("S", Object::Name(b"Document".to_vec().into()));
    document_elem.set("P", Object::Reference(root_id));
    document_elem.set("K", Object::Array(p_elements));
    document
        .objects
        .insert(document_elem_id, Object::Dictionary(document_elem));
    let mut parent_tree = Dictionary::new();
    parent_tree.set("Nums", Object::Array(parent_nums));
    let mut root = Dictionary::new();
    root.set("Type", Object::Name(b"StructTreeRoot".to_vec().into()));
    root.set("K", Object::Reference(document_elem_id));
    root.set("ParentTree", Object::Dictionary(parent_tree));
    if annotation_elements > 0 {
        root.set("ParentTreeNextKey", Object::Integer(next_key));
    }
    document.objects.insert(root_id, Object::Dictionary(root));
    let catalog = document
        .catalog_mut()
        .map_err(|error| format!("document has no catalog: {error}"))?;
    catalog.set("StructTreeRoot", Object::Reference(root_id));
    let mut mark_info = match catalog.get(b"MarkInfo").ok() {
        Some(Object::Dictionary(dict)) => dict.clone(),
        _ => Dictionary::new(),
    };
    mark_info.set("Marked", Object::Boolean(true));
    catalog.set("MarkInfo", Object::Dictionary(mark_info));
    let block_elements_created: usize = blocks_total;
    Ok(AutoTagReport {
        pages_tagged,
        elements_created: pages_tagged + 1 + annotation_elements + block_elements_created,
    })
}

/// Adds the coarse structure tree when missing and saves the result.
pub fn write_with_auto_tag(
    input: &PdfFile,
    incremental: bool,
) -> Result<(Vec<u8>, AutoTagReport), WriteError> {
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let base = incremental.then(|| document.clone());
    let report = apply_auto_tag(&mut document).map_err(WriteError::Edit)?;
    let bytes = crate::edit::EditTransaction::save_document(document, input, base)
        .map_err(WriteError::from)?;
    Ok((bytes, report))
}

/// Applies `/Alt` edits and saves the result (optionally as an incremental
/// update).
pub fn write_with_alt_texts(
    input: &PdfFile,
    edits: &[AltTextEdit],
    incremental: bool,
) -> Result<(Vec<u8>, AltTextReport), WriteError> {
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let base = incremental.then(|| document.clone());
    let report = apply_alt_text_edits(&mut document, edits).map_err(WriteError::Edit)?;
    let bytes = crate::edit::EditTransaction::save_document(document, input, base)
        .map_err(WriteError::from)?;
    Ok((bytes, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn fixture() -> Vec<u8> {
        let mut document = Document::with_version("1.7");
        let pages_id = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "StructParents" => 0,
        });
        document
            .get_object_mut(pages_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        document
            .get_object_mut(pages_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Count", Object::Integer(1));
        let elem_id = document.add_object(dictionary! {
            "Type" => "StructElem",
            "S" => "Figure",
            "P" => root_placeholder(),
            "Pg" => Object::Reference(page_id),
            "K" => 0,
        });
        let root_id = document.add_object(dictionary! {
            "Type" => "StructTreeRoot",
            "K" => Object::Reference(elem_id),
            "ParentTree" => dictionary! {
                "Nums" => vec![
                    0.into(),
                    vec![Object::Reference(elem_id)].into(),
                ],
            },
        });
        document
            .get_object_mut(elem_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("P", Object::Reference(root_id));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "StructTreeRoot" => Object::Reference(root_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    fn root_placeholder() -> Object {
        Object::Null
    }

    fn alt_of(bytes: &[u8]) -> Option<String> {
        let document = PdfFile::from_bytes(bytes.to_vec()).document().unwrap();
        let root_id = document
            .catalog()
            .unwrap()
            .get(b"StructTreeRoot")
            .unwrap()
            .as_reference()
            .unwrap();
        let root = document.get_dictionary(root_id).unwrap();
        let elem_id = root.get(b"K").unwrap().as_reference().unwrap();
        let elem = document.get_dictionary(elem_id).unwrap();
        match elem.get(b"Alt").ok() {
            Some(Object::String(bytes, _)) => {
                Some(String::from_utf8_lossy(bytes.as_slice()).into_owned())
            }
            _ => None,
        }
    }

    #[test]
    fn sets_and_removes_alt_text_by_page_and_mcid() {
        let input = PdfFile::from_bytes(fixture());
        let (output, report) = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: Some("A red circle".to_string()),
            }],
            false,
        )
        .unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(alt_of(&output).as_deref(), Some("A red circle"));
        let reloaded = PdfFile::from_bytes(output.clone());
        let (removed, report) = write_with_alt_texts(
            &reloaded,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: None,
            }],
            false,
        )
        .unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(alt_of(&removed), None);
    }

    #[test]
    fn incremental_alt_edit_preserves_the_original_prefix() {
        let original = fixture();
        let input = PdfFile::from_bytes(original.clone());
        let (output, _) = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 0,
                alt: Some("Figure alt".to_string()),
            }],
            true,
        )
        .unwrap();
        assert!(output.starts_with(&original));
        assert_eq!(alt_of(&output).as_deref(), Some("Figure alt"));
    }

    #[test]
    fn rejects_missing_page_and_unknown_mcid() {
        let input = PdfFile::from_bytes(fixture());
        let missing_page = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 2,
                mcid: 0,
                alt: Some("x".to_string()),
            }],
            false,
        )
        .unwrap_err();
        assert!(missing_page.to_string().contains("out of range"));
        let missing_mcid = write_with_alt_texts(
            &input,
            &[AltTextEdit {
                page: 1,
                mcid: 7,
                alt: Some("x".to_string()),
            }],
            false,
        )
        .unwrap_err();
        assert!(missing_mcid.to_string().contains("out of range"));
    }
    #[test]
    fn auto_tag_uses_figure_for_image_only_pages() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2,
                "Height" => 2,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            vec![0u8; 12],
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 10 0 0 10 10 10 cm /Im1 Do Q\n".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => Object::Reference(image_id) } },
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
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, _) = write_with_auto_tag(&input, false).unwrap();
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let root_id = parsed
            .catalog()
            .unwrap()
            .get(b"StructTreeRoot")
            .unwrap()
            .as_reference()
            .unwrap();
        let root = parsed.get_dictionary(root_id).unwrap();
        let doc_elem_id = root.get(b"K").unwrap().as_reference().unwrap();
        let doc_elem = parsed.get_dictionary(doc_elem_id).unwrap();
        let page_elem = doc_elem.get(b"K").unwrap().as_array().unwrap()[0]
            .as_reference()
            .unwrap();
        let page_elem = parsed.get_dictionary(page_elem).unwrap();
        assert_eq!(page_elem.get(b"S").unwrap().as_name().unwrap(), b"Figure");
    }

    #[test]
    fn auto_tag_wraps_each_page_and_is_idempotent() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(dictionary! {}, b"q Q\n".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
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
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes.clone());
        let (output, report) = write_with_auto_tag(&input, true).unwrap();
        assert_eq!(report.pages_tagged, 1);
        assert_eq!(report.elements_created, 2);
        assert!(output.starts_with(&bytes));
        let parsed = PdfFile::from_bytes(output.clone()).document().unwrap();
        assert!(parsed.catalog().unwrap().get(b"StructTreeRoot").is_ok());
        let page_id = *parsed.get_pages().get(&1).unwrap();
        let page = parsed.get_dictionary(page_id).unwrap();
        assert_eq!(page.get(b"StructParents").unwrap().as_i64().unwrap(), 0);
        let contents = page.get(b"Contents").unwrap().as_array().unwrap();
        assert_eq!(contents.len(), 3, "prefix + original + suffix");
        let content = parsed.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("/Document <</MCID 0>> BDC"), "{text}");
        assert!(text.trim_end().ends_with("EMC"), "{text}");
        let again = PdfFile::from_bytes(output.clone());
        let (output_again, report_again) = write_with_auto_tag(&again, false).unwrap();
        assert_eq!(report_again.pages_tagged, 0);
        assert_eq!(
            PdfFile::from_bytes(output_again.clone())
                .document()
                .unwrap()
                .get_pages()
                .len(),
            1
        );
    }
    #[test]
    fn auto_tag_references_page_annotations_from_the_structure_tree() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(dictionary! {}, b"q Q\n".to_vec()));
        let annot_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Link",
            "Rect" => vec![10.into(), 10.into(), 40.into(), 40.into()],
            "A" => dictionary! { "S" => "URI", "URI" => "https://example.invalid/" },
        });
        let widget_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Rect" => vec![50.into(), 50.into(), 80.into(), 80.into()],
        });
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Contents" => Object::Reference(content_id),
            "Annots" => vec![
                Object::Reference(annot_id),
                Object::Reference(widget_id),
            ],
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, report) = write_with_auto_tag(&input, false).unwrap();
        assert_eq!(report.pages_tagged, 1);
        assert_eq!(report.elements_created, 4);
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let link = parsed.get_dictionary(annot_id).unwrap();
        assert_eq!(link.get(b"StructParent").unwrap().as_i64().unwrap(), 1);
        let widget = parsed.get_dictionary(widget_id).unwrap();
        assert_eq!(widget.get(b"StructParent").unwrap().as_i64().unwrap(), 2);
        let tree =
            torcular_content::structure::document_structure(&parsed).expect("structure tree");
        let mut roles = Vec::new();
        fn collect(kids: &[torcular_content::structure::StructureKid], roles: &mut Vec<String>) {
            for kid in kids {
                match kid {
                    torcular_content::structure::StructureKid::Element(element) => {
                        roles.push(element.structure_type.clone());
                        collect(&element.kids, roles);
                    }
                    torcular_content::structure::StructureKid::ObjectReference { .. } => {
                        roles.push("OBJR".to_string());
                    }
                    torcular_content::structure::StructureKid::MarkedContent { .. } => {}
                }
            }
        }
        collect(&tree.kids, &mut roles);
        assert!(roles.contains(&"Link".to_string()), "{roles:?}");
        assert!(roles.contains(&"Form".to_string()), "{roles:?}");
        assert!(roles.iter().filter(|role| role.as_str() == "OBJR").count() >= 2);
        let report = torcular_content::a11y::accessibility_report(&parsed).expect("a11y report");
        assert!(
            !report
                .issues
                .iter()
                .any(|issue| issue.code == "a11y.annotation-untagged"
                    || issue.code == "a11y.tagged-form-fields"),
            "{:?}",
            report.issues
        );
    }
    #[test]
    fn auto_tag_marks_headings_and_paragraphs_as_semantic_elements() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 700 Td (Title) Tj ET\nBT /F1 10 Tf 72 650 Td (Body) Tj ET\n".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" } } },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, report) = write_with_auto_tag(&input, false).unwrap();
        assert_eq!(report.pages_tagged, 1);
        assert_eq!(report.elements_created, 4);
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let tree = torcular_content::structure::document_structure(&parsed).expect("tree");
        let page_entries = tree.parent_tree.get(&0).expect("page parent entry");
        assert_eq!(page_entries.len(), 2);
        let mut roles = Vec::new();
        for entry in page_entries {
            let Some(torcular_content::structure::StructureRef::Element(id)) = entry else {
                panic!("expected structure element");
            };
            roles.push(
                parsed
                    .get_dictionary(*id)
                    .unwrap()
                    .get(b"S")
                    .unwrap()
                    .as_name()
                    .unwrap()
                    .to_vec(),
            );
        }
        assert_eq!(roles, vec![b"H1".to_vec(), b"P".to_vec()]);
        let content = parsed.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("H1"), "{text}");
        assert!(text.contains("MCID 0"), "{text}");
        assert!(text.contains("MCID 1"), "{text}");
        assert!(text.contains("EMC"), "{text}");
        let report = torcular_content::a11y::accessibility_report(&parsed).expect("a11y");
        assert!(
            !report
                .issues
                .iter()
                .any(|issue| issue.code == "a11y.tagged-content"),
            "{:?}",
            report.issues
        );
    }
    #[test]
    fn auto_tag_groups_list_items_under_list_and_lbody() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 700 Td (Title) Tj ET\nBT /F1 10 Tf 72 660 Td (1. First) Tj ET\nBT /F1 10 Tf 72 640 Td (- Second) Tj ET\n".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" } } },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, report) = write_with_auto_tag(&input, false).unwrap();
        assert_eq!(report.elements_created, 8);
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let tree = torcular_content::structure::document_structure(&parsed).expect("tree");
        let page_entries = tree.parent_tree.get(&0).expect("page parent entry");
        let mut roles = Vec::new();
        for entry in page_entries {
            let Some(torcular_content::structure::StructureRef::Element(id)) = entry else {
                panic!("expected element");
            };
            roles.push(
                parsed
                    .get_dictionary(*id)
                    .unwrap()
                    .get(b"S")
                    .unwrap()
                    .as_name()
                    .unwrap()
                    .to_vec(),
            );
        }
        assert_eq!(
            roles,
            vec![b"H1".to_vec(), b"LBody".to_vec(), b"LBody".to_vec()]
        );
        let torcular_content::structure::StructureKid::Element(document_elem) = &tree.kids[0]
        else {
            panic!("document element");
        };
        let torcular_content::structure::StructureKid::Element(page_elem) = &document_elem.kids[0]
        else {
            panic!("page element");
        };
        let list = page_elem
            .kids
            .iter()
            .find_map(|kid| match kid {
                torcular_content::structure::StructureKid::Element(element)
                    if element.structure_type == "L" =>
                {
                    Some(element)
                }
                _ => None,
            })
            .expect("list element");
        assert_eq!(list.kids.len(), 2);
        for item in &list.kids {
            let torcular_content::structure::StructureKid::Element(li) = item else {
                panic!("list item");
            };
            assert_eq!(li.structure_type, "LI");
            let torcular_content::structure::StructureKid::Element(body) = &li.kids[0] else {
                panic!("lbody");
            };
            assert_eq!(body.structure_type, "LBody");
        }
        let report = torcular_content::a11y::accessibility_report(&parsed).expect("a11y");
        assert!(
            !report.issues.iter().any(|issue| {
                matches!(
                    issue.code.as_str(),
                    "a11y.list-no-items" | "a11y.list-item-body" | "a11y.tagged-content"
                )
            }),
            "{:?}",
            report.issues
        );
    }
    #[test]
    fn auto_tag_marks_image_xobjects_as_figures_on_text_pages() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1,
                "Height" => 1,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            vec![0u8],
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 10 Tf 72 700 Td (Caption) Tj ET\nq 10 0 0 10 10 10 cm /Im1 Do Q\n".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" } },
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) },
            },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, report) = write_with_auto_tag(&input, false).unwrap();
        assert_eq!(report.elements_created, 4);
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let tree = torcular_content::structure::document_structure(&parsed).expect("tree");
        let page_entries = tree.parent_tree.get(&0).expect("page parent entry");
        assert_eq!(page_entries.len(), 2);
        let roles: Vec<Vec<u8>> = page_entries
            .iter()
            .map(|entry| {
                let torcular_content::structure::StructureRef::Element(id) =
                    entry.as_ref().unwrap()
                else {
                    panic!("element");
                };
                parsed
                    .get_dictionary(*id)
                    .unwrap()
                    .get(b"S")
                    .unwrap()
                    .as_name()
                    .unwrap()
                    .to_vec()
            })
            .collect();
        assert_eq!(roles, vec![b"P".to_vec(), b"Figure".to_vec()]);
        let content = parsed.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("Figure"), "{text}");
        assert!(text.contains("/P"), "{text}");
    }
    #[test]
    fn auto_tag_marks_aligned_cells_as_table_structure() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 10 Tf 1 0 0 1 72 700 Tm (Name) Tj ET\nBT /F1 10 Tf 1 0 0 1 220 700 Tm (Value) Tj ET\nBT /F1 10 Tf 1 0 0 1 72 680 Tm (One) Tj ET\nBT /F1 10 Tf 1 0 0 1 220 680 Tm (Two) Tj ET\n".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" } } },
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let (output, report) = write_with_auto_tag(&input, false).unwrap();
        assert_eq!(report.elements_created, 9);
        let parsed = PdfFile::from_bytes(output).document().unwrap();
        let tree = torcular_content::structure::document_structure(&parsed).expect("tree");
        let page_entries = tree.parent_tree.get(&0).expect("page parent entry");
        let roles: Vec<Vec<u8>> = page_entries
            .iter()
            .map(|entry| {
                let torcular_content::structure::StructureRef::Element(id) =
                    entry.as_ref().unwrap()
                else {
                    panic!("element");
                };
                parsed
                    .get_dictionary(*id)
                    .unwrap()
                    .get(b"S")
                    .unwrap()
                    .as_name()
                    .unwrap()
                    .to_vec()
            })
            .collect();
        assert_eq!(
            roles,
            vec![
                b"TH".to_vec(),
                b"TH".to_vec(),
                b"TD".to_vec(),
                b"TD".to_vec()
            ]
        );
        let report = torcular_content::a11y::accessibility_report(&parsed).expect("a11y");
        for code in [
            "a11y.table-no-headers",
            "a11y.table-summary",
            "a11y.table-no-rows",
            "a11y.table-irregular",
            "a11y.table-row-no-cells",
            "a11y.table-row-placement",
            "a11y.table-cell-placement",
            "a11y.tagged-content",
        ] {
            assert!(
                !report.issues.iter().any(|issue| issue.code == code),
                "unexpected {code}: {:?}",
                report.issues
            );
        }
    }
}

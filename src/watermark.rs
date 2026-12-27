//! Text watermarks requested by Acrobat `doc.addWatermarkFromText`.
//!
//! The watermark is drawn as a normal page content stream using the standard
//! Helvetica face (WinAnsi).  Each page gets a private copy of its inherited
//! resources before the watermark font/ExtGState entries are inserted, so
//! shared resource dictionaries are never mutated.

use std::sync::atomic::{AtomicU64, Ordering};

use torcular_js::{ImageWatermarkEdit, TextWatermarkEdit};
use torcular_syntax::lopdf::{dictionary, Dictionary};
use torcular_syntax::{Document, Object, ObjectId, PdfFile, Stream};

use crate::WriteError;

const WATERMARK_FONT: &[u8] = b"TorcularWatermark";
const WATERMARK_ALPHA: &[u8] = b"TorcularWatermarkAlpha";
static WATERMARK_OCG_COUNTER: AtomicU64 = AtomicU64::new(1);

fn create_watermark_ocg(
    document: &mut Document,
    on_screen: bool,
    on_print: bool,
) -> Result<(ObjectId, String), String> {
    let serial = WATERMARK_OCG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let resource_name = format!("TorcularWatermarkOCG{serial}");
    let state = |on: bool| {
        Object::Name(if on { b"ON".to_vec() } else { b"OFF".to_vec() }.into())
    };
    let ocg_id = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::string_literal(format!("Watermark {serial}")),
        "Usage" => dictionary! {
            "View" => dictionary! { "ViewState" => state(on_screen) },
            "Print" => dictionary! { "PrintState" => state(on_print) },
        },
    });
    register_ocg_in_catalog(document, ocg_id, on_screen)?;
    Ok((ocg_id, resource_name))
}

fn array_objects(document: &Document, dict: &Dictionary, key: &[u8]) -> Vec<Object> {
    match dict.get(key).ok() {
        Some(Object::Array(items)) => items.clone(),
        Some(Object::Reference(id)) => document
            .get_object(*id)
            .ok()
            .and_then(|object| object.as_array().ok().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn dictionary_from(
    document: &Document,
    dict: &Dictionary,
    key: &[u8],
) -> (Option<ObjectId>, Dictionary) {
    match dict.get(key).ok() {
        Some(Object::Reference(id)) => (
            Some(*id),
            document
                .get_dictionary(*id)
                .map(Clone::clone)
                .unwrap_or_default(),
        ),
        Some(Object::Dictionary(value)) => (None, value.clone()),
        _ => (None, Dictionary::new()),
    }
}

fn register_ocg_in_catalog(
    document: &mut Document,
    ocg_id: ObjectId,
    on_screen: bool,
) -> Result<(), String> {
    let catalog_id = document
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|error| format!("watermark catalog: {error}"))?;
    let catalog = document
        .get_dictionary(catalog_id)
        .map_err(|error| format!("watermark catalog: {error}"))?
        .clone();
    let (properties_id, mut properties) = dictionary_from(document, &catalog, b"OCProperties");
    let mut ocgs = array_objects(document, &properties, b"OCGs");
    if !ocgs.iter().any(|item| item.as_reference().ok() == Some(ocg_id)) {
        ocgs.push(Object::Reference(ocg_id));
    }
    properties.set("OCGs", Object::Array(ocgs));
    let (config_id, mut config) = dictionary_from(document, &properties, b"D");
    let mut order = array_objects(document, &config, b"Order");
    if !order.iter().any(|item| item.as_reference().ok() == Some(ocg_id)) {
        order.push(Object::Reference(ocg_id));
    }
    config.set("Order", Object::Array(order));
    for (key, enabled) in [(b"ON".as_slice(), on_screen), (b"OFF".as_slice(), !on_screen)] {
        let mut items = array_objects(document, &config, key);
        items.retain(|item| item.as_reference().ok() != Some(ocg_id));
        if enabled {
            items.push(Object::Reference(ocg_id));
        }
        if items.is_empty() {
            config.remove(key);
        } else {
            config.set(key.to_vec(), Object::Array(items));
        }
    }
    if let Some(id) = config_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("watermark OCProperties D: {error}"))? = config;
    } else {
        properties.set("D", Object::Dictionary(config));
    }
    if let Some(id) = properties_id {
        *document
            .get_dictionary_mut(id)
            .map_err(|error| format!("watermark OCProperties: {error}"))? = properties;
    } else {
        let mut updated = catalog;
        updated.set("OCProperties", Object::Dictionary(properties));
        *document
            .get_dictionary_mut(catalog_id)
            .map_err(|error| format!("watermark catalog: {error}"))? = updated;
    }
    Ok(())
}

/// Applies all text watermarks in order, on their selected page ranges.
pub fn apply_text_watermarks(
    document: &mut Document,
    edits: &[TextWatermarkEdit],
) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err("document has no pages for watermark".to_string());
    }
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    for edit in edits {
        if edit.text.trim().is_empty() {
            return Err("watermark text is empty".to_string());
        }
        let count = pages.len() as u32;
        let (start, end) = match (edit.start, edit.end) {
            (None, None) => (0, count - 1),
            (Some(start), None) => (start, start),
            (None, Some(end)) => (0, end),
            (Some(start), Some(end)) => (start, end),
        };
        if start > end || start >= count || end >= count {
            return Err(format!(
                "watermark page range {start}..={end} is outside 0..{}",
                count - 1
            ));
        }
        let _ = encode_watermark_lines(&edit.text, edit.font_size)?;
        let (ocg_id, ocg_name) = create_watermark_ocg(document, edit.on_screen, edit.on_print)?;
        let gs_id = if edit.opacity < 0.999 {
            Some(document.add_object(dictionary! {
                "Type" => "ExtGState",
                "ca" => Object::Real(edit.opacity.clamp(0.0, 1.0)),
                "CA" => Object::Real(edit.opacity.clamp(0.0, 1.0)),
            }))
        } else {
            None
        };
        for index in start..=end {
            let Some(page_id) = pages.get(&(index as u32 + 1)).copied() else {
                continue;
            };
            apply_page_watermark(
                document,
                page_id,
                edit,
                font_id,
                gs_id,
                ocg_id,
                &ocg_name,
            )?;
        }
    }
    Ok(())
}

fn apply_page_watermark(
    document: &mut Document,
    page_id: ObjectId,
    edit: &TextWatermarkEdit,
    font_id: ObjectId,
    gs_id: Option<ObjectId>,
    ocg_id: ObjectId,
    ocg_name: &str,
) -> Result<(), String> {
    let page_box = page_media_box(document, page_id)?;
    let lines = encode_watermark_lines(&edit.text, edit.font_size)?;
    if lines.is_empty() {
        return Err("watermark text has no lines".to_string());
    }
    let line_height = edit.font_size * 1.2;
    let block_height = lines.len() as f64 * line_height;
    let block_width = lines
        .iter()
        .map(|(width, _)| *width)
        .fold(0.0_f64, f64::max);
    if !block_width.is_finite() || block_width <= 0.0 || block_height <= 0.0 {
        return Err("watermark text has no measurable size".to_string());
    }
    let page_width = page_box[2] - page_box[0];
    let page_height = page_box[3] - page_box[1];
    if page_width <= 0.0 || page_height <= 0.0 {
        return Err("page box has no area for watermark".to_string());
    }
    let scale = if edit.scale < 0.0 {
        (page_width * 0.9 / block_width)
            .min(page_height * 0.9 / block_height)
            .max(0.01)
    } else if edit.scale > 0.0 {
        edit.scale
    } else {
        1.0
    };
    let width = block_width * scale;
    let height = block_height * scale;
    let horiz_offset = if edit.percentage {
        edit.horiz_offset / 100.0 * page_width
    } else {
        edit.horiz_offset
    };
    let vert_offset = if edit.percentage {
        edit.vert_offset / 100.0 * page_height
    } else {
        edit.vert_offset
    };
    let center_x = match edit.horiz_align.as_str() {
        "left" => page_box[0] + width / 2.0 + horiz_offset,
        "right" => page_box[2] - width / 2.0 + horiz_offset,
        _ => (page_box[0] + page_box[2]) / 2.0 + horiz_offset,
    };
    let center_y = match edit.vert_align.as_str() {
        "top" => page_box[3] - height / 2.0 + vert_offset,
        "bottom" => page_box[1] + height / 2.0 + vert_offset,
        _ => (page_box[1] + page_box[3]) / 2.0 + vert_offset,
    };
    let radians = edit.rotation.to_radians();
    let (sin, cos) = radians.sin_cos();
    let mut content = String::new();
    content.push_str(&format!("/OC /{ocg_name} BDC\n"));
    content.push_str("q\n");
    if gs_id.is_some() {
        content.push_str("/TorcularWatermarkAlpha gs\n");
    }
    content.push_str(&format!(
        "{:.6} {:.6} {:.6} rg\n",
        edit.color[0], edit.color[1], edit.color[2]
    ));
    content.push_str(&format!(
        "{cos:.6} {sin:.6} {:.6} {cos:.6} {center_x:.6} {center_y:.6} cm\n",
        -sin
    ));
    content.push_str("BT\n");
    content.push_str(&format!("/TorcularWatermark {:.6} Tf\n", edit.font_size * scale));
    for (index, (line_width, bytes)) in lines.iter().enumerate() {
        let local_x = match edit.text_align.as_str() {
            "center" => -(line_width * scale) / 2.0,
            "right" => -line_width * scale,
            _ => -width / 2.0,
        };
        let baseline = height / 2.0
            - index as f64 * line_height * scale
            - edit.font_size * scale * 0.8;
        content.push_str(&format!(
            "1 0 0 1 {local_x:.6} {baseline:.6} Tm\n({}) Tj\n",
            escape_pdf_literal(bytes)
        ));
    }
    content.push_str("ET\nQ\n");
    content.push_str("EMC\n");

    attach_page_resources(document, page_id, font_id, gs_id, ocg_id, ocg_name)?;
    add_page_content(document, page_id, content.as_bytes(), edit.on_top)
}

fn attach_page_resources(
    document: &mut Document,
    page_id: ObjectId,
    font_id: ObjectId,
    gs_id: Option<ObjectId>,
    ocg_id: ObjectId,
    ocg_name: &str,
) -> Result<(), String> {
    let mut resources = inherited_resources(document, page_id)?;
    for category in [
        b"Font".as_slice(),
        b"XObject".as_slice(),
        b"ExtGState".as_slice(),
        b"Properties".as_slice(),
    ] {
        if let Ok(Object::Reference(id)) = resources.get(category) {
            let copied = document
                .get_dictionary(*id)
                .map_err(|error| format!("watermark resource {category:?}: {error}"))?
                .clone();
            resources.set(category.to_vec(), Object::Dictionary(copied));
        }
    }
    {
        let fonts = ensure_category(&mut resources, b"Font");
        fonts.set(WATERMARK_FONT.to_vec(), Object::Reference(font_id));
    }
    if let Some(gs_id) = gs_id {
        let ext = ensure_category(&mut resources, b"ExtGState");
        ext.set(WATERMARK_ALPHA.to_vec(), Object::Reference(gs_id));
    }
    {
        let properties = ensure_category(&mut resources, b"Properties");
        properties.set(ocg_name.as_bytes().to_vec(), Object::Reference(ocg_id));
    }
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("watermark page: {error}"))?;
    page.set("Resources", Object::Dictionary(resources));
    Ok(())
}

fn inherited_resources(document: &Document, page_id: ObjectId) -> Result<Dictionary, String> {
    let mut current = Some(page_id);
    for _ in 0..64 {
        let Some(id) = current else {
            break;
        };
        let dict = document
            .get_dictionary(id)
            .map_err(|error| format!("watermark resources: {error}"))?;
        if let Ok(Object::Dictionary(resources)) = dict.get_deref(b"Resources", document) {
            return Ok(resources.clone());
        }
        current = dict.get(b"Parent").ok().and_then(|value| value.as_reference().ok());
    }
    Ok(Dictionary::new())
}

fn ensure_category<'a>(resources: &'a mut Dictionary, category: &[u8]) -> &'a mut Dictionary {
    if !matches!(resources.get(category), Ok(Object::Dictionary(_))) {
        resources.set(category.to_vec(), Object::Dictionary(Dictionary::new()));
    }
    resources
        .get_mut(category)
        .and_then(Object::as_dict_mut)
        .expect("category was just installed as a dictionary")
}

fn page_media_box(document: &Document, page_id: ObjectId) -> Result<[f64; 4], String> {
    let mut current = Some(page_id);
    for _ in 0..64 {
        let Some(id) = current else {
            break;
        };
        let dict = document
            .get_dictionary(id)
            .map_err(|error| format!("watermark page box: {error}"))?;
        if let Ok(Object::Array(values)) = dict.get_deref(b"MediaBox", document) {
            if values.len() >= 4 {
                let number = |index: usize| -> Option<f64> {
                    let value = values.get(index)?;
                    value
                        .as_float()
                        .ok()
                        .map(f64::from)
                        .or_else(|| value.as_i64().ok().map(|n| n as f64))
                };
                if let (Some(a), Some(b), Some(c), Some(d)) =
                    (number(0), number(1), number(2), number(3))
                {
                    return Ok([a.min(c), b.min(d), a.max(c), b.max(d)]);
                }
            }
        }
        current = dict.get(b"Parent").ok().and_then(|value| value.as_reference().ok());
    }
    Ok([0.0, 0.0, 612.0, 792.0])
}

fn encode_watermark_lines(
    text: &str,
    font_size: f64,
) -> Result<Vec<(f64, Vec<u8>)>, String> {
    let mut lines = Vec::new();
    for line in text.split(['\r', '\n']) {
        let mut encoded = Vec::with_capacity(line.len());
        for ch in line.chars() {
            let code = crate::win_ansi_code(ch).ok_or_else(|| {
                format!("watermark text contains {ch:?}, which standard Helvetica cannot show")
            })?;
            encoded.push(code);
        }
        let width = crate::measure_standard_text_width(line, font_size);
        lines.push((width, encoded));
    }
    while lines.last().is_some_and(|(_, bytes)| bytes.is_empty()) && lines.len() > 1 {
        lines.pop();
    }
    Ok(lines)
}

fn escape_pdf_literal(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out
}

fn add_page_content(
    document: &mut Document,
    page_id: ObjectId,
    content: &[u8],
    on_top: bool,
) -> Result<(), String> {
    let stream_id = document.add_object(Stream::new(dictionary! {}, content.to_vec()));
    let existing = document
        .get_dictionary(page_id)
        .map_err(|error| format!("watermark content: {error}"))?
        .get(b"Contents")
        .ok()
        .cloned();
    let contents = match existing {
        Some(Object::Reference(id)) if on_top => {
            Object::Array(vec![Object::Reference(id), Object::Reference(stream_id)])
        }
        Some(Object::Reference(id)) => {
            Object::Array(vec![Object::Reference(stream_id), Object::Reference(id)])
        }
        Some(Object::Array(mut array)) if on_top => {
            array.push(Object::Reference(stream_id));
            Object::Array(array)
        }
        Some(Object::Array(mut array)) => {
            array.insert(0, Object::Reference(stream_id));
            Object::Array(array)
        }
        Some(Object::Stream(stream)) => {
            let existing_id = document.add_object(Object::Stream(stream));
            if on_top {
                Object::Array(vec![Object::Reference(existing_id), Object::Reference(stream_id)])
            } else {
                Object::Array(vec![Object::Reference(stream_id), Object::Reference(existing_id)])
            }
        }
        _ => Object::Reference(stream_id),
    };
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("watermark content: {error}"))?;
    page.set("Contents", contents);
    Ok(())
}

/// Applies text watermarks and saves the result (incremental when possible).
pub fn write_with_watermarks(
    input: &PdfFile,
    edits: &[TextWatermarkEdit],
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    crate::annotation::write_with_edit(input, incremental, |document| {
        apply_text_watermarks(document, edits)
    })
}

static IMAGE_WATERMARK_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Applies one host-resolved PNG/JPEG image watermark on its page range.
///
/// `bytes` must already be resolved from the host file table; the writer
/// never opens paths itself.
pub fn apply_image_watermark(
    document: &mut Document,
    edit: &ImageWatermarkEdit,
    bytes: &[u8],
) -> Result<(), String> {
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err("document has no pages for image watermark".to_string());
    }
    let (image_id, pixel_width, pixel_height) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        crate::form_mutate::embed_png_bytes(document, bytes)?
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        crate::form_mutate::embed_jpeg_image(document, bytes)?
    } else {
        return Err("watermark file must be a PNG or JPEG image".to_string());
    };
    if pixel_width == 0 || pixel_height == 0 {
        return Err("watermark image has zero dimensions".to_string());
    }
    let count = pages.len() as u32;
    let (start, end) = match (edit.start, edit.end) {
        (None, None) => (0, count - 1),
        (Some(start), None) => (start, start),
        (None, Some(end)) => (0, end),
        (Some(start), Some(end)) => (start, end),
    };
    if start > end || start >= count || end >= count {
        return Err(format!(
            "watermark page range {start}..={end} is outside 0..{}",
            count - 1
        ));
    }
    let gs_id = if edit.opacity < 0.999 {
        Some(document.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => Object::Real(edit.opacity.clamp(0.0, 1.0)),
            "CA" => Object::Real(edit.opacity.clamp(0.0, 1.0)),
        }))
    } else {
        None
    };
    let serial = IMAGE_WATERMARK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let resource_name = format!("TorcularWatermarkImage{serial}");
    let (ocg_id, ocg_name) = create_watermark_ocg(document, edit.on_screen, edit.on_print)?;
    for index in start..=end {
        let Some(page_id) = pages.get(&(index as u32 + 1)).copied() else {
            continue;
        };
        let page_box = page_media_box(document, page_id)?;
        let page_width = page_box[2] - page_box[0];
        let page_height = page_box[3] - page_box[1];
        if page_width <= 0.0 || page_height <= 0.0 {
            return Err("page box has no area for image watermark".to_string());
        }
        let base_width = f64::from(pixel_width);
        let base_height = f64::from(pixel_height);
        let scale = if edit.scale < 0.0 {
            (page_width * 0.9 / base_width)
                .min(page_height * 0.9 / base_height)
                .max(0.01)
        } else if edit.scale > 0.0 {
            edit.scale
        } else {
            1.0
        };
        let width = base_width * scale;
        let height = base_height * scale;
        let horiz_offset = if edit.percentage {
            edit.horiz_offset / 100.0 * page_width
        } else {
            edit.horiz_offset
        };
        let vert_offset = if edit.percentage {
            edit.vert_offset / 100.0 * page_height
        } else {
            edit.vert_offset
        };
        let center_x = match edit.horiz_align.as_str() {
            "left" => page_box[0] + width / 2.0 + horiz_offset,
            "right" => page_box[2] - width / 2.0 + horiz_offset,
            _ => (page_box[0] + page_box[2]) / 2.0 + horiz_offset,
        };
        let center_y = match edit.vert_align.as_str() {
            "top" => page_box[3] - height / 2.0 + vert_offset,
            "bottom" => page_box[1] + height / 2.0 + vert_offset,
            _ => (page_box[1] + page_box[3]) / 2.0 + vert_offset,
        };
        let (sin, cos) = edit.rotation.to_radians().sin_cos();
        let mut content = String::new();
        content.push_str(&format!("/OC /{ocg_name} BDC\n"));
        content.push_str("q\n");
        if gs_id.is_some() {
            content.push_str("/TorcularWatermarkAlpha gs\n");
        }
        content.push_str(&format!(
            "{cos:.6} {sin:.6} {:.6} {cos:.6} {center_x:.6} {center_y:.6} cm\n",
            -sin
        ));
        content.push_str(&format!(
            "{width:.6} 0 0 {height:.6} {:.6} {:.6} cm\n",
            -width / 2.0,
            -height / 2.0
        ));
        content.push_str(&format!("/{resource_name} Do\nQ\nEMC\n"));
        attach_image_resources(
            document,
            page_id,
            &resource_name,
            image_id,
            gs_id,
            ocg_id,
            &ocg_name,
        )?;
        add_page_content(document, page_id, content.as_bytes(), edit.on_top)?;
    }
    Ok(())
}

fn attach_image_resources(
    document: &mut Document,
    page_id: ObjectId,
    name: &str,
    image_id: ObjectId,
    gs_id: Option<ObjectId>,
    ocg_id: ObjectId,
    ocg_name: &str,
) -> Result<(), String> {
    let mut resources = inherited_resources(document, page_id)?;
    for category in [
        b"Font".as_slice(),
        b"XObject".as_slice(),
        b"ExtGState".as_slice(),
        b"Properties".as_slice(),
    ] {
        if let Ok(Object::Reference(id)) = resources.get(category) {
            let copied = document
                .get_dictionary(*id)
                .map_err(|error| format!("watermark resource {category:?}: {error}"))?
                .clone();
            resources.set(category.to_vec(), Object::Dictionary(copied));
        }
    }
    {
        let xobjects = ensure_category(&mut resources, b"XObject");
        xobjects.set(name.as_bytes().to_vec(), Object::Reference(image_id));
    }
    if let Some(gs_id) = gs_id {
        let ext = ensure_category(&mut resources, b"ExtGState");
        ext.set(WATERMARK_ALPHA.to_vec(), Object::Reference(gs_id));
    }
    {
        let properties = ensure_category(&mut resources, b"Properties");
        properties.set(ocg_name.as_bytes().to_vec(), Object::Reference(ocg_id));
    }
    let page = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("watermark page: {error}"))?;
    page.set("Resources", Object::Dictionary(resources));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::Document;

    fn fixture() -> (Document, ObjectId) {
        let mut document = Document::with_version("1.7");
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let content = document.add_object(Stream::new(dictionary! {}, b"q Q\n".to_vec()));
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {},
            "Contents" => content,
        });
        document.get_dictionary_mut(pages).unwrap().set("Kids", vec![Object::Reference(page)]);
        document.get_dictionary_mut(pages).unwrap().set("Count", 1);
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages,
        });
        document.trailer.set("Root", catalog);
        (document, page)
    }

    fn watermark(text: &str) -> TextWatermarkEdit {
        TextWatermarkEdit {
            text: text.to_string(),
            font_size: 48.0,
            color: [0.0, 0.0, 0.0],
            start: None,
            end: None,
            on_top: true,
            on_screen: true,
            on_print: true,
            rotation: 45.0,
            opacity: 0.25,
            scale: 1.0,
            horiz_align: "center".to_string(),
            vert_align: "center".to_string(),
            horiz_offset: 0.0,
            vert_offset: 0.0,
            percentage: false,
            text_align: "left".to_string(),
        }
    }

    #[test]
    fn text_watermark_appends_resources_alpha_and_centered_rotation() {
        let (mut document, page) = fixture();
        apply_text_watermarks(&mut document, &[watermark("Draft")]).unwrap();
        let page_dict = document.get_dictionary(page).unwrap();
        let resources = page_dict.get(b"Resources").unwrap().as_dict().unwrap();
        let fonts = resources.get(b"Font").unwrap().as_dict().unwrap();
        assert!(fonts.has(b"TorcularWatermark"));
        assert!(resources.get(b"ExtGState").unwrap().as_dict().unwrap().has(b"TorcularWatermarkAlpha"));
        let contents = page_dict.get(b"Contents").unwrap().as_array().unwrap();
        assert_eq!(contents.len(), 2);
        let body = document
            .get_object(contents[1].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("/OC /TorcularWatermarkOCG"));
        assert!(text.contains(" BDC\n"));
        assert!(text.ends_with("Q\nEMC\n"));
        assert!(text.contains("/TorcularWatermarkAlpha gs"));
        assert!(text.contains("/TorcularWatermark 48.000000 Tf"));
        assert!(text.contains("306.000000 396.000000 cm"));
        assert!(text.contains("(Draft) Tj"));
    }

    #[test]
    fn watermark_on_top_false_prepends_and_inherited_resources_are_copied() {
        let mut document = Document::with_version("1.7");
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 400.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => dictionary! {} },
            },
        });
        let content = document.add_object(Stream::new(dictionary! {}, b"q Q\n".to_vec()));
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "Contents" => content,
        });
        document.get_dictionary_mut(pages).unwrap().set("Kids", vec![Object::Reference(page)]);
        document.get_dictionary_mut(pages).unwrap().set("Count", 1);
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages,
        });
        document.trailer.set("Root", catalog);
        let mut edit = watermark("Top");
        edit.on_top = false;
        edit.start = Some(0);
        edit.end = Some(0);
        apply_text_watermarks(&mut document, &[edit]).unwrap();
        let page_dict = document.get_dictionary(page).unwrap();
        let resources = page_dict.get(b"Resources").unwrap().as_dict().unwrap();
        assert!(resources.get(b"Font").unwrap().as_dict().unwrap().has(b"F1"));
        let contents = page_dict.get(b"Contents").unwrap().as_array().unwrap();
        let first = document
            .get_object(contents[0].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        assert!(String::from_utf8(first).unwrap().contains("(Top) Tj"));
    }

    #[test]
    fn watermark_rejects_out_of_range_and_unencodable_text() {
        let (mut document, _) = fixture();
        let mut edit = watermark("Draft");
        edit.start = Some(2);
        let error = apply_text_watermarks(&mut document, &[edit]).unwrap_err();
        assert!(error.contains("outside"));
        let (mut document, _) = fixture();
        let error = apply_text_watermarks(&mut document, &[watermark("中文")]).unwrap_err();
        assert!(error.contains("standard Helvetica cannot show"));
    }
    #[test]
    fn image_watermark_registers_xobject_and_centered_transform() {
        let (mut document, page) = fixture();
        let edit = ImageWatermarkEdit {
            path: "/icons/logo.png".to_string(),
            start: None,
            end: None,
            on_top: true,
            on_screen: true,
            on_print: true,
            rotation: 0.0,
            opacity: 0.5,
            scale: 100.0,
            horiz_align: "center".to_string(),
            vert_align: "center".to_string(),
            horiz_offset: 0.0,
            vert_offset: 0.0,
            percentage: false,
        };
        apply_image_watermark(&mut document, &edit, crate::formula::TEST_PNG_1X1).unwrap();
        let page_dict = document.get_dictionary(page).unwrap();
        let resources = page_dict.get(b"Resources").unwrap().as_dict().unwrap();
        let xobjects = resources.get(b"XObject").unwrap().as_dict().unwrap();
        assert!(xobjects.iter().any(|(name, _)| name.starts_with(b"TorcularWatermarkImage")));
        assert!(resources
            .get(b"ExtGState")
            .unwrap()
            .as_dict()
            .unwrap()
            .has(b"TorcularWatermarkAlpha"));
        let contents = page_dict.get(b"Contents").unwrap().as_array().unwrap();
        let body = document
            .get_object(contents[1].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("100.000000 0 0 100.000000 -50.000000 -50.000000 cm"));
        assert!(text.contains(" Do\nQ\nEMC\n"));
        let error = apply_image_watermark(&mut document, &edit, b"not an image").unwrap_err();
        assert!(error.contains("PNG or JPEG"));
    }

    #[test]
    fn watermark_ocg_records_screen_print_usage_and_properties() {
        let (mut document, page) = fixture();
        let mut edit = watermark("Draft");
        edit.on_screen = false;
        edit.on_print = true;
        apply_text_watermarks(&mut document, &[edit]).unwrap();
        let catalog = document.catalog().unwrap().clone();
        let properties = catalog.get(b"OCProperties").unwrap().as_dict().unwrap();
        let ocgs = properties.get(b"OCGs").unwrap().as_array().unwrap();
        assert_eq!(ocgs.len(), 1);
        let ocg = document
            .get_dictionary(ocgs[0].as_reference().unwrap())
            .unwrap();
        assert_eq!(ocg.get(b"Type").unwrap().as_name().unwrap(), b"OCG");
        let usage = ocg.get(b"Usage").unwrap().as_dict().unwrap();
        let view = usage.get(b"View").unwrap().as_dict().unwrap();
        assert_eq!(view.get(b"ViewState").unwrap().as_name().unwrap(), b"OFF");
        let print = usage.get(b"Print").unwrap().as_dict().unwrap();
        assert_eq!(print.get(b"PrintState").unwrap().as_name().unwrap(), b"ON");
        let config = properties.get(b"D").unwrap().as_dict().unwrap();
        assert_eq!(config.get(b"OFF").unwrap().as_array().unwrap().len(), 1);
        assert!(config.get(b"ON").is_err());
        let order = config.get(b"Order").unwrap().as_array().unwrap();
        assert_eq!(order.len(), 1);
        let page_dict = document.get_dictionary(page).unwrap();
        let resources = page_dict.get(b"Resources").unwrap().as_dict().unwrap();
        let map = resources.get(b"Properties").unwrap().as_dict().unwrap();
        let name = String::from_utf8_lossy(map.iter().next().unwrap().0).into_owned();
        assert!(name.starts_with("TorcularWatermarkOCG"));
        let contents = page_dict.get(b"Contents").unwrap().as_array().unwrap();
        let body = document
            .get_object(contents[1].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with(&format!("/OC /{name} BDC\n")));
    }

}

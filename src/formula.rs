//! Formula image overlays for translated scanned pages.

use std::sync::atomic::{AtomicU64, Ordering};

use torcular_syntax::{Document, ObjectId};

static FORMULA_IMAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Embeds a rendered PNG formula image and draws it fitted inside `rect`
/// (PDF user-space points `[left, bottom, right, top]`).
pub fn append_formula_png(
    document: &mut Document,
    page_id: ObjectId,
    rect: [f64; 4],
    png: &[u8],
) -> Result<(), String> {
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err("formula rectangle must have positive width and height".to_string());
    }
    let (image_id, pixel_width, pixel_height) = crate::image_embed::embed_png_bytes(document, png)?;
    if pixel_width == 0 || pixel_height == 0 {
        return Err("formula image has zero dimensions".to_string());
    }
    let serial = FORMULA_IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("TorcularFormula{serial}");
    crate::formfill::register_page_xobject(document, page_id, &name, image_id)?;
    let scale = (width / f64::from(pixel_width)).min(height / f64::from(pixel_height));
    let draw_width = f64::from(pixel_width) * scale;
    let draw_height = f64::from(pixel_height) * scale;
    let draw_x = rect[0] + (width - draw_width) * 0.5;
    let draw_y = rect[1] + (height - draw_height) * 0.5;
    let draw =
        format!("q {draw_width:.6} 0 0 {draw_height:.6} {draw_x:.6} {draw_y:.6} cm /{name} Do Q\n");
    crate::formfill::append_to_page_content(document, page_id, draw.as_bytes())
}

#[cfg(test)]
pub(crate) const TEST_PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;
    use torcular_syntax::Object;

    #[test]
    fn embeds_png_formula_and_registers_page_xobject() {
        let mut document = Document::with_version("1.7");
        let pages = document.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let content = document.add_object(torcular_syntax::Stream::new(
            dictionary! {},
            b"q Q\n".to_vec(),
        ));
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Resources" => dictionary! {},
            "Contents" => content,
        });
        let catalog = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages,
        });
        document.trailer.set("Root", catalog);
        append_formula_png(&mut document, page, [10.0, 20.0, 110.0, 70.0], TEST_PNG_1X1).unwrap();
        let page_dict = document.get_dictionary(page).unwrap();
        let resources = page_dict.get(b"Resources").unwrap().as_dict().unwrap();
        let xobjects = resources.get(b"XObject").unwrap().as_dict().unwrap();
        assert_eq!(xobjects.len(), 1);
        let (name, value) = xobjects.iter().next().unwrap();
        assert!(name.starts_with(b"TorcularFormula"));
        let image = document.get_object(value.as_reference().unwrap()).unwrap();
        let image = image.as_stream().unwrap();
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 1);
        let body = document
            .get_object(content)
            .unwrap()
            .as_stream()
            .unwrap()
            .get_plain_content()
            .unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("50.000000 0 0 50.000000 35.000000 20.000000 cm"));
    }
}

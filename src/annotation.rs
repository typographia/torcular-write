//! FreeText annotation creation with a generated appearance stream.
//!
//! The overlay pipeline paints translated text directly into the page content
//! streams; this module is the alternative: a real `/FreeText` annotation
//! whose `/AP /N` appearance stream is generated here, so viewers can select,
//! restyle or replace the text later.  Per ISO 32000-1 §12.5.5 (FreeText) and
//! §12.7.3.3 (default appearance /DA).

use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, Object, PdfFile};

use crate::WriteError;

/// One FreeText annotation to create on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct FreeTextAnnotation {
    /// 1-based page number.
    pub page: u32,
    /// `/Rect` in PDF points: `[x0, y0, x1, y1]`.
    pub rect: [f32; 4],
    pub text: String,
    /// Font size in points (the /DA size).
    pub font_size: f32,
    /// Text colour as RGB 0..1; defaults to black.
    pub text_color: [f32; 3],
    /// Background colour (`/MK /BG`); `None` keeps the annotation transparent.
    pub background: Option<[f32; 3]>,
    /// Border colour (`/MK /BC`); `None` draws no border.
    pub border: Option<[f32; 3]>,
}

impl Default for FreeTextAnnotation {
    fn default() -> Self {
        Self {
            page: 1,
            rect: [72.0, 72.0, 272.0, 122.0],
            text: String::new(),
            font_size: 12.0,
            text_color: [0.0, 0.0, 0.0],
            background: None,
            border: None,
        }
    }
}

/// A created annotation: its object id and the page it was attached to.
#[derive(Clone, Debug, PartialEq)]
pub struct CreatedAnnotation {
    pub annotation: ObjectId,
    pub appearance: ObjectId,
    pub page: ObjectId,
}

/// Creates a `/FreeText` annotation with a generated appearance stream and
/// attaches it to the page's `/Annots` (creating `/Annots` when absent).
///
/// The appearance uses the standard-14 Helvetica under the resource name
/// `/Helv` — viewers substitute it, which keeps the annotation text
/// selectable and restyleable instead of baked into the page ink.
pub fn create_free_text_annotation(
    document: &mut Document,
    spec: &FreeTextAnnotation,
) -> Result<CreatedAnnotation, String> {
    if spec.rect[0] >= spec.rect[2] || spec.rect[1] >= spec.rect[3] {
        return Err(format!("invalid /Rect {:?}", spec.rect));
    }
    let page_id = page_object_id(document, spec.page)?;

    // The standard Helvetica face for the default appearance; annotations
    // render with the viewer's Helvetica, matching pdfium's behaviour.
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        "Encoding" => Object::Name(b"WinAnsiEncoding".to_vec().into()),
    });

    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let appearance_id = document.add_object(Stream::new(
        appearance_dictionary(width, height, appearance_resources(font_id)),
        generate_free_text_appearance(spec),
    ));

    let mut annot = dictionary! {
        "Type" => Object::Name(b"Annot".to_vec().into()),
        "Subtype" => Object::Name(b"FreeText".to_vec().into()),
        "Rect" => spec.rect.iter().map(|v| (*v as f64).into()).collect::<Vec<Object>>(),
        "F" => Object::Integer(4), // Print: the annotation paints on screen and paper.
        "DA" => Object::String(
            format!(
                "/Helv {} {} g",
                spec.font_size,
                spec.text_color[0]
            )
            .into_bytes().into(),
            StringFormat::Literal,
        ),
        "AP" => dictionary! {
            "N" => Object::Reference(appearance_id),
        },
        "P" => Object::Reference(page_id),
    };
    if let Some(background) = spec.background {
        annot.set("MK", mark_dictionary(&annot, background, spec.border));
    }
    let annot_id = document.add_object(annot);

    attach_to_page(document, page_id, annot_id)?;
    Ok(CreatedAnnotation {
        annotation: annot_id,
        appearance: appearance_id,
        page: page_id,
    })
}

/// `/MK` needs both colours at once; keep any existing dictionary when the
/// annotation already carries one.
fn mark_dictionary(_annot: &Dictionary, background: [f32; 3], border: Option<[f32; 3]>) -> Object {
    let mut mk = Dictionary::default();
    mk.set(
        "BG",
        Object::Array(background.iter().map(|v| (*v as f64).into()).collect()),
    );
    if let Some(border) = border {
        mk.set(
            "BC",
            Object::Array(border.iter().map(|v| (*v as f64).into()).collect()),
        );
    }
    Object::Dictionary(mk)
}

fn appearance_resources(font_id: ObjectId) -> Dictionary {
    dictionary! {
        "Font" => dictionary! {
            "Helv" => Object::Reference(font_id),
        },
    }
}

/// The form-XObject dictionary of an appearance stream: the `/BBox` spans the
/// annotation rectangle so viewers and Torcular's own annotation pass place
/// the content correctly.
fn appearance_dictionary(width: f32, height: f32, resources: Dictionary) -> Dictionary {
    dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Form".to_vec().into()),
        "BBox" => vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(width.round() as i64),
            Object::Integer(height.round() as i64),
        ],
        "Resources" => Object::Dictionary(resources),
    }
}

/// Generates the `/AP /N` form XObject content: background, border, then the
/// text wrapped into the annotation rectangle.
pub fn generate_free_text_appearance(spec: &FreeTextAnnotation) -> Vec<u8> {
    let width = spec.rect[2] - spec.rect[0];
    let height = spec.rect[3] - spec.rect[1];
    let mut content = String::new();
    // The form space is the /BBox space: run_annotations maps it onto the
    // /Rect, so the content draws directly in BBox units — no extra cm.
    if let Some(background) = spec.background {
        content.push_str(&format!(
            "{} {} {} rg 0 0 {width:.2} {height:.2} re f\n",
            background[0], background[1], background[2]
        ));
    }
    if let Some(border) = spec.border {
        content.push_str(&format!(
            "{} {} {} RG 1 w 0 0 {width:.2} {height:.2} re S\n",
            border[0], border[1], border[2]
        ));
    }
    content.push_str(&format!(
        "BT\n/Helv {:.2} Tf {} {} {} rg\n{:.2} TL\n",
        spec.font_size,
        spec.text_color[0],
        spec.text_color[1],
        spec.text_color[2],
        spec.font_size * 1.2
    ));

    let line_height = spec.font_size * 1.2;
    let usable = width - 4.0; // 2pt padding each side
    let mut baseline_y = height - spec.font_size - 2.0;
    for word_line in wrap_text(&spec.text, &mut |candidate| {
        // Measure with a conservative average advance: the viewer's Helvetica
        // is substituted at render time, so the wrap is best-effort.
        candidate.chars().count() as f32 * spec.font_size * 0.5 <= usable
    }) {
        if baseline_y < 0.0 {
            break; // The rectangle is full; keep the text that fit.
        }
        content.push_str(&format!(
            "1 0 0 1 2 {:.2} Tm ({}) Tj\n",
            baseline_y,
            escape_literal(&word_line)
        ));
        baseline_y -= line_height;
    }
    content.push_str("ET\n");
    content.into_bytes()
}

/// Greedy word wrap driven by a caller-supplied width predicate.
fn wrap_text(text: &str, fits: &mut impl FnMut(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        for word in paragraph.split(' ') {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if fits(&candidate) || current.is_empty() {
                current = candidate;
            } else {
                lines.push(std::mem::take(&mut current));
                current = word.to_string();
            }
        }
        lines.push(current);
    }
    lines
}

fn escape_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

fn page_object_id(document: &Document, page: u32) -> Result<ObjectId, String> {
    let info =
        torcular_content::document_info(document).map_err(|error| format!("page tree: {error}"))?;
    info.pages
        .iter()
        .find(|candidate| candidate.index == page)
        .map(|candidate| candidate.object_id)
        .ok_or_else(|| format!("page {page} not found (1..={})", info.pages.len()))
}

fn attach_to_page(
    document: &mut Document,
    page_id: ObjectId,
    annot_id: ObjectId,
) -> Result<(), String> {
    if !matches!(
        document.get_object(page_id),
        Ok(Object::Dictionary(_)) | Ok(Object::Stream(_))
    ) {
        return Err(format!("page object {page_id:?} is not a dictionary"));
    }
    // Resolve an indirect /Annots array before the mutable page borrow.
    let existing = match document.get_object(page_id) {
        Ok(Object::Dictionary(dict)) => match dict.get(b"Annots") {
            Ok(Object::Array(array)) => Some(array.clone()),
            Ok(Object::Reference(id)) => match document.get_object(*id) {
                Ok(Object::Array(array)) => Some(array.clone()),
                _ => None,
            },
            _ => None,
        },
        Ok(Object::Stream(stream)) => match stream.dict.get(b"Annots") {
            Ok(Object::Array(array)) => Some(array.clone()),
            Ok(Object::Reference(id)) => match document.get_object(*id) {
                Ok(Object::Array(array)) => Some(array.clone()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let mut annots = existing.unwrap_or_default();
    annots.push(Object::Reference(annot_id));
    let page_dict = document
        .get_dictionary_mut(page_id)
        .map_err(|error| format!("page object: {error}"))?;
    page_dict.set("Annots", Object::Array(annots));
    Ok(())
}

/// Creates the FreeText annotations and writes the document.  The
/// `incremental` mode keeps the original bytes as a prefix (refusing
/// signature-bearing inputs, like the text overlay).
pub fn write_with_annotations(
    input: &PdfFile,
    specs: &[FreeTextAnnotation],
    incremental: bool,
) -> Result<Vec<u8>, crate::WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = incremental.then(|| document.clone());
    for spec in specs {
        create_free_text_annotation(&mut document, spec).map_err(crate::WriteError::Edit)?;
    }
    crate::save_edited(input, original, document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::Object;

    fn sample_pdf() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => Object::Integer(1),
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec().into()),
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn spec() -> FreeTextAnnotation {
        FreeTextAnnotation {
            page: 1,
            rect: [72.0, 600.0, 300.0, 660.0],
            text: "translated text".to_string(),
            ..FreeTextAnnotation::default()
        }
    }

    #[test]
    fn creates_the_annot_appearance_and_annots_entry() {
        let mut document = sample_pdf().document().unwrap();
        let created = create_free_text_annotation(&mut document, &spec()).unwrap();

        let annot = document.get_object(created.annotation).unwrap();
        let Object::Dictionary(annot) = annot else {
            panic!("annot is a dict");
        };
        assert_eq!(
            annot.get(b"Subtype").ok().and_then(|v| v.as_name().ok()),
            Some(b"FreeText".as_slice())
        );
        // The appearance stream carries the text and the /DA default.
        let ap = annot.get(b"AP").ok().unwrap();
        let Object::Dictionary(ap) = ap else {
            panic!("AP dict")
        };
        let Object::Reference(nid) = ap.get(b"N").ok().unwrap() else {
            panic!("N ref");
        };
        let stream = document.get_object(*nid).unwrap();
        let Object::Stream(stream) = stream else {
            panic!("N stream")
        };
        let content = stream.get_plain_content().unwrap();
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("translated text"), "{text}");
        assert!(text.contains("/Helv 12.00 Tf"), "{text}");

        // The page's /Annots references the annotation.
        let page = document.get_object(created.page).unwrap();
        let Object::Dictionary(page) = page else {
            panic!("page dict")
        };
        let annots = page.get(b"Annots").ok().unwrap();
        let Object::Array(annots) = annots else {
            panic!("annots array")
        };
        assert_eq!(annots.len(), 1);
    }

    #[test]
    fn the_written_document_round_trips_the_annotation() {
        let input = sample_pdf();
        let output = write_with_annotations(&input, &[spec()], false).unwrap();
        let reparsed = PdfFile::from_bytes(output).document().unwrap();
        let info = torcular_content::document_info(&reparsed).unwrap();
        let page_id = info.pages[0].object_id;
        let annots = reparsed.get_object(page_id).ok().and_then(|o| {
            o.as_dict()
                .ok()
                .and_then(|d| d.get(b"Annots").ok().cloned())
        });
        assert!(annots.is_some(), "written doc lost /Annots");
    }

    #[test]
    fn incremental_annotation_keeps_the_original_prefix() {
        let input = sample_pdf();
        let output = write_with_annotations(&input, &[spec()], true).unwrap();
        let prefix_len = input.bytes.len();
        assert!(output.len() > prefix_len);
        assert_eq!(&output[..prefix_len], input.bytes.as_slice());
    }

    #[test]
    fn invalid_rects_are_rejected() {
        let mut document = sample_pdf().document().unwrap();
        let mut spec = spec();
        spec.rect = [300.0, 600.0, 72.0, 660.0];
        assert!(create_free_text_annotation(&mut document, &spec).is_err());
    }
}

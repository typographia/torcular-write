//! XFA multi-page writer (XFA-2e slice 3).
//!
//! The dynamic-XFA corpus ships a single PDF page whose content stream only
//! prints "Please wait...".  This module turns the template's N logical pages
//! into N real PDF pages: it replays the layout IR as vector text (subset
//! fonts, one per XFA typeface/style), rectangle/border marks, the special UI
//! marks and QR/PDF417 barcodes.  Those marks share their operators with the
//! painter (crate::xfa_marks) so both produce the same page.  Inline JPEG
//! images become DCTDecode image XObjects under the page's /XObject
//! resources; PNG is available behind the `image-png` feature.  Non-inline
//! sources go through [ImageProvider], which is inline-only by default.

use std::collections::BTreeMap;
use std::sync::Arc;

use skrifa::MetadataProvider;
use torcular_content::xfa_marks::{barcode_ops, border_ops, special_ui_ops, text_clip_ops};
use torcular_content::{xfa_substitute_face, FontSearch, SubstituteFont};
use torcular_syntax::lopdf::{dictionary, Dictionary, ObjectId, Stream};
use torcular_syntax::{Document, Object, PdfFile};
use torcular_xfa::image::{image_placement, jpeg_dpi, png_dpi};
use torcular_xfa::layout::{
    XfaBox, XfaHAlign, XfaImageAspect, XfaImageFormat, XfaImageSource, XfaItem, XfaItemKind,
    XfaTextRun, XfaVAlign, ASCENT_FACTOR,
};
use torcular_xfa::XfaForm;

use crate::edit::EditTransaction;
use crate::translate::insert_page_after;
use crate::{
    add_named_font_resource, add_named_page_resource, create_subset_font, WriteError, WriteMode,
};

/// Resolves an [XfaImageSource] to the bytes a writer embeds.  The default
/// [InlineImageProvider] handles the template's already-decoded inline
/// content and rejects href references; a native HTTP client, a wasm host
/// callback, or a form-runtime image store can implement this trait without
/// changing the writer.  Network access is never enabled by this crate.
pub trait ImageProvider {
    fn resolve(&self, source: &XfaImageSource) -> Result<Arc<Vec<u8>>, String>;
}

/// The only provider enabled by default: inline template bytes, no I/O.
#[derive(Clone, Copy, Debug, Default)]
pub struct InlineImageProvider;

impl ImageProvider for InlineImageProvider {
    fn resolve(&self, source: &XfaImageSource) -> Result<Arc<Vec<u8>>, String> {
        match source {
            XfaImageSource::Inline(data) => Ok(Arc::clone(data)),
            XfaImageSource::Href(href) => Err(format!(
                "image href {href:?} needs an image provider; image skipped"
            )),
        }
    }
}

/// Options for [write_xfa_pages].
#[derive(Clone, Copy, Debug)]
pub struct XfaWriteOptions {
    pub mode: WriteMode,
    /// Keep the `/AcroForm /XFA` packet (flattening is the default: an XFA
    /// viewer may otherwise re-layout the page tree this writer built).
    pub keep_xfa: bool,
    /// Wrap static text that declares an explicit h (see
    /// [torcular_xfa::layout]).  On by default: pdfium reflows static text to
    /// its content width, and with the XFA typeface map in place the corpus
    /// shows no page worse than the one-line clamp.
    pub wrap_fixed: bool,
}

impl Default for XfaWriteOptions {
    fn default() -> Self {
        Self {
            mode: WriteMode::Incremental,
            keep_xfa: false,
            wrap_fixed: true,
        }
    }
}

/// What [write_xfa_pages] did.
#[derive(Clone, Debug, Default)]
pub struct XfaWriteReport {
    pub pages: usize,
    pub warnings: Vec<String>,
    /// True when the `/XFA` packet was removed from the output.
    pub flattened: bool,
}

/// Replays a dynamic-XFA template as a real N-page PDF, resolving outside
/// image sources through the default [InlineImageProvider].
// The mutation owns its walk; `EditTransaction::save_document` owns the save path (A3).
pub fn write_xfa_pages(
    input: &PdfFile,
    search: &FontSearch,
    options: XfaWriteOptions,
) -> Result<(Vec<u8>, XfaWriteReport), WriteError> {
    write_xfa_pages_with_provider(input, search, options, &InlineImageProvider)
}

/// Replays a dynamic-XFA template as a real N-page PDF, asking `provider` for
/// any image source the layout could not decode itself (href/usehref today).
// The mutation owns its walk; `EditTransaction::save_document` owns the save path (A3).
pub fn write_xfa_pages_with_provider(
    input: &PdfFile,
    search: &FontSearch,
    options: XfaWriteOptions,
    provider: &dyn ImageProvider,
) -> Result<(Vec<u8>, XfaWriteReport), WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let _form = XfaForm::from_document(&document)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .ok_or(WriteError::NotImplemented("XFA template packet"))?;

    let pages = document.get_pages();
    if pages.len() != 1 {
        return Err(WriteError::NotImplemented(
            "XFA multi-page write needs exactly one placeholder PDF page",
        ));
    }
    let first_page_id = *pages.values().next().expect("one page");
    let (media_w, media_h) = media_box(&document, first_page_id)?;
    guard_page_tree(&document, first_page_id)?;
    guard_page_geometry(&document, first_page_id)?;

    // Lay every page out before the page tree is edited: the placeholder
    // test reads the original content stream.  The layout paginates the body
    // flow across the template's page areas (and past them when it overflows).
    let layouts = torcular_content::layout_xfa_pages(
        &document,
        first_page_id,
        search,
        false,
        true,
        options.wrap_fixed,
    )
    .ok_or_else(|| WriteError::Edit("XFA layout is not available".to_string()))?;
    if layouts.is_empty() {
        return Err(WriteError::Edit("XFA layout produced no pages".to_string()));
    }
    for page in &layouts {
        if (page.width - media_w).abs() > 0.01 || (page.height - media_h).abs() > 0.01 {
            return Err(WriteError::NotImplemented(
                "XFA page medium differs from the PDF MediaBox",
            ));
        }
    }

    let original = (options.mode == WriteMode::Incremental).then(|| document.clone());

    // Page 1 keeps its object (and /Annots); later pages are fresh objects
    // inserted after the previous page with the same /Parent.
    let mut page_ids = Vec::with_capacity(layouts.len());
    page_ids.push(first_page_id);
    let source = document
        .get_dictionary(first_page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?
        .clone();
    let mut previous = first_page_id;
    for _ in 1..layouts.len() {
        let mut page_dict = Dictionary::new();
        page_dict.set("Type", Object::Name(b"Page".to_vec().into()));
        for key in ["MediaBox", "CropBox", "Rotate", "UserUnit"] {
            if let Ok(value) = source.get(key.as_bytes()) {
                page_dict.set(key, value.clone());
            }
        }
        let page_id = document.add_object(Object::Dictionary(page_dict));
        insert_page_after(&mut document, previous, page_id)?;
        previous = page_id;
        page_ids.push(page_id);
    }

    let mut warnings = Vec::new();
    for (index, page) in layouts.iter().enumerate() {
        let page_id = page_ids[index];
        warnings.extend(page.warnings.iter().cloned());
        let content = write_page(
            &mut document,
            page_id,
            page,
            search,
            provider,
            &mut warnings,
        )?;
        let stream_id = document.add_object(Stream::new(dictionary! {}, content));
        let page_dict = document
            .get_dictionary_mut(page_id)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
        page_dict.set("Contents", Object::Reference(stream_id));
    }

    let flattened = if options.keep_xfa {
        warnings.push(
            "--keep-xfa: the XFA packet is kept; an XFA viewer may re-layout the page tree"
                .to_string(),
        );
        false
    } else {
        flatten(&mut document)?
    };

    let bytes =
        EditTransaction::save_document(document, input, original).map_err(WriteError::from)?;
    Ok((
        bytes,
        XfaWriteReport {
            pages: layouts.len(),
            warnings,
            flattened,
        },
    ))
}

/// One tab-separated piece of a text run: its dx from the run origin plus the
/// face gids and text for that piece.
struct TextSegment {
    dx: f64,
    old_gids: Vec<u16>,
    text: String,
}

/// Notes how one text run becomes a show operator, or why it was skipped.
struct TextPlan {
    font_key: (String, bool, bool),
    face: Arc<SubstituteFont>,
    /// One segment for a tab-free line; one per piece around a tab otherwise.
    segments: Vec<TextSegment>,
    size: f64,
    x: f64,
    baseline: f64,
    color: [u8; 4],
    /// Extra advance per space for a justified line, in points.
    word_spacing: f64,
    /// `re W n` ops for a clipped fixed-h run; empty when the run fits.
    clip_ops: String,
}

enum ItemPlan {
    Border,
    /// Operators shared with the painter (barcode grid, special UI mark).
    Ops(String),
    /// A barcode symbol plus its optional human-readable label.
    Barcode {
        ops: String,
        text: Option<TextPlan>,
    },
    Text(TextPlan),
    Image(ImagePlan),
    Skip,
}

/// One image that will become an image XObject.  The frame is the XFA
/// widget/content box; the intrinsic size comes from the encoded bytes, and
/// the shared [image_placement] geometry resolves aspect and alignment when
/// the operators are emitted.
struct ImagePlan {
    /// Per-page image ordinal, used as the XObject name (`XFI{n}`).
    index: usize,
    frame: XfaBox,
    data: Arc<Vec<u8>>,
    format: XfaImageFormat,
    aspect: XfaImageAspect,
    h_align: XfaHAlign,
    v_align: XfaVAlign,
    /// Physical resolution for `aspect="actual"`: the container density
    /// when declared, 96 dpi otherwise.
    dpi: f64,
    /// Decoded BMP/GIF/TIFF samples, shared with the painter's decoder and
    /// reused by embed_raster so the writer decodes once.
    raster: Option<Arc<torcular_content::xfa_image_decode::DecodedImage>>,
}

struct PageFont {
    resource: String,
    remapper: subsetter::GlyphRemapper,
}

/// Emits one page's content stream (border marks and text in item order).
fn write_page(
    document: &mut Document,
    page_id: ObjectId,
    page: &torcular_xfa::layout::XfaLayoutPage,
    search: &FontSearch,
    provider: &dyn ImageProvider,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, WriteError> {
    let mut plans = Vec::with_capacity(page.items.len());
    let mut faces: BTreeMap<(String, bool, bool), Arc<SubstituteFont>> = BTreeMap::new();
    let mut texts: BTreeMap<(String, bool, bool), Vec<String>> = BTreeMap::new();
    let mut image_index = 0usize;
    for item in &page.items {
        match item.kind {
            XfaItemKind::Border => match special_ui_ops(item) {
                Some(ops) => plans.push(ItemPlan::Ops(ops)),
                None => plans.push(ItemPlan::Border),
            },
            XfaItemKind::Text => {
                let Some(run) = &item.text else {
                    plans.push(ItemPlan::Skip);
                    continue;
                };
                match plan_text(search, run) {
                    Ok(plan) => {
                        faces
                            .entry(plan.font_key.clone())
                            .or_insert_with(|| Arc::clone(&plan.face));
                        texts
                            .entry(plan.font_key.clone())
                            .or_default()
                            .push(plan.segments.iter().map(|s| s.text.as_str()).collect());
                        plans.push(ItemPlan::Text(plan));
                    }
                    Err(message) => {
                        warnings.push(format!("{}: {message}", item.name));
                        plans.push(ItemPlan::Skip);
                    }
                }
            }
            XfaItemKind::Barcode => {
                let (ops, warning) = barcode_ops(item);
                if let Some(warning) = warning {
                    warnings.push(warning);
                }
                if ops.is_empty() {
                    plans.push(ItemPlan::Skip);
                } else {
                    // The label shares the text subset pipeline; a glyph
                    // the face cannot provide only drops the label.
                    let text = match &item.text {
                        Some(run) => match plan_text(search, run) {
                            Ok(plan) => {
                                faces
                                    .entry(plan.font_key.clone())
                                    .or_insert_with(|| Arc::clone(&plan.face));
                                texts
                                    .entry(plan.font_key.clone())
                                    .or_default()
                                    .push(plan.segments.iter().map(|s| s.text.as_str()).collect());
                                Some(plan)
                            }
                            Err(message) => {
                                warnings.push(format!("{}: {message}", item.name));
                                None
                            }
                        },
                        None => None,
                    };
                    plans.push(ItemPlan::Barcode { ops, text });
                }
            }
            XfaItemKind::Image => match plan_image(item, image_index, provider) {
                Ok(plan) => {
                    image_index += 1;
                    plans.push(ItemPlan::Image(plan));
                }
                Err(message) => {
                    warnings.push(format!("{}: {message}", item.name));
                    plans.push(ItemPlan::Skip);
                }
            },
        }
    }

    let mut fonts: BTreeMap<(String, bool, bool), PageFont> = BTreeMap::new();
    for (index, (key, face)) in faces.iter().enumerate() {
        let Some(font_ref) = face.font_ref() else {
            return Err(WriteError::NotImplemented(
                "XFA substitute face is not an OpenType program",
            ));
        };
        let resource = format!("XF{index}");
        let (font_id, remapper) = create_subset_font(
            document,
            face.raw_data(),
            texts
                .get(key)
                .map(|v| v.iter().map(String::as_str))
                .into_iter()
                .flatten(),
            &font_ref,
            &resource,
            face.face_index(),
        )?;
        add_named_font_resource(document, page_id, resource.as_bytes(), font_id)?;
        fonts.insert(key.clone(), PageFont { resource, remapper });
    }

    let mut ops = String::new();
    for (item, plan) in page.items.iter().zip(plans.iter()) {
        match plan {
            ItemPlan::Border => {
                if let Some(ops_for_item) = border_ops(item) {
                    ops.push_str(&ops_for_item);
                }
            }
            ItemPlan::Ops(planned) => ops.push_str(planned),
            ItemPlan::Text(plan) => emit_text(&mut ops, &item.name, plan, &fonts, warnings),
            ItemPlan::Barcode { ops: planned, text } => {
                ops.push_str(planned);
                if let Some(plan) = text {
                    emit_text(&mut ops, &item.name, plan, &fonts, warnings);
                }
            }
            ItemPlan::Image(plan) => match embed_image(document, page_id, plan) {
                Ok((width, height, resource)) => {
                    ops.push_str(&image_ops(plan, width, height, &resource));
                }
                Err(message) => warnings.push(format!("{}: {message}", item.name)),
            },
            ItemPlan::Skip => {}
        }
    }
    Ok(ops.into_bytes())
}

/// Appends one text plan.  Text items and barcode labels share it, so both
/// reduce glyph ids through the same subset remapper and emit the same Tm
/// sequence.
fn emit_text(
    ops: &mut String,
    name: &str,
    plan: &TextPlan,
    fonts: &BTreeMap<(String, bool, bool), PageFont>,
    warnings: &mut Vec<String>,
) {
    let Some(font) = fonts.get(&plan.font_key) else {
        return;
    };
    // Each tab-separated segment is shown separately, positioned with its
    // own Tm so a tab lands exactly on the layout stop.
    let mut shows: Vec<(f64, String)> = Vec::with_capacity(plan.segments.len());
    let mut covered = true;
    for segment in &plan.segments {
        let mut gids = Vec::with_capacity(segment.old_gids.len());
        for old_gid in &segment.old_gids {
            match font.remapper.get(*old_gid) {
                Some(gid) => gids.push(gid),
                None => {
                    covered = false;
                    break;
                }
            }
        }
        if !covered {
            break;
        }
        shows.push((
            segment.dx,
            show_text(&segment.text, &gids, plan.word_spacing, plan.size),
        ));
    }
    if !covered {
        warnings.push(format!(
            "{name}: a glyph is missing from the subset; run skipped"
        ));
        return;
    }
    if shows.is_empty() {
        return;
    }
    let color = format!(
        "{:.4} {:.4} {:.4} rg",
        f64::from(plan.color[0]) / 255.0,
        f64::from(plan.color[1]) / 255.0,
        f64::from(plan.color[2]) / 255.0
    );
    // A clipped run opens its clip in the same q/Q as the colour: with no
    // clip this string is empty, so fitted runs keep the original bytes.
    let clip = &plan.clip_ops;
    if shows.len() == 1 && shows[0].0 == 0.0 {
        ops.push_str(&format!(
            "q {clip}{color} BT /{} {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm {} ET Q\n",
            font.resource, plan.size, plan.x, plan.baseline, shows[0].1
        ));
    } else {
        ops.push_str(&format!(
            "q {clip}{color} BT /{} {:.4} Tf ",
            font.resource, plan.size
        ));
        for (dx, show) in &shows {
            ops.push_str(&format!(
                "1 0 0 1 {:.4} {:.4} Tm {show} ",
                plan.x + dx,
                plan.baseline
            ));
        }
        ops.push_str("ET Q\n");
    }
}

/// The show operator for one run.  A justified line keeps the ordinary
/// single-string `Tj` shape when it has no extra spacing; otherwise it is a
/// `TJ` array whose negative numbers widen each space by `word_spacing`
/// (a TJ number shifts the next glyph by `-n/1000 * size`, so the adjustment
/// is `-word_spacing * 1000 / size`, the same geometry the painter applies).
fn show_text(text: &str, gids: &[u16], word_spacing: f64, size: f64) -> String {
    let mut hex = String::with_capacity(gids.len() * 4);
    for gid in gids {
        hex.push_str(&format!("{gid:04X}"));
    }
    let chars: Vec<char> = text.chars().collect();
    if word_spacing <= 0.0 || size <= 0.0 || chars.len() != gids.len() || !chars.contains(&' ') {
        return format!("<{hex}> Tj");
    }
    let adjust = -word_spacing * 1000.0 / size;
    let mut out = String::from("[");
    let mut segment = String::new();
    for (index, (ch, gid)) in chars.iter().zip(gids.iter()).enumerate() {
        segment.push_str(&format!("{gid:04X}"));
        if *ch == ' ' && index + 1 < chars.len() {
            out.push_str(&format!("<{segment}> {adjust:.4} "));
            segment.clear();
        }
    }
    if !segment.is_empty() {
        out.push_str(&format!("<{segment}>"));
    }
    out.push_str("] TJ");
    out
}

/// Validates an image item and asks the provider for its bytes.  Every
/// aspect and alignment is carried into [ImagePlan]; only an unsupported
/// container format skips the image, reported through the item name by the
/// caller and never failing the page.
fn plan_image(
    item: &XfaItem,
    index: usize,
    provider: &dyn ImageProvider,
) -> Result<ImagePlan, String> {
    let image = item
        .image
        .as_ref()
        .ok_or_else(|| "image item has no payload; image skipped".to_string())?;
    let data = provider.resolve(&image.source)?;
    let format = match image.format {
        XfaImageFormat::Unknown => torcular_xfa::layout::image_format(&data),
        format => format,
    };
    if format == XfaImageFormat::Unknown {
        return Err(format!(
            "image contentType {:?} is not a supported JPEG/PNG/BMP/GIF/TIFF stream; image skipped",
            image.content_type
        ));
    }
    let raster = match format {
        XfaImageFormat::Bmp | XfaImageFormat::Gif | XfaImageFormat::Tiff => Some(Arc::new(
            torcular_content::xfa_image_decode::decode_image(format, &data)?,
        )),
        _ => None,
    };
    // `aspect="actual"` uses the stream's declared density (JFIF APP0 for
    // JPEG, pHYs for PNG, the header for BMP/TIFF) when there is one.
    let dpi = match &raster {
        Some(raster) => raster.dpi,
        None => match format {
            XfaImageFormat::Jpeg => jpeg_dpi(&data).unwrap_or(96.0),
            XfaImageFormat::Png => png_dpi(&data).unwrap_or(96.0),
            _ => 96.0,
        },
    };
    Ok(ImagePlan {
        index,
        frame: item.rect,
        data,
        format,
        aspect: image.aspect,
        h_align: image.h_align,
        v_align: image.v_align,
        dpi,
        raster,
    })
}

/// True when the page's /Resources/XObject dictionary already uses `name`.
fn xobject_name_taken(document: &Document, page_id: ObjectId, name: &str) -> bool {
    let Some(page) = document.get_dictionary(page_id).ok() else {
        return false;
    };
    let Some(resources) = page
        .get(b"Resources")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .map(|(_, object)| object)
        .and_then(|object| object.as_dict().ok())
    else {
        return false;
    };
    let Some(xobjects) = resources
        .get(b"XObject")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .map(|(_, object)| object)
        .and_then(|object| object.as_dict().ok())
    else {
        return false;
    };
    xobjects.has(name.as_bytes())
}

fn unique_xobject_name(document: &Document, page_id: ObjectId, start: usize) -> String {
    let mut index = start;
    loop {
        let name = format!("XFI{index}");
        if !xobject_name_taken(document, page_id, &name) {
            return name;
        }
        index += 1;
    }
}

/// Adds a DCTDecode image XObject carrying the original JPEG bytes.
fn embed_jpeg(
    document: &mut Document,
    page_id: ObjectId,
    plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    if !plan.data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err("inline image is not a JPEG (no FF D8 FF magic); image skipped".to_string());
    }
    let mut decoder = jpeg_decoder::Decoder::new(plan.data.as_slice());
    decoder
        .read_info()
        .map_err(|error| format!("JPEG header parse failed: {error}; image skipped"))?;
    let info = decoder
        .info()
        .ok_or_else(|| "JPEG header has no image info; image skipped".to_string())?;
    let (components, device_space) = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => (1i64, "DeviceGray"),
        jpeg_decoder::PixelFormat::RGB24 => (3, "DeviceRGB"),
        jpeg_decoder::PixelFormat::CMYK32 => (4, "DeviceCMYK"),
        other => {
            return Err(format!(
                "JPEG pixel format {other:?} is not supported; image skipped"
            ))
        }
    };
    let color_space = match decoder.icc_profile().filter(|profile| profile.len() >= 20) {
        Some(profile) => {
            let profile_id =
                document.add_object(Stream::new(dictionary! { "N" => components }, profile));
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ])
        }
        None => Object::Name(device_space.as_bytes().to_vec().into()),
    };
    let name = unique_xobject_name(document, page_id, plan.index);
    let width = u32::from(info.width);
    let height = u32::from(info.height);
    let stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => i64::from(info.width),
            "Height" => i64::from(info.height),
            "ColorSpace" => color_space,
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        plan.data.as_ref().clone(),
    );
    let id = document.add_object(stream);
    add_named_page_resource(document, page_id, b"XObject", name.as_bytes(), id)
        .map_err(|error| format!("image resource: {error}; image skipped"))?;
    Ok((width, height, name))
}

/// Flate-compresses `stream` unconditionally and marks it `/FlateDecode`.
///
/// [Stream::compress] only applies Flate when it saves at least 19 bytes, so
/// a tiny alpha mask would otherwise stay raw.  Both the PNG base image and
/// its /SMask must be Flate streams, so this path compresses deterministically.
#[cfg(any(
    feature = "image-png",
    feature = "image-bmp",
    feature = "image-gif",
    feature = "image-tiff"
))]
fn flate_stream(stream: &mut Stream) -> Result<(), String> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(&stream.content)
        .map_err(|error| format!("PNG stream compression failed: {error}; image skipped"))?;
    let compressed = encoder
        .finish()
        .map_err(|error| format!("PNG stream compression failed: {error}; image skipped"))?;
    stream.dict.set("Filter", "FlateDecode");
    stream.set_content(compressed);
    Ok(())
}

/// Decodes a PNG to 8-bit RGB/Gray and embeds it Flate-compressed.  Palettes
/// expand to RGB (a palette tRNS chunk becomes alpha), sub-8-bit samples
/// expand, and 16-bit samples drop to their high byte.  An alpha channel
/// (RGBA, GrayAlpha, or a tRNS colour key expanded to alpha) becomes a
/// separate 8-bit DeviceGray /SMask stream, also Flate-compressed; a fully
/// opaque image omits the /SMask.
#[cfg(feature = "image-png")]
fn embed_png(
    document: &mut Document,
    page_id: ObjectId,
    plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(plan.data.as_slice()));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|error| format!("PNG header parse failed: {error}; image skipped"))?;
    let icc_profile = reader
        .info()
        .icc_profile
        .as_deref()
        .filter(|profile| profile.len() >= 20)
        .map(<[u8]>::to_vec);
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer is too large; image skipped".to_string())?;
    let mut buffer = vec![0u8; size];
    let output = reader
        .next_frame(&mut buffer)
        .map_err(|error| format!("PNG decode failed: {error}; image skipped"))?;
    buffer.truncate(output.buffer_size());
    let pixels = output.width as usize * output.height as usize;
    // Split an alpha channel into its own plane; the base image keeps the
    // colour samples so the renderer sees a standard RGB/Gray image plus an
    // /SMask, never an alpha-blended one.
    let (color_space, base, alpha): (&str, Vec<u8>, Option<Vec<u8>>) = match output.color_type {
        png::ColorType::Rgb => ("DeviceRGB", buffer, None),
        png::ColorType::Grayscale => ("DeviceGray", buffer, None),
        png::ColorType::Rgba => {
            let mut rgb = Vec::with_capacity(pixels * 3);
            let mut mask = Vec::with_capacity(pixels);
            for pixel in buffer.chunks_exact(4) {
                rgb.extend_from_slice(&pixel[..3]);
                mask.push(pixel[3]);
            }
            ("DeviceRGB", rgb, Some(mask))
        }
        png::ColorType::GrayscaleAlpha => {
            let mut gray = Vec::with_capacity(pixels);
            let mut mask = Vec::with_capacity(pixels);
            for pixel in buffer.chunks_exact(2) {
                gray.push(pixel[0]);
                mask.push(pixel[1]);
            }
            ("DeviceGray", gray, Some(mask))
        }
        // `normalize_to_color8` expands a palette to RGB/RGBA, so this is
        // unreachable unless the decoder changes that contract.
        png::ColorType::Indexed => {
            return Err("PNG palette expansion failed; image skipped".to_string())
        }
    };
    embed_raw_image(
        document,
        page_id,
        plan,
        output.width,
        output.height,
        color_space,
        base,
        alpha,
        icc_profile,
    )
}

/// Embeds 8-bit RGB/Gray samples as a Flate image, with an optional Gray
/// /SMask for alpha.  PNG, BMP, GIF and TIFF share it so their written
/// pixels and masks are identical.
#[cfg(any(
    feature = "image-png",
    feature = "image-bmp",
    feature = "image-gif",
    feature = "image-tiff"
))]
fn embed_raw_image(
    document: &mut Document,
    page_id: ObjectId,
    plan: &ImagePlan,
    width: u32,
    height: u32,
    color_space: &str,
    base: Vec<u8>,
    alpha: Option<Vec<u8>>,
    icc_profile: Option<Vec<u8>>,
) -> Result<(u32, u32, String), String> {
    // A fully opaque mask carries no information; drop it so a plain RGB
    // source and an RGBA source that never uses transparency embed alike.
    let alpha = alpha.filter(|mask| mask.iter().any(|sample| *sample != 255));
    let smask_id = match alpha {
        Some(mask) => {
            let mut smask = Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => i64::from(width),
                    "Height" => i64::from(height),
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                mask,
            );
            flate_stream(&mut smask)?;
            Some(document.add_object(smask))
        }
        None => None,
    };
    let color_space = match icc_profile.filter(|profile| profile.len() >= 20) {
        Some(profile) => {
            let components = if color_space == "DeviceGray" { 1i64 } else { 3 };
            let profile_id =
                document.add_object(Stream::new(dictionary! { "N" => components }, profile));
            Object::Array(vec![
                Object::Name(b"ICCBased".to_vec().into()),
                Object::Reference(profile_id),
            ])
        }
        None => Object::Name(color_space.as_bytes().to_vec().into()),
    };
    let name = unique_xobject_name(document, page_id, plan.index);
    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => i64::from(width),
        "Height" => i64::from(height),
        "ColorSpace" => color_space,
        "BitsPerComponent" => 8,
    };
    if let Some(smask_id) = smask_id {
        dict.set("SMask", Object::Reference(smask_id));
    }
    let mut stream = Stream::new(dict, base);
    flate_stream(&mut stream)?;
    let id = document.add_object(stream);
    add_named_page_resource(document, page_id, b"XObject", name.as_bytes(), id)
        .map_err(|error| format!("image resource: {error}; image skipped"))?;
    Ok((width, height, name))
}

/// Embeds a decoded BMP/GIF/TIFF raster.
#[cfg(any(feature = "image-bmp", feature = "image-gif", feature = "image-tiff"))]
fn embed_raster(
    document: &mut Document,
    page_id: ObjectId,
    plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    let raster = plan
        .raster
        .as_ref()
        .ok_or_else(|| "image was not decoded; image skipped".to_string())?;
    let color_space = if raster.gray {
        "DeviceGray"
    } else {
        "DeviceRGB"
    };
    embed_raw_image(
        document,
        page_id,
        plan,
        raster.width,
        raster.height,
        color_space,
        raster.samples.clone(),
        raster.alpha.clone(),
        raster.icc.clone(),
    )
}

#[cfg(not(any(feature = "image-bmp", feature = "image-gif", feature = "image-tiff")))]
fn embed_raster(
    _document: &mut Document,
    _page_id: ObjectId,
    _plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    Err("BMP/GIF/TIFF decoding is not enabled; image skipped".to_string())
}

#[cfg(not(feature = "image-png"))]
fn embed_png(
    _document: &mut Document,
    _page_id: ObjectId,
    _plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    Err("PNG image requires the image-png feature; image skipped".to_string())
}

fn embed_image(
    document: &mut Document,
    page_id: ObjectId,
    plan: &ImagePlan,
) -> Result<(u32, u32, String), String> {
    match plan.format {
        XfaImageFormat::Jpeg => embed_jpeg(document, page_id, plan),
        XfaImageFormat::Png => embed_png(document, page_id, plan),
        XfaImageFormat::Bmp | XfaImageFormat::Gif | XfaImageFormat::Tiff => {
            embed_raster(document, page_id, plan)
        }
        XfaImageFormat::Unknown => Err("image format is not supported; image skipped".to_string()),
    }
}

/// Trim a point value to the shortest exact decimal (`80`, not `80.0000`).
fn point(value: f64) -> String {
    let text = format!("{value:.4}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

/// Emits the image `q/clip/cm/Do/Q` with the rectangle resolved by the
/// shared [image_placement] geometry: the same aspect scaling and
/// `hAlign`/`vAlign` anchoring the painter applies, clipped to the frame.
fn image_ops(plan: &ImagePlan, width: u32, height: u32, resource: &str) -> String {
    let Some(placement) = image_placement(
        plan.frame,
        f64::from(width),
        f64::from(height),
        plan.aspect,
        plan.dpi,
        plan.h_align,
        plan.v_align,
    ) else {
        return String::new();
    };
    format!(
        "q {}{} 0 0 {} {} {} cm /{} Do Q\n",
        torcular_content::xfa_marks::text_clip_ops(plan.frame),
        point(placement.width),
        point(placement.height),
        point(placement.x),
        point(placement.y),
        resource
    )
}

fn plan_text(search: &FontSearch, run: &XfaTextRun) -> Result<TextPlan, String> {
    if run.text.is_empty() || run.font.size <= 0.0 {
        return Err("empty text run".to_string());
    }
    let original = xfa_substitute_face(search, &run.font)
        .ok_or_else(|| format!("no substitute face for {:?}", run.font.family))?;
    // The bundled generic faces (Chrome Sans/Serif) are Type 1 programs and
    // the standard-14 Foxit faces are bare CFF; neither is an OpenType sfnt,
    // so the Type0 subsetter cannot embed them.  Fall back to a bundled sfnt
    // (Liberation) with the same style for the subset; the baseline still
    // uses the painter's face metrics so run positions do not move.
    let face = if original.font_ref().is_some() {
        Arc::clone(&original)
    } else {
        sfnt_fallback(search, run, &original).ok_or_else(|| {
            format!(
                "substitute face {:?} is not an OpenType program and no sfnt fallback exists",
                original.family
            )
        })?
    };
    let Some(font) = face.font_ref() else {
        return Err(format!("fallback face {:?} has no charmap", face.family));
    };
    let charmap = font.charmap();
    // A tab-separated line is emitted as one segment per piece, each at its
    // own dx; the tab itself is never mapped to a glyph.
    let pieces: Vec<(f64, &str)> = if run.text.contains('\t') {
        run.tabs
            .iter()
            .map(|(dx, text)| (*dx, text.as_str()))
            .collect()
    } else {
        vec![(0.0, run.text.as_str())]
    };
    let mut segments = Vec::with_capacity(pieces.len());
    for (dx, text) in pieces {
        let mut old_gids = Vec::with_capacity(text.chars().count());
        for ch in text.chars() {
            match charmap.map(ch) {
                Some(gid) if gid.to_u32() != 0 => old_gids.push(gid.to_u32() as u16),
                _ => {
                    return Err(format!(
                        "glyph {ch:?} is missing from {:?}; run skipped",
                        face.family
                    ))
                }
            }
        }
        segments.push(TextSegment {
            dx,
            old_gids,
            text: text.to_string(),
        });
    }
    // The painter's baseline formula (paint_text): a static draw run uses the
    // ascent normalised to the ascent..descent span, a field keeps the raw
    // ascent; both are relative to the already-centred run box top.
    let span = original.ascent - original.descent;
    let ascent = if run.role == "draw" && span > 0.0 {
        original.ascent / span
    } else if span > 0.0 {
        original.ascent
    } else {
        ASCENT_FACTOR
    };
    Ok(TextPlan {
        font_key: (run.font.family.clone(), run.font.bold, run.font.italic),
        face,
        segments,
        size: run.font.size,
        x: run.origin_x,
        baseline: if run.role == "barcode" {
            run.baseline
        } else {
            run.rect.top - ascent * run.font.size
        },
        color: run.font.color,
        word_spacing: run.word_spacing,
        clip_ops: if run.clip {
            text_clip_ops(run.rect)
        } else {
            String::new()
        },
    })
}

/// An sfnt face with the painter face's broad style, for subsetting when the
/// resolved substitute is a bare Type 1/CFF program.
fn sfnt_fallback(
    search: &FontSearch,
    run: &XfaTextRun,
    original: &SubstituteFont,
) -> Option<Arc<SubstituteFont>> {
    let family = original.family.to_ascii_lowercase();
    let (name, serif, monospace) =
        if family.contains("mono") || family.contains("courier") || family.contains("fixed") {
            ("Liberation Mono", false, true)
        } else if family.contains("serif") || family.contains("times") || family.contains("roman") {
            ("Liberation Serif", true, false)
        } else {
            ("Liberation Sans", false, false)
        };
    let mut request = torcular_content::FontRequest::from_base_font_with_flags(name, None);
    request.family = name.to_string();
    request.bold = run.font.bold;
    request.italic = run.font.italic;
    request.serif = serif;
    request.monospace = monospace;
    search
        .resolve(&request)
        .filter(|face| face.font_ref().is_some())
}

fn media_box(document: &Document, page_id: ObjectId) -> Result<(f64, f64), WriteError> {
    let dict = document
        .get_dictionary(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let value = dict
        .get(b"MediaBox")
        .map_err(|_| WriteError::Edit("page has no /MediaBox".to_string()))?;
    let value = document
        .dereference(value)
        .map(|(_, object)| object)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let array = value
        .as_array()
        .map_err(|_| WriteError::Edit("page /MediaBox is not an array".to_string()))?;
    if array.len() < 4 {
        return Err(WriteError::Edit(
            "page /MediaBox has fewer than four numbers".to_string(),
        ));
    }
    let mut numbers = [0.0f64; 4];
    for (slot, object) in numbers.iter_mut().zip(array.iter()) {
        *slot = document
            .dereference(object)
            .ok()
            .map(|(_, object)| object)
            .and_then(|object| object.as_float().ok())
            .map(f64::from)
            .ok_or_else(|| WriteError::Edit("page /MediaBox has a non-number".to_string()))?;
    }
    Ok((numbers[2] - numbers[0], numbers[3] - numbers[1]))
}

fn guard_page_tree(document: &Document, page_id: ObjectId) -> Result<(), WriteError> {
    let dict = document
        .get_dictionary(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let parent_id = dict
        .get(b"Parent")
        .and_then(Object::as_reference)
        .map_err(|_| WriteError::NotImplemented("XFA page has no /Parent"))?;
    let parent = document
        .get_dictionary(parent_id)
        .map_err(|_| WriteError::NotImplemented("XFA page /Parent is not a dictionary"))?;
    let kids = parent
        .get(b"Kids")
        .and_then(Object::as_array)
        .map_err(|_| WriteError::NotImplemented("XFA page parent has no /Kids array"))?;
    if !kids.contains(&Object::Reference(page_id)) {
        return Err(WriteError::Edit(
            "XFA page is not listed in its parent /Kids".to_string(),
        ));
    }
    Ok(())
}

fn guard_page_geometry(document: &Document, page_id: ObjectId) -> Result<(), WriteError> {
    let dict = document
        .get_dictionary(page_id)
        .map_err(|error| WriteError::Edit(error.to_string()))?;
    let rotate = dict
        .get(b"Rotate")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .and_then(|(_, object)| object.as_i64().ok())
        .unwrap_or(0);
    if rotate % 360 != 0 {
        return Err(WriteError::NotImplemented("rotated XFA placeholder page"));
    }
    let user_unit = dict
        .get(b"UserUnit")
        .ok()
        .and_then(|object| document.dereference(object).ok())
        .and_then(|(_, object)| object.as_float().ok())
        .map(f64::from)
        .unwrap_or(1.0);
    if (user_unit - 1.0).abs() > 1e-6 {
        return Err(WriteError::NotImplemented(
            "XFA placeholder /UserUnit is not 1",
        ));
    }
    Ok(())
}

/// Removes `/NeedsRendering` and `/AcroForm /XFA`; keeps /Fields, /DR, /DA
/// and the page annotations.  Returns true when the XFA packet was removed.
fn flatten(document: &mut Document) -> Result<bool, WriteError> {
    let root = document
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|_| WriteError::Edit("document has no /Root".to_string()))?;
    if let Ok(catalog) = document.get_dictionary_mut(root) {
        catalog.remove(b"NeedsRendering");
    }
    let acroform_id = document
        .get_dictionary(root)
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok())
        .and_then(|object| object.as_reference().ok());
    let mut flattened = false;
    if let Some(acroform_id) = acroform_id {
        if let Ok(acroform) = document.get_dictionary_mut(acroform_id) {
            flattened = acroform.has(b"XFA");
            acroform.remove(b"XFA");
        }
    } else if let Ok(catalog) = document.get_dictionary_mut(root) {
        if let Ok(Object::Dictionary(acroform)) = catalog.get_mut(b"AcroForm") {
            flattened = acroform.has(b"XFA");
            acroform.remove(b"XFA");
        }
    }
    Ok(flattened)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xfa_image::CallbackImageProvider;
    use torcular_content::{paint_xfa_page_with_options, XfaPaintOutcome};
    use torcular_layout::PageBox;
    use torcular_syntax::lopdf::dictionary;

    const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
            <draw name="Banner" x="20pt" y="20pt" w="300pt" h="24pt">
              <border><edge stroke="solid"/></border>
              <font typeface="Helvetica" size="12pt"/>
              <value><text>Furniture</text></value>
            </draw>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Body" x="0pt" y="0pt" w="300pt" h="24pt">
            <font typeface="Helvetica" size="12pt"/>
            <value><text>Body</text></value>
          </draw>
        </subform>
        <subform name="Next" w="576pt" h="756pt">
          <breakBefore targetType="pageArea"/>
        </subform>
      </subform>
    </template>"#;

    fn build(template: &str, placeholder_pages: usize, rotate: i64) -> PdfFile {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        let mut kids = Vec::new();
        for _ in 0..placeholder_pages {
            let page_id = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => Object::Reference(content_id),
                "Resources" => dictionary! {},
                "Rotate" => rotate,
            });
            kids.push(Object::Reference(page_id));
        }
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => placeholder_pages as i64,
            }),
        );
        let template_id =
            document.add_object(Stream::new(dictionary! {}, template.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Reference(template_id),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        PdfFile::from_bytes(bytes)
    }

    fn page_text(document: &Document, page_number: usize, search: &FontSearch) -> String {
        let info = torcular_content::document_info(document).expect("info");
        let page = &info.pages[page_number - 1];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            search,
        );
        interpreter.set_paint_glyphs(false);
        interpreter
            .run_page(document, page.object_id)
            .expect("run page");
        let (layout, _) = interpreter.finish_page();
        layout
            .text_items()
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The pdfium xfa_image_edit fixture: one dynamic XFA page with an
    /// inline base64 mona_lisa.jpg (120x120 RGB).  Its page has no /Contents,
    /// so add the "Please wait..." placeholder stream the writer's fallback
    /// guard expects instead of relaxing that global predicate.
    fn image_fixture() -> PdfFile {
        let input =
            PdfFile::from_bytes(include_bytes!("../tests/fixtures/xfa_image_edit.pdf").to_vec());
        let mut document = input.document().expect("fixture document");
        let page_id = *document.get_pages().values().next().expect("one page");
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        document
            .get_dictionary_mut(page_id)
            .expect("page")
            .set("Contents", Object::Reference(content_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        PdfFile::from_bytes(bytes)
    }

    fn write(input: &PdfFile, options: XfaWriteOptions) -> (PdfFile, XfaWriteReport) {
        let (bytes, report) =
            write_xfa_pages(input, &FontSearch::bundled(), options).expect("write xfa pages");
        (PdfFile::from_bytes(bytes), report)
    }

    #[test]
    fn writes_two_pages_with_text_and_a_subset_font() {
        let input = build(TEMPLATE, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 2);
        assert!(report.flattened);
        let document = output.document().expect("parse output");
        let pages = document.get_pages();
        assert_eq!(pages.len(), 2);
        let search = FontSearch::bundled();
        assert_eq!(page_text(&document, 1, &search), "Furniture Body");
        assert_eq!(page_text(&document, 2, &search), "Furniture");

        let page = document.get_dictionary(*pages.get(&1).unwrap()).unwrap();
        let resources = page
            .get(b"Resources")
            .and_then(Object::as_dict)
            .expect("resources");
        let fonts = resources
            .get(b"Font")
            .and_then(Object::as_dict)
            .expect("font resources");
        let font_id = fonts
            .get(b"XF0")
            .and_then(Object::as_reference)
            .expect("XF0");
        let font = document.get_dictionary(font_id).unwrap();
        assert_eq!(font.get(b"Subtype").unwrap().as_name().unwrap(), b"Type0");
        assert!(font.has(b"ToUnicode"));
        assert!(font.get(b"DescendantFonts").is_ok());
    }

    const JUSTIFY_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Just" x="0pt" y="0pt" w="200pt">
            <font typeface="Helvetica" size="10pt"/>
            <para hAlign="justify"/>
            <value><text>alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#;

    #[test]
    fn justified_line_writes_a_tj_array_that_matches_the_layout() {
        let input = build(JUSTIFY_TEMPLATE, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        // The source layout carries the extra space; the writer must emit the
        // equivalent TJ adjustment, -(word_spacing * 1000 / size).
        let source = input.document().expect("source");
        let source_page = *source.get_pages().values().next().unwrap();
        let pages = torcular_content::layout_xfa_pages(
            &source,
            source_page,
            &FontSearch::bundled(),
            false,
            true,
            false,
        )
        .expect("layout");
        let page = &pages[0];
        let runs: Vec<&XfaTextRun> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .collect();
        assert!(runs.len() > 1, "{runs:?}");
        assert!(runs[0].word_spacing > 0.0, "{runs:?}");
        assert_eq!(runs.last().unwrap().word_spacing, 0.0);

        let document = output.document().expect("parse output");
        let output_page = *document.get_pages().values().next().unwrap();
        let content = String::from_utf8_lossy(&document.get_page_content(output_page)).into_owned();
        assert!(content.contains(" TJ"), "no TJ operator: {content}");
        let adjust = -runs[0].word_spacing * 1000.0 / runs[0].font.size;
        assert!(
            content.contains(&format!("{adjust:.4}")),
            "TJ adjustment {adjust:.4} missing: {content}"
        );

        // Re-read the written page: the TJ adjustment must place the glyphs
        // exactly where the painter puts them, i.e. the first line fills the
        // 200pt box within half a point.
        let info = torcular_content::document_info(&document).expect("info");
        let info_page = &info.pages[0];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            info_page.object_id,
            info_page.index,
            info_page.page_box.clone(),
            &FontSearch::bundled(),
        );
        interpreter.set_paint_glyphs(false);
        interpreter
            .run_page(&document, info_page.object_id)
            .expect("run written page");
        let (layout, _) = interpreter.finish_page();
        let items = layout.text_items();
        let first = items
            .iter()
            .find(|item| item.text.starts_with("alpha"))
            .expect("written first line");
        const SCALE: f64 = 1_000_000.0;
        let (mut left, mut right) = (f64::INFINITY, f64::NEG_INFINITY);
        for index in 0..layout.glyphs.len() {
            let Some(glyph) = layout.glyph(index) else {
                continue;
            };
            let y = glyph.origin.y as f64 / SCALE;
            if (y - first.origin[1]).abs() > 0.5 {
                continue;
            }
            left = left.min(glyph.origin.x as f64 / SCALE);
            right = right.max(glyph.origin.x as f64 / SCALE + glyph.advance.x as f64 / SCALE);
        }
        let span = right - left;
        assert!(
            (span - 200.0).abs() < 0.5,
            "written first line span {span}, painter target 200"
        );
    }

    #[test]
    fn tab_jump_is_written_at_the_layout_stop() {
        // "A\tB" at 20pt: the writer positions the B segment with its own Tm
        // 36pt past A, matching the painter's geometry.
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Tabbed" x="0pt" y="0pt" w="300pt">
            <font typeface="Helvetica" size="20pt"/>
            <value><text>A{tab}B</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#,
            tab = '\t'
        );
        let input = build(&template, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let document = output.document().expect("parse output");
        let output_page = *document.get_pages().values().next().unwrap();
        let content = String::from_utf8_lossy(&document.get_page_content(output_page)).into_owned();
        assert_eq!(
            content.matches("1 0 0 1").count(),
            2,
            "expected two Tm positions: {content}"
        );

        let info = torcular_content::document_info(&document).expect("info");
        let info_page = &info.pages[0];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            info_page.object_id,
            info_page.index,
            info_page.page_box.clone(),
            &FontSearch::bundled(),
        );
        interpreter.set_paint_glyphs(false);
        interpreter
            .run_page(&document, info_page.object_id)
            .expect("run written page");
        let (layout, _) = interpreter.finish_page();
        const SCALE: f64 = 1_000_000.0;
        let (mut left, mut right) = (f64::INFINITY, f64::NEG_INFINITY);
        for index in 0..layout.glyphs.len() {
            let Some(glyph) = layout.glyph(index) else {
                continue;
            };
            let x = glyph.origin.x as f64 / SCALE;
            left = left.min(x);
            right = right.max(x);
        }
        assert!(
            (right - left - 36.0).abs() < 0.5,
            "written B pen at {right}, A at {left}: gap {}",
            right - left
        );
    }

    #[test]
    fn right_tab_stop_is_written_at_the_layout_position() {
        // "A\tB" at 20pt with a right stop at 72: the writer puts B's Tm 62pt
        // after A (B is 10pt wide), matching the painter and layout.
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Tabbed" x="0pt" y="0pt" w="300pt">
            <font typeface="Helvetica" size="20pt"/>
            <para tabStops="right 72pt"/>
            <value><text>A{tab}B</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#,
            tab = '\t'
        );
        let input = build(&template, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let document = output.document().expect("parse output");
        let info = torcular_content::document_info(&document).expect("info");
        let info_page = &info.pages[0];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            info_page.object_id,
            info_page.index,
            info_page.page_box.clone(),
            &FontSearch::bundled(),
        );
        interpreter.set_paint_glyphs(false);
        interpreter
            .run_page(&document, info_page.object_id)
            .expect("run written page");
        let (layout, _) = interpreter.finish_page();
        const SCALE: f64 = 1_000_000.0;
        let (mut left, mut right_edge) = (f64::INFINITY, f64::NEG_INFINITY);
        for index in 0..layout.glyphs.len() {
            let Some(glyph) = layout.glyph(index) else {
                continue;
            };
            let x = glyph.origin.x as f64 / SCALE;
            let advance = glyph.advance.x as f64 / SCALE;
            left = left.min(x);
            right_edge = right_edge.max(x + advance);
        }
        // B ends on the 72pt stop even though its real face is wider than the
        // layout's approximate 10pt.
        assert!(
            (right_edge - left - 72.0).abs() < 0.5,
            "written line right edge {right_edge}, A at {left}: span {}",
            right_edge - left
        );
    }

    /// Ten 20pt draws in a 100pt content area: five per page, no split.
    fn paginated_template() -> String {
        let draws: String = (1..=10)
            .map(|index| {
                format!(
                    r#"<draw name="L{index}" w="300pt" h="20pt"><font typeface="Helvetica" size="10pt"/><value><text>Line {index}</text></value></draw>"#
                )
            })
            .collect();
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="100pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="100pt">{draws}</subform>
      </subform>
    </template>"#
        )
    }

    #[test]
    fn body_overflow_writes_a_second_page_with_extractable_text() {
        let template = paginated_template();
        let input = build(&template, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 2, "warnings: {:?}", report.warnings);
        let document = output.document().expect("parse output");
        assert_eq!(document.get_pages().len(), 2);
        let search = FontSearch::bundled();
        assert_eq!(
            page_text(&document, 1, &search),
            "Line 1 Line 2 Line 3 Line 4 Line 5"
        );
        assert_eq!(
            page_text(&document, 2, &search),
            "Line 6 Line 7 Line 8 Line 9 Line 10"
        );
    }

    #[test]
    fn border_mark_is_written() {
        let input = build(TEMPLATE, 1, 0);
        let (output, _) = write(&input, XfaWriteOptions::default());
        let document = output.document().expect("parse output");
        let pages = document.get_pages();
        let page = document.get_dictionary(*pages.get(&1).unwrap()).unwrap();
        let content = document.get_page_content(*pages.get(&1).unwrap());
        assert!(
            content.windows(2).any(|w| w == b"re"),
            "border rectangle missing: {}",
            String::from_utf8_lossy(&content)
        );
        assert!(
            content.windows(2).any(|w| w == b"Tj"),
            "text show operator missing"
        );
        // Page 1 keeps its object, so /Annots (when present) survives.
        assert!(page.get(b"Type").is_ok());
    }

    #[test]
    fn flatten_removes_needs_rendering_and_xfa() {
        let input = build(TEMPLATE, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(report.flattened);
        let document = output.document().expect("parse output");
        let catalog = document.catalog().expect("catalog");
        assert!(!catalog.has(b"NeedsRendering"));
        let acroform_id = catalog
            .get(b"AcroForm")
            .and_then(Object::as_reference)
            .expect("AcroForm");
        let acroform = document.get_dictionary(acroform_id).unwrap();
        assert!(!acroform.has(b"XFA"));
        assert!(acroform.has(b"Fields"));
    }

    #[test]
    fn keep_xfa_keeps_the_packet() {
        let input = build(TEMPLATE, 1, 0);
        let options = XfaWriteOptions {
            keep_xfa: true,
            ..XfaWriteOptions::default()
        };
        let (output, report) = write(&input, options);
        assert!(!report.flattened);
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("keep-xfa")));
        let document = output.document().expect("parse output");
        let catalog = document.catalog().expect("catalog");
        assert!(catalog.has(b"NeedsRendering"));
        let acroform_id = catalog
            .get(b"AcroForm")
            .and_then(Object::as_reference)
            .expect("AcroForm");
        let acroform = document.get_dictionary(acroform_id).unwrap();
        assert!(acroform.has(b"XFA"));
    }

    #[test]
    fn two_placeholder_pages_are_not_implemented() {
        let input = build(TEMPLATE, 2, 0);
        let error = write_xfa_pages(&input, &FontSearch::bundled(), XfaWriteOptions::default())
            .expect_err("two placeholder pages must be refused");
        assert!(matches!(error, WriteError::NotImplemented(_)), "{error:?}");
    }

    #[test]
    fn rotated_placeholder_is_not_implemented() {
        let input = build(TEMPLATE, 1, 90);
        let error = write_xfa_pages(&input, &FontSearch::bundled(), XfaWriteOptions::default())
            .expect_err("rotated page must be refused");
        assert!(matches!(error, WriteError::NotImplemented(_)), "{error:?}");
    }

    #[test]
    fn missing_glyph_skips_the_run_with_a_warning() {
        let template = TEMPLATE.replace("Furniture", "A中B");
        let input = build(&template, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("missing")),
            "warnings: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let search = FontSearch::bundled();
        // The unencodable furniture run is skipped; the body run still paints.
        assert_eq!(page_text(&document, 1, &search), "Body");
        assert_eq!(page_text(&document, 2, &search), "");
    }

    /// The written page's display list, i.e. what a renderer sees.
    fn written_display_list(
        document: &Document,
        page_number: usize,
        search: &FontSearch,
    ) -> torcular_render::DisplayList {
        let info = torcular_content::document_info(document).expect("info");
        let page = &info.pages[page_number - 1];
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            document,
            page.object_id,
            page.index,
            page.page_box.clone(),
            search,
        );
        interpreter.set_paint_glyphs(false);
        interpreter
            .run_page(document, page.object_id)
            .expect("run page");
        let (_, display_list) = interpreter.finish_page();
        display_list
    }

    /// Path bboxes (1/1e6 pt) from a page's content stream.
    fn path_ops(
        document: &Document,
        page_number: usize,
        search: &FontSearch,
    ) -> Vec<(i64, i64, i64, i64)> {
        collect_paths(&written_display_list(document, page_number, search))
    }

    fn raster(list: &torcular_render::DisplayList) -> Vec<u8> {
        let viewport =
            torcular_render::Viewport::from_page_box(&torcular_layout::PageBox::default(), 72.0);
        torcular_render::render(list, &viewport)
            .expect("render")
            .data()
            .to_vec()
    }

    fn dark_pixels(rgba: &[u8]) -> usize {
        rgba.chunks(4).filter(|pixel| pixel[0] < 128).count()
    }

    /// Bar paths only: the human-readable label adds a white strip and glyph
    /// paths whose device-hinted outlines differ slightly between the painter
    /// and the embedded subset.
    fn bar_paths(paths: &[(i64, i64, i64, i64)]) -> Vec<(i64, i64, i64, i64)> {
        paths
            .iter()
            .copied()
            .filter(|(_, bottom, _, top)| top - bottom == 40_000_000)
            .collect()
    }

    fn collect_paths(list: &torcular_render::DisplayList) -> Vec<(i64, i64, i64, i64)> {
        list.ops
            .iter()
            .filter_map(|op| match op {
                torcular_render::DrawOp::Path { bbox, .. } => {
                    Some((bbox.left, bbox.bottom, bbox.right, bbox.top))
                }
                _ => None,
            })
            .collect()
    }

    /// The painter's own display list for the placeholder page (renderer
    /// direct), i.e. what a plain `torcular render` draws.
    fn painter_display_list(input: &PdfFile, search: &FontSearch) -> torcular_render::DisplayList {
        let document = input.document().expect("parse input");
        let page_id = *document.get_pages().values().next().expect("one page");
        torcular_content::layout_xfa_page(
            &document,
            page_id,
            1,
            &torcular_layout::PageBox::default(),
            search,
            true,
        )
        .expect("layout")
        .expect("xfa page")
        .display_list
    }

    fn painter_paths(input: &PdfFile, search: &FontSearch) -> Vec<(i64, i64, i64, i64)> {
        collect_paths(&painter_display_list(input, search))
    }

    /// Painter display list with fixed-h wrapping switched off, so a single
    /// over-long token stays on one line and has to be clipped horizontally.
    fn painter_display_list_no_wrap(
        input: &PdfFile,
        search: &FontSearch,
    ) -> torcular_render::DisplayList {
        let document = input.document().expect("parse input");
        let page_id = *document.get_pages().values().next().expect("one page");
        let mut interpreter = torcular_content::Interpreter::for_page_with_search(
            &document,
            page_id,
            1,
            PageBox::default(),
            search,
        );
        interpreter.set_paint_glyphs(true);
        let outcome = paint_xfa_page_with_options(
            &mut interpreter,
            &document,
            page_id,
            1,
            search,
            false,
            false,
            false,
        );
        assert!(matches!(outcome, XfaPaintOutcome::Painted { .. }));
        let (_, list) = interpreter.finish_page();
        list
    }

    /// Ink bounding box in device pixels, `(left, top, right, bottom)` with an
    /// exclusive right/bottom.  A pixel counts as ink when any RGB channel is
    /// below 250; the raster's paper is opaque white.
    fn ink_bbox(rgba: &[u8]) -> (usize, usize, usize, usize) {
        let width = 612usize;
        let mut box_ = (width, 792, 0usize, 0usize);
        for (index, pixel) in rgba.chunks(4).enumerate() {
            if pixel[0] < 250 || pixel[1] < 250 || pixel[2] < 250 {
                let x = index % width;
                let y = index / width;
                box_.0 = box_.0.min(x);
                box_.1 = box_.1.min(y);
                box_.2 = box_.2.max(x + 1);
                box_.3 = box_.3.max(y + 1);
            }
        }
        box_
    }

    fn sorted(mut paths: Vec<(i64, i64, i64, i64)>) -> Vec<(i64, i64, i64, i64)> {
        paths.sort_unstable();
        paths
    }

    /// A template whose body is just the supplied widget XML.
    fn widget_template(fields: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">{fields}</subform>
      </subform>
    </template>"#
        )
    }

    fn qr_field(box_size: &str, value: &str) -> String {
        format!(
            r#"<field name="QR1" x="100pt" y="100pt" w="{box_size}" h="{box_size}" access="readOnly">
            <ui><barcode type="QRCode" dataLength="100" moduleWidth="0.0167in"
                         moduleHeight="0.0167in" errorCorrectionLevel="1"/></ui>
            <value><text>{value}</text></value>
          </field>"#
        )
    }

    fn pdf417_field() -> String {
        r#"<field name="PDF417" x="220pt" y="100pt" w="189pt" h="72pt" access="readOnly">
            <ui><barcode type="pdf417" dataLength="100" moduleWidth="0.0133in"
                        moduleHeight="0.02661in" errorCorrectionLevel="5"/></ui>
            <value><text>1234567890</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn barcode_modules_match_the_painter() {
        let fields = format!("{}{}", qr_field("72pt", "1234567890"), pdf417_field());
        let input = build(&widget_template(&fields), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        // QR modules plus the PDF417 grid: all rectangular module fills.
        assert!(actual.len() > 100, "too few module paths: {}", actual.len());
        assert_eq!(actual, expected, "writer and painter modules differ");
        let page_id = *document.get_pages().values().next().expect("one page");
        let content = document.get_page_content(page_id);
        let text = String::from_utf8_lossy(&content);
        assert!(text.matches(" re f Q").count() > 100);
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn code128c_field() -> String {
        r#"<field name="Code128C" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="code128C" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>123456</text></value>
          </field>"#
            .to_string()
    }

    fn code128_field() -> String {
        r#"<field name="Code128" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="code128" dataLength="100" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>123456</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn code128c_bars_match_the_painter() {
        let input = build(&widget_template(&code128c_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol = torcular_content::xfa_code128::encode_c("123456").expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    #[test]
    fn code128_bars_match_the_painter() {
        let input = build(&widget_template(&code128_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol = torcular_content::xfa_code128::encode("123456").expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn code39_field() -> String {
        r#"<field name="Code39" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="code3Of9" wideNarrowRatio="2" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>abc-123</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn code39_bars_match_the_painter() {
        let input = build(&widget_template(&code39_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol = torcular_content::xfa_code39::encode_with_ratio("ABC-123", 2).expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    #[test]
    fn barcode_label_rasterises_in_both_outputs() {
        let input = build(&widget_template(&code128_field()), 1, 0);
        let search = FontSearch::bundled();
        let painter = raster(&painter_display_list(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let written = raster(&written_display_list(&document, 1, &search));

        // Locate the widget through the same layout the writer uses; the
        // output page is no longer the XFA placeholder, so read the input.
        let source = input.document().expect("parse input");
        let page_id = *source.get_pages().values().next().expect("one page");
        let layout =
            torcular_content::layout_xfa_pages(&source, page_id, &search, false, false, false)
                .expect("xfa pages");
        let field = layout[0]
            .items
            .iter()
            .find(|item| item.kind == torcular_xfa::layout::XfaItemKind::Barcode)
            .expect("barcode item")
            .rect;
        let width = 612usize;
        let height = 792usize;
        assert_eq!(painter.len(), width * height * 4);
        let dark_in = |rgba: &[u8], x0: usize, x1: usize, y0: usize, y1: usize| {
            let mut dark = 0;
            for y in y0..y1 {
                for x in x0..x1 {
                    if rgba[(y * width + x) * 4] < 128 {
                        dark += 1;
                    }
                }
            }
            dark
        };
        // PDF y grows up, raster rows grow down; the label strip is the
        // bottom font_size+1 points of the widget.
        let strip_top = (f64::from(height as u32) - field.bottom - 11.0).floor() as usize;
        let strip_bottom = (f64::from(height as u32) - field.bottom).floor() as usize;
        let x0 = field.left.floor() as usize;
        let x1 = field.right.ceil() as usize;
        let painted_label = dark_in(&painter, x0, x1, strip_top, strip_bottom);
        let written_label = dark_in(&written, x0, x1, strip_top, strip_bottom);
        assert!(painted_label > 5, "no painter label text: {painted_label}");
        assert!(written_label > 5, "no written label text: {written_label}");
        // The white strip replaces the bars, so only the glyphs stay dark;
        // a full 11 pt bar block would be roughly (x1 - x0) * 11 pixels.
        assert!(
            painted_label < 1500,
            "painter strip not cleared: {painted_label}"
        );
        assert!(
            written_label < 1500,
            "writer strip not cleared: {written_label}"
        );
        // Bars above the strip are untouched in both outputs.
        let bars_top = (f64::from(height as u32) - field.top).floor() as usize;
        assert!(dark_in(&painter, x0, x1, bars_top + 5, strip_top - 5) > 500);
        assert!(dark_in(&written, x0, x1, bars_top + 5, strip_top - 5) > 500);
    }

    fn code39_checksum_field() -> String {
        r#"<field name="Code39C" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="code3Of9" checksum="auto" wideNarrowRatio="2"
                        moduleWidth="0.0167in" moduleHeight="0.0167in"/></ui>
            <value><text>abc-123</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn code39_checksum_bars_match_the_painter() {
        let input = build(&widget_template(&code39_checksum_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol =
            torcular_content::xfa_code39::encode_with_options("abc-123", 2, true).expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn code2of5_field(kind: &str, value: &str) -> String {
        format!(
            r#"<field name="Code25" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="{kind}" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>{value}</text></value>
          </field>"#
        )
    }

    #[test]
    fn non_interleaved_2of5_bars_match_the_painter() {
        let cases = [
            (
                "code2Of5Standard",
                "1234",
                torcular_content::xfa_code2of5::encode_standard("1234").expect("encode"),
            ),
            (
                "code2Of5Industrial",
                "12345",
                torcular_content::xfa_code2of5::encode_industrial("12345").expect("encode"),
            ),
            (
                "code2Of5Matrix",
                "1234",
                torcular_content::xfa_code2of5::encode_matrix("1234").expect("encode"),
            ),
        ];
        for (kind, value, symbol) in cases {
            let input = build(&widget_template(&code2of5_field(kind, value)), 1, 0);
            let search = FontSearch::bundled();
            let expected = sorted(painter_paths(&input, &search));
            let (output, report) = write(&input, XfaWriteOptions::default());
            assert_eq!(report.pages, 1, "{kind}");
            let document = output.document().expect("parse output");

            let actual = sorted(path_ops(&document, 1, &search));
            let bars = bar_paths(&actual);
            assert_eq!(
                bars.len(),
                (0..symbol.width())
                    .filter(|index| symbol.is_dark(*index))
                    .count(),
                "{kind}: one bar path per dark module"
            );
            assert_eq!(
                bars,
                bar_paths(&expected),
                "{kind}: writer and painter bars differ"
            );
            assert!(
                !report
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("barcode")),
                "{kind} warnings: {:?}",
                report.warnings
            );
        }
    }

    fn ean13_short_field() -> String {
        r#"<field name="EAN13Short" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="ean13" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>123</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn ean13_short_value_bars_match_the_painter() {
        let input = build(&widget_template(&ean13_short_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol = torcular_content::xfa_ean::encode("123").expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn ean13_field() -> String {
        r#"<field name="EAN13" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="ean13" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>1234567890128</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn ean13_bars_match_the_painter() {
        let input = build(&widget_template(&ean13_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol = torcular_content::xfa_ean::encode("1234567890128").expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn codabar_field() -> String {
        r#"<field name="Codabar" x="100pt" y="100pt" w="200pt" h="40pt" access="readOnly">
            <ui><barcode type="codabar" startChar="N" endChar="*" moduleWidth="0.0167in"
                        moduleHeight="0.0167in"/></ui>
            <value><text>987</text></value>
          </field>"#
            .to_string()
    }

    #[test]
    fn codabar_bars_match_the_painter() {
        let input = build(&widget_template(&codabar_field()), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert_eq!(report.pages, 1);
        let document = output.document().expect("parse output");

        let actual = sorted(path_ops(&document, 1, &search));
        let symbol =
            torcular_content::xfa_codabar::encode_with("987", 'B', 'C', 2).expect("encode");
        let bars = bar_paths(&actual);
        assert_eq!(
            bars.len(),
            (0..symbol.width())
                .filter(|index| symbol.is_dark(*index))
                .count(),
            "one bar path per dark module"
        );
        assert_eq!(bars, bar_paths(&expected), "writer and painter bars differ");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("barcode")),
            "warnings: {:?}",
            report.warnings
        );
    }

    fn checked_check_box(mark: &str) -> String {
        format!(
            r#"<field name="Check1" x="20pt" y="120pt" w="20pt" h="20pt" access="readOnly">
            <ui><checkButton mark="{mark}"><border><edge stroke="lowered"/></border></checkButton></ui>
            <items><text>on</text></items>
            <value><text>on</text></value>
          </field>"#
        )
    }

    #[test]
    fn check_mark_matches_the_painter() {
        let input = build(&widget_template(&checked_check_box("check")), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("special UI")),
            "warnings: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let actual = sorted(path_ops(&document, 1, &search));
        assert!(!actual.is_empty(), "check mark must paint a path");
        assert_eq!(actual, expected, "writer and painter check marks differ");
    }

    #[test]
    fn empty_qr_value_warns_and_paints_nothing() {
        let input = build(&widget_template(&qr_field("72pt", "")), 1, 0);
        let search = FontSearch::bundled();
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("has no value")),
            "warnings: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        assert!(path_ops(&document, 1, &search).is_empty());
    }

    #[test]
    fn tiny_qr_field_warns_instead_of_panicking() {
        let input = build(&widget_template(&qr_field("8pt", "1234567890")), 1, 0);
        let search = FontSearch::bundled();
        let expected = sorted(painter_paths(&input, &search));
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("too small")),
            "warnings: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let actual = sorted(path_ops(&document, 1, &search));
        assert_eq!(actual, expected);
    }

    #[test]
    fn writer_raster_matches_the_painter_raster() {
        let fields = format!(
            "{}{}{}",
            qr_field("72pt", "1234567890"),
            pdf417_field(),
            checked_check_box("check")
        );
        let input = build(&widget_template(&fields), 1, 0);
        let search = FontSearch::bundled();
        let expected = raster(&painter_display_list(&input, &search));

        let (output, _) = write(&input, XfaWriteOptions::default());
        let document = output.document().expect("parse output");
        let actual = raster(&written_display_list(&document, 1, &search));

        let expected_dark = dark_pixels(&expected);
        let actual_dark = dark_pixels(&actual);
        assert!(actual_dark > 500, "too few dark pixels: {actual_dark}");
        assert_eq!(
            actual_dark, expected_dark,
            "dark pixel count differs: writer {actual_dark} vs painter {expected_dark}"
        );
        assert!(
            actual == expected,
            "writer raster differs from the painter raster"
        );
    }

    /// A 100pt-wide draw with explicit h and 36 unbreakable 12pt `W`s: the
    /// line wants ~400pt, so it must be clipped at the draw box instead of
    /// painting over the rest of the page.
    const CLIP_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <draw name="Wide" x="20pt" y="20pt" w="100pt" h="40pt">
            <font typeface="Helvetica" size="12pt"/>
            <value><text>WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW</text></value>
          </draw>
        </subform>
      </subform>
    </template>"#;

    #[test]
    fn fixed_h_token_clips_at_the_box_in_both_painter_and_writer() {
        let input = build(CLIP_TEMPLATE, 1, 0);
        let search = FontSearch::bundled();
        let expected = raster(&painter_display_list_no_wrap(&input, &search));
        let (output, _) = write(
            &input,
            XfaWriteOptions {
                wrap_fixed: false,
                ..XfaWriteOptions::default()
            },
        );
        let document = output.document().expect("parse output");
        let actual = raster(&written_display_list(&document, 1, &search));

        let expected_box = ink_bbox(&expected);
        let actual_box = ink_bbox(&actual);
        // The draw box is x 38..138, y 38..50 in device points at 72 dpi.
        assert!(
            expected_box.0 < 100,
            "no ink inside the box: {expected_box:?}"
        );
        assert!(actual_box.0 < 100, "no ink inside the box: {actual_box:?}");
        assert!(
            expected_box.2 <= 139,
            "painter paints past the 100pt box: {expected_box:?}"
        );
        assert!(
            actual_box.2 <= 139,
            "writer paints past the 100pt box: {actual_box:?}"
        );
        for (a, b) in [
            expected_box.0,
            expected_box.1,
            expected_box.2,
            expected_box.3,
        ]
        .into_iter()
        .zip([actual_box.0, actual_box.1, actual_box.2, actual_box.3])
        {
            assert!(
                a.abs_diff(b) <= 2,
                "painter {expected_box:?} vs writer {actual_box:?}"
            );
        }

        // The writer emits the clip as a real PDF clipping path.
        let page = document
            .get_dictionary(*document.get_pages().get(&1).unwrap())
            .unwrap();
        let content_id = page
            .get(b"Contents")
            .unwrap()
            .as_reference()
            .expect("contents");
        let stream = document
            .get_object(content_id)
            .and_then(Object::as_stream)
            .expect("content stream");
        let content =
            String::from_utf8_lossy(&stream.get_plain_content().expect("plain")).into_owned();
        assert!(content.contains(" re W n "), "no clip operator: {content}");
    }

    #[test]
    fn inline_base64_jpeg_becomes_a_dctdecode_image_xobject() {
        let input = image_fixture();
        let search = FontSearch::bundled();
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "{:?}",
            report.warnings
        );

        // The layout decoded the template's base64 content to the exact JPEG.
        let source = input.document().expect("source");
        let source_page = *source.get_pages().values().next().expect("page");
        let layouts =
            torcular_content::layout_xfa_pages(&source, source_page, &search, false, true, true)
                .expect("layout");
        let expected = layouts[0]
            .items
            .iter()
            .find_map(
                |item| match item.image.as_ref().map(|image| &image.source) {
                    Some(XfaImageSource::Inline(data)) => Some(data.as_ref().clone()),
                    _ => None,
                },
            )
            .expect("layout image");
        assert_eq!(expected.len(), 6167);
        assert_eq!(&expected[..3], &[0xFF, 0xD8, 0xFF]);

        let document = output.document().expect("parse output");
        let page_id = *document.get_pages().values().next().expect("page");
        let page = document.get_dictionary(page_id).expect("page dict");
        let resources = page
            .get(b"Resources")
            .and_then(|object| document.dereference(object))
            .map(|(_, object)| object)
            .and_then(Object::as_dict)
            .expect("resources");
        let xobjects = resources
            .get(b"XObject")
            .and_then(|object| document.dereference(object))
            .map(|(_, object)| object)
            .and_then(Object::as_dict)
            .expect("xobjects");
        assert_eq!(xobjects.len(), 1, "exactly one image XObject");
        let (name, object) = xobjects.iter().next().expect("one xobject");
        assert_eq!(name.as_slice(), b"XFI0");
        let image_id = object.as_reference().expect("image reference");
        let image = document
            .get_object(image_id)
            .and_then(Object::as_stream)
            .expect("image stream");
        let dict = &image.dict;
        assert_eq!(
            dict.get(b"Subtype")
                .and_then(Object::as_name)
                .expect("subtype"),
            b"Image"
        );
        assert_eq!(
            dict.get(b"Width").and_then(Object::as_i64).expect("width"),
            120
        );
        assert_eq!(
            dict.get(b"Height")
                .and_then(Object::as_i64)
                .expect("height"),
            120
        );
        assert_eq!(
            dict.get(b"ColorSpace")
                .and_then(Object::as_name)
                .expect("colorspace"),
            b"DeviceRGB"
        );
        assert_eq!(
            dict.get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .expect("bits"),
            8
        );
        assert_eq!(
            dict.get(b"Filter")
                .and_then(Object::as_name)
                .expect("filter"),
            b"DCTDecode"
        );
        assert_eq!(image.content, expected, "stream is the original JPEG bytes");

        let content_id = page
            .get(b"Contents")
            .and_then(Object::as_reference)
            .expect("contents");
        let content = document
            .get_object(content_id)
            .and_then(Object::as_stream)
            .expect("content stream")
            .get_plain_content()
            .expect("plain content");
        let content = String::from_utf8_lossy(&content).into_owned();
        assert!(
            content.contains("80 0 0 80 18 694 cm"),
            "fit matrix missing: {content}"
        );
        assert!(content.contains("/XFI0 Do"), "image Do missing: {content}");

        // Rendered geometry: the 120x120 image covers (18,18)-(97,97),
        // matching the pdfium golden's ink bbox.
        let rgba = raster(&written_display_list(&document, 1, &search));
        assert_eq!(ink_bbox(&rgba), (18, 18, 98, 98));
    }

    /// A dynamic-XFA template whose only body item is an `href` image, so the
    /// bytes can only come from an [ImageProvider].
    fn href_template(href: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="18pt" y="18pt" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="ImageField" x="18pt" y="18pt" w="80pt" h="80pt">
            <ui><imageEdit data="embed"/></ui>
            <value><image contentType="image/jpg" aspect="fit" href="{href}"/></value>
          </field>
        </subform>
      </subform>
    </template>"#
        )
    }

    /// The fixture's inline mona_lisa.jpg, reused as the bytes a host
    /// callback would hand back for an href.
    fn fixture_jpeg() -> Vec<u8> {
        let input = image_fixture();
        let source = input.document().expect("source");
        let source_page = *source.get_pages().values().next().expect("page");
        let layouts = torcular_content::layout_xfa_pages(
            &source,
            source_page,
            &FontSearch::bundled(),
            false,
            true,
            true,
        )
        .expect("layout");
        layouts[0]
            .items
            .iter()
            .find_map(
                |item| match item.image.as_ref().map(|image| &image.source) {
                    Some(XfaImageSource::Inline(data)) => Some(data.as_ref().clone()),
                    _ => None,
                },
            )
            .expect("inline jpeg")
    }

    #[test]
    fn callback_provider_embeds_an_href_jpeg() {
        let input = build(&href_template("mona.jpg"), 1, 0);
        let jpeg = fixture_jpeg();
        let expected = jpeg.clone();
        let provider = CallbackImageProvider::new(move |href: &str| {
            assert_eq!(href, "mona.jpg");
            Ok(jpeg.clone())
        });
        let (bytes, report) = write_xfa_pages_with_provider(
            &input,
            &FontSearch::bundled(),
            XfaWriteOptions::default(),
            &provider,
        )
        .expect("write with callback provider");
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "{:?}",
            report.warnings
        );

        let output = PdfFile::from_bytes(bytes);
        let document = output.document().expect("output document");
        let xobjects = page_xobjects(&document);
        assert_eq!(xobjects.len(), 1, "exactly one image XObject: {xobjects:?}");
        let (name, object) = xobjects.iter().next().expect("one xobject");
        assert_eq!(name.as_slice(), b"XFI0");
        let image_id = object.as_reference().expect("image reference");
        let image = document
            .get_object(image_id)
            .and_then(Object::as_stream)
            .expect("image stream");
        assert_eq!(
            image.dict.get(b"Filter").and_then(Object::as_name).unwrap(),
            b"DCTDecode"
        );
        assert_eq!(
            image.dict.get(b"Width").and_then(Object::as_i64).unwrap(),
            120
        );
        assert_eq!(
            image.dict.get(b"Height").and_then(Object::as_i64).unwrap(),
            120
        );
        // The provider's bytes are embedded verbatim, not re-encoded.
        assert_eq!(image.content.as_slice(), expected.as_slice());
    }

    #[test]
    fn default_provider_warns_on_href_and_embeds_nothing() {
        let input = build(&href_template("mona.jpg"), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("needs an image provider")),
            "{:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        assert!(
            page_xobjects(&document).is_empty(),
            "skipped image must leave no /XObject"
        );
    }

    #[test]
    fn callback_provider_refuses_a_file_href() {
        let input = build(&href_template("file:///etc/passwd"), 1, 0);
        let provider = CallbackImageProvider::new(|_: &str| -> Result<Vec<u8>, String> {
            panic!("the host must not resolve a file: href")
        });
        let (bytes, report) = write_xfa_pages_with_provider(
            &input,
            &FontSearch::bundled(),
            XfaWriteOptions::default(),
            &provider,
        )
        .expect("write");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("scheme") && warning.contains("image skipped")),
            "{:?}",
            report.warnings
        );
        let output = PdfFile::from_bytes(bytes);
        let document = output.document().expect("document");
        assert!(page_xobjects(&document).is_empty());
    }

    // A 4x4 8-bit RGB PNG (filter 0 on every scanline): the top two rows are
    // red, the bottom two blue.  The long flat runs keep the Flate stream
    // well under Stream::compress's 19-byte saving threshold, while a
    // transpose or row flip still changes the bytes, so the exact-pixel
    // assertion pins orientation.  Inline so the test builds no files and
    // exercises the exact base64 -> layout -> writer path the XFA template
    // uses.
    const PNG_RGB_4X4: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR42mP4z8AARwwoHDQuggMAnqMP8QyY6uUAAAAASUVORK5CYII=";

    /// A minimal dynamic-XFA template whose only body item is an inline
    /// base64 image.  `build` adds the placeholder page the writer's global
    /// fallback guard expects, so this does not relax `page_is_xfa_fallback`.
    fn png_template(content_type: &str, base64: &str) -> String {
        png_template_aspect(content_type, "fit", base64)
    }

    fn png_template_aspect(content_type: &str, aspect: &str, base64: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="18pt" y="18pt" w="576pt" h="756pt"/>
            <medium short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="ImageField" x="18pt" y="18pt" w="80pt" h="80pt">
            <ui><imageEdit data="embed"/></ui>
            <value><image contentType="{content_type}" aspect="{aspect}" transferEncoding="base64">{base64}</image></value>
          </field>
        </subform>
      </subform>
    </template>"#
        )
    }

    /// The page's /Resources/XObject dictionary, empty when the writer added
    /// no image (a skipped image must not leave a resource behind).
    fn page_xobjects(document: &Document) -> Dictionary {
        let page_id = *document.get_pages().values().next().expect("one page");
        let page = document.get_dictionary(page_id).expect("page dict");
        page.get(b"Resources")
            .ok()
            .and_then(|object| document.dereference(object).ok())
            .map(|(_, object)| object)
            .and_then(|object| object.as_dict().ok())
            .and_then(|resources| resources.get(b"XObject").ok())
            .and_then(|object| document.dereference(object).ok())
            .map(|(_, object)| object)
            .and_then(|object| object.as_dict().ok())
            .cloned()
            .unwrap_or_default()
    }

    /// The only image XObject, asserting there is exactly one.
    #[cfg(any(
        feature = "image-png",
        feature = "image-bmp",
        feature = "image-gif",
        feature = "image-tiff"
    ))]
    fn only_image(document: &Document) -> (Vec<u8>, &Stream) {
        let xobjects = page_xobjects(document);
        assert_eq!(xobjects.len(), 1, "exactly one image XObject: {xobjects:?}");
        let (name, object) = xobjects.iter().next().expect("one xobject");
        let id = object.as_reference().expect("image reference");
        let stream = document
            .get_object(id)
            .and_then(Object::as_stream)
            .expect("image stream");
        (name.to_vec(), stream)
    }

    #[cfg(not(feature = "image-png"))]
    #[test]
    fn inline_png_without_feature_warns_and_skips() {
        let input = build(&png_template("image/png", PNG_RGB_4X4), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")
                    && warning.contains("requires the image-png feature")),
            "expected the feature gate warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        assert!(
            page_xobjects(&document).is_empty(),
            "a skipped PNG must not add an image XObject"
        );
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn inline_rgb_png_becomes_a_flate_image_xobject() {
        let input = build(&png_template("image/png", PNG_RGB_4X4), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );

        let document = output.document().expect("parse output");
        let (name, image) = only_image(&document);
        assert_eq!(name.as_slice(), b"XFI0");
        let dict = &image.dict;
        assert_eq!(
            dict.get(b"Subtype")
                .and_then(Object::as_name)
                .expect("subtype"),
            b"Image"
        );
        assert_eq!(
            dict.get(b"Width").and_then(Object::as_i64).expect("width"),
            4
        );
        assert_eq!(
            dict.get(b"Height")
                .and_then(Object::as_i64)
                .expect("height"),
            4
        );
        assert_eq!(
            dict.get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .expect("bits"),
            8
        );
        assert_eq!(
            dict.get(b"ColorSpace")
                .and_then(Object::as_name)
                .expect("colorspace"),
            b"DeviceRGB"
        );
        // The stream must decode to exactly the source pixels, not a
        // resampled or palette-expanded buffer.
        let mut expected = Vec::new();
        for y in 0..4u32 {
            for _ in 0..4u32 {
                expected.extend(if y < 2 { [255, 0, 0] } else { [0, 0, 255] });
            }
        }
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            expected,
            "stream pixels differ from the encoded 4x4 RGB image"
        );
        assert_eq!(
            dict.get(b"Filter").and_then(Object::as_name).ok(),
            Some(&b"FlateDecode"[..]),
            "image dictionary: {dict:?}"
        );

        let page_id = *document.get_pages().values().next().expect("page");
        let content = String::from_utf8_lossy(&document.get_page_content(page_id)).into_owned();
        assert!(
            content.contains("80 0 0 80"),
            "fit matrix missing: {content}"
        );
        assert!(content.contains("/XFI0 Do"), "image Do missing: {content}");
    }

    /// Base64 encoder for the inline-image fixtures; the template path only
    /// accepts `transferEncoding="base64"`.
    #[cfg(any(feature = "image-bmp", feature = "image-gif", feature = "image-tiff"))]
    fn base64(data: &[u8]) -> String {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(TABLE[(n >> 18) as usize & 63] as char);
            out.push(TABLE[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    /// The 4x4 RGB sample order shared by the BMP, GIF and palette TIFF
    /// fixtures; the writer must embed exactly these bytes.
    #[cfg(any(feature = "image-bmp", feature = "image-gif", feature = "image-tiff"))]
    const RGB_4X4_SAMPLES: [u8; 48] = [
        255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255, 128, 128, 128, 255,
        255, 255, 0, 0, 0, 64, 32, 16, 16, 32, 64, 200, 100, 50, 10, 20, 30, 40, 50, 60, 70, 80,
        90, 100, 110, 120,
    ];

    #[cfg(feature = "image-bmp")]
    #[test]
    fn inline_bmp_becomes_a_flate_image_xobject() {
        let data = include_bytes!("../tests/assets/xfa_image/rgb24.bmp");
        let input = build(&png_template("image/bmp", &base64(data)), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (_, image) = only_image(&document);
        assert_eq!(
            image
                .dict
                .get(b"ColorSpace")
                .and_then(Object::as_name)
                .expect("colorspace"),
            b"DeviceRGB"
        );
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            RGB_4X4_SAMPLES.to_vec()
        );
    }

    #[cfg(feature = "image-gif")]
    #[test]
    fn inline_gif_moves_transparency_into_an_smask() {
        let data = include_bytes!("../tests/assets/xfa_image/rgb.gif");
        let input = build(&png_template("image/gif", &base64(data)), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (_, image) = only_image(&document);
        let mask = image_smask(&document, image);
        assert_eq!(
            mask.decompressed_content().expect("inflate smask"),
            vec![255u8, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255]
        );
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn inline_tiff_icc_profile_becomes_iccbased_colorspace() {
        let data = include_bytes!("../../torcular-content/tests/fixtures/xfa_image/gray8_icc.tif");
        let profile = include_bytes!("../../torcular-content/tests/fixtures/xfa_image/gray.icc");
        let input = build(&png_template("image/tiff", &base64(data)), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (_, image) = only_image(&document);
        let colorspace = image
            .dict
            .get(b"ColorSpace")
            .and_then(Object::as_array)
            .expect("ICCBased array");
        assert_eq!(colorspace[0].as_name().expect("name"), b"ICCBased");
        let profile_id = colorspace[1].as_reference().expect("profile reference");
        let stream = document
            .get_object(profile_id)
            .and_then(Object::as_stream)
            .expect("profile stream");
        assert_eq!(
            stream.dict.get(b"N").and_then(Object::as_i64).expect("N"),
            1
        );
        assert_eq!(stream.content.as_slice(), &profile[..]);
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            vec![0u8, 64, 128, 192, 255, 32]
        );
    }

    #[cfg(feature = "image-tiff")]
    #[test]
    fn inline_palette_tiff_expands_to_rgb() {
        let data = include_bytes!("../tests/assets/xfa_image/palette.tif");
        let input = build(&png_template("image/tiff", &base64(data)), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (_, image) = only_image(&document);
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            RGB_4X4_SAMPLES.to_vec()
        );
    }

    // A 4x4 8-bit RGBA PNG (filter 0 on every scanline).  Each row has its
    // own colour and the same alpha strip: 0, 128, 255, 255.  The writer must
    // keep the colour samples in the base image and move the alphas into a
    // DeviceGray /SMask, so the row colour pins the base plane and the alpha
    // strip pins the mask plane independently.
    #[cfg(feature = "image-png")]
    const PNG_RGBA_4X4: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAAJElEQVR4nDWKAQoAAAwBPd3PTVi6XAIBMDRStAtNs4U76ItRc3Y9HeXd+98QAAAAAElFTkSuQmCC";

    // A 2x2 8-bit GrayAlpha PNG: gray 10/20/30/40 with alpha 0/128/255/255.
    #[cfg(feature = "image-png")]
    const PNG_GRAY_ALPHA_2X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAQAAADYv8WvAAAAEklEQVR4nGPgYhBpYJD7r/EfAAi0AuORxHehAAAAAElFTkSuQmCC";

    // A fully opaque 2x2 RGBA PNG: no /SMask should be written.
    #[cfg(feature = "image-png")]
    const PNG_RGBA_OPAQUE_2X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAGklEQVR4nGNgZGL+z8LK9p+BnYPzPxc3z38AIAsES1rHcHcAAAAASUVORK5CYII=";

    #[cfg(feature = "image-png")]
    const PNG_INDEXED_2X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAMAAABFaP0WAAAABlBMVEX/AAAA/wDSh+9xAAAADElEQVR42mNgYARCAAAMAAMVnhj8AAAAAElFTkSuQmCC";

    #[cfg(any(
        feature = "image-png",
        feature = "image-bmp",
        feature = "image-gif",
        feature = "image-tiff"
    ))]
    fn image_smask<'a>(document: &'a Document, image: &Stream) -> &'a Stream {
        let id = image
            .dict
            .get(b"SMask")
            .and_then(Object::as_reference)
            .expect("image /SMask reference");
        document
            .get_object(id)
            .and_then(Object::as_stream)
            .expect("SMask stream")
    }

    // A 2x2 16-bit RGB PNG: red, green / blue, mid-grey at 16 bits per
    // channel.  The writer must keep the high byte of every sample.
    #[cfg(feature = "image-png")]
    const PNG_RGB16_2X2: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACEAIAAACtREYwAAAAE0lEQVR4nGP4/58BDGA0kNEABgBrOQj7AgjO4AAAAABJRU5ErkJggg==";

    #[cfg(feature = "image-png")]
    #[test]
    fn indexed_png_expands_its_palette_to_rgb() {
        let input = build(&png_template("image/png", PNG_INDEXED_2X2), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (name, image) = only_image(&document);
        assert_eq!(name.as_slice(), b"XFI0");
        let dict = &image.dict;
        assert_eq!(
            dict.get(b"ColorSpace")
                .and_then(Object::as_name)
                .expect("colorspace"),
            b"DeviceRGB"
        );
        assert_eq!(
            dict.get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .expect("bits"),
            8
        );
        // Palette entries red and green, indices 0,1 / 1,0, no tRNS.
        let expected: Vec<u8> = [255, 0, 0, 0, 255, 0, 0, 255, 0, 255, 0, 0].to_vec();
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            expected
        );
        assert!(
            dict.get(b"SMask").is_err(),
            "a palette without tRNS must not add an /SMask"
        );
    }

    // The 4x4 RGB PNG above with a pHYs chunk declaring 3937 px/m, i.e.
    // 99.9998 dpi: `aspect="actual"` must scale 4 px to 4 * 72 / 100 pt.
    #[cfg(feature = "image-png")]
    const PNG_RGB_4X4_PHYS: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAACXBIWXMAAA9hAAAPYQGoP6dpAAAAFElEQVR42mP4z8AARwwoHDQuggMAnqMP8QyY6uUAAAAASUVORK5CYII=";

    #[cfg(feature = "image-png")]
    #[test]
    fn png_phys_density_drives_the_actual_size() {
        let input = build(
            &png_template_aspect("image/png", "actual", PNG_RGB_4X4_PHYS),
            1,
            0,
        );
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let page_id = *document.get_pages().values().next().expect("page");
        let content = String::from_utf8_lossy(&document.get_page_content(page_id)).into_owned();
        // 4 px at 100 dpi is 2.88 pt instead of the 4 pt a 72 dpi or the
        // 3 pt a 96 dpi default would give; the writer's PDF y axis puts the
        // top-aligned image at 753.12.
        assert!(
            content.contains("2.88 0 0 2.88 36 753.12 cm"),
            "actual-size matrix missing: {content}"
        );
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn sixteen_bit_png_keeps_the_high_byte_of_each_sample() {
        let input = build(&png_template("image/png", PNG_RGB16_2X2), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let (_, image) = only_image(&document);
        assert_eq!(
            image
                .dict
                .get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .expect("bits"),
            8
        );
        let expected: Vec<u8> = [255, 0, 0, 0, 255, 0, 0, 0, 255, 128, 128, 128].to_vec();
        assert_eq!(
            image.decompressed_content().expect("inflate image stream"),
            expected
        );
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn rgba_png_becomes_rgb_image_with_flate_smask() {
        let input = build(&png_template("image/png", PNG_RGBA_4X4), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );

        let document = output.document().expect("parse output");
        let (_name, image) = only_image(&document);
        let dict = &image.dict;
        assert_eq!(
            dict.get(b"Width").and_then(Object::as_i64).expect("width"),
            4
        );
        assert_eq!(
            dict.get(b"Height")
                .and_then(Object::as_i64)
                .expect("height"),
            4
        );
        assert_eq!(
            dict.get(b"ColorSpace")
                .and_then(Object::as_name)
                .expect("colorspace"),
            b"DeviceRGB"
        );
        assert_eq!(
            dict.get(b"Filter").and_then(Object::as_name).ok(),
            Some(&b"FlateDecode"[..]),
            "base image dictionary: {dict:?}"
        );

        // Base plane: each row repeats its own RGB colour four times; the
        // alpha samples must not leak into the colour stream.
        let mut expected = Vec::new();
        for rgb in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]] {
            for _ in 0..4 {
                expected.extend_from_slice(&rgb);
            }
        }
        assert_eq!(
            image.decompressed_content().expect("inflate base stream"),
            expected,
            "base RGB differ from the encoded 4x4 RGBA image"
        );

        let smask = image_smask(&document, image);
        let mask_dict = &smask.dict;
        assert_eq!(
            mask_dict.get(b"Width").and_then(Object::as_i64).ok(),
            Some(4)
        );
        assert_eq!(
            mask_dict.get(b"Height").and_then(Object::as_i64).ok(),
            Some(4)
        );
        assert_eq!(
            mask_dict.get(b"ColorSpace").and_then(Object::as_name).ok(),
            Some(&b"DeviceGray"[..])
        );
        assert_eq!(
            mask_dict
                .get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .ok(),
            Some(8)
        );
        assert_eq!(
            mask_dict.get(b"Filter").and_then(Object::as_name).ok(),
            Some(&b"FlateDecode"[..]),
            "SMask dictionary: {mask_dict:?}"
        );
        let mut mask = Vec::new();
        for _ in 0..4u32 {
            mask.extend_from_slice(&[0u8, 128, 255, 255]);
        }
        assert_eq!(
            smask.decompressed_content().expect("inflate SMask stream"),
            mask,
            "SMask samples differ from the encoded alpha strip"
        );
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn gray_alpha_png_keeps_gray_base_and_gray_smask() {
        let input = build(&png_template("image/png", PNG_GRAY_ALPHA_2X2), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );

        let document = output.document().expect("parse output");
        let (_name, image) = only_image(&document);
        assert_eq!(
            image.dict.get(b"ColorSpace").and_then(Object::as_name).ok(),
            Some(&b"DeviceGray"[..])
        );
        assert_eq!(
            image.decompressed_content().expect("inflate gray stream"),
            vec![10u8, 20, 30, 40]
        );

        let smask = image_smask(&document, image);
        assert_eq!(
            smask.dict.get(b"ColorSpace").and_then(Object::as_name).ok(),
            Some(&b"DeviceGray"[..])
        );
        assert_eq!(
            smask.decompressed_content().expect("inflate SMask stream"),
            vec![0u8, 128, 255, 255]
        );
    }

    #[cfg(feature = "image-png")]
    #[test]
    fn fully_opaque_rgba_png_omits_the_smask() {
        let input = build(&png_template("image/png", PNG_RGBA_OPAQUE_2X2), 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("ImageField")),
            "unexpected image warning: {:?}",
            report.warnings
        );

        let document = output.document().expect("parse output");
        let (_name, image) = only_image(&document);
        assert!(
            image.dict.get(b"SMask").is_err(),
            "an all-opaque PNG must not carry an /SMask: {:?}",
            image.dict
        );
        assert_eq!(
            image.decompressed_content().expect("inflate base stream"),
            vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
    }

    /// The fixture's XFA template XML (the inline 120x120 JPEG lives there).
    fn image_template() -> String {
        let file =
            PdfFile::from_bytes(include_bytes!("../tests/fixtures/xfa_image_edit.pdf").to_vec());
        let document = file.document().expect("fixture document");
        XfaForm::from_document(&document)
            .expect("xfa packets")
            .expect("xfa form")
            .packet("template")
            .expect("template packet")
            .to_string()
    }

    /// One plan for the fixture's 425x80 field at (18, 18), with no bytes to
    /// embed: image_ops only needs the geometry.
    fn plan(aspect: XfaImageAspect, h: XfaHAlign, v: XfaVAlign, dpi: f64) -> ImagePlan {
        ImagePlan {
            index: 0,
            frame: XfaBox {
                left: 18.0,
                bottom: 18.0,
                right: 443.0,
                top: 98.0,
            },
            data: Arc::new(Vec::new()),
            format: XfaImageFormat::Jpeg,
            aspect,
            h_align: h,
            v_align: v,
            dpi,
            raster: None,
        }
    }

    #[test]
    fn image_ops_follow_every_aspect_and_alignment() {
        // Fit/Height: min(425, 80) -> 80x80 at the frame's top-left.
        let fit = image_ops(
            &plan(XfaImageAspect::Fit, XfaHAlign::Left, XfaVAlign::Top, 96.0),
            120,
            120,
            "XFI0",
        );
        assert!(fit.contains("80 0 0 80 18 18 cm"), "{fit}");
        assert!(
            fit.contains("18.0000 18.0000 425.0000 80.0000 re W n"),
            "clip to frame: {fit}"
        );
        let height = image_ops(
            &plan(
                XfaImageAspect::Height,
                XfaHAlign::Left,
                XfaVAlign::Top,
                96.0,
            ),
            120,
            120,
            "XFI0",
        );
        assert!(height.contains("80 0 0 80 18 18 cm"), "{height}");

        // Width fills 425, so the horizontal centre adds no offset; the
        // vertical middle is 18 + (80 - 425) / 2 = -154.5.  The frame clip
        // keeps the visible 80 pt.
        let width = image_ops(
            &plan(
                XfaImageAspect::Width,
                XfaHAlign::Center,
                XfaVAlign::Middle,
                96.0,
            ),
            120,
            120,
            "XFI0",
        );
        assert!(width.contains("425 0 0 425 18 -154.5 cm"), "{width}");

        // None: intrinsic 120x120, right/bottom anchored.
        let none = image_ops(
            &plan(
                XfaImageAspect::None,
                XfaHAlign::Right,
                XfaVAlign::Bottom,
                96.0,
            ),
            120,
            120,
            "XFI0",
        );
        assert!(none.contains("120 0 0 120 323 18 cm"), "{none}");

        // Actual at 96 dpi is 120 * 72/96 = 90x90; 72 dpi is the identity.
        let actual = image_ops(
            &plan(
                XfaImageAspect::Actual,
                XfaHAlign::Left,
                XfaVAlign::Top,
                96.0,
            ),
            120,
            120,
            "XFI0",
        );
        assert!(actual.contains("90 0 0 90 18 8 cm"), "{actual}");
        let actual72 = image_ops(
            &plan(
                XfaImageAspect::Actual,
                XfaHAlign::Left,
                XfaVAlign::Top,
                72.0,
            ),
            120,
            120,
            "XFI0",
        );
        assert!(actual72.contains("120 0 0 120 18 -22 cm"), "{actual72}");
    }

    #[test]
    fn written_page_places_a_width_image_like_the_painter() {
        let template = image_template();
        let patched = template.replace(
            r#"<image contentType="image/jpg">"#,
            r#"<image contentType="image/jpg" aspect="width" hAlign="center" vAlign="middle">"#,
        );
        assert_ne!(patched, template, "fixture carries the image element");
        let input = build(&patched, 1, 0);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "{:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let page_id = *document.get_pages().values().next().expect("page");
        let page = document.get_dictionary(page_id).expect("page dict");
        let content_id = page
            .get(b"Contents")
            .and_then(Object::as_reference)
            .expect("contents");
        let content = document
            .get_object(content_id)
            .and_then(Object::as_stream)
            .expect("content stream")
            .get_plain_content()
            .expect("plain content");
        let content = String::from_utf8_lossy(&content).into_owned();
        // Same matrix the painter builds from image_placement(): 425x425 at
        // (18, 521.5), middle-anchored in the 694..774 frame.
        assert!(content.contains("425 0 0 425 18 521.5 cm"), "{content}");
        assert!(
            content.contains("18.0000 694.0000 425.0000 80.0000 re W n"),
            "{content}"
        );
        assert!(content.contains("/XFI0 Do"), "{content}");
    }

    // A 2x2 red JPEG (template placeholder) and a 4x4 blue JPEG (form
    // packet).  Both are 634 bytes; the XObject's Width/Height tells them
    // apart, and `image.content` is compared byte for byte with the form one.
    const PLACEHOLDER_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAACAAIDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD50ooor8MP9Uz/2Q==";
    const FORM_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAAEAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD896KKK/1TPhz/2Q==";

    fn decode_b64(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0;
        for ch in text.bytes() {
            let value = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a' + 26,
                b'0'..=b'9' => ch - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                _ => continue,
            } as u32;
            acc = (acc << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1u32 << bits) - 1;
            }
        }
        out
    }

    fn form_image_template() -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
    <subform name="form1" layout="tb">
      <pageSet><pageArea name="Page1"><contentArea x="18pt" y="18pt" w="576pt" h="756pt"/><medium short="612pt" long="792pt"/></pageArea></pageSet>
      <subform w="576pt" h="756pt">
        <field name="Photo" x="0pt" y="0pt" w="100pt" h="100pt">
          <ui><imageEdit data="embed"/></ui>
          <value><image contentType="image/jpeg" aspect="fit">{placeholder}</image></value>
        </field>
      </subform>
    </subform>
  </template>"#,
            placeholder = PLACEHOLDER_JPEG_B64,
        )
    }

    fn form_image_packet() -> String {
        format!(
            r#"<form xmlns="http://www.xfa.org/schema/xfa-form/2.6/">
    <form1><Photo><value><image contentType="image/jpeg" transferEncoding="base64">{form}</image></value></Photo></form1>
  </form>"#,
            form = FORM_JPEG_B64,
        )
    }

    /// Like [build] but with a separate `form` packet in the /XFA array.
    fn build_with_form_packet(template: &str, form_xml: &str) -> PdfFile {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 24 Tf 72 720 Td (Please wait...) Tj ET".to_vec(),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference(content_id),
            "Resources" => dictionary! {},
            "Rotate" => 0,
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let template_id =
            document.add_object(Stream::new(dictionary! {}, template.as_bytes().to_vec()));
        let form_id =
            document.add_object(Stream::new(dictionary! {}, form_xml.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Reference(template_id),
                Object::string_literal(b"form".to_vec()),
                Object::Reference(form_id),
            ]),
        });
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "NeedsRendering" => true,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save fixture");
        PdfFile::from_bytes(bytes)
    }

    const CMYK_JPEG_B64: &str = "/9j/7gAOQWRvYmUAZAAAAAAA/9sAQwACAQEBAQECAQEBAgICAgIEAwICAgIFBAQDBAYFBgYGBQYGBgcJCAYHCQcGBggLCAkKCgoKCgYICwwLCgwJCgoK/8AAFAgAAgACBEMRAE0RAFkRAEsRAP/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/aAA4EQwBNAFkASwAAPwD9Hf8Agnt/wT2/YF+Pf7AvwP8Ajp8dP2Hvg/408beNPg/4Z13xj4x8WfDTStR1XXdVvNKtri7v727uLd5rq5nmkkllmlZnkd2ZmLMTX6+/8Enf+UWX7NP/AGb/AODf/THZ1+vv/Dp3/gll/wBI0/2f/wDwzeh//Itfv5X/2Q==";

    #[test]
    fn cmyk_jpeg_is_embedded_as_device_cmyk_dct() {
        let template = form_image_template();
        let packet = format!(
            r#"<form xmlns="http://www.xfa.org/schema/xfa-form/2.6/">
    <form1><Photo><value><image contentType="image/jpeg" transferEncoding="base64">{}</image></value></Photo></form1>
  </form>"#,
            CMYK_JPEG_B64
        );
        let input = build_with_form_packet(&template, &packet);
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "{:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let xobjects = page_xobjects(&document);
        assert_eq!(xobjects.len(), 1, "exactly one image XObject: {xobjects:?}");
        let image = xobjects
            .iter()
            .next()
            .and_then(|(_, object)| object.as_reference().ok())
            .and_then(|id| document.get_object(id).ok())
            .and_then(|object| object.as_stream().ok())
            .expect("image stream");
        assert_eq!(
            image.dict.get(b"ColorSpace").and_then(Object::as_name).ok(),
            Some(&b"DeviceCMYK"[..])
        );
        assert_eq!(
            image.dict.get(b"Filter").and_then(Object::as_name).ok(),
            Some(&b"DCTDecode"[..])
        );
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 2);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 2);
        assert_eq!(image.content, decode_b64(CMYK_JPEG_B64));
    }

    #[test]
    fn form_packet_image_overrides_the_template_in_the_written_page() {
        let input = build_with_form_packet(&form_image_template(), &form_image_packet());
        let (output, report) = write(&input, XfaWriteOptions::default());
        assert!(
            !report
                .warnings
                .iter()
                .any(|warning| warning.contains("image")),
            "{:?}",
            report.warnings
        );
        let document = output.document().expect("parse output");
        let xobjects = page_xobjects(&document);
        assert_eq!(xobjects.len(), 1, "exactly one image XObject: {xobjects:?}");
        let image = xobjects
            .iter()
            .next()
            .and_then(|(_, object)| object.as_reference().ok())
            .and_then(|id| document.get_object(id).ok())
            .and_then(|object| object.as_stream().ok())
            .expect("image stream");
        // The form packet's 4x4 JPEG wins over the template's 2x2 placeholder.
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 4);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 4);
        assert_eq!(
            image.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"DCTDecode"
        );
        let expected = decode_b64(FORM_JPEG_B64);
        assert_eq!(expected.len(), 634);
        assert_ne!(expected, decode_b64(PLACEHOLDER_JPEG_B64));
        assert_eq!(image.content, expected, "stream is the form JPEG bytes");
    }
}

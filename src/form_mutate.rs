//! AcroForm property write-back from JavaScript field/widget mutations.
//!
//! [`apply_field_mutations`] updates field and widget dictionaries in place:
//! rich-text `/RV`/`/V`, choice `/Opt`/`/I`/`/V`, button `/Opt` and `/AS`,
//! flags, `/MaxLen`, `/Q`, `/DA`, widget `/MK` captions/colours/rotation,
//! `/Rect`, and embedded button icon artwork streams.  The combined
//! [`write_with_form_state`] applies property mutations and value assignments
//! in one transaction and uses the existing appearance baking, flattening and
//! incremental/full save path.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use torcular_content::forms::rich_text_plain;
use torcular_js::{
    AddedField, ChoiceItem, FieldMutation, IconArtwork, OcgStateMutation, PageBoxEdit, PageEdit,
};
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, ObjectId, Stream, StringFormat};
use torcular_syntax::{Document, PdfFile};

use crate::edit::EditTransaction;
use crate::formfill::{
    annotation_rect, appearance_text_encodable, bake_form_appearances, da_font_resource,
    defer_appearance, escape_literal, field_default_appearance, field_flags, fill_text_field,
    find_fillable_field, flatten_fields, inherited_read_only, named_field_read_only,
    normalize_rotation_degrees, parse_da, regenerate_choice_appearance, regenerate_display,
    rotation_layout, widget_rotation_degrees, FieldValue,
};
use crate::WriteError;

/// Applies a batch of field/widget property mutations to `document`.
pub fn apply_field_mutations(
    document: &mut Document,
    mutations: &[FieldMutation],
) -> Result<(), String> {
    for mutation in mutations {
        apply_field_mutation(document, mutation)?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct EmbeddedIcon {
    pub(crate) form_id: ObjectId,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) format: String,
}

fn validate_widget_rect(rect: [f64; 4]) -> Result<[f64; 4], String> {
    if !rect.iter().all(|value| value.is_finite()) {
        return Err("widget rect must contain finite numbers".to_string());
    }
    let normalized = [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ];
    if normalized[2] - normalized[0] <= 0.0 || normalized[3] - normalized[1] <= 0.0 {
        return Err("widget rect must have positive width and height".to_string());
    }
    Ok(normalized)
}

fn pdf_rect_object(rect: [f64; 4]) -> Object {
    Object::Array(
        rect.iter()
            .map(|value| Object::Real(*value as f32))
            .collect(),
    )
}

fn flate_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(data)
        .map_err(|error| format!("icon image compression failed: {error}"))?;
    encoder
        .finish()
        .map_err(|error| format!("icon image compression failed: {error}"))
}

fn embed_raw_image(
    document: &mut Document,
    width: u32,
    height: u32,
    color_space: &str,
    samples: Vec<u8>,
    alpha: Option<Vec<u8>>,
) -> Result<(ObjectId, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("icon image has zero dimensions".to_string());
    }
    let channels = if color_space == "DeviceRGB" { 3 } else { 1 };
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "icon image dimensions overflow".to_string())?;
    if pixels > 16_777_216 {
        return Err("icon image is larger than the 16 megapixel limit".to_string());
    }
    if samples.len() != pixels * channels {
        return Err("icon raw pixel byte count does not match its dimensions".to_string());
    }
    let alpha =
        alpha.filter(|mask| mask.len() == pixels && mask.iter().any(|sample| *sample != 255));
    let smask_id = match alpha {
        Some(mask) => {
            let dict = dictionary! {
                "Type" => Object::Name(b"XObject".to_vec().into()),
                "Subtype" => Object::Name(b"Image".to_vec().into()),
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "ColorSpace" => Object::Name(b"DeviceGray".to_vec().into()),
                "BitsPerComponent" => 8,
                "Filter" => Object::Name(b"FlateDecode".to_vec().into()),
            };
            let content = flate_compress(&mask)?;
            Some(document.add_object(Stream::new(dict, content)))
        }
        None => None,
    };
    let mut dict = dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Image".to_vec().into()),
        "Width" => i64::from(width),
        "Height" => i64::from(height),
        "ColorSpace" => Object::Name(color_space.as_bytes().to_vec().into()),
        "BitsPerComponent" => 8,
        "Filter" => Object::Name(b"FlateDecode".to_vec().into()),
    };
    if let Some(smask_id) = smask_id {
        dict.set("SMask", Object::Reference(smask_id));
    }
    let content = flate_compress(&samples)?;
    let image_id = document.add_object(Stream::new(dict, content));
    Ok((image_id, width, height))
}

pub(crate) fn embed_png_bytes(
    document: &mut Document,
    data: &[u8],
) -> Result<(ObjectId, u32, u32), String> {
    let png = decode_png(data)?;
    embed_raw_image(
        document,
        png.width,
        png.height,
        png.color_space,
        png.samples,
        png.alpha,
    )
}

fn jpeg_precision(data: &[u8]) -> Option<u8> {
    let mut index = 2usize;
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = data[index + 1];
        index += 2;
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if marker == 0xDA || index + 2 > data.len() {
            break;
        }
        let length = usize::from(u16::from_be_bytes([data[index], data[index + 1]]));
        if length < 2 || index + length > data.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) {
            return data.get(index + 2).copied();
        }
        index += length;
    }
    None
}

fn embed_raw_image_16(
    document: &mut Document,
    width: u32,
    height: u32,
    color_space: &str,
    samples: Vec<u8>,
    channels: usize,
) -> Result<(ObjectId, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("icon image has zero dimensions".to_string());
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "icon image dimensions overflow".to_string())?;
    if pixels > 16_777_216 {
        return Err("icon image is larger than the 16 megapixel limit".to_string());
    }
    if samples.len() != pixels * channels * 2 {
        return Err("icon raw 16-bit pixel byte count does not match its dimensions".to_string());
    }
    let dict = dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Image".to_vec().into()),
        "Width" => i64::from(width),
        "Height" => i64::from(height),
        "ColorSpace" => Object::Name(color_space.as_bytes().to_vec().into()),
        "BitsPerComponent" => 16,
        "Filter" => Object::Name(b"FlateDecode".to_vec().into()),
    };
    let content = flate_compress(&samples)?;
    let image_id = document.add_object(Stream::new(dict, content));
    Ok((image_id, width, height))
}

pub(crate) fn embed_jpeg_image(document: &mut Document, data: &[u8]) -> Result<(ObjectId, u32, u32), String> {
    if !data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err("icon JPEG has no FF D8 FF magic".to_string());
    }
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder
        .read_info()
        .map_err(|error| format!("icon JPEG header parse failed: {error}"))?;
    let info = decoder
        .info()
        .ok_or_else(|| "icon JPEG header has no image info".to_string())?;
    if jpeg_precision(data).is_some_and(|precision| precision > 8) {
        let width = u32::from(info.width);
        let height = u32::from(info.height);
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| "icon image dimensions overflow".to_string())?;
        if pixels > 16_777_216 {
            return Err("icon image is larger than the 16 megapixel limit".to_string());
        }
        let decoded = decoder
            .decode()
            .map_err(|error| format!("icon high-bit-depth JPEG decode failed: {error}"))?;
        let channels = match (decoded.len() == pixels * 2, decoded.len() == pixels * 6, decoded.len() == pixels * 8) {
            (true, _, _) => 1,
            (_, true, _) => 3,
            (_, _, true) => 4,
            _ => return Err("icon high-bit-depth JPEG decoded sample count is truncated".to_string()),
        };
        let color_space = match channels {
            1 => "DeviceGray",
            3 => "DeviceRGB",
            _ => "DeviceCMYK",
        };
        let mut samples = Vec::with_capacity(decoded.len());
        for chunk in decoded.chunks_exact(2) {
            let value = u16::from_ne_bytes([chunk[0], chunk[1]]);
            samples.extend_from_slice(&value.to_be_bytes());
        }
        return embed_raw_image_16(document, width, height, color_space, samples, channels);
    }
    if info.pixel_format == jpeg_decoder::PixelFormat::CMYK32 {
        let width = u32::from(info.width);
        let height = u32::from(info.height);
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| "icon image dimensions overflow".to_string())?;
        if pixels > 16_777_216 {
            return Err("icon image is larger than the 16 megapixel limit".to_string());
        }
        let decoded = decoder
            .decode()
            .map_err(|error| format!("icon CMYK JPEG decode failed: {error}"))?;
        if decoded.len() < pixels * 4 {
            return Err("icon CMYK JPEG decoded sample count is truncated".to_string());
        }
        let mut rgb = Vec::with_capacity(pixels * 3);
        for pixel in decoded.chunks_exact(4) {
            let k = u16::from(255 - pixel[3]);
            for channel in &pixel[..3] {
                let c = u16::from(255 - *channel);
                rgb.push(((c * k + 127) / 255) as u8);
            }
        }
        return embed_raw_image(document, width, height, "DeviceRGB", rgb, None);
    }
    let color_space = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => "DeviceGray",
        jpeg_decoder::PixelFormat::RGB24 => "DeviceRGB",
        other => {
            return Err(format!(
                "icon JPEG pixel format {other:?} is not supported; use RGB, Gray or CMYK"
            ))
        }
    };
    let stream = Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Image".to_vec().into()),
            "Width" => i64::from(info.width),
            "Height" => i64::from(info.height),
            "ColorSpace" => Object::Name(color_space.as_bytes().to_vec().into()),
            "BitsPerComponent" => 8,
            "Filter" => Object::Name(b"DCTDecode".to_vec().into()),
        },
        data.to_vec(),
    );
    let image_id = document.add_object(stream);
    Ok((image_id, u32::from(info.width), u32::from(info.height)))
}

struct DecodedPng {
    width: u32,
    height: u32,
    color_space: &'static str,
    samples: Vec<u8>,
    alpha: Option<Vec<u8>>,
}

const PNG_ADAM7_PASSES: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

fn png_pass_dimension(extent: usize, start: usize, step: usize) -> usize {
    if extent <= start {
        0
    } else {
        (extent - start + step - 1) / step
    }
}

fn png_unfilter_rows(
    raw: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
) -> Result<Vec<u8>, String> {
    let total = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
    let mut filtered = vec![0u8; total];
    let mut previous = vec![0u8; row_bytes];
    for row in 0..height {
        let base = row * (row_bytes + 1);
        let filter_type = raw[base];
        let source = &raw[base + 1..base + 1 + row_bytes];
        let destination = &mut filtered[row * row_bytes..(row + 1) * row_bytes];
        for x in 0..row_bytes {
            let left = if x >= bpp { destination[x - bpp] } else { 0 };
            let up = previous[x];
            let upper_left = if x >= bpp { previous[x - bpp] } else { 0 };
            let predictor = match filter_type {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => {
                    let p = i32::from(left) + i32::from(up) - i32::from(upper_left);
                    let pa = (p - i32::from(left)).abs();
                    let pb = (p - i32::from(up)).abs();
                    let pc = (p - i32::from(upper_left)).abs();
                    if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        up
                    } else {
                        upper_left
                    }
                }
                other => return Err(format!("icon PNG uses invalid filter {other}")),
            };
            destination[x] = source[x].wrapping_add(predictor);
        }
        previous.copy_from_slice(destination);
    }
    Ok(filtered)
}

fn png_sample(line: &[u8], index: usize, bit_depth: u8) -> (u16, u8) {
    match bit_depth {
        16 => (
            u16::from_be_bytes([line[index * 2], line[index * 2 + 1]]),
            line[index * 2],
        ),
        8 => (u16::from(line[index]), line[index]),
        depth @ (1 | 2 | 4) => {
            let depth = usize::from(depth);
            let bit = index * depth;
            let shift = 8 - depth - (bit % 8);
            let mask = (1u8 << depth) - 1;
            let raw = (line[bit / 8] >> shift) & mask;
            let scaled = (u16::from(raw) * 255 / u16::from(mask as u8)) as u8;
            (u16::from(raw), scaled)
        }
        _ => unreachable!("bit depth was validated above"),
    }
}

fn png_row_bytes(width: usize, channels: usize, bit_depth: u8) -> Option<usize> {
    let bits = width
        .checked_mul(channels)?
        .checked_mul(usize::from(bit_depth))?;
    Some((bits + 7) / 8)
}

fn png_filter_bpp(channels: usize, bit_depth: u8) -> usize {
    ((channels * usize::from(bit_depth)) + 7) / 8
}

fn decode_png(data: &[u8]) -> Result<DecodedPng, String> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !data.starts_with(SIGNATURE) {
        return Err("icon PNG has an invalid signature".to_string());
    }
    let mut cursor = SIGNATURE.len();
    let mut header: Option<(u32, u32, u8, u8, u8, u8, u8)> = None;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut transparency: Vec<u8> = Vec::new();
    let mut idat = Vec::new();
    while cursor + 8 <= data.len() {
        let length = u32::from_be_bytes([
            data[cursor],
            data[cursor + 1],
            data[cursor + 2],
            data[cursor + 3],
        ]) as usize;
        let kind = &data[cursor + 4..cursor + 8];
        let start = cursor + 8;
        let end = start
            .checked_add(length)
            .ok_or_else(|| "icon PNG chunk length overflow".to_string())?;
        if end + 4 > data.len() {
            return Err("icon PNG chunk is truncated".to_string());
        }
        match kind {
            b"IHDR" => {
                if length != 13 {
                    return Err("icon PNG IHDR has the wrong length".to_string());
                }
                let width = u32::from_be_bytes([
                    data[start],
                    data[start + 1],
                    data[start + 2],
                    data[start + 3],
                ]);
                let height = u32::from_be_bytes([
                    data[start + 4],
                    data[start + 5],
                    data[start + 6],
                    data[start + 7],
                ]);
                header = Some((
                    width,
                    height,
                    data[start + 8],
                    data[start + 9],
                    data[start + 10],
                    data[start + 11],
                    data[start + 12],
                ));
            }
            b"PLTE" => {
                palette.clear();
                for rgb in data[start..end].chunks_exact(3) {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"tRNS" => transparency = data[start..end].to_vec(),
            b"IDAT" => idat.extend_from_slice(&data[start..end]),
            b"IEND" => break,
            _ => {}
        }
        cursor = end + 4;
    }
    let (width, height, bit_depth, color_type, compression, filter, interlace) =
        header.ok_or_else(|| "icon PNG has no IHDR".to_string())?;
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err("icon PNG dimensions are out of range".to_string());
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
    if pixels > 16_777_216 {
        return Err("icon PNG is larger than the 16 megapixel limit".to_string());
    }
    if compression != 0 || filter != 0 {
        return Err("icon PNG must use standard compression/filter".to_string());
    }
    if interlace > 1 {
        return Err(format!(
            "icon PNG interlace method {interlace} is not supported"
        ));
    }
    let channels = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        other => return Err(format!("icon PNG color type {other} is not supported")),
    };
    let bit_depth_supported = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => matches!(bit_depth, 8 | 16),
    };
    if !bit_depth_supported {
        return Err(format!(
            "icon PNG bit depth {bit_depth} is not supported for color type {color_type}"
        ));
    }
    if color_type == 3 && palette.is_empty() {
        return Err("indexed icon PNG has no PLTE palette".to_string());
    }
    let bpp = png_filter_bpp(channels, bit_depth);
    let width_usize = width as usize;
    let height_usize = height as usize;
    let passes: Vec<[usize; 6]> = if interlace == 0 {
        vec![[0, 0, 1, 1, width_usize, height_usize]]
    } else {
        PNG_ADAM7_PASSES
            .iter()
            .map(|(start_x, start_y, step_x, step_y)| {
                [
                    *start_x,
                    *start_y,
                    *step_x,
                    *step_y,
                    png_pass_dimension(width_usize, *start_x, *step_x),
                    png_pass_dimension(height_usize, *start_y, *step_y),
                ]
            })
            .collect()
    };
    let mut raw_len = 0usize;
    for pass in &passes {
        if pass[4] == 0 || pass[5] == 0 {
            continue;
        }
        let row_bytes = png_row_bytes(pass[4], channels, bit_depth)
            .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
        let pass_len = (row_bytes + 1)
            .checked_mul(pass[5])
            .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
        raw_len = raw_len
            .checked_add(pass_len)
            .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
    }
    let mut decoder = flate2::read::ZlibDecoder::new(idat.as_slice());
    let mut raw = Vec::with_capacity(raw_len);
    decoder
        .by_ref()
        .take(raw_len as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|error| format!("icon PNG decompression failed: {error}"))?;
    if raw.len() != raw_len {
        return Err("icon PNG decompressed pixel data has the wrong length".to_string());
    }
    let transparent_gray = if color_type == 0 && transparency.len() >= 2 {
        Some(u16::from_be_bytes([transparency[0], transparency[1]]))
    } else {
        None
    };
    let transparent_rgb = if color_type == 2 && transparency.len() >= 6 {
        Some([
            u16::from_be_bytes([transparency[0], transparency[1]]),
            u16::from_be_bytes([transparency[2], transparency[3]]),
            u16::from_be_bytes([transparency[4], transparency[5]]),
        ])
    } else {
        None
    };
    let mut samples = match color_type {
        0 | 4 => vec![0u8; pixels],
        _ => vec![0u8; pixels * 3],
    };
    let mut alpha = if color_type == 4 || color_type == 6 {
        Some(vec![0u8; pixels])
    } else if (color_type == 3 && !transparency.is_empty())
        || transparent_gray.is_some()
        || transparent_rgb.is_some()
    {
        Some(vec![255u8; pixels])
    } else {
        None
    };
    let mut offset = 0usize;
    for pass in passes {
        let [start_x, start_y, step_x, step_y, pass_width, pass_height] = pass;
        if pass_width == 0 || pass_height == 0 {
            continue;
        }
        let row_bytes = png_row_bytes(pass_width, channels, bit_depth)
            .ok_or_else(|| "icon PNG dimensions overflow".to_string())?;
        let pass_len = (row_bytes + 1) * pass_height;
        let pass_raw = &raw[offset..offset + pass_len];
        offset += pass_len;
        let rows = png_unfilter_rows(pass_raw, row_bytes, pass_height, bpp)?;
        for row in 0..pass_height {
            let line = &rows[row * row_bytes..(row + 1) * row_bytes];
            let destination_y = start_y + row * step_y;
            for column in 0..pass_width {
                let destination = destination_y * width_usize + start_x + column * step_x;
                match color_type {
                    0 => {
                        let (raw_sample, sample) = png_sample(line, column, bit_depth);
                        samples[destination] = sample;
                        if let (Some(transparent), Some(mask)) = (transparent_gray, alpha.as_mut())
                        {
                            if raw_sample == transparent {
                                mask[destination] = 0;
                            }
                        }
                    }
                    2 => {
                        let mut rgb = [0u8; 3];
                        let mut raw_rgb = [0u16; 3];
                        for (channel, slot) in rgb.iter_mut().enumerate() {
                            let (raw_sample, sample) =
                                png_sample(line, column * channels + channel, bit_depth);
                            *slot = sample;
                            raw_rgb[channel] = raw_sample;
                        }
                        samples[destination * 3..destination * 3 + 3].copy_from_slice(&rgb);
                        if let (Some(transparent), Some(mask)) = (transparent_rgb, alpha.as_mut()) {
                            if raw_rgb == transparent {
                                mask[destination] = 0;
                            }
                        }
                    }
                    3 => {
                        let index = png_sample(line, column, bit_depth).0 as usize;
                        let color = palette.get(index).ok_or_else(|| {
                            "indexed icon PNG palette index out of range".to_string()
                        })?;
                        samples[destination * 3..destination * 3 + 3].copy_from_slice(color);
                        if let Some(mask) = alpha.as_mut() {
                            mask[destination] = transparency.get(index).copied().unwrap_or(255);
                        }
                    }
                    4 => {
                        let (_, gray) = png_sample(line, column * channels, bit_depth);
                        let (_, gray_alpha) =
                            png_sample(line, column * channels + 1, bit_depth);
                        samples[destination] = gray;
                        if let Some(mask) = alpha.as_mut() {
                            mask[destination] = gray_alpha;
                        }
                    }
                    6 => {
                        let mut rgb = [0u8; 3];
                        for (channel, slot) in rgb.iter_mut().enumerate() {
                            let (_, sample) =
                                png_sample(line, column * channels + channel, bit_depth);
                            *slot = sample;
                        }
                        samples[destination * 3..destination * 3 + 3].copy_from_slice(&rgb);
                        let (_, sample_alpha) =
                            png_sample(line, column * channels + 3, bit_depth);
                        if let Some(mask) = alpha.as_mut() {
                            mask[destination] = sample_alpha;
                        }
                    }
                    _ => unreachable!("color type was validated above"),
                }
            }
        }
    }
    let color_space = match color_type {
        0 | 4 => "DeviceGray",
        2 | 3 | 6 => "DeviceRGB",
        _ => unreachable!("color type was validated above"),
    };
    Ok(DecodedPng {
        width,
        height,
        color_space,
        samples,
        alpha,
    })
}

fn detect_icon_format(
    bytes: &[u8],
    width: Option<u32>,
    height: Option<u32>,
) -> Result<String, String> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok("jpeg".to_string());
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok("png".to_string());
    }
    if let (Some(width), Some(height)) = (width, height) {
        if let Some(pixels) = (width as usize).checked_mul(height as usize) {
            if bytes.len() == pixels * 3 {
                return Ok("raw-rgb".to_string());
            }
            if bytes.len() == pixels * 4 {
                return Ok("raw-rgba".to_string());
            }
            if bytes.len() == pixels {
                return Ok("raw-gray".to_string());
            }
            if bytes.len() == pixels * 2 {
                return Ok("raw-gray-alpha".to_string());
            }
        }
    }
    Err("icon artwork format is missing or unsupported".to_string())
}

pub(crate) fn embed_icon_artwork(
    document: &mut Document,
    artwork: &IconArtwork,
) -> Result<Option<EmbeddedIcon>, String> {
    if artwork.bytes.is_empty() {
        return Ok(None);
    }
    let raw_format = artwork.format.trim().to_ascii_lowercase();
    let raw_format = raw_format.strip_prefix("image/").unwrap_or(&raw_format);
    let format = match raw_format {
        "" | "raw" => detect_icon_format(&artwork.bytes, artwork.width, artwork.height)?,
        "jpg" | "jpeg" | "pjpeg" => "jpeg".to_string(),
        "rgb" | "raw-rgb" => "raw-rgb".to_string(),
        "rgba" | "raw-rgba" => "raw-rgba".to_string(),
        "gray" | "grey" | "grayscale" | "grey-scale" | "raw-gray" => "raw-gray".to_string(),
        "gray-alpha" | "grey-alpha" | "grayalpha" | "greyalpha" | "raw-gray-alpha" => {
            "raw-gray-alpha".to_string()
        }
        other => other.to_string(),
    };
    if matches!(
        format.as_str(),
        "appearance" | "form" | "form-xobject" | "content"
    ) {
        let width = artwork
            .width
            .ok_or_else(|| "icon appearance artwork requires a width".to_string())?;
        let height = artwork
            .height
            .ok_or_else(|| "icon appearance artwork requires a height".to_string())?;
        if width == 0 || height == 0 {
            return Err("icon appearance artwork has zero dimensions".to_string());
        }
        let form_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => Object::Name(b"XObject".to_vec().into()),
                "Subtype" => Object::Name(b"Form".to_vec().into()),
                "BBox" => vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(i64::from(width)),
                    Object::Integer(i64::from(height)),
                ],
            },
            artwork.bytes.clone(),
        ));
        return Ok(Some(EmbeddedIcon {
            form_id,
            width: width as f32,
            height: height as f32,
            format: format.clone(),
        }));
    }
    let (image_id, width, height) = match format.as_str() {
        "jpeg" => embed_jpeg_image(document, &artwork.bytes)?,
        "png" => {
            let png = decode_png(&artwork.bytes)?;
            embed_raw_image(
                document,
                png.width,
                png.height,
                png.color_space,
                png.samples,
                png.alpha,
            )?
        }
        "raw-rgb" | "raw-rgba" | "raw-gray" | "raw-gray-alpha" => {
            let width = artwork
                .width
                .ok_or_else(|| "icon raw artwork requires a width".to_string())?;
            let height = artwork
                .height
                .ok_or_else(|| "icon raw artwork requires a height".to_string())?;
            let pixels = (width as usize)
                .checked_mul(height as usize)
                .ok_or_else(|| "icon raw artwork dimensions overflow".to_string())?;
            let expected = match format.as_str() {
                "raw-rgb" => pixels * 3,
                "raw-rgba" => pixels * 4,
                "raw-gray" => pixels,
                _ => pixels * 2,
            };
            if artwork.bytes.len() != expected {
                return Err(format!(
                    "icon {} artwork has {} bytes, expected {expected}",
                    format,
                    artwork.bytes.len()
                ));
            }
            match format.as_str() {
                "raw-rgb" => embed_raw_image(
                    document,
                    width,
                    height,
                    "DeviceRGB",
                    artwork.bytes.clone(),
                    None,
                )?,
                "raw-rgba" => {
                    let mut samples = Vec::with_capacity(pixels * 3);
                    let mut alpha = Vec::with_capacity(pixels);
                    for pixel in artwork.bytes.chunks_exact(4) {
                        samples.extend_from_slice(&pixel[..3]);
                        alpha.push(pixel[3]);
                    }
                    embed_raw_image(document, width, height, "DeviceRGB", samples, Some(alpha))?
                }
                "raw-gray" => embed_raw_image(
                    document,
                    width,
                    height,
                    "DeviceGray",
                    artwork.bytes.clone(),
                    None,
                )?,
                _ => {
                    let mut samples = Vec::with_capacity(pixels);
                    let mut alpha = Vec::with_capacity(pixels);
                    for pixel in artwork.bytes.chunks_exact(2) {
                        samples.push(pixel[0]);
                        alpha.push(pixel[1]);
                    }
                    embed_raw_image(document, width, height, "DeviceGray", samples, Some(alpha))?
                }
            }
        }
        other => return Err(format!("icon artwork format {other:?} is not supported")),
    };
    let content = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q\n");
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(i64::from(width)),
                Object::Integer(i64::from(height)),
            ],
            "Resources" => dictionary! {
                "XObject" => dictionary! {
                    "Im0" => Object::Reference(image_id),
                },
            },
        },
        content.into_bytes(),
    ));
    Ok(Some(EmbeddedIcon {
        form_id,
        width: width as f32,
        height: height as f32,
        format,
    }))
}

fn action_trigger_key(trigger: &str) -> Option<&'static [u8]> {
    match trigger.trim().to_ascii_lowercase().as_str() {
        "k" | "keystroke" => Some(b"K"),
        "f" | "format" => Some(b"F"),
        "v" | "validate" => Some(b"V"),
        "c" | "calculate" => Some(b"C"),
        _ => None,
    }
}

fn apply_field_actions(
    document: &mut Document,
    field_id: ObjectId,
    actions: &[torcular_js::FieldActionEdit],
) -> Result<(), String> {
    let mut existing = match document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get(b"AA").ok())
    {
        Some(Object::Dictionary(dict)) => Some(dict.clone()),
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok().cloned(),
        _ => None,
    }
    .unwrap_or_default();
    for action in actions {
        let Some(key) = action_trigger_key(&action.trigger) else {
            continue;
        };
        if action.remove {
            existing.remove(key);
            continue;
        }
        let mut entry = Dictionary::new();
        entry.set("S", Object::Name(b"JavaScript".to_vec().into()));
        entry.set("JS", pdf_text_string(&action.script));
        existing.set(key.to_vec(), Object::Dictionary(entry));
    }
    dictionary_mut(document, field_id)?.set("AA", Object::Dictionary(existing));
    Ok(())
}

fn normalize_border_style(style: &str) -> Option<&'static str> {
    match style.trim().to_ascii_lowercase().as_str() {
        "s" | "solid" => Some("solid"),
        "d" | "dashed" => Some("dashed"),
        "b" | "beveled" => Some("beveled"),
        "i" | "inset" => Some("inset"),
        "u" | "underline" => Some("underline"),
        _ => None,
    }
}

fn border_style_letter(style: &str) -> &'static [u8] {
    match style {
        "dashed" => b"D",
        "beveled" => b"B",
        "inset" => b"I",
        "underline" => b"U",
        _ => b"S",
    }
}

fn update_widget_border(
    document: &mut Document,
    widget_id: ObjectId,
    line_width: Option<f32>,
    border_style: Option<&'static str>,
) -> Result<(), String> {
    let existing = match document
        .get_dictionary(widget_id)
        .ok()
        .and_then(|dict| dict.get(b"BS").ok())
    {
        Some(Object::Dictionary(dict)) => Some(dict.clone()),
        Some(Object::Reference(id)) => document.get_dictionary(*id).ok().cloned(),
        _ => None,
    };
    let mut bs = existing.unwrap_or_default();
    if let Some(width) = line_width {
        if width.is_finite() {
            bs.set("W", Object::Real(width.clamp(0.0, 100.0)));
        }
    }
    if let Some(style) = border_style {
        bs.set(
            "S",
            Object::Name(border_style_letter(style).to_vec().into()),
        );
        if style == "dashed" {
            if bs.get(b"D").is_err() {
                bs.set(
                    "D",
                    Object::Array(vec![Object::Integer(3), Object::Integer(3)]),
                );
            }
        } else {
            bs.remove(b"D");
        }
    }
    dictionary_mut(document, widget_id)?.set("BS", Object::Dictionary(bs));
    Ok(())
}

fn widget_border_width_and_style(
    document: &Document,
    widget: &Dictionary,
) -> (f32, Option<String>) {
    if let Ok(bs) = widget.get_deref(b"BS", document).and_then(Object::as_dict) {
        let width = bs
            .get_deref(b"W", document)
            .ok()
            .and_then(|object| object.as_float().ok())
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 100.0) as f32)
            .unwrap_or(1.0);
        let style = bs
            .get_deref(b"S", document)
            .ok()
            .and_then(|object| object.as_name().ok())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .and_then(|style| normalize_border_style(&style).map(str::to_string));
        return (width, style);
    }
    if let Ok(array) = widget
        .get_deref(b"Border", document)
        .and_then(Object::as_array)
    {
        let width = array
            .get(2)
            .and_then(|object| object.as_float().ok())
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 100.0) as f32)
            .unwrap_or(1.0);
        return (width, Some("solid".to_string()));
    }
    (1.0, None)
}

/// Applies one field/widget property mutation to `document`.
pub fn apply_field_mutation(
    document: &mut Document,
    mutation: &FieldMutation,
) -> Result<(), String> {
    if mutation.remove_field {
        return remove_form_field(document, &mutation.name);
    }
    let field_id = if let Some(added) = &mutation.add_field {
        add_form_field(document, &mutation.name, added, mutation.flags)?
    } else {
        find_fillable_field(document, &mutation.name)?.0
    };
    let field_type = inherited_name(document, field_id, b"FT").unwrap_or_default();
    let is_button = field_type.as_slice() == b"Btn";
    let read_only_before = inherited_read_only(document, field_id);
    let widget_ids = mutation_widget_ids(document, field_id);
    let mut old_widget_rotations: BTreeMap<usize, i64> = BTreeMap::new();
    for (index, widget_id) in widget_ids.iter().enumerate() {
        old_widget_rotations.insert(index, widget_rotation_degrees(document, *widget_id));
    }

    let mut widget_rects: BTreeMap<usize, [f64; 4]> = BTreeMap::new();
    let mut widget_rotations: BTreeMap<usize, i64> = BTreeMap::new();
    if !read_only_before {
        for widget in &mutation.widgets {
            if let Some(rect) = widget.rect {
                widget_rects.insert(widget.index, validate_widget_rect(rect)?);
            }
            if let Some(rotation) = widget.rotation {
                let normalized = normalize_rotation_degrees(rotation).ok_or_else(|| {
                    format!("widget rotation {rotation} is not a multiple of 90 degrees")
                })?;
                widget_rotations.insert(widget.index, normalized);
            }
        }
    }
    let mut field_embedded_icons: BTreeMap<u8, Option<EmbeddedIcon>> = BTreeMap::new();
    for artwork in &mutation.icon_artworks {
        field_embedded_icons.insert(artwork.face.min(2), embed_icon_artwork(document, artwork)?);
    }
    let mut widget_embedded_icons: BTreeMap<(usize, u8), Option<EmbeddedIcon>> = BTreeMap::new();
    for widget in &mutation.widgets {
        if let Some(artwork) = &widget.icon_artwork {
            let face = artwork.face.min(2);
            widget_embedded_icons
                .insert((widget.index, face), embed_icon_artwork(document, artwork)?);
        }
    }

    if let Some(flags) = mutation.flags {
        dictionary_mut(document, field_id)?.set("Ff", Object::Integer(i64::from(flags)));
    }
    if let Some(user_name) = &mutation.user_name {
        let dict = dictionary_mut(document, field_id)?;
        if user_name.is_empty() {
            dict.remove(b"TU");
        } else {
            dict.set("TU", pdf_text_string(user_name));
        }
    }
    if let Some(submit_name) = &mutation.submit_name {
        let dict = dictionary_mut(document, field_id)?;
        if submit_name.is_empty() {
            dict.remove(b"TM");
        } else {
            dict.set("TM", pdf_text_string(submit_name));
        }
    }
    if !mutation.actions.is_empty() {
        apply_field_actions(document, field_id, &mutation.actions)?;
    }
    if let Some(annotation_flags) = mutation.annotation_flags {
        for widget_id in &widget_ids {
            dictionary_mut(document, *widget_id)?
                .set("F", Object::Integer(i64::from(annotation_flags)));
        }
    }
    let mut widget_border_changed = vec![false; widget_ids.len()];
    let border_changed = mutation.line_width.is_some() || mutation.border_style.is_some();
    if border_changed {
        let canonical_style = mutation
            .border_style
            .as_deref()
            .and_then(normalize_border_style);
        for (index, widget_id) in widget_ids.iter().enumerate() {
            update_widget_border(
                document,
                *widget_id,
                mutation.line_width,
                canonical_style,
            )?;
            widget_border_changed[index] = true;
        }
    }
    if let Some(max_len) = mutation.max_len {
        let dict = dictionary_mut(document, field_id)?;
        if max_len == 0 {
            dict.remove(b"MaxLen");
        } else {
            dict.set("MaxLen", Object::Integer(max_len as i64));
        }
    }
    if let Some(alignment) = mutation.alignment {
        dictionary_mut(document, field_id)?.set("Q", Object::Integer(alignment.clamp(0, 2)));
    }
    if let Some(default_value) = &mutation.default_value {
        dictionary_mut(document, field_id)?.set("DV", pdf_text_string(default_value));
    }

    let effective_flags = field_flags(document, field_id, &widget_ids).0;

    let da_changed = mutation.default_appearance.is_some()
        || mutation.text_font.is_some()
        || mutation.text_size.is_some()
        || (mutation.text_color.is_some() && !is_button);
    if da_changed {
        let base_da = mutation
            .default_appearance
            .clone()
            .or_else(|| field_default_appearance(document, field_id, &widget_ids));
        let new_da = build_da(
            base_da.as_deref(),
            mutation.text_font.as_deref(),
            mutation.text_size,
            mutation.text_color.as_deref(),
        );
        dictionary_mut(document, field_id)?.set(
            "DA",
            Object::String(new_da.into_bytes().into(), StringFormat::Literal),
        );
        for widget_id in &widget_ids {
            if *widget_id == field_id {
                continue;
            }
            let widget_da = document.get_dictionary(*widget_id).ok().and_then(|dict| {
                match dict.get(b"DA").ok()? {
                    Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).into_owned()),
                    _ => None,
                }
            });
            if let Some(widget_da) = widget_da {
                let updated = build_da(
                    Some(&widget_da),
                    mutation.text_font.as_deref(),
                    mutation.text_size,
                    mutation.text_color.as_deref(),
                );
                dictionary_mut(document, *widget_id)?.set(
                    "DA",
                    Object::String(updated.into_bytes().into(), StringFormat::Literal),
                );
            }
        }
    }

    let mut text_display: Option<String> = None;
    let mut rich_changed = false;
    if !read_only_before {
        if let Some(segments) = &mutation.rich_value {
            rich_changed = true;
            let markup = segments.concat();
            if markup.is_empty() {
                let dict = dictionary_mut(document, field_id)?;
                dict.remove(b"RV");
                dict.remove(b"V");
                text_display = Some(String::new());
            } else {
                let plain = rich_text_plain(&markup);
                let dict = dictionary_mut(document, field_id)?;
                dict.set("RV", pdf_text_string(&markup));
                dict.set("V", pdf_text_string(&plain));
                text_display = Some(plain);
            }
        } else if mutation.clear_rich_text {
            dictionary_mut(document, field_id)?.remove(b"RV");
            rich_changed = true;
        }
    }

    let mut choice_changed = false;
    if field_type.as_slice() == b"Ch"
        && (mutation.items.is_some()
            || mutation.selected_indices.is_some()
            || mutation.export_values.is_some())
    {
        choice_changed = true;
        let mut items = mutation
            .items
            .clone()
            .unwrap_or_else(|| read_choice_items(document, field_id));
        if let Some(exports) = &mutation.export_values {
            if items.len() == exports.len() {
                for (item, export) in items.iter_mut().zip(exports.iter()) {
                    item.export = export.clone();
                }
            } else {
                items = exports
                    .iter()
                    .enumerate()
                    .map(|(index, export)| ChoiceItem {
                        export: export.clone(),
                        display: items
                            .get(index)
                            .map(|item| item.display.clone())
                            .unwrap_or_else(|| export.clone()),
                    })
                    .collect();
            }
        }
        if mutation.items.is_some() || mutation.export_values.is_some() {
            write_choice_opt(document, field_id, &items)?;
        }
        let selected: Vec<usize> = if let Some(indices) = &mutation.selected_indices {
            let mut unique = Vec::new();
            for index in indices {
                if *index < items.len() && !unique.contains(index) {
                    unique.push(*index);
                }
            }
            unique
        } else {
            current_choice_selection(document, field_id, &items)
        };
        if !read_only_before {
            if mutation.selected_indices.is_some() {
                if selected.is_empty() {
                    let dict = dictionary_mut(document, field_id)?;
                    dict.remove(b"I");
                    dict.remove(b"V");
                } else {
                    let dict = dictionary_mut(document, field_id)?;
                    dict.set(
                        "I",
                        Object::Array(
                            selected
                                .iter()
                                .map(|index| Object::Integer(*index as i64))
                                .collect(),
                        ),
                    );
                    let values: Vec<String> = selected
                        .iter()
                        .filter_map(|index| items.get(*index).map(|item| item.export.clone()))
                        .collect();
                    let value_object = if values.len() > 1 {
                        Object::Array(values.iter().map(|value| pdf_text_string(value)).collect())
                    } else if let Some(first) = values.first() {
                        pdf_text_string(first)
                    } else {
                        pdf_text_string("")
                    };
                    dict.set("V", value_object);
                }
            } else if (mutation.items.is_some() || mutation.export_values.is_some())
                && !selected.is_empty()
            {
                let dict = dictionary_mut(document, field_id)?;
                dict.set(
                    "I",
                    Object::Array(
                        selected
                            .iter()
                            .map(|index| Object::Integer(*index as i64))
                            .collect(),
                    ),
                );
                let values: Vec<String> = selected
                    .iter()
                    .filter_map(|index| items.get(*index).map(|item| item.export.clone()))
                    .collect();
                let value_object = if values.len() > 1 {
                    Object::Array(values.iter().map(|value| pdf_text_string(value)).collect())
                } else if let Some(first) = values.first() {
                    pdf_text_string(first)
                } else {
                    pdf_text_string("")
                };
                dict.set("V", value_object);
            }
        }
    }

    if is_button {
        if let Some(exports) = &mutation.export_values {
            dictionary_mut(document, field_id)?.set(
                "Opt",
                Object::Array(
                    exports
                        .iter()
                        .map(|export| pdf_text_string(export))
                        .collect(),
                ),
            );
        }
    }

    let mut any_mk_changed = false;
    let mut caption_changed = false;
    let field_fill = mutation.fill_color.as_ref();
    let field_border = mutation
        .stroke_color
        .as_ref()
        .or(mutation.border_color.as_ref());
    let field_text_mk = if is_button {
        mutation.text_color.as_ref()
    } else {
        None
    };
    let mut apply_field_colors = |mk: &mut Dictionary| {
        if let Some(components) = field_fill {
            set_mk_color(mk, b"BG", components);
            any_mk_changed = true;
        }
        if let Some(components) = field_border {
            set_mk_color(mk, b"BC", components);
            any_mk_changed = true;
        }
        if let Some(components) = field_text_mk {
            set_mk_color(mk, b"C", components);
            any_mk_changed = true;
        }
        for face in &mutation.captions {
            mk.set(caption_key(face.face), pdf_text_string(&face.value));
            any_mk_changed = true;
            if face.face == 0 {
                caption_changed = true;
            }
        }
        for face in &mutation.icons {
            if face.value.is_empty() {
                mk.remove(icon_key(face.face));
            } else {
                mk.set(icon_key(face.face), pdf_text_string(&face.value));
            }
            any_mk_changed = true;
        }
    };
    let field_mk_changed = field_fill.is_some()
        || field_border.is_some()
        || field_text_mk.is_some()
        || !mutation.captions.is_empty()
        || !mutation.icons.is_empty();
    if field_mk_changed {
        for widget_id in &widget_ids {
            with_mk(document, *widget_id, &mut apply_field_colors)?;
        }
    }
    if !field_embedded_icons.is_empty() {
        for widget_id in &widget_ids {
            with_mk(document, *widget_id, &mut |mk| {
                for (face, embedded) in &field_embedded_icons {
                    match embedded {
                        Some(icon) => {
                            mk.set(icon_key(*face), Object::Reference(icon.form_id));
                        }
                        None => {
                            mk.remove(icon_key(*face));
                        }
                    }
                    any_mk_changed = true;
                }
            })?;
        }
    }

    let mut widget_geometry_changed = vec![false; widget_ids.len()];
    let mut widget_rotation_changed = vec![false; widget_ids.len()];
    for widget in &mutation.widgets {
        let Some(widget_id) = widget_ids.get(widget.index).copied() else {
            continue;
        };
        if widget.line_width.is_some() || widget.border_style.is_some() {
            let style = widget.border_style.as_deref().and_then(normalize_border_style);
            update_widget_border(document, widget_id, widget.line_width, style)?;
            if let Some(changed) = widget_border_changed.get_mut(widget.index) {
                *changed = true;
            }
        }
        let mut apply_widget = |mk: &mut Dictionary| {
            if let Some(caption) = &widget.caption {
                let face = widget.caption_face.unwrap_or(0);
                mk.set(caption_key(face), pdf_text_string(caption));
                any_mk_changed = true;
                if face == 0 {
                    caption_changed = true;
                }
            }
            if let Some(icon) = &widget.icon {
                let face = widget.icon_face.unwrap_or(0);
                if icon.is_empty() {
                    mk.remove(icon_key(face));
                } else {
                    mk.set(icon_key(face), pdf_text_string(icon));
                }
                any_mk_changed = true;
            }
            if let Some(components) = &widget.color {
                set_mk_color(mk, b"C", components);
                any_mk_changed = true;
            }
            if let Some(components) = &widget.background {
                set_mk_color(mk, b"BG", components);
                any_mk_changed = true;
            }
            if let Some(components) = &widget.border_color {
                set_mk_color(mk, b"BC", components);
                any_mk_changed = true;
            }
            if let Some(artwork) = &widget.icon_artwork {
                let face = artwork.face.min(2);
                if let Some(embedded) = widget_embedded_icons.get(&(widget.index, face)) {
                    match embedded {
                        Some(icon) => {
                            mk.set(icon_key(face), Object::Reference(icon.form_id));
                        }
                        None => {
                            mk.remove(icon_key(face));
                        }
                    }
                    any_mk_changed = true;
                }
            }
        };
        let widget_mk_changed = widget.caption.is_some()
            || widget.icon.is_some()
            || widget.color.is_some()
            || widget.background.is_some()
            || widget.border_color.is_some()
            || widget.icon_artwork.is_some()
            || widget_rotations.contains_key(&widget.index);
        if widget_mk_changed {
            with_mk(document, widget_id, &mut apply_widget)?;
        }
        if let Some(rect) = widget_rects.get(&widget.index) {
            dictionary_mut(document, widget_id)?.set("Rect", pdf_rect_object(*rect));
            widget_geometry_changed[widget.index] = true;
        }
        if let Some(rotation) = widget_rotations.get(&widget.index) {
            with_mk(document, widget_id, &mut |mk| {
                mk.set("R", Object::Integer(*rotation));
            })?;
            widget_rotation_changed[widget.index] = true;
        }
        if let Some(state) = &widget.current_state {
            let dict = dictionary_mut(document, widget_id)?;
            if state.is_empty() {
                dict.remove(b"AS");
            } else {
                dict.set("AS", Object::Name(state.as_bytes().to_vec().into()));
            }
        }
        if let Some(annotation_flags) = widget.annotation_flags {
            dictionary_mut(document, widget_id)?
                .set("F", Object::Integer(i64::from(annotation_flags)));
        }
        if let Some(export) = &widget.export_value {
            if is_button {
                update_widget_export(document, field_id, widget.index, export)?;
            }
        }
    }

    let any_geometry_changed = widget_geometry_changed.iter().any(|changed| *changed);
    let any_rotation_changed = widget_rotation_changed.iter().any(|changed| *changed);
    let any_border_changed = widget_border_changed.iter().any(|changed| *changed);
    let effective_icon = |index: usize, face: u8| -> Option<&EmbeddedIcon> {
        match widget_embedded_icons.get(&(index, face)) {
            Some(value) => value.as_ref(),
            None => field_embedded_icons
                .get(&face)
                .and_then(|value| value.as_ref()),
        }
    };

    if is_button
        && effective_flags & (1 << 16) == 0
        && (any_geometry_changed || any_rotation_changed || any_border_changed)
    {
        let is_radio = effective_flags & (1 << 15) != 0;
        for (index, widget_id) in widget_ids.iter().enumerate() {
            if widget_geometry_changed[index]
                || widget_rotation_changed[index]
                || widget_border_changed[index]
            {
                regenerate_button_state_appearances(
                    document,
                    *widget_id,
                    is_radio,
                    old_widget_rotations.get(&index).copied().unwrap_or(0),
                )?;
            }
        }
    }

    if is_button
        && effective_flags & (1 << 16) != 0
        && (caption_changed
            || any_mk_changed
            || any_geometry_changed
            || any_rotation_changed
            || any_border_changed)
    {
        for (index, widget_id) in widget_ids.iter().enumerate() {
            let geometry = widget_geometry_changed[index];
            let rotation = widget_rotation_changed[index];
            if !(caption_changed
                || any_mk_changed
                || geometry
                || rotation
                || widget_border_changed[index])
            {
                continue;
            }
            let artwork = effective_icon(index, 0);
            let caption = widget_mk_caption(document, *widget_id)
                .or_else(|| field_mk_caption(document, field_id))
                .unwrap_or_default();
            if artwork.is_some() || !caption.is_empty() || geometry || rotation {
                regenerate_button_face_appearance(
                    document, field_id, *widget_id, 0, &caption, artwork,
                )?;
            }
            for face in [1u8, 2u8] {
                if let Some(artwork) = effective_icon(index, face) {
                    regenerate_button_face_appearance(
                        document,
                        field_id,
                        *widget_id,
                        face,
                        "",
                        Some(artwork),
                    )?;
                }
            }
        }
    }

    if field_type.as_slice() == b"Tx"
        && (rich_changed
            || mutation.flags.is_some()
            || da_changed
            || any_geometry_changed
            || any_rotation_changed
            || any_border_changed)
    {
        let value = text_display
            .unwrap_or_else(|| read_current_field_value(document, field_id).unwrap_or_default());
        regenerate_display(document, field_id, &widget_ids, &value)?;
    }
    if field_type.as_slice() == b"Ch"
        && (choice_changed
            || mutation.flags.is_some()
            || da_changed
            || any_geometry_changed
            || any_rotation_changed
            || any_border_changed)
    {
        let items = read_choice_items(document, field_id);
        let labels: Vec<String> = items.iter().map(|item| item.display.clone()).collect();
        let selected = current_choice_selection(document, field_id, &items);
        let top_index = field_top_index(document, field_id);
        let combo = effective_flags & (1 << 17) != 0;
        let display = selected
            .first()
            .and_then(|index| items.get(*index))
            .map(|item| item.display.clone())
            .unwrap_or_else(|| read_current_field_value(document, field_id).unwrap_or_default());
        regenerate_choice_appearance(
            document,
            field_id,
            &widget_ids,
            &labels,
            &selected,
            top_index,
            combo,
            &display,
        )?;
    }

    Ok(())
}

/// Applies property mutations and value assignments in one transaction, then
/// bakes appearances and saves incrementally or fully.
pub fn write_with_form_state(
    input: &PdfFile,
    assignments: &[FieldValue],
    mutations: &[FieldMutation],
    flatten: bool,
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    write_with_document_state(input, assignments, mutations, &[], flatten, incremental)
}

/// Applies field mutations, value assignments and OCG visibility changes in
/// one transaction, then bakes appearances and saves incrementally or fully.
pub fn write_with_document_state(
    input: &PdfFile,
    assignments: &[FieldValue],
    mutations: &[FieldMutation],
    ocg_states: &[OcgStateMutation],
    flatten: bool,
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    write_with_document_state_and_info(
        input,
        assignments,
        mutations,
        ocg_states,
        &crate::metadata::InfoEdits::default(),
        &[],
        &[],
        flatten,
        incremental,
    )
}

/// Applies field mutations, value assignments, OCG changes and `/Info`
/// metadata edits in one transaction, then bakes appearances and saves.
#[allow(clippy::too_many_arguments)]
pub fn write_with_document_state_and_info(
    input: &PdfFile,
    assignments: &[FieldValue],
    mutations: &[FieldMutation],
    ocg_states: &[OcgStateMutation],
    info_edits: &crate::metadata::InfoEdits,
    page_box_edits: &[PageBoxEdit],
    page_edits: &[PageEdit],
    flatten: bool,
    incremental: bool,
) -> Result<Vec<u8>, WriteError> {
    if input.version.is_none() {
        return Err(WriteError::NotPdf);
    }
    let mut document = input
        .document()
        .map_err(|error| WriteError::Parse(error.to_string()))?;
    let original = incremental.then(|| document.clone());
    apply_page_edits(&mut document, page_edits).map_err(WriteError::Edit)?;
    let mut protected: std::collections::BTreeSet<String> = assignments
        .iter()
        .filter(|assignment| named_field_read_only(&document, &assignment.name))
        .map(|assignment| assignment.name.clone())
        .collect();
    for mutation in mutations.iter().filter(|mutation| mutation.remove_field) {
        protected.insert(mutation.name.clone());
    }
    apply_field_mutations(&mut document, mutations).map_err(WriteError::Edit)?;
    crate::form_ocg::apply_ocg_states(&mut document, ocg_states).map_err(WriteError::Edit)?;
    for assignment in assignments {
        if protected.contains(&assignment.name) {
            continue;
        }
        fill_text_field(&mut document, &assignment.name, &assignment.value)
            .map_err(WriteError::Edit)?;
    }
    bake_form_appearances(&mut document).map_err(WriteError::Edit)?;
    if flatten {
        flatten_fields(&mut document).map_err(WriteError::Edit)?;
    }
    if !info_edits.is_empty() {
        crate::metadata::set_document_info(&mut document, info_edits)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
        crate::metadata::sync_xmp_from_info(&mut document)
            .map_err(|error| WriteError::Edit(error.to_string()))?;
    }
    apply_page_box_edits(&mut document, page_box_edits).map_err(WriteError::Edit)?;
    EditTransaction::save_document(document, input, original).map_err(WriteError::from)
}

fn apply_page_edits(document: &mut Document, edits: &[PageEdit]) -> Result<(), String> {
    for edit in edits {
        match edit {
            PageEdit::Delete { start, end } => {
                let pages: Vec<u32> = (*start..=*end).map(|page| page + 1).collect();
                crate::pages::remove_pages(document, &pages)
                    .map_err(|error| error.to_string())?;
            }
            PageEdit::Move { page, new_index } => {
                crate::pages::move_pages(
                    document,
                    crate::pages::PageSelection::Indices(vec![page + 1]),
                    new_index + 1,
                )
                .map_err(|error| error.to_string())?;
            }
            PageEdit::New {
                page,
                width,
                height,
            } => {
                crate::pages::insert_blank_page(document, *page, *width, *height)
                    .map_err(|error| error.to_string())?;
            }
            PageEdit::Rotate {
                start,
                end,
                rotation,
            } => {
                for page in *start..=*end {
                    crate::pages::set_page_rotation(document, page + 1, *rotation)
                        .map_err(|error| error.to_string())?;
                }
            }
            PageEdit::Labels { labels } => {
                crate::pages::set_page_labels(document, labels)
                    .map_err(|error| error.to_string())?;
            }
            PageEdit::TabOrder { page, order } => {
                crate::pages::set_page_tab_order(document, page + 1, order)
                    .map_err(|error| error.to_string())?;
            }
            PageEdit::PageAction {
                page,
                trigger,
                script,
                remove,
            } => {
                crate::pages::set_page_action(document, *page, trigger, script, *remove)
                    .map_err(|error| error.to_string())?;
            }
            PageEdit::Transitions {
                start,
                end,
                remove,
                duration,
                transition,
                trans_duration,
            } => {
                crate::pages::set_page_transitions(
                    document,
                    *start,
                    *end,
                    *remove,
                    *duration,
                    transition,
                    *trans_duration,
                )
                .map_err(|error| error.to_string())?;
            }
            PageEdit::Flatten { start, end } => {
                crate::formfill::flatten_annotations_in_range(document, *start, *end)
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(())
}

fn apply_page_box_edits(document: &mut Document, edits: &[PageBoxEdit]) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let pages = document.get_pages();
    for edit in edits {
        let key = match edit.box_name.as_str() {
            "Media" | "MediaBox" => "MediaBox",
            "Crop" | "CropBox" => "CropBox",
            "Trim" | "TrimBox" => "TrimBox",
            "Bleed" | "BleedBox" => "BleedBox",
            "Art" | "ArtBox" => "ArtBox",
            other => return Err(format!("unknown page box {other:?}")),
        };
        let [left, bottom, right, top] = edit.rect;
        if !left.is_finite()
            || !bottom.is_finite()
            || !right.is_finite()
            || !top.is_finite()
            || right <= left
            || top <= bottom
        {
            return Err(format!("invalid page box rectangle {:?}", edit.rect));
        }
        let rect = Object::Array(vec![
            Object::Real(left as f32),
            Object::Real(bottom as f32),
            Object::Real(right as f32),
            Object::Real(top as f32),
        ]);
        for page_number in edit.start.saturating_add(1)..=edit.end.saturating_add(1) {
            let Some((_, page_id)) = pages.iter().find(|(number, _)| **number == page_number) else {
                continue;
            };
            dictionary_mut(document, *page_id)?.set(key.as_bytes().to_vec(), rect.clone());
        }
    }
    Ok(())
}

fn add_form_field(
    document: &mut Document,
    name: &str,
    added: &AddedField,
    mutation_flags: Option<u32>,
) -> Result<ObjectId, String> {
    let rect = validate_widget_rect(added.rect)?;
    let page_number = added.page.saturating_add(1);
    let page_id = document
        .get_pages()
        .get(&page_number)
        .copied()
        .ok_or_else(|| format!("doc.addField: page {} does not exist", added.page))?;
    let (field_type, default_flags) = match added.field_type.as_str() {
        "text" => (b"Tx".as_slice(), 0u32),
        "button" => (b"Btn".as_slice(), 0u32),
        "pushbutton" => (b"Btn".as_slice(), 1u32 << 16),
        "combobox" => (b"Ch".as_slice(), 1u32 << 17),
        "listbox" => (b"Ch".as_slice(), 0u32),
        "signature" => (b"Sig".as_slice(), 0u32),
        other => {
            return Err(format!(
                "doc.addField: unsupported field type {other:?}"
            ))
        }
    };
    let flags = mutation_flags.unwrap_or(default_flags);
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"Annot".to_vec().into()));
    dict.set("Subtype", Object::Name(b"Widget".to_vec().into()));
    dict.set("T", pdf_text_string(name));
    dict.set(
        "FT",
        Object::Name(field_type.to_vec().into()),
    );
    dict.set("Rect", pdf_rect_object(rect));
    dict.set("P", Object::Reference(page_id));
    dict.set("F", Object::Integer(4));
    if flags != 0 {
        dict.set("Ff", Object::Integer(i64::from(flags)));
    }
    if field_type != b"Sig" {
        dict.set(
            "DA",
            pdf_text_string("/Helv 0 Tf 0 g"),
        );
    }
    if field_type == b"Btn" && flags & (1 << 16) == 0 {
        dict.set("V", Object::Name(b"Off".to_vec().into()));
        dict.set(
            "Opt",
            Object::Array(vec![pdf_text_string("Yes")]),
        );
    }
    let field_id = document.add_object(Object::Dictionary(dict));
    append_dict_array_object(document, page_id, b"Annots", Object::Reference(field_id))?;
    let acroform_id = ensure_acroform(document)?;
    append_dict_array_object(
        document,
        acroform_id,
        b"Fields",
        Object::Reference(field_id),
    )?;
    Ok(field_id)
}

fn ensure_acroform(document: &mut Document) -> Result<ObjectId, String> {
    let existing = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok().cloned());
    let acroform_id = match existing {
        Some(Object::Reference(id)) => id,
        Some(Object::Dictionary(dict)) => {
            let id = document.add_object(Object::Dictionary(dict));
            document
                .catalog_mut()
                .map_err(|error| format!("catalog: {error}"))?
                .set("AcroForm", Object::Reference(id));
            id
        }
        Some(_) => return Err("doc.addField: /AcroForm is not a dictionary".to_string()),
        None => {
            let id = document.add_object(Dictionary::new());
            document
                .catalog_mut()
                .map_err(|error| format!("catalog: {error}"))?
                .set("AcroForm", Object::Reference(id));
            id
        }
    };
    let has_da = document
        .get_dictionary(acroform_id)
        .ok()
        .is_some_and(|dict| dict.get(b"DA").is_ok());
    if !has_da {
        dictionary_mut(document, acroform_id)?.set(
            "DA",
            pdf_text_string("/Helv 0 Tf 0 g"),
        );
    }
    ensure_helv_font_resource(document, acroform_id)?;
    Ok(acroform_id)
}

fn ensure_helv_font_resource(document: &mut Document, acroform_id: ObjectId) -> Result<(), String> {
    let dr = document
        .get_dictionary(acroform_id)
        .map_err(|error| format!("AcroForm: {error}"))?
        .get(b"DR")
        .ok()
        .cloned();
    let dr_id = match dr {
        Some(Object::Reference(id)) => id,
        Some(Object::Dictionary(dict)) => {
            let id = document.add_object(Object::Dictionary(dict));
            dictionary_mut(document, acroform_id)?.set("DR", Object::Reference(id));
            id
        }
        _ => {
            let id = document.add_object(Dictionary::new());
            dictionary_mut(document, acroform_id)?.set("DR", Object::Reference(id));
            id
        }
    };
    let fonts = document
        .get_dictionary(dr_id)
        .map_err(|error| format!("AcroForm DR: {error}"))?
        .get(b"Font")
        .ok()
        .cloned();
    let has_helv = match &fonts {
        Some(Object::Reference(id)) => document
            .get_dictionary(*id)
            .ok()
            .is_some_and(|dict| dict.get(b"Helv").is_ok()),
        Some(Object::Dictionary(dict)) => dict.get(b"Helv").is_ok(),
        _ => false,
    };
    if has_helv {
        return Ok(());
    }
    let font_id = document.add_object(dictionary! {
        "Type" => Object::Name(b"Font".to_vec().into()),
        "Subtype" => Object::Name(b"Type1".to_vec().into()),
        "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
    });
    match fonts {
        Some(Object::Reference(id)) => {
            dictionary_mut(document, id)?.set("Helv", Object::Reference(font_id));
        }
        Some(Object::Dictionary(mut dict)) => {
            dict.set("Helv", Object::Reference(font_id));
            dictionary_mut(document, dr_id)?.set("Font", Object::Dictionary(dict));
        }
        _ => {
            let mut font_dict = Dictionary::new();
            font_dict.set("Helv", Object::Reference(font_id));
            dictionary_mut(document, dr_id)?.set("Font", Object::Dictionary(font_dict));
        }
    }
    Ok(())
}

fn append_dict_array_object(
    document: &mut Document,
    holder_id: ObjectId,
    key: &[u8],
    object: Object,
) -> Result<(), String> {
    let value = document
        .get_dictionary(holder_id)
        .map_err(|error| format!("field array holder: {error}"))?
        .get(key)
        .ok()
        .cloned();
    match value {
        Some(Object::Reference(array_id)) => {
            let array = document
                .get_object_mut(array_id)
                .map_err(|error| format!("field array: {error}"))?
                .as_array_mut()
                .map_err(|error| format!("field array: {error}"))?;
            array.push(object);
        }
        Some(Object::Array(mut array)) => {
            array.push(object);
            dictionary_mut(document, holder_id)?.set(key.to_vec(), Object::Array(array));
        }
        _ => {
            dictionary_mut(document, holder_id)?.set(key.to_vec(), Object::Array(vec![object]));
        }
    }
    Ok(())
}

fn remove_form_field(document: &mut Document, name: &str) -> Result<(), String> {
    let (field_id, _) = find_fillable_field(document, name)?;
    let widget_ids = mutation_widget_ids(document, field_id);
    let mut remove_ids = vec![field_id];
    let mut current = field_id;
    for _ in 0..32 {
        let parent = document
            .get_dictionary(current)
            .ok()
            .and_then(|dict| dict.get(b"Parent").ok())
            .and_then(|object| object.as_reference().ok());
        if let Some(parent_id) = parent {
            remove_array_reference(document, parent_id, b"Kids", current)?;
            if array_object_len(document, parent_id, b"Kids")? == 0 {
                if !remove_ids.contains(&parent_id) {
                    remove_ids.push(parent_id);
                }
                current = parent_id;
                continue;
            }
            break;
        }
        remove_acrofom_field_reference(document, current)?;
        break;
    }
    remove_widget_annotations(document, &widget_ids)?;
    for widget_id in widget_ids {
        if !remove_ids.contains(&widget_id) {
            remove_ids.push(widget_id);
        }
    }
    for id in remove_ids {
        document.objects.remove(&id);
    }
    Ok(())
}

fn array_object_len(
    document: &Document,
    holder_id: ObjectId,
    key: &[u8],
) -> Result<usize, String> {
    let dict = document
        .get_dictionary(holder_id)
        .map_err(|error| format!("field array holder: {error}"))?;
    let Some(value) = dict.get(key).ok() else {
        return Ok(0);
    };
    let array = match value {
        Object::Reference(id) => document
            .get_object(*id)
            .map_err(|error| format!("field array: {error}"))?
            .as_array()
            .map_err(|error| format!("field array: {error}"))?,
        other => other
            .as_array()
            .map_err(|error| format!("field array: {error}"))?,
    };
    Ok(array.len())
}

fn remove_array_reference(
    document: &mut Document,
    holder_id: ObjectId,
    key: &[u8],
    target: ObjectId,
) -> Result<(), String> {
    let value = document
        .get_dictionary(holder_id)
        .map_err(|error| format!("field array holder: {error}"))?
        .get(key)
        .ok()
        .cloned();
    match value {
        Some(Object::Reference(array_id)) => {
            if let Ok(Object::Array(array)) = document.get_object_mut(array_id) {
                array.retain(|item| item.as_reference().ok() != Some(target));
            }
        }
        Some(Object::Array(mut array)) => {
            array.retain(|item| item.as_reference().ok() != Some(target));
            dictionary_mut(document, holder_id)?.set(key.to_vec(), Object::Array(array));
        }
        _ => {}
    }
    Ok(())
}

fn remove_acrofom_field_reference(document: &mut Document, target: ObjectId) -> Result<(), String> {
    let acroform = document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok().cloned());
    match acroform {
        Some(Object::Reference(id)) => remove_array_reference(document, id, b"Fields", target),
        Some(Object::Dictionary(dict)) => {
            let fields = dict.get(b"Fields").ok().cloned();
            match fields {
                Some(Object::Reference(array_id)) => {
                    if let Ok(Object::Array(array)) = document.get_object_mut(array_id) {
                        array.retain(|item| item.as_reference().ok() != Some(target));
                    }
                    Ok(())
                }
                Some(Object::Array(mut array)) => {
                    array.retain(|item| item.as_reference().ok() != Some(target));
                    let catalog = document
                        .catalog_mut()
                        .map_err(|error| format!("catalog: {error}"))?;
                    if let Ok(Object::Dictionary(acroform)) = catalog.get_mut(b"AcroForm") {
                        acroform.set("Fields", Object::Array(array));
                    }
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        _ => Err("document has no /AcroForm".to_string()),
    }
}

fn remove_widget_annotations(
    document: &mut Document,
    widget_ids: &[ObjectId],
) -> Result<(), String> {
    if widget_ids.is_empty() {
        return Ok(());
    }
    let pages: Vec<ObjectId> = document.get_pages().values().copied().collect();
    for page_id in pages {
        let annots = document
            .get_dictionary(page_id)
            .ok()
            .and_then(|page| page.get(b"Annots").ok().cloned());
        match annots {
            Some(Object::Reference(array_id)) => {
                if let Ok(Object::Array(array)) = document.get_object_mut(array_id) {
                    array.retain(|item| {
                        item.as_reference()
                            .ok()
                            .is_none_or(|id| !widget_ids.contains(&id))
                    });
                }
            }
            Some(Object::Array(mut array)) => {
                array.retain(|item| {
                    item.as_reference()
                        .ok()
                        .is_none_or(|id| !widget_ids.contains(&id))
                });
                let page = dictionary_mut(document, page_id)?;
                if array.is_empty() {
                    page.remove(b"Annots");
                } else {
                    page.set("Annots", Object::Array(array));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn dictionary_mut(document: &mut Document, id: ObjectId) -> Result<&mut Dictionary, String> {
    document
        .get_dictionary_mut(id)
        .map_err(|error| format!("field object: {error}"))
}

fn inherited_name(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<Vec<u8>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(name) = dict.get(key).and_then(Object::as_name) {
            return Some(name.to_vec());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn mutation_widget_ids(document: &Document, field_id: ObjectId) -> Vec<ObjectId> {
    let Ok(dict) = document.get_dictionary(field_id) else {
        return vec![field_id];
    };
    let is_widget = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Widget");
    let mut widgets = Vec::new();
    if is_widget {
        widgets.push(field_id);
    }
    if let Ok(kids) = dict.get_deref(b"Kids", document).and_then(Object::as_array) {
        for kid in kids {
            let Object::Reference(id) = kid else {
                continue;
            };
            let kid_is_widget = document
                .get_dictionary(*id)
                .ok()
                .and_then(|dict| dict.get(b"Subtype").and_then(Object::as_name).ok())
                .is_some_and(|name| name == b"Widget");
            if kid_is_widget {
                widgets.push(*id);
            }
        }
    }
    if widgets.is_empty() {
        widgets.push(field_id);
    }
    widgets
}

fn pdf_text_string(text: &str) -> Object {
    let ascii = text.chars().all(|ch| (' '..='~').contains(&ch));
    if ascii {
        Object::String(text.as_bytes().to_vec().into(), StringFormat::Literal)
    } else {
        let mut units = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            units.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(units.into(), StringFormat::Hexadecimal)
    }
}

fn build_da(
    base: Option<&str>,
    font: Option<&str>,
    size: Option<f64>,
    color: Option<&[f64]>,
) -> String {
    let (mut font_name, mut font_size, _) = base
        .map(parse_da)
        .unwrap_or_else(|| ("Helv".to_string(), 12.0, [0.0, 0.0, 0.0]));
    if let Some(font) = font {
        let trimmed = font.trim().trim_start_matches('/');
        if !trimmed.is_empty() {
            font_name = trimmed.to_string();
        }
    }
    if let Some(size) = size {
        if size.is_finite() && size >= 0.0 {
            font_size = size as f32;
        }
    }
    let color_ops = match color {
        Some(components) => color_ops(components),
        None => base
            .map(base_color_ops)
            .unwrap_or_else(|| "0 g".to_string()),
    };
    format!("/{font_name} {font_size} Tf {color_ops}")
}

fn base_color_ops(base: &str) -> String {
    let tokens: Vec<&str> = base.split_whitespace().collect();
    let mut color = String::from("0 g");
    for (index, token) in tokens.iter().enumerate() {
        match *token {
            "g" if index >= 1 => color = format!("{} g", tokens[index - 1]),
            "rg" if index >= 3 => {
                color = format!(
                    "{} {} {} rg",
                    tokens[index - 3],
                    tokens[index - 2],
                    tokens[index - 1]
                );
            }
            "k" if index >= 4 => {
                color = format!(
                    "{} {} {} {} k",
                    tokens[index - 4],
                    tokens[index - 3],
                    tokens[index - 2],
                    tokens[index - 1]
                );
            }
            _ => {}
        }
    }
    color
}

fn color_ops(components: &[f64]) -> String {
    let finite = |value: &f64| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    match components.len() {
        0 => "0 g".to_string(),
        1 => format!("{} g", finite(&components[0])),
        2 | 3 => format!(
            "{} {} {} rg",
            finite(&components[0]),
            finite(components.get(1).unwrap_or(&0.0)),
            finite(components.get(2).unwrap_or(&0.0))
        ),
        _ => format!(
            "{} {} {} {} k",
            finite(&components[0]),
            finite(&components[1]),
            finite(&components[2]),
            finite(&components[3])
        ),
    }
}

fn read_field_value_object(document: &Document, field_id: ObjectId, key: &[u8]) -> Option<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Some(text) = object_text(document, dict.get(key).ok()) {
            return Some(text);
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_current_field_value(document: &Document, field_id: ObjectId) -> Option<String> {
    read_field_value_object(document, field_id, b"V")
        .or_else(|| read_field_value_object(document, field_id, b"DV"))
}

fn object_text(document: &Document, object: Option<&Object>) -> Option<String> {
    match object? {
        Object::String(bytes, _) => Some(torcular_content::metadata::decode_pdf_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Real(value) => Some(value.to_string()),
        Object::Array(values) => {
            let joined = values
                .iter()
                .filter_map(|value| object_text(document, Some(value)))
                .collect::<Vec<_>>()
                .join(", ");
            (!joined.is_empty()).then_some(joined)
        }
        Object::Reference(id) => object_text(document, document.get_object(*id).ok()),
        _ => None,
    }
}

fn read_inherited_opt(document: &Document, field_id: ObjectId) -> Option<Vec<Object>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(options) = dict.get_deref(b"Opt", document).and_then(Object::as_array) {
            return Some(options.to_vec());
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_choice_items(document: &Document, field_id: ObjectId) -> Vec<ChoiceItem> {
    read_inherited_opt(document, field_id)
        .unwrap_or_default()
        .iter()
        .map(|option| match option {
            Object::String(bytes, _) => {
                let text = torcular_content::metadata::decode_pdf_string(bytes);
                ChoiceItem {
                    export: text.clone(),
                    display: text,
                }
            }
            Object::Name(name) => {
                let text = String::from_utf8_lossy(name).into_owned();
                ChoiceItem {
                    export: text.clone(),
                    display: text,
                }
            }
            Object::Array(pair) => {
                let export = pair
                    .first()
                    .and_then(|value| object_text(document, Some(value)))
                    .unwrap_or_default();
                let display = pair
                    .get(1)
                    .and_then(|value| object_text(document, Some(value)))
                    .unwrap_or_else(|| export.clone());
                ChoiceItem { export, display }
            }
            _ => ChoiceItem {
                export: String::new(),
                display: String::new(),
            },
        })
        .collect()
}

fn write_choice_opt(
    document: &mut Document,
    field_id: ObjectId,
    items: &[ChoiceItem],
) -> Result<(), String> {
    let options: Vec<Object> = items
        .iter()
        .map(|item| {
            if item.export == item.display {
                pdf_text_string(&item.export)
            } else {
                Object::Array(vec![
                    pdf_text_string(&item.export),
                    pdf_text_string(&item.display),
                ])
            }
        })
        .collect();
    dictionary_mut(document, field_id)?.set("Opt", Object::Array(options));
    Ok(())
}

fn read_choice_indices(document: &Document, field_id: ObjectId) -> Option<Vec<usize>> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        let dict = document.get_dictionary(id).ok()?;
        if let Ok(object) = dict.get_deref(b"I", document) {
            let raw: Vec<i64> = match object {
                Object::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_i64().ok())
                    .collect(),
                other => other.as_i64().ok().into_iter().collect(),
            };
            return Some(
                raw.into_iter()
                    .filter(|index| *index >= 0)
                    .map(|index| index as usize)
                    .collect(),
            );
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn current_choice_selection(
    document: &Document,
    field_id: ObjectId,
    items: &[ChoiceItem],
) -> Vec<usize> {
    if let Some(indices) = read_choice_indices(document, field_id) {
        let filtered: Vec<usize> = indices
            .into_iter()
            .filter(|index| *index < items.len())
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    if let Some(value) = read_current_field_value(document, field_id) {
        if let Some(index) = items.iter().position(|item| item.export == value) {
            return vec![index];
        }
        let parts: Vec<String> = value
            .split(',')
            .map(|part| part.trim().to_string())
            .collect();
        let mut indices = Vec::new();
        for part in parts {
            if let Some(index) = items.iter().position(|item| item.export == part) {
                indices.push(index);
            }
        }
        return indices;
    }
    Vec::new()
}

fn field_top_index(document: &Document, field_id: ObjectId) -> usize {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Some(value) = dict
            .get(b"TI")
            .ok()
            .and_then(|object| object.as_i64().ok())
            .filter(|value| *value >= 0)
        {
            return value as usize;
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    0
}

fn with_mk(
    document: &mut Document,
    widget_id: ObjectId,
    apply: &mut impl FnMut(&mut Dictionary),
) -> Result<(), String> {
    let mut mk = match document.get_dictionary(widget_id).ok().and_then(|dict| {
        match dict.get(b"MK").ok()? {
            Object::Dictionary(mk) => Some(mk.clone()),
            Object::Reference(id) => document.get_dictionary(*id).ok().cloned(),
            _ => None,
        }
    }) {
        Some(mk) => mk,
        None => Dictionary::default(),
    };
    apply(&mut mk);
    dictionary_mut(document, widget_id)?.set("MK", Object::Dictionary(mk));
    Ok(())
}

fn set_mk_color(mk: &mut Dictionary, key: &[u8], components: &[f64]) {
    let array: Vec<Object> = components
        .iter()
        .map(|component| {
            let value = if component.is_finite() {
                component.clamp(0.0, 1.0)
            } else {
                0.0
            };
            Object::Real(value as f32)
        })
        .collect();
    mk.set(key, Object::Array(array));
}

fn caption_key(face: u8) -> &'static [u8] {
    match face {
        1 => b"RC",
        2 => b"AC",
        _ => b"CA",
    }
}

fn icon_key(face: u8) -> &'static [u8] {
    match face {
        1 => b"RI",
        2 => b"IX",
        _ => b"I",
    }
}

fn update_widget_export(
    document: &mut Document,
    field_id: ObjectId,
    index: usize,
    export: &str,
) -> Result<(), String> {
    let existing = read_inherited_opt(document, field_id).unwrap_or_default();
    let mut options = existing;
    while options.len() <= index {
        options.push(Object::String(Vec::new().into(), StringFormat::Literal));
    }
    options[index] = pdf_text_string(export);
    dictionary_mut(document, field_id)?.set("Opt", Object::Array(options));
    Ok(())
}

fn read_mk_dict(document: &Document, id: ObjectId) -> Option<Dictionary> {
    let dict = document.get_dictionary(id).ok()?;
    match dict.get(b"MK").ok()? {
        Object::Dictionary(mk) => Some(mk.clone()),
        Object::Reference(mk_id) => document.get_dictionary(*mk_id).ok().cloned(),
        _ => None,
    }
}

fn widget_mk_caption(document: &Document, widget_id: ObjectId) -> Option<String> {
    let mk = read_mk_dict(document, widget_id)?;
    match mk.get(b"CA").ok()? {
        Object::String(bytes, _) => Some(torcular_content::metadata::decode_pdf_string(bytes)),
        _ => None,
    }
}

fn field_mk_caption(document: &Document, field_id: ObjectId) -> Option<String> {
    let mut current = Some(field_id);
    for _ in 0..32 {
        let id = current?;
        if let Some(caption) = widget_mk_caption(document, id) {
            return Some(caption);
        }
        current = document
            .get_dictionary(id)
            .ok()?
            .get(b"Parent")
            .ok()
            .and_then(|parent| parent.as_reference().ok());
    }
    None
}

fn read_mk_array(document: &Document, widget_id: ObjectId, key: &[u8]) -> Option<Vec<f32>> {
    let mk = read_mk_dict(document, widget_id)?;
    let array = mk.get(key).ok()?.as_array().ok()?;
    Some(
        array
            .iter()
            .filter_map(|value| value.as_float().ok().map(|value| value as f32))
            .collect(),
    )
}

fn mk_color_ops(components: &[f32]) -> String {
    match components.len() {
        0 => "0 g".to_string(),
        1 => format!("{} g", components[0]),
        2 | 3 => format!(
            "{} {} {} rg",
            components[0],
            components.get(1).copied().unwrap_or(0.0),
            components.get(2).copied().unwrap_or(0.0)
        ),
        _ => format!(
            "{} {} {} {} k",
            components[0], components[1], components[2], components[3]
        ),
    }
}

fn set_widget_appearance_face(
    document: &mut Document,
    widget_id: ObjectId,
    face: u8,
    appearance_id: ObjectId,
) -> Result<(), String> {
    let mut ap = match document
        .get_dictionary(widget_id)
        .ok()
        .and_then(|dict| dict.get(b"AP").ok().cloned())
    {
        Some(Object::Dictionary(dict)) => dict,
        Some(Object::Reference(id)) => document
            .get_dictionary(id)
            .ok()
            .cloned()
            .unwrap_or_default(),
        _ => Dictionary::default(),
    };
    let key = match face {
        1 => "R",
        2 => "D",
        _ => "N",
    };
    ap.set(key, Object::Reference(appearance_id));
    dictionary_mut(document, widget_id)?.set("AP", Object::Dictionary(ap));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn regenerate_button_face_appearance(
    document: &mut Document,
    field_id: ObjectId,
    widget_id: ObjectId,
    face: u8,
    caption: &str,
    artwork: Option<&EmbeddedIcon>,
) -> Result<bool, String> {
    if artwork.is_none() && !caption.is_empty() && !appearance_text_encodable(caption) {
        return defer_appearance(document);
    }
    let rect = document
        .get_dictionary(widget_id)
        .ok()
        .and_then(annotation_rect)
        .unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let physical_width = rect[2] - rect[0];
    let physical_height = rect[3] - rect[1];
    if physical_width <= 0.0 || physical_height <= 0.0 {
        return Ok(false);
    }
    let rotation = widget_rotation_degrees(document, widget_id);
    let (width, height, rotation_cm) = rotation_layout(rotation, physical_width, physical_height);
    let background = read_mk_array(document, widget_id, b"BG")
        .map(|components| mk_color_ops(&components))
        .unwrap_or_else(|| "1 1 1 rg".to_string());
    let mut content = String::from("/Tx BMC\nq\n");
    if let Some(rotation_cm) = &rotation_cm {
        content.push_str(rotation_cm);
        content.push('\n');
    }
    content.push_str(&format!("{background} 0 0 {width:.2} {height:.2} re f\n"));
    let mut resources = Dictionary::default();
    if let Some(icon) = artwork {
        let scale = (width / icon.width.max(1.0))
            .min(height / icon.height.max(1.0))
            .max(0.0001);
        let drawn_width = icon.width * scale;
        let drawn_height = icon.height * scale;
        let x = (width - drawn_width) / 2.0;
        let y = (height - drawn_height) / 2.0;
        content.push_str(&format!(
            "q {drawn_width:.3} 0 0 {drawn_height:.3} {x:.3} {y:.3} cm /Ico0 Do Q\n"
        ));
        let mut xobjects = Dictionary::default();
        xobjects.set(b"Ico0".to_vec(), Object::Reference(icon.form_id));
        resources.set("XObject", Object::Dictionary(xobjects));
    } else if !caption.is_empty() {
        let Some(da) = field_default_appearance(document, field_id, &[widget_id]) else {
            return defer_appearance(document);
        };
        let (font_name, mut font_size, da_color) = parse_da(&da);
        let Some(font_id) = da_font_resource(document, field_id, widget_id, &font_name) else {
            return defer_appearance(document);
        };
        if font_size <= 0.0 {
            let characters = caption.chars().count().max(1) as f32;
            font_size = (height * 0.7)
                .min(width / (characters * 0.5))
                .clamp(1.0, 200.0);
        }
        let text_color = read_mk_array(document, widget_id, b"C")
            .map(|components| mk_color_ops(&components))
            .unwrap_or_else(|| {
                color_ops(&[da_color[0] as f64, da_color[1] as f64, da_color[2] as f64])
            });
        let text_width = caption.chars().count() as f32 * font_size * 0.5;
        let x = ((width - text_width) / 2.0).max(2.0);
        let baseline = (height - font_size) / 2.0 + font_size * 0.2;
        content.push_str(&format!(
            "BT\n/{font_name} {font_size:.2} Tf {text_color}\n1 0 0 1 {x:.2} {baseline:.2} Tm ({}) Tj\nET\n",
            escape_literal(caption)
        ));
        let mut fonts = Dictionary::default();
        fonts.set(font_name.as_bytes().to_vec(), Object::Reference(font_id));
        resources.set("Font", Object::Dictionary(fonts));
    }
    content.push_str("Q\nEMC\n");
    let mut appearance_dict = dictionary! {
        "Type" => Object::Name(b"XObject".to_vec().into()),
        "Subtype" => Object::Name(b"Form".to_vec().into()),
        "BBox" => vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(physical_width.round() as i64),
            Object::Integer(physical_height.round() as i64),
        ],
    };
    if !resources.is_empty() {
        appearance_dict.set("Resources", Object::Dictionary(resources));
    }
    let appearance_id = document.add_object(Stream::new(appearance_dict, content.into_bytes()));
    set_widget_appearance_face(document, widget_id, face, appearance_id)?;
    Ok(true)
}

fn state_resolve_stream(document: &Document, object: &Object) -> Option<Stream> {
    let mut current = object;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            Object::Stream(stream) => return Some(stream.clone()),
            _ => return None,
        }
    }
    None
}

fn state_object_numbers(object: Option<&Object>) -> Option<Vec<f32>> {
    let values = object?.as_array().ok()?;
    Some(
        values
            .iter()
            .filter_map(|value| value.as_float().ok().map(|value| value as f32))
            .collect(),
    )
}

fn old_appearance_transform(
    bbox: [f32; 4],
    matrix: Option<[f32; 6]>,
    logical_width: f32,
    logical_height: f32,
) -> Option<String> {
    let transform_point = |matrix: &[f32; 6], x: f32, y: f32| -> (f32, f32) {
        (
            matrix[0] * x + matrix[2] * y + matrix[4],
            matrix[1] * x + matrix[3] * y + matrix[5],
        )
    };
    let corners = [
        (bbox[0], bbox[1]),
        (bbox[2], bbox[1]),
        (bbox[2], bbox[3]),
        (bbox[0], bbox[3]),
    ];
    let (min_x, min_y, max_x, max_y) = if let Some(matrix) = matrix.as_ref() {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (x, y) in corners {
            let (tx, ty) = transform_point(matrix, x, y);
            if !tx.is_finite() || !ty.is_finite() {
                return None;
            }
            min_x = min_x.min(tx);
            min_y = min_y.min(ty);
            max_x = max_x.max(tx);
            max_y = max_y.max(ty);
        }
        (min_x, min_y, max_x, max_y)
    } else {
        (
            bbox[0].min(bbox[2]),
            bbox[1].min(bbox[3]),
            bbox[0].max(bbox[2]),
            bbox[1].max(bbox[3]),
        )
    };
    let old_width = max_x - min_x;
    let old_height = max_y - min_y;
    if !old_width.is_finite() || !old_height.is_finite() || old_width <= 0.0 || old_height <= 0.0 {
        return None;
    }
    let sx = logical_width / old_width;
    let sy = logical_height / old_height;
    let tx = if min_x.abs() < 1e-6 { 0.0 } else { -min_x * sx };
    let ty = if min_y.abs() < 1e-6 { 0.0 } else { -min_y * sy };
    if !sx.is_finite() || !sy.is_finite() || !tx.is_finite() || !ty.is_finite() {
        return None;
    }
    let identity =
        (sx - 1.0).abs() < 1e-5 && (sy - 1.0).abs() < 1e-5 && tx.abs() < 1e-4 && ty.abs() < 1e-4;
    let matrix_non_identity = matrix.is_some_and(|matrix| {
        let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        matrix
            .iter()
            .zip(identity.iter())
            .any(|(value, expected)| (value - expected).abs() > 1e-5)
    });
    if identity && !matrix_non_identity {
        return None;
    }
    let mut transform = String::new();
    if !identity {
        transform.push_str(&format!("{sx:.6} 0 0 {sy:.6} {tx:.4} {ty:.4} cm"));
    }
    if matrix_non_identity {
        if !transform.is_empty() {
            transform.push('\n');
        }
        let matrix = matrix.expect("matrix was checked above");
        transform.push_str(&format!(
            "{:.6} {:.6} {:.6} {:.6} {:.4} {:.4} cm",
            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5]
        ));
    }
    Some(transform)
}

fn circle_path_ops(cx: f32, cy: f32, radius: f32) -> String {
    let kappa = radius * 0.552_284_8;
    let top = cy + radius;
    let bottom = cy - radius;
    let left = cx - radius;
    let right = cx + radius;
    format!(
        "{cx:.2} {top:.2} m {:.2} {top:.2} {right:.2} {:.2} {right:.2} {cy:.2} c {right:.2} {:.2} {:.2} {bottom:.2} {cx:.2} {bottom:.2} c {:.2} {bottom:.2} {left:.2} {:.2} {left:.2} {cy:.2} c {left:.2} {:.2} {:.2} {top:.2} {cx:.2} {top:.2} c h",
        cx + kappa,
        cy + kappa,
        cy - kappa,
        cx + kappa,
        cx - kappa,
        cy - kappa,
        cy + kappa,
        cx - kappa,
    )
}

#[allow(clippy::too_many_arguments)]
fn fallback_state_appearance_ops(
    is_radio: bool,
    is_on: bool,
    logical_width: f32,
    logical_height: f32,
    background: &str,
    border: Option<&str>,
    mark: &str,
    border_width: f32,
    border_style: Option<&str>,
) -> String {
    let width = logical_width.max(0.01);
    let height = logical_height.max(0.01);
    let border_color = border.unwrap_or("0 g");
    let border_width = border_width.clamp(0.0, 100.0);
    let dash = if border_style == Some("dashed") {
        "[3 3] 0 d "
    } else {
        ""
    };
    let mut ops = String::new();
    ops.push_str(&format!("{background} 0 0 {width:.2} {height:.2} re f\n"));
    if is_radio {
        let cx = width / 2.0;
        let cy = height / 2.0;
        let radius = ((width.min(height) / 2.0) - border_width / 2.0).max(0.01);
        if border_width > 0.0 {
            ops.push_str(&format!(
                "{border_color} {border_width:.2} w {dash}{} S\n",
                circle_path_ops(cx, cy, radius)
            ));
        }
        if is_on {
            let dot_radius = (radius * 0.55).max(0.01);
            ops.push_str(&format!(
                "{mark} [] 0 d {} f\n",
                circle_path_ops(cx, cy, dot_radius)
            ));
        }
    } else {
        let inset = (border_width / 2.0).min(width / 2.0).min(height / 2.0);
        let box_width = (width - border_width).max(0.0);
        let box_height = (height - border_width).max(0.0);
        if border_width > 0.0 {
            ops.push_str(&format!(
                "{border_color} {border_width:.2} w {dash}{inset:.2} {inset:.2} {box_width:.2} {box_height:.2} re S\n"
            ));
        }
        if is_on {
            let line_width = (width.min(height) * 0.12).clamp(1.0, 4.0);
            ops.push_str(&format!(
                "{mark} [] 0 d {line_width:.2} w 1 J 1 j {:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l S\n",
                width * 0.20,
                height * 0.52,
                width * 0.40,
                height * 0.27,
                width * 0.82,
                height * 0.76
            ));
        }
    }
    ops
}

fn unwrap_generated_state_content(content: &str, old_rotation_cm: Option<&str>) -> Option<String> {
    let body = content.strip_prefix("/Tx BMC\nq\n")?;
    let body = body.strip_suffix("Q\nEMC\n")?;
    if let Some(rotation_cm) = old_rotation_cm {
        let prefix = format!("{rotation_cm}\n");
        return Some(body.strip_prefix(&prefix)?.to_string());
    }
    Some(body.to_string())
}

#[allow(clippy::too_many_arguments)]
fn state_appearance_content(
    old_stream: Option<&Stream>,
    old_rotation: i64,
    is_on: bool,
    is_radio: bool,
    logical_width: f32,
    logical_height: f32,
    rotation_cm: Option<&str>,
    background: &str,
    border: Option<&str>,
    mark: &str,
    border_width: f32,
    border_style: Option<&str>,
) -> String {
    let mut old_content = old_stream
        .and_then(|stream| {
            stream
                .get_plain_content()
                .ok()
                .or_else(|| Some(stream.content.clone()))
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let mut old_logical_size: Option<(f32, f32)> = None;
    if let Some(stream) = old_stream {
        if let Some(bbox) = state_object_numbers(stream.dict.get(b"BBox").ok())
            .filter(|bbox| bbox.len() == 4)
            .map(|bbox| [bbox[0], bbox[1], bbox[2], bbox[3]])
        {
            let (old_physical_width, old_physical_height) =
                ((bbox[2] - bbox[0]).abs(), (bbox[3] - bbox[1]).abs());
            let (old_logical_width, old_logical_height, old_rotation_cm) =
                rotation_layout(old_rotation, old_physical_width, old_physical_height);
            if let Some(inner) =
                unwrap_generated_state_content(&old_content, old_rotation_cm.as_deref())
            {
                old_content = inner;
                old_logical_size = Some((old_logical_width, old_logical_height));
            }
        }
    }
    let mut content = String::from("/Tx BMC\nq\n");
    if let Some(rotation_cm) = rotation_cm {
        content.push_str(rotation_cm);
        content.push('\n');
    }
    if old_content.trim().is_empty() {
        content.push_str(&fallback_state_appearance_ops(
            is_radio,
            is_on,
            logical_width,
            logical_height,
            background,
            border,
            mark,
            border_width,
            border_style,
        ));
    } else {
        if let Some((old_width, old_height)) = old_logical_size {
            if old_width > 0.0 && old_height > 0.0 {
                let sx = logical_width / old_width;
                let sy = logical_height / old_height;
                if (sx - 1.0).abs() > 1e-5 || (sy - 1.0).abs() > 1e-5 {
                    content.push_str(&format!("{sx:.6} 0 0 {sy:.6} 0.0000 0.0000 cm\n"));
                }
            }
        } else if let Some(stream) = old_stream {
            if let Some(bbox) = state_object_numbers(stream.dict.get(b"BBox").ok())
                .filter(|bbox| bbox.len() == 4)
                .map(|bbox| [bbox[0], bbox[1], bbox[2], bbox[3]])
            {
                let matrix = state_object_numbers(stream.dict.get(b"Matrix").ok())
                    .filter(|matrix| matrix.len() == 6)
                    .map(|matrix| {
                        [
                            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5],
                        ]
                    });
                if let Some(transform) =
                    old_appearance_transform(bbox, matrix, logical_width, logical_height)
                {
                    content.push_str(&transform);
                    content.push('\n');
                }
            }
        }
        content.push_str(&old_content);
        if !old_content.ends_with('\n') {
            content.push('\n');
        }
    }
    content.push_str("Q\nEMC\n");
    content
}

fn regenerate_button_state_appearances(
    document: &mut Document,
    widget_id: ObjectId,
    is_radio: bool,
    old_rotation: i64,
) -> Result<bool, String> {
    let Some(widget) = document.get_dictionary(widget_id).ok().cloned() else {
        return Ok(false);
    };
    let Some(ap_value) = widget.get(b"AP").ok().cloned() else {
        return Ok(false);
    };
    let (ap_id, mut ap_dict) = match ap_value {
        Object::Reference(id) => match document.get_object(id).ok() {
            Some(Object::Dictionary(dict)) => (Some(id), dict.clone()),
            _ => return Ok(false),
        },
        Object::Dictionary(dict) => (None, dict),
        _ => return Ok(false),
    };
    let Some(normal_value) = ap_dict.get(b"N").ok().cloned() else {
        return Ok(false);
    };
    let (states, normal_id) = match normal_value {
        Object::Reference(id) => match document.get_object(id).ok() {
            Some(Object::Dictionary(dict)) => (dict.clone(), Some(id)),
            _ => return Ok(false),
        },
        Object::Dictionary(dict) => (dict, None),
        _ => return Ok(false),
    };
    if states.is_empty() {
        return Ok(false);
    }
    let Some(rect) = annotation_rect(&widget) else {
        return Ok(false);
    };
    let physical_width = rect[2] - rect[0];
    let physical_height = rect[3] - rect[1];
    if physical_width <= 0.0 || physical_height <= 0.0 {
        return Ok(false);
    }
    let rotation = widget_rotation_degrees(document, widget_id);
    let (logical_width, logical_height, rotation_cm) =
        rotation_layout(rotation, physical_width, physical_height);
    let (border_width, border_style) = widget_border_width_and_style(document, &widget);
    let background = read_mk_array(document, widget_id, b"BG")
        .map(|components| mk_color_ops(&components))
        .unwrap_or_else(|| "1 1 1 rg".to_string());
    let border =
        read_mk_array(document, widget_id, b"BC").map(|components| mk_color_ops(&components));
    let mark = read_mk_array(document, widget_id, b"C")
        .map(|components| mk_color_ops(&components))
        .unwrap_or_else(|| "0 g".to_string());
    let entries: Vec<(Vec<u8>, Object)> = states
        .iter()
        .map(|(name, value)| (name.as_ref().to_vec(), value.clone()))
        .collect();
    let mut updated = states.clone();
    for (name, value) in entries {
        let old_stream = state_resolve_stream(document, &value);
        let is_on = !name.eq_ignore_ascii_case(b"Off");
        let content = state_appearance_content(
            old_stream.as_ref(),
            old_rotation,
            is_on,
            is_radio,
            logical_width,
            logical_height,
            rotation_cm.as_deref(),
            &background,
            border.as_deref(),
            &mark,
            border_width,
            border_style.as_deref(),
        );
        let mut dict = dictionary! {
            "Type" => Object::Name(b"XObject".to_vec().into()),
            "Subtype" => Object::Name(b"Form".to_vec().into()),
            "BBox" => vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(physical_width.round() as i64),
                Object::Integer(physical_height.round() as i64),
            ],
        };
        if let Some(stream) = old_stream.as_ref() {
            for key in [b"Resources".as_slice(), b"Group".as_slice()] {
                if let Ok(value) = stream.dict.get(key) {
                    dict.set(key.to_vec(), value.clone());
                }
            }
        }
        let appearance_id = document.add_object(Stream::new(dict, content.into_bytes()));
        updated.set(name, Object::Reference(appearance_id));
    }
    if let Some(id) = normal_id {
        *document
            .get_object_mut(id)
            .map_err(|error| format!("appearance state dictionary: {error}"))? =
            Object::Dictionary(updated);
        return Ok(true);
    }
    ap_dict.set("N", Object::Dictionary(updated));
    if let Some(id) = ap_id {
        *document
            .get_object_mut(id)
            .map_err(|error| format!("appearance dictionary: {error}"))? =
            Object::Dictionary(ap_dict);
    } else {
        dictionary_mut(document, widget_id)?.set("AP", Object::Dictionary(ap_dict));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_content::document_form_fields;
    use torcular_js::{FaceText, WidgetMutation};
    use torcular_syntax::lopdf::Dictionary as LopdfDictionary;

    fn form_fixture() -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Font".to_vec().into()),
            "Subtype" => Object::Name(b"Type1".to_vec().into()),
            "BaseFont" => Object::Name(b"Helvetica".to_vec().into()),
        });
        let dr_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
        });
        let content_id = doc.add_object(Stream::new(
            LopdfDictionary::default(),
            b"0 0 400 300 re S".to_vec(),
        ));
        let rich_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Tx".to_vec().into()),
            "T" => Object::String(b"rich".to_vec().into(), StringFormat::Literal),
            "V" => Object::String(b"old".to_vec().into(), StringFormat::Literal),
            "DV" => Object::String(b"old".to_vec().into(), StringFormat::Literal),
            "RV" => Object::String(b"<p>old</p>".to_vec().into(), StringFormat::Literal),
            "Ff" => Object::Integer(1 << 25),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 150.into(), 250.into(), 180.into()],
            "P" => Object::Reference(page_id),
        });
        let choice_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Ch".to_vec().into()),
            "T" => Object::String(b"choice".to_vec().into(), StringFormat::Literal),
            "V" => Object::String(b"a".to_vec().into(), StringFormat::Literal),
            "Opt" => vec![
                Object::Array(vec![
                    Object::String(b"a".to_vec().into(), StringFormat::Literal),
                    Object::String(b"Alpha".to_vec().into(), StringFormat::Literal),
                ]),
                Object::Array(vec![
                    Object::String(b"b".to_vec().into(), StringFormat::Literal),
                    Object::String(b"Beta".to_vec().into(), StringFormat::Literal),
                ]),
            ],
            "I" => Object::Integer(0),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 90.into(), 250.into(), 130.into()],
            "P" => Object::Reference(page_id),
        });
        let button_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Btn".to_vec().into()),
            "T" => Object::String(b"button".to_vec().into(), StringFormat::Literal),
            "Ff" => Object::Integer(1 << 16),
            "MK" => dictionary! {
                "CA" => Object::String(b"Old".to_vec().into(), StringFormat::Literal),
            },
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "Rect" => vec![50.into(), 40.into(), 150.into(), 70.into()],
            "P" => Object::Reference(page_id),
        });
        let off_id = doc.add_object(Stream::new(LopdfDictionary::default(), Vec::new()));
        let yes_id = doc.add_object(Stream::new(LopdfDictionary::default(), Vec::new()));
        let check_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Btn".to_vec().into()),
            "T" => Object::String(b"check".to_vec().into(), StringFormat::Literal),
            "V" => Object::Name(b"Off".to_vec().into()),
            "Opt" => vec![Object::String(b"Yes".to_vec().into(), StringFormat::Literal)],
            "AP" => dictionary! {
                "N" => dictionary! {
                    "Off" => Object::Reference(off_id),
                    "Yes" => Object::Reference(yes_id),
                },
            },
            "Rect" => vec![200.into(), 40.into(), 220.into(), 60.into()],
            "P" => Object::Reference(page_id),
        });
        let fields = vec![
            Object::Reference(rich_id),
            Object::Reference(choice_id),
            Object::Reference(button_id),
            Object::Reference(check_id),
        ];
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => fields.clone(),
            "DA" => Object::String(b"/Helv 10 Tf 0 g".to_vec().into(), StringFormat::Literal),
            "DR" => Object::Reference(dr_id),
        });
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "MediaBox" => vec![0.into(), 0.into(), 400.into(), 300.into()],
                "Annots" => fields,
                "Resources" => dictionary! {
                    "Font" => dictionary! { "Helv" => Object::Reference(font_id) },
                },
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
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
        let mut current = object;
        for _ in 0..8 {
            match current {
                Object::Reference(id) => current = document.get_object(*id).ok()?,
                other => return Some(other),
            }
        }
        None
    }

    fn appearance_content(document: &Document, field_name: &str) -> String {
        let field = document_form_fields(document)
            .into_iter()
            .find(|field| field.name == field_name)
            .expect("field");
        let field_id = field
            .object_id
            .or_else(|| {
                find_fillable_field(document, field_name)
                    .ok()
                    .map(|(id, _)| id)
            })
            .expect("field id");
        let dict = document.get_dictionary(field_id).unwrap();
        let ap = resolve(document, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(document, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        let stream = match normal {
            Object::Stream(stream) => stream,
            Object::Dictionary(states) => {
                let state = dict
                    .get(b"AS")
                    .ok()
                    .and_then(|value| value.as_name().ok())
                    .unwrap_or(b"Off");
                let selected = states.get(state).ok().unwrap();
                resolve(document, selected).unwrap().as_stream().unwrap()
            }
            _ => panic!("appearance N is not a stream or state dictionary"),
        };
        String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned()
    }

    fn field_dict<'a>(document: &'a Document, name: &str) -> &'a LopdfDictionary {
        let field = document_form_fields(document)
            .into_iter()
            .find(|field| field.name == name)
            .expect("field");
        document
            .get_dictionary(field.object_id.expect("indirect field"))
            .unwrap()
    }

    #[test]
    fn rich_text_mutation_writes_rv_v_and_saves_full_and_incremental() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            rich_value: Some(vec!["<b>new</b>".to_string()]),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        assert_eq!(
            dict.get(b"RV").unwrap().as_str().unwrap(),
            b"<b>new</b>".as_slice()
        );
        assert_eq!(dict.get(b"V").unwrap().as_str().unwrap(), b"new".as_slice());
        assert!(appearance_content(&document, "rich").contains("(new) Tj"));
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.value.as_deref(), Some("new"));
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));

        let full = write_with_form_state(&input, &[], &[mutation.clone()], false, false).unwrap();
        assert!(!full.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(full).document().unwrap();
        let rich = document_form_fields(&reloaded)
            .into_iter()
            .find(|field| field.name == "rich")
            .unwrap();
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));
        assert_eq!(rich.value.as_deref(), Some("new"));

        let incremental = write_with_form_state(&input, &[], &[mutation], false, true).unwrap();
        assert!(incremental.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(incremental).document().unwrap();
        let rich = document_form_fields(&reloaded)
            .into_iter()
            .find(|field| field.name == "rich")
            .unwrap();
        assert_eq!(rich.rich_text.as_deref(), Some("<b>new</b>"));
        assert_eq!(rich.value.as_deref(), Some("new"));
    }

    #[test]
    fn explicit_value_assignment_overrides_rich_derived_value() {
        let input = form_fixture();
        let mutation = FieldMutation {
            rich_value: Some(vec!["<b>mapped</b>".to_string()]),
            ..FieldMutation::new("rich")
        };
        let bytes = write_with_form_state(
            &input,
            &[FieldValue {
                name: "rich".to_string(),
                value: "manual".to_string(),
            }],
            &[mutation],
            false,
            false,
        )
        .unwrap();
        let document = PdfFile::from_bytes(bytes).document().unwrap();
        let dict = field_dict(&document, "rich");
        assert_eq!(
            dict.get(b"RV").unwrap().as_str().unwrap(),
            b"<b>mapped</b>".as_slice()
        );
        assert_eq!(
            dict.get(b"V").unwrap().as_str().unwrap(),
            b"manual".as_slice()
        );
    }

    #[test]
    fn choice_items_and_selection_mutations_update_opt_i_v_and_label() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            items: Some(vec![
                ChoiceItem {
                    export: "x".to_string(),
                    display: "Ex".to_string(),
                },
                ChoiceItem {
                    export: "y".to_string(),
                    display: "Why".to_string(),
                },
            ]),
            selected_indices: Some(vec![1]),
            ..FieldMutation::new("choice")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.options, ["x", "y"]);
        assert_eq!(choice.option_labels, ["Ex", "Why"]);
        assert_eq!(choice.selected_indices, vec![1]);
        assert_eq!(choice.value.as_deref(), Some("y"));
        let dict = field_dict(&document, "choice");
        assert_eq!(dict.get(b"V").unwrap().as_str().unwrap(), b"y".as_slice());
        assert!(appearance_content(&document, "choice").contains("(Why) Tj"));

        let multi = FieldMutation {
            flags: Some(1 << 21),
            items: Some(vec![
                ChoiceItem {
                    export: "x".to_string(),
                    display: "Ex".to_string(),
                },
                ChoiceItem {
                    export: "y".to_string(),
                    display: "Yy".to_string(),
                },
                ChoiceItem {
                    export: "z".to_string(),
                    display: "Zed".to_string(),
                },
            ]),
            selected_indices: Some(vec![0, 2]),
            ..FieldMutation::new("choice")
        };
        apply_field_mutation(&mut document, &multi).unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.selected_indices, vec![0, 2]);
        assert_eq!(choice.value.as_deref(), Some("x, z"));
        assert!(choice.choice_is_multi);
        let dict = field_dict(&document, "choice");
        let Object::Array(values) = dict.get(b"V").unwrap() else {
            panic!("multi-select V should be an array");
        };
        assert_eq!(values.len(), 2);
        let content = appearance_content(&document, "choice");
        assert!(content.contains("(Ex) Tj"), "{content}");
        assert!(content.contains("(Zed) Tj"), "{content}");

        apply_field_mutation(
            &mut document,
            &FieldMutation {
                export_values: Some(vec!["x2".to_string(), "y2".to_string(), "z2".to_string()]),
                ..FieldMutation::new("choice")
            },
        )
        .unwrap();
        let fields = document_form_fields(&document);
        let choice = fields.iter().find(|field| field.name == "choice").unwrap();
        assert_eq!(choice.options, ["x2", "y2", "z2"]);
        assert_eq!(choice.option_labels, ["Ex", "Yy", "Zed"]);
        assert_eq!(choice.selected_indices, vec![0, 2]);
        assert_eq!(choice.value.as_deref(), Some("x2, z2"));
    }

    #[test]
    fn widget_caption_and_color_mutations_write_mk_and_appearance() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            captions: vec![FaceText {
                face: 0,
                value: "Submit".to_string(),
            }],
            icons: vec![FaceText {
                face: 1,
                value: "roll".to_string(),
            }],
            fill_color: Some(vec![0.25, 0.5, 0.75]),
            border_color: Some(vec![0.0, 0.0, 0.0]),
            widgets: vec![WidgetMutation {
                color: Some(vec![1.0, 0.0, 0.0]),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("button")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let button_id = fields
            .iter()
            .find(|field| field.name == "button")
            .and_then(|field| field.object_id)
            .unwrap();
        let mk = document
            .get_dictionary(button_id)
            .unwrap()
            .get(b"MK")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        assert_eq!(
            mk.get(b"CA").unwrap().as_str().unwrap(),
            b"Submit".as_slice()
        );
        assert_eq!(mk.get(b"RI").unwrap().as_str().unwrap(), b"roll".as_slice());
        let background = mk.get(b"BG").unwrap().as_array().unwrap();
        let values: Vec<f32> = background
            .iter()
            .map(|value| value.as_float().unwrap() as f32)
            .collect();
        assert_eq!(values, vec![0.25, 0.5, 0.75]);
        let caption_color = mk.get(b"C").unwrap().as_array().unwrap();
        assert_eq!(caption_color[0].as_float().unwrap() as f32, 1.0);
        let content = appearance_content(&document, "button");
        assert!(content.contains("(Submit) Tj"), "{content}");
        assert!(content.contains("0.25 0.5 0.75 rg"), "{content}");
        assert!(content.contains("1 0 0 rg"), "{content}");
    }

    #[test]
    fn widget_level_caption_and_export_values_override_mk_and_opt() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            export_values: Some(vec!["On".to_string()]),
            widgets: vec![WidgetMutation {
                caption: Some("Go".to_string()),
                background: Some(vec![0.9, 0.9, 0.9]),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("check")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let check = fields.iter().find(|field| field.name == "check").unwrap();
        assert_eq!(check.options, ["On"]);
        let check_id = check.object_id.unwrap();
        let mk = document
            .get_dictionary(check_id)
            .unwrap()
            .get(b"MK")
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(mk.get(b"CA").unwrap().as_str().unwrap(), b"Go".as_slice());
        assert!(mk.get(b"BG").is_ok());
    }

    #[test]
    fn user_and_submit_names_mutation_writes_tu_tm() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            user_name: Some("Friendly Name".to_string()),
            submit_name: Some("friendly_name".to_string()),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        assert_eq!(
            dict.get(b"TU").unwrap().as_str().unwrap(),
            b"Friendly Name".as_slice()
        );
        assert_eq!(
            dict.get(b"TM").unwrap().as_str().unwrap(),
            b"friendly_name".as_slice()
        );
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.user_name.as_deref(), Some("Friendly Name"));
        assert_eq!(rich.submit_name.as_deref(), Some("friendly_name"));
        let bytes = write_with_form_state(&input, &[], &[mutation], false, false).unwrap();
        let mut reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        {
            let fields = document_form_fields(&reloaded);
            let rich = fields.iter().find(|field| field.name == "rich").unwrap();
            assert_eq!(rich.user_name.as_deref(), Some("Friendly Name"));
            assert_eq!(rich.submit_name.as_deref(), Some("friendly_name"));
        }

        let cleared = FieldMutation {
            user_name: Some(String::new()),
            submit_name: Some(String::new()),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut reloaded, &cleared).expect("clear names");
        let dict = field_dict(&reloaded, "rich");
        assert!(dict.get(b"TU").is_err());
        assert!(dict.get(b"TM").is_err());
    }

    #[test]
    fn line_width_and_border_style_mutation_writes_bs() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            line_width: Some(2.5),
            border_style: Some("dashed".to_string()),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 2.5);
        assert_eq!(bs.get(b"S").unwrap().as_name().unwrap(), b"D");
        let dash = bs.get(b"D").unwrap().as_array().unwrap();
        assert_eq!(dash.len(), 2);
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.border_width, Some(2.5));
        assert_eq!(rich.border_style.as_deref(), Some("dashed"));

        let bytes = write_with_form_state(&input, &[], &[mutation], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        let fields = document_form_fields(&reloaded);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.border_width, Some(2.5));
        assert_eq!(rich.border_style.as_deref(), Some("dashed"));

        let mut reloaded = reloaded;
        let solid = FieldMutation {
            line_width: Some(0.75),
            border_style: Some("solid".to_string()),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut reloaded, &solid).unwrap();
        let dict = field_dict(&reloaded, "rich");
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 0.75);
        assert_eq!(bs.get(b"S").unwrap().as_name().unwrap(), b"S");
        assert!(bs.get(b"D").is_err());
    }

    #[test]
    fn widget_border_mutation_overrides_only_that_widget() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let widget = torcular_js::WidgetMutation {
            index: 0,
            line_width: Some(3.0),
            border_style: Some("beveled".to_string()),
            ..torcular_js::WidgetMutation::new(0)
        };
        let mutation = FieldMutation {
            widgets: vec![widget],
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        let bs = dict.get(b"BS").unwrap().as_dict().unwrap();
        assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 3.0);
        assert_eq!(bs.get(b"S").unwrap().as_name().unwrap(), b"B");
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.widgets[0].border_width, Some(3.0));
        assert_eq!(rich.widgets[0].border_style.as_deref(), Some("beveled"));
    }

    #[test]
    fn document_info_edits_are_saved_with_form_state() {
        let input = form_fixture();
        let info = crate::metadata::InfoEdits {
            title: Some("JS Title".to_string()),
            author: Some("Bob".to_string()),
            ..crate::metadata::InfoEdits::default()
        };
        let bytes = write_with_document_state_and_info(
            &input,
            &[],
            &[],
            &[],
            &info,
            &[],
            &[],
            false,
            false,
        )
        .unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        let metadata = torcular_content::document_metadata(&reloaded);
        assert_eq!(metadata.title.as_deref(), Some("JS Title"));
        assert_eq!(metadata.author.as_deref(), Some("Bob"));
    }

    #[test]
    fn page_box_edits_are_saved_with_form_state() {
        let input = form_fixture();
        let edits = [PageBoxEdit {
            box_name: "Crop".to_string(),
            start: 0,
            end: 0,
            rect: [10.0, 20.0, 200.0, 250.0],
        }];
        let bytes = write_with_document_state_and_info(
            &input,
            &[],
            &[],
            &[],
            &crate::metadata::InfoEdits::default(),
            &edits,
            &[],
            false,
            false,
        )
        .unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        let info = torcular_content::document_info(&reloaded).unwrap();
        let crop = info.pages[0].page_box.crop;
        assert_eq!(crop.left, 10_000_000);
        assert_eq!(crop.bottom, 20_000_000);
        assert_eq!(crop.right, 200_000_000);
        assert_eq!(crop.top, 250_000_000);
    }

    #[test]
    fn page_edits_delete_and_move_pages() {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_ids: Vec<ObjectId> = (0..3).map(|_| doc.new_object_id()).collect();
        for (index, page_id) in page_ids.iter().enumerate() {
            doc.objects.insert(
                *page_id,
                Object::Dictionary(dictionary! {
                    "Type" => Object::Name(b"Page".to_vec().into()),
                    "Parent" => Object::Reference(pages_id),
                    "MediaBox" => vec![0.into(), 0.into(), Object::Integer(100 + index as i64), Object::Integer(200 + index as i64)],
                }),
            );
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Pages".to_vec().into()),
                "Kids" => page_ids.iter().map(|id| Object::Reference(*id)).collect::<Vec<Object>>(),
                "Count" => 3,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec().into()),
            "Pages" => Object::Reference(pages_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let edits = [
            PageEdit::Delete { start: 1, end: 1 },
            PageEdit::Move {
                page: 1,
                new_index: 0,
            },
            PageEdit::New {
                page: -1,
                width: 150.0,
                height: 250.0,
            },
            PageEdit::Rotate {
                start: 0,
                end: 1,
                rotation: 90,
            },
        ];
        let bytes = write_with_document_state_and_info(
            &input,
            &[],
            &[],
            &[],
            &crate::metadata::InfoEdits::default(),
            &[],
            &edits,
            false,
            false,
        )
        .unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        let info = torcular_content::document_info(&reloaded).unwrap();
        assert_eq!(info.pages.len(), 3);
        assert_eq!(info.pages[0].page_box.media.right, 102_000_000);
        assert_eq!(info.pages[1].page_box.media.right, 100_000_000);
        assert_eq!(info.pages[2].page_box.media.right, 150_000_000);
        assert_eq!(info.pages[2].page_box.media.top, 250_000_000);
        let rotation_for = |index: usize| {
            reloaded
                .get_dictionary(info.pages[index].object_id)
                .unwrap()
                .get(b"Rotate")
                .and_then(Object::as_i64)
                .unwrap_or(0)
        };
        assert_eq!(rotation_for(0), 90);
        assert_eq!(rotation_for(1), 90);
        assert_eq!(rotation_for(2), 0);
    }

    #[test]
    fn add_field_mutation_creates_widget_and_writes_value() {
        let input = form_fixture();
        let mutation = FieldMutation {
            add_field: Some(AddedField {
                field_type: "text".to_string(),
                page: 0,
                rect: [60.0, 200.0, 260.0, 230.0],
            }),
            flags: Some(0),
            ..FieldMutation::new("fresh")
        };
        let check_mutation = FieldMutation {
            add_field: Some(AddedField {
                field_type: "button".to_string(),
                page: 0,
                rect: [60.0, 240.0, 80.0, 260.0],
            }),
            flags: Some(0),
            ..FieldMutation::new("agree")
        };
        let bytes = write_with_form_state(
            &input,
            &[
                FieldValue {
                    name: "fresh".to_string(),
                    value: "Hello".to_string(),
                },
                FieldValue {
                    name: "agree".to_string(),
                    value: "Yes".to_string(),
                },
            ],
            &[mutation, check_mutation],
            false,
            false,
        )
        .unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        let fields = torcular_content::document_form_fields(&reloaded);
        let fresh = fields.iter().find(|field| field.name == "fresh").unwrap();
        assert_eq!(fresh.value.as_deref(), Some("Hello"));
        assert_eq!(fresh.field_type, torcular_content::FieldType::Text);
        let agree = fields.iter().find(|field| field.name == "agree").unwrap();
        assert_eq!(agree.value.as_deref(), Some("Yes"));
        assert_eq!(agree.field_type, torcular_content::FieldType::Button);
        let page = reloaded.get_pages().values().copied().next().unwrap();
        let annots = reloaded
            .get_dictionary(page)
            .unwrap()
            .get(b"Annots")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(annots.len(), 6);
    }

    #[test]
    fn remove_field_mutation_removes_field_and_annotation() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let (rich_id, _) = find_fillable_field(&document, "rich").unwrap();
        let mutation = FieldMutation {
            remove_field: true,
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        assert!(find_fillable_field(&document, "rich").is_err());
        assert!(!document.objects.contains_key(&rich_id));
        let page = document.get_pages().values().copied().next().unwrap();
        let annots = document
            .get_dictionary(page)
            .unwrap()
            .get(b"Annots")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(annots.len(), 3);
        assert!(annots.iter().all(|item| item.as_reference().ok() != Some(rich_id)));
        let bytes = write_with_form_state(&input, &[], &[mutation], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        assert!(find_fillable_field(&reloaded, "rich").is_err());
        let fields = torcular_content::document_form_fields(&reloaded);
        assert!(fields.iter().all(|field| field.name != "rich"));
    }

    #[test]
    fn field_action_mutation_writes_aa_scripts() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            actions: vec![
                torcular_js::FieldActionEdit {
                    trigger: "Keystroke".to_string(),
                    script: "AFNumber_Keystroke(2, 0, 0, 0, \"\", true);".to_string(),
                    remove: false,
                },
                torcular_js::FieldActionEdit {
                    trigger: "c".to_string(),
                    script: "event.value = 1;".to_string(),
                    remove: false,
                },
            ],
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        let aa = dict.get(b"AA").unwrap().as_dict().unwrap();
        let key = aa.get(b"K").unwrap().as_dict().unwrap();
        assert_eq!(key.get(b"S").unwrap().as_name().unwrap(), b"JavaScript");
        assert_eq!(
            key.get(b"JS").unwrap().as_str().unwrap(),
            b"AFNumber_Keystroke(2, 0, 0, 0, \"\", true);".as_slice()
        );
        let calculate = aa.get(b"C").unwrap().as_dict().unwrap();
        assert_eq!(
            calculate.get(b"JS").unwrap().as_str().unwrap(),
            b"event.value = 1;".as_slice()
        );
        let delete = FieldMutation {
            actions: vec![torcular_js::FieldActionEdit {
                trigger: "k".to_string(),
                script: String::new(),
                remove: true,
            }],
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &delete).unwrap();
        let dict = field_dict(&document, "rich");
        let aa = dict.get(b"AA").unwrap().as_dict().unwrap();
        assert!(aa.get(b"K").is_err());
        assert!(aa.get(b"C").is_ok());
    }

    #[test]
    fn annotation_flags_mutation_writes_widget_visibility_flags() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            annotation_flags: Some(2 | 32),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        assert_eq!(
            field_dict(&document, "rich")
                .get(b"F")
                .unwrap()
                .as_i64()
                .unwrap(),
            34
        );
        let bytes = write_with_form_state(&input, &[], &[mutation], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        assert_eq!(
            field_dict(&reloaded, "rich")
                .get(b"F")
                .unwrap()
                .as_i64()
                .unwrap(),
            34
        );
    }

    #[test]
    fn widget_annotation_flags_override_field_level_flags() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            annotation_flags: Some(4),
            widgets: vec![WidgetMutation {
                annotation_flags: Some(2 | 32),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        assert_eq!(
            field_dict(&document, "rich")
                .get(b"F")
                .unwrap()
                .as_i64()
                .unwrap(),
            34
        );
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.widgets[0].annotation_flags, Some(34));
        let bytes = write_with_form_state(&input, &[], &[mutation], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(bytes).document().unwrap();
        assert_eq!(
            field_dict(&reloaded, "rich")
                .get(b"F")
                .unwrap()
                .as_i64()
                .unwrap(),
            34
        );
        let fields = document_form_fields(&reloaded);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.widgets[0].annotation_flags, Some(34));
    }

    #[test]
    fn flags_da_and_button_value_write_as_state() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            flags: Some((1 << 25) | 1 | 2),
            max_len: Some(20),
            alignment: Some(2),
            text_font: Some("Helv".to_string()),
            text_size: Some(14.0),
            text_color: Some(vec![0.2, 0.4, 0.6]),
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.flags, (1 << 25) | 1 | 2);
        assert!(rich.read_only);
        assert!(rich.required);
        assert_eq!(rich.max_len, Some(20));
        assert_eq!(rich.alignment, Some(2));
        let dict = field_dict(&document, "rich");
        let da = String::from_utf8_lossy(dict.get(b"DA").unwrap().as_str().unwrap()).into_owned();
        assert_eq!(da, "/Helv 14 Tf 0.2 0.4 0.6 rg");
        let content = appearance_content(&document, "rich");
        assert!(content.contains("/Helv 14.00 Tf"), "{content}");
        assert!(content.contains("0.2 0.4 0.6 rg"), "{content}");

        let input = form_fixture();
        let bytes = write_with_form_state(
            &input,
            &[FieldValue {
                name: "check".to_string(),
                value: "On".to_string(),
            }],
            &[FieldMutation {
                export_values: Some(vec!["On".to_string()]),
                ..FieldMutation::new("check")
            }],
            false,
            false,
        )
        .unwrap();
        let document = PdfFile::from_bytes(bytes).document().unwrap();
        let fields = document_form_fields(&document);
        let check = fields.iter().find(|field| field.name == "check").unwrap();
        assert_eq!(check.value.as_deref(), Some("On"));
        assert_eq!(
            check.widgets[0].current_state.as_deref(),
            Some("Yes"),
            "widget /AS follows the AP on-state while /V stores the export value"
        );
    }

    #[test]
    fn read_only_field_ignores_value_mutations_but_keeps_property_changes() {
        let mut input_doc = form_fixture().document().unwrap();
        let rich_id = find_fillable_field(&input_doc, "rich").unwrap().0;
        input_doc
            .get_dictionary_mut(rich_id)
            .unwrap()
            .set("Ff", Object::Integer((1 << 25) | 1));
        let mut bytes = Vec::new();
        input_doc.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                rich_value: Some(vec!["<b>blocked</b>".to_string()]),
                max_len: Some(16),
                ..FieldMutation::new("rich")
            },
        )
        .unwrap();
        let fields = document_form_fields(&document);
        let rich = fields.iter().find(|field| field.name == "rich").unwrap();
        assert_eq!(rich.value.as_deref(), Some("old"));
        assert_eq!(rich.rich_text.as_deref(), Some("<p>old</p>"));
        assert_eq!(rich.max_len, Some(16));
    }
    fn tiny_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut raw = Vec::new();
        for row in 0..height {
            raw.push(0);
            for column in 0..width {
                let offset = ((row * width + column) * 4) as usize;
                raw.extend_from_slice(&rgba[offset..offset + 4]);
            }
        }
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).unwrap();
        let idat = encoder.finish().unwrap();
        fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            output.extend_from_slice(kind);
            output.extend_from_slice(data);
            output.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &idat);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    fn widget_ap_stream<'a>(document: &'a Document, widget_id: ObjectId) -> &'a Stream {
        let dict = document.get_dictionary(widget_id).unwrap();
        let ap = resolve(&document, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(&document, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        normal.as_stream().unwrap()
    }

    #[test]
    fn embedded_icon_artwork_embeds_png_stream_and_generates_appearance() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let png = tiny_png(
            2,
            2,
            &[
                255, 0, 0, 255, 0, 255, 0, 200, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        );
        let mutation = FieldMutation {
            icon_artworks: vec![IconArtwork::new(0, png)
                .with_format("png")
                .with_name("logo")],
            ..FieldMutation::new("button")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let fields = document_form_fields(&document);
        let button_id = fields
            .iter()
            .find(|field| field.name == "button")
            .and_then(|field| field.object_id)
            .unwrap();
        let dict = document.get_dictionary(button_id).unwrap();
        let mk = resolve(&document, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        let icon_ref = mk.get(b"I").unwrap().as_reference().unwrap();
        let icon_form = document.get_object(icon_ref).unwrap().as_stream().unwrap();
        assert_eq!(
            icon_form.dict.get(b"Subtype").unwrap().as_name().unwrap(),
            b"Form"
        );
        let resources = icon_form.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let xobjects = resources.get(b"XObject").unwrap().as_dict().unwrap();
        let image_ref = xobjects.get(b"Im0").unwrap().as_reference().unwrap();
        let image = document.get_object(image_ref).unwrap().as_stream().unwrap();
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 2);
        assert_eq!(
            image.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        assert_eq!(
            image.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"FlateDecode"
        );
        assert!(
            image.dict.has(b"SMask"),
            "semi-transparent pixel keeps SMask"
        );
        let normal = widget_ap_stream(&document, button_id);
        assert_eq!(
            normal.dict.get(b"BBox").unwrap().as_array().unwrap()[2]
                .as_float()
                .unwrap(),
            100.0
        );
        let content = String::from_utf8_lossy(&normal.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("/Ico0 Do"), "{content}");
        let ap_resources = normal.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let ap_xobjects = ap_resources.get(b"XObject").unwrap().as_dict().unwrap();
        assert_eq!(
            ap_xobjects.get(b"Ico0").unwrap().as_reference().unwrap(),
            icon_ref
        );

        let full = write_with_form_state(&input, &[], &[mutation.clone()], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(full).document().unwrap();
        let (reloaded_button, _) = find_fillable_field(&reloaded, "button").unwrap();
        let ap = widget_ap_stream(&reloaded, reloaded_button);
        let content = String::from_utf8_lossy(&ap.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("/Ico0 Do"), "{content}");

        let incremental = write_with_form_state(&input, &[], &[mutation], false, true).unwrap();
        assert!(incremental.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(incremental).document().unwrap();
        let (reloaded_button, _) = find_fillable_field(&reloaded, "button").unwrap();
        let dict = reloaded.get_dictionary(reloaded_button).unwrap();
        let mk = resolve(&reloaded, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(mk.get(b"I").unwrap().as_reference().is_ok());
    }

    #[test]
    fn widget_icon_artwork_accepts_raw_rgba_bytes() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            widgets: vec![WidgetMutation {
                icon_artwork: Some(IconArtwork {
                    face: 1,
                    bytes: vec![255, 0, 0, 128, 0, 255, 0, 255],
                    format: "raw-rgba".to_string(),
                    width: Some(2),
                    height: Some(1),
                    name: None,
                }),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("button")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let (button_id, _) = find_fillable_field(&document, "button").unwrap();
        let dict = document.get_dictionary(button_id).unwrap();
        let mk = resolve(&document, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(mk.get(b"RI").unwrap().as_reference().is_ok());
        let ap = resolve(&document, dict.get(b"AP").unwrap()).unwrap();
        assert!(ap
            .as_dict()
            .unwrap()
            .get(b"R")
            .unwrap()
            .as_reference()
            .is_ok());
        let rollover = resolve(&document, ap.as_dict().unwrap().get(b"R").unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        let content = String::from_utf8_lossy(&rollover.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("/Ico0 Do"), "{content}");
    }

    #[test]
    fn widget_rect_and_rotation_regenerate_text_choice_and_button_appearances() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            widgets: vec![WidgetMutation {
                rect: Some([10.0, 20.0, 210.0, 80.0]),
                rotation: Some(90),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("rich")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = field_dict(&document, "rich");
        let rect = dict.get(b"Rect").unwrap().as_array().unwrap();
        let values: Vec<f32> = rect
            .iter()
            .map(|value| value.as_float().unwrap() as f32)
            .collect();
        assert_eq!(values, vec![10.0, 20.0, 210.0, 80.0]);
        let mk = dict.get(b"MK").unwrap().as_dict().unwrap();
        assert_eq!(mk.get(b"R").unwrap().as_i64().unwrap(), 90);
        let ap = widget_ap_stream(&document, find_fillable_field(&document, "rich").unwrap().0);
        let bbox = ap.dict.get(b"BBox").unwrap().as_array().unwrap();
        assert_eq!(bbox[2].as_float().unwrap(), 200.0);
        assert_eq!(bbox[3].as_float().unwrap(), 60.0);
        let content = String::from_utf8_lossy(&ap.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("0 1 -1 0 200.00 0 cm"), "{content}");
        assert!(content.contains("(old) Tj"), "{content}");

        let button = FieldMutation {
            widgets: vec![WidgetMutation {
                rect: Some([0.0, 0.0, 120.0, 40.0]),
                rotation: Some(180),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("button")
        };
        apply_field_mutation(&mut document, &button).unwrap();
        let button_id = find_fillable_field(&document, "button").unwrap().0;
        let ap = widget_ap_stream(&document, button_id);
        let content = String::from_utf8_lossy(&ap.get_plain_content().unwrap()).into_owned();
        assert!(content.contains("-1 0 0 -1 120.00 40.00 cm"), "{content}");
        assert!(content.contains("(Old) Tj"), "{content}");

        let full = write_with_form_state(&input, &[], &[mutation.clone()], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(full).document().unwrap();
        let (rich_id, _) = find_fillable_field(&reloaded, "rich").unwrap();
        let dict = reloaded.get_dictionary(rich_id).unwrap();
        assert_eq!(
            dict.get(b"MK")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"R")
                .unwrap()
                .as_i64()
                .unwrap(),
            90
        );
        let rect = dict.get(b"Rect").unwrap().as_array().unwrap();
        assert_eq!(rect[2].as_float().unwrap(), 210.0);
        let incremental = write_with_form_state(&input, &[], &[mutation], false, true).unwrap();
        assert!(incremental.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(incremental).document().unwrap();
        let (rich_id, _) = find_fillable_field(&reloaded, "rich").unwrap();
        let dict = reloaded.get_dictionary(rich_id).unwrap();
        assert_eq!(
            dict.get(b"Rect").unwrap().as_array().unwrap()[3]
                .as_float()
                .unwrap(),
            80.0
        );
    }

    #[test]
    fn geometry_and_rotation_mutations_are_ignored_on_read_only_fields() {
        let mut input_doc = form_fixture().document().unwrap();
        let button_id = find_fillable_field(&input_doc, "button").unwrap().0;
        input_doc
            .get_dictionary_mut(button_id)
            .unwrap()
            .set("Ff", Object::Integer((1 << 16) | 1));
        let mut bytes = Vec::new();
        input_doc.save_to(&mut bytes).unwrap();
        let input = PdfFile::from_bytes(bytes);
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rect: Some([0.0, 0.0, 50.0, 20.0]),
                    rotation: Some(270),
                    caption: Some("Readonly".to_string()),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("button")
            },
        )
        .unwrap();
        let button_id = find_fillable_field(&document, "button").unwrap().0;
        let dict = document.get_dictionary(button_id).unwrap();
        let rect = dict.get(b"Rect").unwrap().as_array().unwrap();
        assert_eq!(rect[0].as_float().unwrap(), 50.0);
        assert_eq!(rect[2].as_float().unwrap(), 150.0);
        let mk = dict.get(b"MK").unwrap().as_dict().unwrap();
        assert!(mk.get(b"R").is_err());
        assert_eq!(
            mk.get(b"CA").unwrap().as_str().unwrap(),
            b"Readonly".as_slice()
        );
    }

    #[test]
    fn invalid_widget_rect_or_rotation_is_rejected() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let error = apply_field_mutation(
            &mut document,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rect: Some([10.0, 10.0, 10.0, 20.0]),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("rich")
            },
        )
        .unwrap_err();
        assert!(error.contains("positive width"), "{error}");
        let error = apply_field_mutation(
            &mut document,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rotation: Some(45),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("rich")
            },
        )
        .unwrap_err();
        assert!(error.contains("multiple of 90"), "{error}");
    }

    #[test]
    fn empty_rich_value_mutation_clears_rv_and_derived_v() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                rich_value: Some(Vec::new()),
                ..FieldMutation::new("rich")
            },
        )
        .unwrap();
        let dict = field_dict(&document, "rich");
        assert!(dict.get(b"RV").is_err());
        assert!(dict.get(b"V").is_err());
        let content = appearance_content(&document, "rich");
        assert!(!content.contains("(old) Tj"), "{content}");
    }
    fn encode_png_pixels(
        width: u32,
        height: u32,
        bit_depth: u8,
        color_type: u8,
        interlace: u8,
        pixels: &[u8],
    ) -> Vec<u8> {
        use std::io::Write;
        let channels = match color_type {
            0 | 3 => 1usize,
            2 => 3,
            4 => 2,
            6 => 4,
            _ => panic!("unsupported test PNG color type"),
        };
        let bytes_per_sample = usize::from(bit_depth / 8);
        let pixel_bytes = channels * bytes_per_sample;
        let width = width as usize;
        let height = height as usize;
        assert_eq!(pixels.len(), width * height * pixel_bytes);
        let mut raw = Vec::new();
        if interlace == 0 {
            for y in 0..height {
                raw.push(0);
                let start = y * width * pixel_bytes;
                raw.extend_from_slice(&pixels[start..start + width * pixel_bytes]);
            }
        } else {
            for (start_x, start_y, step_x, step_y) in PNG_ADAM7_PASSES {
                let pass_width = png_pass_dimension(width, start_x, step_x);
                let pass_height = png_pass_dimension(height, start_y, step_y);
                if pass_width == 0 || pass_height == 0 {
                    continue;
                }
                for pass_row in 0..pass_height {
                    raw.push(0);
                    let y = start_y + pass_row * step_y;
                    for pass_column in 0..pass_width {
                        let x = start_x + pass_column * step_x;
                        let start = (y * width + x) * pixel_bytes;
                        raw.extend_from_slice(&pixels[start..start + pixel_bytes]);
                    }
                }
            }
        }
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).unwrap();
        let idat = encoder.finish().unwrap();
        fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            output.extend_from_slice(kind);
            output.extend_from_slice(data);
            output.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&(width as u32).to_be_bytes());
        ihdr.extend_from_slice(&(height as u32).to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, interlace]);
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &idat);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    fn encode_png_scanlines(
        width: u32,
        height: u32,
        bit_depth: u8,
        color_type: u8,
        palette: Option<&[[u8; 3]]>,
        transparency: Option<&[u8]>,
        scanlines: &[u8],
    ) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(scanlines).unwrap();
        let idat = encoder.finish().unwrap();
        fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            output.extend_from_slice(kind);
            output.extend_from_slice(data);
            output.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        if let Some(palette) = palette {
            let mut data = Vec::new();
            for color in palette {
                data.extend_from_slice(color);
            }
            chunk(&mut png, b"PLTE", &data);
        }
        if let Some(transparency) = transparency {
            chunk(&mut png, b"tRNS", transparency);
        }
        chunk(&mut png, b"IDAT", &idat);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn decode_png_accepts_sub_8_bit_gray_and_indexed_samples() {
        let one_bit = encode_png_scanlines(9, 1, 1, 0, None, None, &[0, 0xAA, 0x80]);
        let decoded = decode_png(&one_bit).unwrap();
        assert_eq!((decoded.width, decoded.height), (9, 1));
        assert_eq!(decoded.color_space, "DeviceGray");
        assert_eq!(
            decoded.samples,
            vec![255, 0, 255, 0, 255, 0, 255, 0, 255]
        );
        assert!(decoded.alpha.is_none());

        let two_bit_gray = encode_png_scanlines(2, 1, 2, 0, None, None, &[0, 0x60]);
        let decoded = decode_png(&two_bit_gray).unwrap();
        assert_eq!(decoded.samples, vec![85, 170]);

        let four_bit_gray = encode_png_scanlines(2, 1, 4, 0, None, None, &[0, 0xA5]);
        let decoded = decode_png(&four_bit_gray).unwrap();
        assert_eq!(decoded.samples, vec![170, 85]);

        let palette = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        let indexed = encode_png_scanlines(
            4,
            1,
            2,
            3,
            Some(&palette),
            Some(&[255, 128, 0, 200]),
            &[0, 0x1B],
        );
        let decoded = decode_png(&indexed).unwrap();
        assert_eq!(decoded.color_space, "DeviceRGB");
        assert_eq!(decoded.samples, vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        assert_eq!(decoded.alpha, Some(vec![255, 128, 0, 200]));

        let invalid = encode_png_scanlines(1, 1, 4, 2, None, None, &[0, 0]);
        assert!(decode_png(&invalid).err().unwrap().contains("bit depth"));
    }

    fn state_button_fixture(flags: i64) -> PdfFile {
        let mut doc = Document::new();
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();
        let mut states = Dictionary::default();
        for (state, content) in [
            ("Off", "1 g 0 0 20 20 re f"),
            ("One", "0 g 0 0 20 20 re f"),
            ("Two", "0.5 g 0 0 20 20 re f"),
        ] {
            let stream_id = doc.add_object(Stream::new(
                dictionary! {
                    "Type" => Object::Name(b"XObject".to_vec().into()),
                    "Subtype" => Object::Name(b"Form".to_vec().into()),
                    "BBox" => vec![0.into(), 0.into(), 20.into(), 20.into()],
                    "Resources" => dictionary! {
                        "ProcSet" => vec![Object::Name(b"PDF".to_vec().into())],
                    },
                },
                content.as_bytes().to_vec(),
            ));
            states.set(state, Object::Reference(stream_id));
        }
        let normal_id = doc.add_object(Object::Dictionary(states));
        let rollover_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => Object::Name(b"XObject".to_vec().into()),
                "Subtype" => Object::Name(b"Form".to_vec().into()),
                "BBox" => vec![0.into(), 0.into(), 20.into(), 20.into()],
            },
            b"0 g 0 0 20 20 re S".to_vec(),
        ));
        let field_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Annot".to_vec().into()),
            "Subtype" => Object::Name(b"Widget".to_vec().into()),
            "FT" => Object::Name(b"Btn".to_vec().into()),
            "T" => Object::String(b"pick".to_vec().into(), StringFormat::Literal),
            "V" => Object::Name(b"One".to_vec().into()),
            "Ff" => Object::Integer(flags),
            "Opt" => vec![
                Object::String(b"One".to_vec().into(), StringFormat::Literal),
                Object::String(b"Two".to_vec().into(), StringFormat::Literal),
            ],
            "AP" => Object::Dictionary(dictionary! {
                "N" => Object::Reference(normal_id),
                "R" => Object::Reference(rollover_id),
            }),
            "MK" => dictionary! {
                "BG" => vec![Object::Real(0.9), Object::Real(0.9), Object::Real(0.9)],
                "BC" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(0.0)],
            },
            "Rect" => vec![10.into(), 20.into(), 30.into(), 40.into()],
            "P" => Object::Reference(page_id),
        });
        let content_id = doc.add_object(Stream::new(LopdfDictionary::default(), Vec::new()));
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => Object::Name(b"Page".to_vec().into()),
                "Parent" => Object::Reference(pages_id),
                "Contents" => Object::Reference(content_id),
                "MediaBox" => vec![0.into(), 0.into(), 400.into(), 300.into()],
                "Annots" => vec![Object::Reference(field_id)],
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
        let acroform_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
        });
        let catalog_id = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec().into()),
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => Object::Reference(acroform_id),
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        PdfFile::from_bytes(bytes)
    }

    #[test]
    fn decode_png_accepts_16_bit_and_adam7_interlaced_samples() {
        let rgb16 = [
            0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xFF, 0x00, 0x00, 0xFF, 0xAB, 0xCD,
        ];
        let png = encode_png_pixels(2, 1, 16, 2, 0, &rgb16);
        let decoded = decode_png(&png).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.color_space, "DeviceRGB");
        assert_eq!(decoded.samples, vec![0x12, 0x56, 0x9A, 0xFF, 0x00, 0xAB]);
        assert!(decoded.alpha.is_none());

        let mut rgba = Vec::new();
        let mut expected_rgb = Vec::new();
        let mut expected_alpha = Vec::new();
        for y in 0..3u8 {
            for x in 0..3u8 {
                let r = 10 + x * 20 + y;
                let g = 30 + x * 10 + y;
                let b = 60 + x + y * 10;
                let a = 100 + x * 30 + y * 5;
                rgba.extend_from_slice(&[r, g, b, a]);
                expected_rgb.extend_from_slice(&[r, g, b]);
                expected_alpha.push(a);
            }
        }
        let png = encode_png_pixels(3, 3, 8, 6, 1, &rgba);
        let decoded = decode_png(&png).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 3));
        assert_eq!(decoded.color_space, "DeviceRGB");
        assert_eq!(decoded.samples, expected_rgb);
        assert_eq!(decoded.alpha, Some(expected_alpha));
    }

    #[test]
    fn checkbox_geometry_and_rotation_regenerate_state_appearances_and_save() {
        let input = form_fixture();
        let mut document = input.document().unwrap();
        let mutation = FieldMutation {
            export_values: Some(vec!["On".to_string()]),
            widgets: vec![WidgetMutation {
                rect: Some([10.0, 20.0, 110.0, 60.0]),
                rotation: Some(90),
                current_state: Some("Yes".to_string()),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("check")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let (check_id, _) = find_fillable_field(&document, "check").unwrap();
        let dict = document.get_dictionary(check_id).unwrap();
        let rect = dict.get(b"Rect").unwrap().as_array().unwrap();
        let values: Vec<f32> = rect
            .iter()
            .map(|value| value.as_float().unwrap() as f32)
            .collect();
        assert_eq!(values, vec![10.0, 20.0, 110.0, 60.0]);
        assert_eq!(
            dict.get(b"MK")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"R")
                .unwrap()
                .as_i64()
                .unwrap(),
            90
        );
        assert_eq!(
            dict.get(b"AS").unwrap().as_name().unwrap(),
            b"Yes".as_slice()
        );
        assert_eq!(
            dict.get(b"Opt").unwrap().as_array().unwrap()[0]
                .as_str()
                .unwrap(),
            b"On".as_slice()
        );
        let ap = resolve(&document, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(&document, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        let states = normal.as_dict().unwrap();
        let names: Vec<Vec<u8>> = states.iter().map(|(name, _)| name.to_vec()).collect();
        assert_eq!(
            names,
            vec![b"Off".to_vec(), b"Yes".to_vec()],
            "state names must be preserved"
        );
        let off_stream = resolve(&document, states.get(b"Off").unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        let yes_stream = resolve(&document, states.get(b"Yes").unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        for stream in [off_stream, yes_stream] {
            let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
            let values: Vec<f32> = bbox
                .iter()
                .map(|value| value.as_float().unwrap() as f32)
                .collect();
            assert_eq!(values, vec![0.0, 0.0, 100.0, 40.0]);
            let content =
                String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
            assert!(content.contains("0 1 -1 0 100.00 0 cm"), "{content}");
        }
        let off_content =
            String::from_utf8_lossy(&off_stream.get_plain_content().unwrap()).into_owned();
        let yes_content =
            String::from_utf8_lossy(&yes_stream.get_plain_content().unwrap()).into_owned();
        assert_ne!(off_content, yes_content);
        assert!(!off_content.contains(" l S"), "{off_content}");
        assert!(yes_content.contains(" l S"), "{yes_content}");
        let (rich_id, _) = find_fillable_field(&document, "rich").unwrap();
        assert!(document
            .get_dictionary(rich_id)
            .unwrap()
            .get(b"AP")
            .is_err());

        apply_field_mutation(
            &mut document,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rect: Some([20.0, 30.0, 120.0, 70.0]),
                    rotation: Some(180),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("check")
            },
        )
        .unwrap();
        let dict = document.get_dictionary(check_id).unwrap();
        let ap = resolve(&document, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(&document, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        let states = normal.as_dict().unwrap();
        let yes_stream = resolve(&document, states.get(b"Yes").unwrap())
            .unwrap()
            .as_stream()
            .unwrap();
        let yes_content =
            String::from_utf8_lossy(&yes_stream.get_plain_content().unwrap()).into_owned();
        assert!(
            yes_content.contains("-1 0 0 -1 100.00 40.00 cm"),
            "{yes_content}"
        );
        assert!(!yes_content.contains("0 1 -1 0"), "{yes_content}");
        assert!(yes_content.contains(" l S"), "{yes_content}");

        let full = write_with_form_state(&input, &[], &[mutation.clone()], false, false).unwrap();
        let reloaded = PdfFile::from_bytes(full).document().unwrap();
        let (reloaded_check, _) = find_fillable_field(&reloaded, "check").unwrap();
        let dict = reloaded.get_dictionary(reloaded_check).unwrap();
        let ap = resolve(&reloaded, dict.get(b"AP").unwrap()).unwrap();
        let normal = resolve(&reloaded, ap.as_dict().unwrap().get(b"N").unwrap()).unwrap();
        let states = normal.as_dict().unwrap();
        assert_eq!(states.len(), 2);
        for state in [b"Off".as_slice(), b"Yes".as_slice()] {
            let stream = resolve(&reloaded, states.get(state).unwrap())
                .unwrap()
                .as_stream()
                .unwrap();
            let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
            assert_eq!(bbox[2].as_float().unwrap(), 100.0);
            assert_eq!(bbox[3].as_float().unwrap(), 40.0);
            let content =
                String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
            assert!(content.contains("0 1 -1 0 100.00 0 cm"), "{content}");
        }
        let incremental = write_with_form_state(&input, &[], &[mutation], false, true).unwrap();
        assert!(incremental.starts_with(&input.bytes));
        let reloaded = PdfFile::from_bytes(incremental).document().unwrap();
        let (reloaded_check, _) = find_fillable_field(&reloaded, "check").unwrap();
        let dict = reloaded.get_dictionary(reloaded_check).unwrap();
        assert_eq!(
            dict.get(b"MK")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"R")
                .unwrap()
                .as_i64()
                .unwrap(),
            90
        );
    }

    #[test]
    fn radio_geometry_rewrites_state_streams_and_preserves_ap_faces_and_resources() {
        let input = state_button_fixture(1 << 15);
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "pick").unwrap();
        let old_dict = document.get_dictionary(field_id).unwrap();
        let old_ap = old_dict.get(b"AP").unwrap().as_dict().unwrap();
        let old_normal = old_ap.get(b"N").unwrap().as_reference().unwrap();
        let old_rollover = old_ap.get(b"R").unwrap().as_reference().unwrap();
        let old_states = document.get_object(old_normal).unwrap().as_dict().unwrap();
        let old_state_ids: Vec<(Vec<u8>, ObjectId)> = old_states
            .iter()
            .map(|(name, value)| (name.to_vec(), value.as_reference().unwrap()))
            .collect();
        let mutation = FieldMutation {
            widgets: vec![WidgetMutation {
                rect: Some([100.0, 100.0, 160.0, 130.0]),
                rotation: Some(270),
                ..WidgetMutation::new(0)
            }],
            ..FieldMutation::new("pick")
        };
        apply_field_mutation(&mut document, &mutation).unwrap();
        let dict = document.get_dictionary(field_id).unwrap();
        let ap = dict.get(b"AP").unwrap().as_dict().unwrap();
        assert_eq!(ap.get(b"N").unwrap().as_reference().unwrap(), old_normal);
        assert_eq!(ap.get(b"R").unwrap().as_reference().unwrap(), old_rollover);
        let rollover = document
            .get_object(old_rollover)
            .unwrap()
            .as_stream()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&rollover.get_plain_content().unwrap()),
            "0 g 0 0 20 20 re S"
        );
        let states = document.get_object(old_normal).unwrap().as_dict().unwrap();
        let names: Vec<Vec<u8>> = states.iter().map(|(name, _)| name.to_vec()).collect();
        assert_eq!(
            names,
            vec![b"Off".to_vec(), b"One".to_vec(), b"Two".to_vec()]
        );
        let expected_contents = [
            "1 g 0 0 20 20 re f",
            "0 g 0 0 20 20 re f",
            "0.5 g 0 0 20 20 re f",
        ];
        for ((name, expected), old_id) in names.iter().zip(expected_contents).zip(old_state_ids) {
            let new_ref = states.get(name).unwrap().as_reference().unwrap();
            assert_ne!(new_ref, old_id.1);
            let stream = document.get_object(new_ref).unwrap().as_stream().unwrap();
            let bbox = stream.dict.get(b"BBox").unwrap().as_array().unwrap();
            let values: Vec<f32> = bbox
                .iter()
                .map(|value| value.as_float().unwrap() as f32)
                .collect();
            assert_eq!(values, vec![0.0, 0.0, 60.0, 30.0]);
            assert!(stream.dict.has(b"Resources"));
            let content =
                String::from_utf8_lossy(&stream.get_plain_content().unwrap()).into_owned();
            assert!(content.contains("0 -1 1 0 0 30.00 cm"), "{content}");
            assert!(
                content.contains("1.500000 0 0 3.000000 0.0000 0.0000 cm"),
                "{content}"
            );
            assert!(content.contains(expected), "{content}");
        }
        assert_eq!(dict.get(b"Opt").unwrap().as_array().unwrap().len(), 2);

        let readonly = state_button_fixture((1 << 15) | 1);
        let mut readonly_doc = readonly.document().unwrap();
        let (readonly_id, _) = find_fillable_field(&readonly_doc, "pick").unwrap();
        let before = readonly_doc.get_dictionary(readonly_id).unwrap().clone();
        apply_field_mutation(
            &mut readonly_doc,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rect: Some([1.0, 2.0, 11.0, 12.0]),
                    rotation: Some(90),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("pick")
            },
        )
        .unwrap();
        let after = readonly_doc.get_dictionary(readonly_id).unwrap();
        assert_eq!(
            before.get(b"Rect").unwrap().as_array().unwrap()[2]
                .as_float()
                .unwrap(),
            after.get(b"Rect").unwrap().as_array().unwrap()[2]
                .as_float()
                .unwrap()
        );
        assert!(after
            .get(b"MK")
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"R")
            .is_err());
        let before_ap = before.get(b"AP").unwrap().as_dict().unwrap().clone();
        let after_ap = after.get(b"AP").unwrap().as_dict().unwrap();
        assert_eq!(
            before_ap.get(b"N").unwrap().as_reference().unwrap(),
            after_ap.get(b"N").unwrap().as_reference().unwrap()
        );
        let readonly_n = after_ap.get(b"N").unwrap().as_reference().unwrap();
        let readonly_states = readonly_doc
            .get_object(readonly_n)
            .unwrap()
            .as_dict()
            .unwrap();
        assert_eq!(readonly_states.len(), 3);
    }

    #[test]
    fn invalid_state_geometry_mutation_leaves_state_appearances_untouched() {
        let input = state_button_fixture(1 << 15);
        let mut document = input.document().unwrap();
        let (field_id, _) = find_fillable_field(&document, "pick").unwrap();
        let before = document.get_dictionary(field_id).unwrap().clone();
        let error = apply_field_mutation(
            &mut document,
            &FieldMutation {
                widgets: vec![WidgetMutation {
                    rect: Some([10.0, 20.0, 10.0, 40.0]),
                    rotation: Some(90),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("pick")
            },
        )
        .unwrap_err();
        assert!(error.contains("positive width"), "{error}");
        let after = document.get_dictionary(field_id).unwrap();
        assert_eq!(
            before.get(b"Rect").unwrap().as_array().unwrap()[2]
                .as_float()
                .unwrap(),
            after.get(b"Rect").unwrap().as_array().unwrap()[2]
                .as_float()
                .unwrap()
        );
        let ap = after.get(b"AP").unwrap().as_dict().unwrap();
        assert_eq!(
            before
                .get(b"AP")
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"N")
                .unwrap()
                .as_reference()
                .unwrap(),
            ap.get(b"N").unwrap().as_reference().unwrap()
        );
        let error = write_with_form_state(
            &input,
            &[],
            &[FieldMutation {
                widgets: vec![WidgetMutation {
                    rotation: Some(45),
                    ..WidgetMutation::new(0)
                }],
                ..FieldMutation::new("pick")
            }],
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("multiple of 90"), "{error}");
    }

    #[test]
    fn icon_artwork_accepts_16_bit_lossless_gray_jpeg() {
        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 0x10, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11,
            0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08,
            0x01, 0x01, 0x00, 0x01, 0x00, 0x00, 0x7F, 0xFF, 0xD9,
        ];
        let input = form_fixture();
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                icon_artworks: vec![IconArtwork::new(0, jpeg)],
                ..FieldMutation::new("button")
            },
        )
        .unwrap();
        let (button_id, _) = find_fillable_field(&document, "button").unwrap();
        let dict = document.get_dictionary(button_id).unwrap();
        let mk = resolve(&document, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        let icon_ref = mk.get(b"I").unwrap().as_reference().unwrap();
        let icon_form = document.get_object(icon_ref).unwrap().as_stream().unwrap();
        let resources = icon_form.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let image_ref = resources
            .get(b"XObject")
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"Im0")
            .unwrap()
            .as_reference()
            .unwrap();
        let image = document.get_object(image_ref).unwrap().as_stream().unwrap();
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 1);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 1);
        assert_eq!(
            image.dict.get(b"BitsPerComponent").unwrap().as_i64().unwrap(),
            16
        );
        assert_eq!(
            image.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceGray"
        );
        use std::io::Read;
        let mut plain = Vec::new();
        flate2::read::ZlibDecoder::new(image.content.as_slice())
            .read_to_end(&mut plain)
            .unwrap();
        assert_eq!(plain, vec![0x80, 0x00]);
    }

    #[test]
    fn icon_artwork_accepts_cmyk_jpeg_and_16_bit_interlaced_png() {
        let cmyk = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/jpeg-decoder/tests/fixtures/scaled_cmyk.jpg"
        ));
        let input = form_fixture();
        let mut document = input.document().unwrap();
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                icon_artworks: vec![IconArtwork::new(0, cmyk.to_vec())],
                ..FieldMutation::new("button")
            },
        )
        .unwrap();
        let (button_id, _) = find_fillable_field(&document, "button").unwrap();
        let dict = document.get_dictionary(button_id).unwrap();
        let mk = resolve(&document, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        let icon_ref = mk.get(b"I").unwrap().as_reference().unwrap();
        let icon_form = document.get_object(icon_ref).unwrap().as_stream().unwrap();
        let resources = icon_form.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let image_ref = resources
            .get(b"XObject")
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"Im0")
            .unwrap()
            .as_reference()
            .unwrap();
        let image = document.get_object(image_ref).unwrap().as_stream().unwrap();
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 61);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 47);
        assert_eq!(
            image.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        assert_eq!(
            image.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"FlateDecode"
        );
        assert!(!image.dict.has(b"SMask"));
        use std::io::Read;
        let mut plain = Vec::new();
        flate2::read::ZlibDecoder::new(image.content.as_slice())
            .read_to_end(&mut plain)
            .unwrap();
        assert_eq!(plain.len(), 61 * 47 * 3);
        assert_eq!(&plain[..3], &[128, 216, 127]);

        let input = form_fixture();
        let mut document = input.document().unwrap();
        let pixels = [
            0x11, 0x00, 0x22, 0x00, 0x33, 0x00, 0x80, 0x00, 0x44, 0x00, 0x55, 0x00, 0x66, 0x00,
            0xFF, 0x00, 0x77, 0x00, 0x88, 0x00, 0x99, 0x00, 0x40, 0x00, 0xAA, 0x00, 0xBB, 0x00,
            0xCC, 0x00, 0xFF, 0x00,
        ];
        let png = encode_png_pixels(2, 2, 16, 6, 1, &pixels);
        apply_field_mutation(
            &mut document,
            &FieldMutation {
                icon_artworks: vec![IconArtwork::new(0, png).with_format("png")],
                ..FieldMutation::new("button")
            },
        )
        .unwrap();
        let (button_id, _) = find_fillable_field(&document, "button").unwrap();
        let dict = document.get_dictionary(button_id).unwrap();
        let mk = resolve(&document, dict.get(b"MK").unwrap())
            .unwrap()
            .as_dict()
            .unwrap();
        let icon_ref = mk.get(b"I").unwrap().as_reference().unwrap();
        let icon_form = document.get_object(icon_ref).unwrap().as_stream().unwrap();
        let resources = icon_form.dict.get(b"Resources").unwrap().as_dict().unwrap();
        let image_ref = resources
            .get(b"XObject")
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"Im0")
            .unwrap()
            .as_reference()
            .unwrap();
        let image = document.get_object(image_ref).unwrap().as_stream().unwrap();
        assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 2);
        assert_eq!(image.dict.get(b"Height").unwrap().as_i64().unwrap(), 2);
        assert_eq!(
            image.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        let mut plain = Vec::new();
        flate2::read::ZlibDecoder::new(image.content.as_slice())
            .read_to_end(&mut plain)
            .unwrap();
        assert_eq!(
            plain,
            vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC]
        );
        let smask_ref = image.dict.get(b"SMask").unwrap().as_reference().unwrap();
        let smask = document.get_object(smask_ref).unwrap().as_stream().unwrap();
        let mut mask = Vec::new();
        flate2::read::ZlibDecoder::new(smask.content.as_slice())
            .read_to_end(&mut mask)
            .unwrap();
        assert_eq!(mask, vec![0x80, 0xFF, 0x40, 0xFF]);
    }
}

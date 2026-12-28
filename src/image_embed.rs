//! Embedded image helpers shared by formula/watermark/icon writers.

use std::io::{Read, Write};

use torcular_js::IconArtwork;
use torcular_syntax::lopdf::{dictionary, Dictionary, Object, ObjectId, Stream};
use torcular_syntax::Document;

#[derive(Clone, Debug)]
pub(crate) struct EmbeddedIcon {
    pub(crate) form_id: ObjectId,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) format: String,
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
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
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

pub(crate) fn embed_jpeg_image(
    document: &mut Document,
    data: &[u8],
) -> Result<(ObjectId, u32, u32), String> {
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
        let channels = match (
            decoded.len() == pixels * 2,
            decoded.len() == pixels * 6,
            decoded.len() == pixels * 8,
        ) {
            (true, _, _) => 1,
            (_, true, _) => 3,
            (_, _, true) => 4,
            _ => {
                return Err("icon high-bit-depth JPEG decoded sample count is truncated".to_string())
            }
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

pub(crate) struct DecodedPng {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) color_space: &'static str,
    pub(crate) samples: Vec<u8>,
    pub(crate) alpha: Option<Vec<u8>>,
}

pub(crate) const PNG_ADAM7_PASSES: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

pub(crate) fn png_pass_dimension(extent: usize, start: usize, step: usize) -> usize {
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

pub(crate) fn decode_png(data: &[u8]) -> Result<DecodedPng, String> {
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
                        let (_, gray_alpha) = png_sample(line, column * channels + 1, bit_depth);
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
                        let (_, sample_alpha) = png_sample(line, column * channels + 3, bit_depth);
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

//! Image recompression pass for [`crate::optimize`] (`edit` feature).
//!
//! Follows the conservative image pipeline proven by PdfCraft/paperbat:
//! only ordinary 8-bit raster images are candidates; masks, soft masks,
//! images with a custom `/Decode` or non-RGB colour spaces are left alone;
//! Flate/unfiltered raw pixel buffers are accepted only as `DeviceRGB`, while
//! `DCTDecode` streams are decoded and re-encoded without the CMYK path.
//! Re-encoding and optional triangle downsampling are kept only when the new
//! JPEG stream is strictly smaller than the original stream.
//!
//! This pass never changes image placement or page content; the dictionary is
//! updated in place (`/Width`, `/Height`, `/ColorSpace`, `/BitsPerComponent`,
//! `/Filter`, `/Length`, dropping `/DecodeParms`).

use std::io::Cursor;

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::imageops::FilterType;
use image::{ColorType, DynamicImage, ExtendedColorType, ImageDecoder, RgbImage};
use torcular_syntax::lopdf::{Document, Object, Stream};

/// Re-encodes every eligible image stream in `document`.
pub(crate) fn recompress_images(
    document: &mut Document,
    quality: u8,
    max_dimension: Option<u32>,
) -> usize {
    let quality = quality.clamp(25, 95);
    let mut count = 0;
    for object in document.objects.values_mut() {
        if let Object::Stream(stream) = object {
            if recompress_stream(stream, quality, max_dimension) {
                count += 1;
            }
        }
    }
    count
}

fn recompress_stream(stream: &mut Stream, quality: u8, max_dimension: Option<u32>) -> bool {
    let dictionary = &stream.dict;
    let is_image = dictionary
        .get(b"Subtype")
        .ok()
        .and_then(|object| object.as_name().ok())
        .is_some_and(|name| name == b"Image");
    if !is_image {
        return false;
    }
    if dictionary
        .get(b"ImageMask")
        .ok()
        .and_then(|object| object.as_bool().ok())
        .unwrap_or(false)
    {
        return false;
    }
    if dictionary.has(b"SMask") || dictionary.has(b"Mask") || dictionary.has(b"Decode") {
        return false;
    }
    let width = dictionary
        .get(b"Width")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(0);
    let height = dictionary
        .get(b"Height")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(0);
    if !(64..=100_000).contains(&width) || !(64..=100_000).contains(&height) {
        return false;
    }
    let width = width as u32;
    let height = height as u32;
    if u64::from(width) * u64::from(height) > 64_000_000 {
        return false;
    }
    let bits = dictionary
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|object| object.as_i64().ok())
        .unwrap_or(8);
    if bits != 8 {
        return false;
    }
    let color_space = dictionary
        .get(b"ColorSpace")
        .ok()
        .and_then(|object| object.as_name().ok());
    let filter = match dictionary.get(b"Filter") {
        Ok(object) => match object.as_name() {
            Ok(name) => Some(name.to_vec()),
            Err(_) => return false,
        },
        Err(_) => None,
    };
    let original_len = stream.content.len();

    let decoded: Option<DynamicImage> = match filter.as_deref() {
        Some(b"DCTDecode") => {
            if !matches!(color_space, Some(b"DeviceRGB") | Some(b"DeviceGray")) {
                return false;
            }
            let is_cmyk = JpegDecoder::new(Cursor::new(&stream.content))
                .is_ok_and(|decoder| decoder.original_color_type() == ExtendedColorType::Cmyk8);
            if is_cmyk {
                return false;
            }
            image::load_from_memory(&stream.content).ok()
        }
        Some(b"FlateDecode") | None => {
            if color_space != Some(b"DeviceRGB") {
                return false;
            }
            let Some(expected) = (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(3))
            else {
                return false;
            };
            let raw = if filter.is_some() {
                match stream.decompressed_content_with_limit(expected) {
                    Ok(raw) if raw.len() == expected => raw,
                    _ => return false,
                }
            } else if stream.content.len() == expected {
                stream.content.clone()
            } else {
                return false;
            };
            RgbImage::from_raw(width, height, raw).map(DynamicImage::ImageRgb8)
        }
        _ => None,
    };
    let Some(mut image) = decoded else {
        return false;
    };

    if let Some(limit) = max_dimension {
        if image.width() > limit || image.height() > limit {
            image = image.resize(limit, limit, FilterType::Triangle);
        }
    }
    let rgb = image.to_rgb8();
    let new_width = rgb.width();
    let new_height = rgb.height();
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
    if encoder
        .encode(&rgb, new_width, new_height, ColorType::Rgb8.into())
        .is_err()
    {
        return false;
    }
    if jpeg.len() >= original_len {
        return false;
    }

    stream.content = jpeg;
    stream.dict.set("Width", new_width as i64);
    stream.dict.set("Height", new_height as i64);
    stream
        .dict
        .set("ColorSpace", Object::Name(b"DeviceRGB".to_vec().into()));
    stream.dict.set("BitsPerComponent", 8);
    stream
        .dict
        .set("Filter", Object::Name(b"DCTDecode".to_vec().into()));
    stream.dict.remove(b"DecodeParms");
    stream.dict.set("Length", stream.content.len() as i64);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::dictionary;

    fn gradient(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                bytes.push((x * 255 / width.max(1)) as u8);
                bytes.push((y * 255 / height.max(1)) as u8);
                bytes.push(((x + y) % 256) as u8);
            }
        }
        bytes
    }

    fn image_stream(width: u32, height: u32, colour: &[u8], data: Vec<u8>) -> Stream {
        Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => width as i64,
                "Height" => height as i64,
                "ColorSpace" => Object::Name(colour.to_vec().into()),
                "BitsPerComponent" => 8,
            },
            data,
        )
    }

    #[test]
    fn flate_rgb_image_is_recompressed_and_downsampled() {
        let raw = gradient(200, 120);
        let mut stream = image_stream(200, 120, b"DeviceRGB", raw);
        stream.compress().unwrap();
        assert_eq!(
            stream.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"FlateDecode"
        );
        let original_len = stream.content.len();
        assert!(recompress_stream(&mut stream, 70, Some(100)));
        assert_eq!(
            stream.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"DCTDecode"
        );
        assert_eq!(stream.dict.get(b"Width").unwrap().as_i64().unwrap(), 100);
        assert_eq!(stream.dict.get(b"Height").unwrap().as_i64().unwrap(), 60);
        assert_eq!(
            stream.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        assert!(stream.content.len() < original_len);
        assert_eq!(
            stream.dict.get(b"Length").unwrap().as_i64().unwrap() as usize,
            stream.content.len()
        );
        assert!(!stream.dict.has(b"DecodeParms"));
        let decoded = image::load_from_memory(&stream.content).expect("valid JPEG");
        assert_eq!((decoded.width(), decoded.height()), (100, 60));
    }

    #[test]
    fn masks_and_masked_images_are_left_untouched() {
        let raw = gradient(96, 96);
        let cases = [
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "ImageMask" => true },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "SMask" => Object::Integer(7) },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Mask" => Object::Array(vec![0.into(), 0.into(), 1.into(), 1.into()]) },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Decode" => Object::Array(vec![1.into(), 0.into()]) },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceCMYK", "BitsPerComponent" => 8 },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 96, "Height" => 96, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 16 },
            dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 32, "Height" => 32, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8 },
        ];
        for dictionary in cases {
            let mut stream = Stream::new(dictionary, raw.clone());
            let before = stream.clone();
            assert!(!recompress_stream(&mut stream, 50, None));
            assert_eq!(stream, before);
        }
    }

    #[test]
    fn already_small_stream_is_not_replaced() {
        let raw = vec![0u8; 64 * 64 * 3];
        let mut stream = image_stream(64, 64, b"DeviceRGB", raw);
        stream.compress().unwrap();
        let before = stream.clone();
        assert!(!recompress_stream(&mut stream, 90, None));
        assert_eq!(stream, before);
    }

    #[test]
    fn recompress_images_walks_only_image_streams() {
        let raw = gradient(96, 96);
        let mut image = image_stream(96, 96, b"DeviceRGB", raw);
        image.compress().unwrap();
        let mut document = Document::new();
        document.objects.insert((1, 0), Object::Stream(image));
        document.objects.insert(
            (2, 0),
            Object::Stream(Stream::new(dictionary! {}, b"not an image".to_vec())),
        );
        document.objects.insert((3, 0), Object::Integer(1));
        assert_eq!(recompress_images(&mut document, 60, None), 1);
    }
}

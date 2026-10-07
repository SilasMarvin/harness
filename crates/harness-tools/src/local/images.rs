use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use harness_core::Content;
use harness_core::Image;
use harness_core::text_content;
use image::DynamicImage;
use image::ImageDecoder;
use image::ImageFormat;
use image::ImageReader;

use super::ImageOptions;
fn be(bytes: &[u8], at: usize) -> usize {
    bytes.get(at..at + 4).and_then(|s| s.try_into().ok()).map(u32::from_be_bytes).unwrap_or(0)
        as usize
}
fn le(bytes: &[u8], at: usize) -> usize {
    bytes.get(at..at + 4).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes).unwrap_or(0)
        as usize
}
fn u16le(bytes: &[u8], at: usize) -> usize {
    bytes.get(at..at + 2).and_then(|s| s.try_into().ok()).map(u16::from_le_bytes).unwrap_or(0)
        as usize
}
pub fn mime(bytes: &[u8]) -> Option<&'static str> {
    let bytes = &bytes[..bytes.len().min(4100)];
    if bytes.starts_with(&[255, 216, 255]) {
        return (bytes.get(3) != Some(&247)).then_some("image/jpeg");
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        if bytes.len() < 16 || be(bytes, 8) != 13 || &bytes[12..16] != b"IHDR" {
            return None;
        }
        let mut at = 8;
        while at + 8 <= bytes.len() {
            let kind = &bytes[at + 4..at + 8];
            if kind == b"acTL" {
                return None;
            }
            if kind == b"IDAT" {
                break;
            }
            let next = at + 12 + be(bytes, at);
            if next > bytes.len() {
                break;
            }
            at = next;
        }
        return Some("image/png");
    }
    if bytes.starts_with(b"GIF") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        let size = le(bytes, 2);
        let pixels = le(bytes, 10);
        let dib = le(bytes, 14);
        if (size != 0 && size < 26) || pixels < 14 + dib || (size != 0 && pixels >= size) {
            return None;
        }
        let (planes, bits) = if dib == 12 {
            (u16le(bytes, 22), u16le(bytes, 24))
        } else if (40..=124).contains(&dib) && bytes.len() >= 30 {
            (u16le(bytes, 26), u16le(bytes, 28))
        } else {
            return None;
        };
        if planes == 1 && [1, 4, 8, 16, 24, 32].contains(&bits) {
            return Some("image/bmp");
        }
    }
    None
}
fn encode(image: &DynamicImage, quality: Option<u8>) -> Result<Vec<u8>, image::ImageError> {
    let mut bytes = Cursor::new(Vec::new());
    if let Some(q) = quality {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, q)
            .encode_image(&image.to_rgb8())?;
    } else {
        image.write_to(&mut bytes, ImageFormat::Png)?;
    }
    Ok(bytes.into_inner())
}

pub fn read(bytes: &[u8], mime: &str, options: &ImageOptions) -> Content {
    let processed = (|| -> Result<(Vec<u8>, String, Vec<String>), image::ImageError> {
        if !options.auto_resize && mime != "image/bmp" {
            return Ok((bytes.to_vec(), mime.into(), Vec::new()));
        }
        let format = ImageFormat::from_mime_type(mime).expect("supported format");
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        reader.no_limits();
        let mut decoder = reader.into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut original = DynamicImage::from_decoder(decoder)?;
        original.apply_orientation(orientation);
        let (ow, oh) = (original.width(), original.height());
        let converted = mime == "image/bmp";
        let normalized = if converted { encode(&original, None)? } else { bytes.to_vec() };
        let normalized_mime = if converted { "image/png" } else { mime };
        let mut hints = Vec::new();
        if !options.auto_resize
            || (ow <= options.max_width
                && oh <= options.max_height
                && normalized.len().div_ceil(3) * 4 < options.max_encoded_bytes)
        {
            if converted {
                hints.push("[Image converted from image/bmp to image/png.]".into());
            }
            return Ok((normalized, normalized_mime.into(), hints));
        }
        let (mut w, mut h) = (ow, oh);
        if w > options.max_width {
            h = (h as f64 * options.max_width as f64 / w as f64).round() as u32;
            w = options.max_width;
        }
        if h > options.max_height {
            w = (w as f64 * options.max_height as f64 / h as f64).round() as u32;
            h = options.max_height;
        }
        loop {
            let resized = original.resize_exact(w, h, image::imageops::FilterType::Lanczos3);
            for quality in
                [None, Some(options.jpeg_quality), Some(85), Some(70), Some(55), Some(40)]
            {
                let candidate = encode(&resized, quality)?;
                if candidate.len().div_ceil(3) * 4 < options.max_encoded_bytes {
                    let output_mime = if quality.is_some() { "image/jpeg" } else { "image/png" };
                    if converted {
                        hints.push(format!("[Image converted from image/bmp to {output_mime}.]"));
                    }
                    hints.push(format!("[Image: original {ow}x{oh}, displayed at {w}x{h}. Multiply coordinates by {:.2} to map to original image.]",ow as f64/w as f64));
                    return Ok((candidate, output_mime.into(), hints));
                }
            }
            if w <= 1 && h <= 1 {
                break;
            }
            w = ((w as f64 * 0.75).floor() as u32).max(1);
            h = ((h as f64 * 0.75).floor() as u32).max(1);
        }
        Err(image::ImageError::IoError(std::io::Error::other("inline image too large")))
    })();
    match processed {
        Ok((bytes, mime, hints)) => {
            let mut text = format!("Read image file [{mime}]");
            for hint in hints {
                text.push('\n');
                text.push_str(&hint);
            }
            let mut content = text_content(text);
            content.push(Box::new(Image { media_type: mime, data: STANDARD.encode(bytes) }));
            content
        }
        Err(_) => text_content(format!(
            "Read image file [{mime}]\n[Image omitted: could not be {}.]",
            if mime == "image/bmp" {
                "converted to a supported inline image format"
            } else {
                "resized below the inline image size limit"
            }
        )),
    }
}

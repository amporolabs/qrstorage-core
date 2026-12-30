use std::io::Cursor;

use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};

use crate::error::CoreError;

pub const PHOTO_TARGET_SIZE: u32 = 800;
pub const PHOTO_WEBP_QUALITY: f32 = 82.0;
pub const AI_MAX_DIMENSION: u32 = 768;
pub const AI_JPEG_QUALITY: u8 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedImageFormat {
    Jpeg,
    Png,
    WebP,
    Heic,
}

/// Validates image format strictly by magic bytes (never by filename or Content-Type).
pub fn detect_image_format(bytes: &[u8]) -> Result<DetectedImageFormat, CoreError> {
    if bytes.len() < 12 {
        return Err(CoreError::unsupported_media_type(
            "File is too small or not a supported image (JPEG, PNG, WebP, HEIC)",
        ));
    }

    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(DetectedImageFormat::Jpeg);
    }

    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok(DetectedImageFormat::Png);
    }

    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(DetectedImageFormat::WebP);
    }

    if &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if matches!(
            brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        ) {
            return Ok(DetectedImageFormat::Heic);
        }
    }

    Err(CoreError::unsupported_media_type(
        "Unsupported media type; magic bytes must match JPEG, PNG, WebP, or HEIC",
    ))
}

/// Validates size and magic bytes, decodes image, applies EXIF orientation, and returns raw pixel buffer
/// with 100% of EXIF/GPS/IPTC/XMP metadata stripped.
fn decode_and_normalize_orientation(
    bytes: &[u8],
    max_upload_bytes: usize,
) -> Result<DynamicImage, CoreError> {
    if bytes.len() > max_upload_bytes {
        return Err(CoreError::PayloadTooLarge {
            max_bytes: max_upload_bytes,
            actual_bytes: Some(bytes.len()),
        });
    }

    let format = detect_image_format(bytes)?;
    let orientation = extract_exif_orientation(bytes, format).unwrap_or(1);

    let img_format = match format {
        DetectedImageFormat::Jpeg => ImageFormat::Jpeg,
        DetectedImageFormat::Png => ImageFormat::Png,
        DetectedImageFormat::WebP => ImageFormat::WebP,
        DetectedImageFormat::Heic => {
            return Err(CoreError::unsupported_media_type(
                "HEIC decoding is unavailable in this server build; please upload JPEG, PNG, or WebP",
            ));
        }
    };

    let decoded = image::load_from_memory_with_format(bytes, img_format)
        .map_err(|e| CoreError::unsupported_media_type(format!("Corrupt or unreadable image: {}", e)))?;

    let (w, h) = decoded.dimensions();
    if w == 0 || h == 0 {
        return Err(CoreError::unsupported_media_type(
            "Image has zero dimensions",
        ));
    }

    Ok(apply_exif_orientation(decoded, orientation))
}

/// Server-side storage pipeline:
/// 1. Enforces `max_upload_bytes` (10 MiB default) and magic bytes.
/// 2. Applies EXIF orientation and strips 100% EXIF/GPS/IPTC/XMP metadata.
/// 3. Center-crops 1:1 square and resizes via Lanczos3 to `800x800`.
/// 4. Encodes WebP at quality `82`.
pub fn normalize_photo_webp(bytes: &[u8], max_upload_bytes: usize) -> Result<Bytes, CoreError> {
    let oriented = decode_and_normalize_orientation(bytes, max_upload_bytes)?;
    let (w, h) = oriented.dimensions();
    let side = w.min(h);
    let crop_x = (w - side) / 2;
    let crop_y = (h - side) / 2;

    let cropped = oriented.crop_imm(crop_x, crop_y, side, side);
    let resized = cropped.resize_exact(PHOTO_TARGET_SIZE, PHOTO_TARGET_SIZE, FilterType::Lanczos3);
    let rgba = resized.to_rgba8();

    let encoder = webp::Encoder::from_rgba(rgba.as_raw(), PHOTO_TARGET_SIZE, PHOTO_TARGET_SIZE);
    let encoded = encoder.encode(PHOTO_WEBP_QUALITY);
    Ok(Bytes::copy_from_slice(&encoded))
}

/// AI pipeline variant:
/// EXIF-stripped, orientation-normalized, aspect-preserved max `768x768` JPEG (quality `80`).
/// Never persisted.
pub fn prepare_ai_jpeg(bytes: &[u8], max_upload_bytes: usize) -> Result<Bytes, CoreError> {
    let oriented = decode_and_normalize_orientation(bytes, max_upload_bytes)?;
    let (w, h) = oriented.dimensions();
    let resized = if w > AI_MAX_DIMENSION || h > AI_MAX_DIMENSION {
        oriented.resize(AI_MAX_DIMENSION, AI_MAX_DIMENSION, FilterType::Lanczos3)
    } else {
        oriented
    };

    let rgb = resized.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut out), AI_JPEG_QUALITY);
    encoder
        .encode_image(&rgb)
        .map_err(|e| CoreError::internal(format!("Failed to encode AI JPEG: {}", e)))?;
    Ok(Bytes::from(out))
}

fn apply_exif_orientation(img: DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn extract_exif_orientation(bytes: &[u8], format: DetectedImageFormat) -> Option<u16> {
    match format {
        DetectedImageFormat::Jpeg => extract_jpeg_exif(bytes).and_then(parse_tiff_orientation),
        DetectedImageFormat::WebP => extract_webp_exif(bytes).and_then(parse_tiff_orientation),
        DetectedImageFormat::Png => extract_png_exif(bytes).and_then(parse_tiff_orientation),
        DetectedImageFormat::Heic => None,
    }
}

fn extract_jpeg_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            pos += 1;
            continue;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        // Standalone markers (RST0..7, SOI, EOI, TEM)
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }
        // Start of Scan -> image data begins
        if marker == 0xDA {
            break;
        }
        if pos + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        if marker == 0xE1 && seg_len >= 8 && &bytes[pos + 2..pos + 8] == b"Exif\0\0" {
            return Some(&bytes[pos + 8..pos + seg_len]);
        }
        pos += seg_len;
    }
    None
}

fn extract_webp_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let data_end = data_start.checked_add(size)?;
        if data_end > bytes.len() {
            break;
        }
        if fourcc == b"EXIF" {
            let payload = &bytes[data_start..data_end];
            if payload.starts_with(b"Exif\0\0") {
                return Some(&payload[6..]);
            }
            return Some(payload);
        }
        pos = data_end + (size & 1);
    }
    None
}

fn extract_png_exif(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 8 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let ctype = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        if data_end + 4 > bytes.len() {
            break;
        }
        if ctype == b"eXIf" {
            return Some(&bytes[data_start..data_end]);
        }
        if ctype == b"IEND" {
            break;
        }
        pos = data_end + 4;
    }
    None
}

fn parse_tiff_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |b: &[u8]| -> u16 {
        if little_endian {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    };
    let read_u32 = |b: &[u8]| -> u32 {
        if little_endian {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    };

    if read_u16(&tiff[2..4]) != 0x002A {
        return None;
    }
    let ifd0_offset = read_u32(&tiff[4..8]) as usize;
    if ifd0_offset.checked_add(2)? > tiff.len() {
        return None;
    }
    let count = read_u16(&tiff[ifd0_offset..ifd0_offset + 2]) as usize;
    let mut entry_pos = ifd0_offset + 2;
    for _ in 0..count {
        if entry_pos.checked_add(12)? > tiff.len() {
            break;
        }
        let tag = read_u16(&tiff[entry_pos..entry_pos + 2]);
        let typ = read_u16(&tiff[entry_pos + 2..entry_pos + 4]);
        let val_count = read_u32(&tiff[entry_pos + 4..entry_pos + 8]);
        if tag == 0x0112 && typ == 3 && val_count >= 1 {
            let orient = read_u16(&tiff[entry_pos + 8..entry_pos + 10]);
            if (1..=8).contains(&orient) {
                return Some(orient);
            }
        }
        entry_pos += 12;
    }
    None
}

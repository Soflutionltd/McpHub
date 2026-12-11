//! Token estimation for MCP tool results: text at 4 bytes/token, images by pixel dimensions.
//!
//! Direct port of `client/tokens.js` (Claude 4.7+ vision formula:
//! `ceil(width / 28) * ceil(height / 28)` after scaling long edge to <= 2576 px and capping at
//! 4784 tokens).

use serde_json::Value;

const IMAGE_PATCH_PX: f64 = 28.0;
const IMAGE_LONG_EDGE_PX: f64 = 2576.0;
const IMAGE_MAX_TOKENS: u64 = 4784;
const MAX_HEADER_BASE64_LEN: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

/// Decodes width and height from the header of a base64-encoded PNG, JPEG, GIF, or WebP image.
pub fn image_size(base64_data: &str) -> Option<ImageDimensions> {
    if base64_data.is_empty() {
        return None;
    }
    let slice = if base64_data.len() > MAX_HEADER_BASE64_LEN {
        &base64_data[..base64_data.floor_char_boundary(MAX_HEADER_BASE64_LEN)]
    } else {
        base64_data
    };
    let bytes = decode_base64_prefix(slice)?;

    // PNG: 8-byte signature + IHDR width/height at offsets 16..24.
    if bytes.len() >= 24
        && u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0x8950_4e47
    {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some(ImageDimensions { width, height });
    }

    // GIF: "GIF" + width/height u16 LE at 6..10.
    if bytes.len() >= 10 && &bytes[0..3] == b"GIF" {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some(ImageDimensions { width, height });
    }

    // WebP: RIFF....WEBP + chunk type at 12..16.
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return match &bytes[12..16] {
            b"VP8X" => {
                let width =
                    1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
                let height =
                    1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
                Some(ImageDimensions { width, height })
            }
            b"VP8 " => {
                let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
                let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
                Some(ImageDimensions { width, height })
            }
            b"VP8L" => {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let width = (bits & 0x3fff) + 1;
                let height = ((bits >> 14) & 0x3fff) + 1;
                Some(ImageDimensions { width, height })
            }
            _ => None,
        };
    }

    // JPEG: SOI (0xFF 0xD8), walk segments until SOFn (0xC0..=0xCF except DHT/JPG/DAC).
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut offset = 2usize;
        while offset + 9 < bytes.len() {
            if bytes[offset] != 0xff {
                return None;
            }
            let marker = bytes[offset + 1];
            let length = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;
            let is_frame = (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
            if is_frame {
                let height = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]) as u32;
                let width = u16::from_be_bytes([bytes[offset + 7], bytes[offset + 8]]) as u32;
                return Some(ImageDimensions { width, height });
            }
            offset = offset.saturating_add(2).saturating_add(length);
        }
    }

    None
}

fn decode_base64_prefix(input: &str) -> Option<Vec<u8>> {
    // Standard RFC 4648 base64 decoder ignoring ASCII whitespace (matches Node Buffer.from).
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for byte in input.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// Estimates Claude vision tokens for a base64 image; returns the ceiling if unreadable.
pub fn image_tokens(base64_data: Option<&str>) -> u64 {
    let Some(dims) = base64_data.and_then(image_size) else {
        return IMAGE_MAX_TOKENS;
    };
    if dims.width == 0 || dims.height == 0 {
        return IMAGE_MAX_TOKENS;
    }
    let width = dims.width as f64;
    let height = dims.height as f64;
    let mut scale = (IMAGE_LONG_EDGE_PX / width.max(height)).min(1.0);
    let tokens_at = |factor: f64| -> u64 {
        ((width * factor / IMAGE_PATCH_PX).ceil() as u64)
            * ((height * factor / IMAGE_PATCH_PX).ceil() as u64)
    };
    while tokens_at(scale) > IMAGE_MAX_TOKENS {
        scale *= (IMAGE_MAX_TOKENS as f64 / tokens_at(scale) as f64).sqrt() * 0.999;
    }
    tokens_at(scale)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResultMetrics {
    pub bytes: u64,
    pub tokens: f64,
}

#[derive(Default)]
struct ByteCount(u64);

impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Count compact JSON bytes without allocating an encoded copy of the payload.
pub fn json_bytes(value: &impl serde::Serialize) -> u64 {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, value)
        .expect("JSON values serialize to an infallible writer");
    count.0
}

#[derive(Default)]
struct ImageCosts {
    encoded_bytes: u64,
    tokens: u64,
}

fn measure(value: &Value, images: &mut ImageCosts) -> u64 {
    match value {
        Value::Array(items) => {
            2 + items.len().saturating_sub(1) as u64
                + items.iter().map(|item| measure(item, images)).sum::<u64>()
        }
        Value::Object(map) => {
            let image = map.get("type").and_then(Value::as_str) == Some("image")
                && map.get("data").is_some_and(Value::is_string);
            let mut bytes = 2 + map.len().saturating_sub(1) as u64;
            for (key, child) in map {
                bytes += json_bytes(key) + 1; // key and colon
                if image {
                    // The original estimator replaces only this image's data with "",
                    // leaving nested metadata (including other images) untouched.
                    let size = json_bytes(child);
                    bytes += size;
                    if key == "data" {
                        images.encoded_bytes += size - 2;
                        images.tokens += image_tokens(child.as_str());
                    }
                } else {
                    bytes += measure(child, images);
                }
            }
            bytes
        }
        other => json_bytes(other),
    }
}

pub fn result_metrics(value: &Value) -> ResultMetrics {
    let mut images = ImageCosts::default();
    let bytes = measure(value, &mut images);
    ResultMetrics {
        bytes,
        tokens: (bytes - images.encoded_bytes) as f64 / 4.0 + images.tokens as f64,
    }
}

pub fn result_tokens(result: Option<&Value>) -> f64 {
    result.map_or(0.0, |value| result_metrics(value).tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn b64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn png(width: u32, height: u32) -> String {
        let mut bytes = vec![0u8; 33];
        bytes[0..4].copy_from_slice(&0x8950_4e47u32.to_be_bytes());
        bytes[4..8].copy_from_slice(&0x0d0a_1a0au32.to_be_bytes());
        bytes[8..12].copy_from_slice(&13u32.to_be_bytes());
        bytes[12..16].copy_from_slice(b"IHDR");
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        b64(&bytes)
    }

    fn jpeg(width: u16, height: u16, marker: u8) -> String {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00];
        let mut sof = vec![0u8; 11];
        sof[0] = 0xff;
        sof[1] = marker;
        sof[2..4].copy_from_slice(&8u16.to_be_bytes());
        sof[4] = 8;
        sof[5..7].copy_from_slice(&height.to_be_bytes());
        sof[7..9].copy_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&sof);
        bytes.extend_from_slice(&[0u8; 4]);
        b64(&bytes)
    }

    fn gif(width: u16, height: u16) -> String {
        let mut bytes = vec![0u8; 13];
        bytes[0..6].copy_from_slice(b"GIF89a");
        bytes[6..8].copy_from_slice(&width.to_le_bytes());
        bytes[8..10].copy_from_slice(&height.to_le_bytes());
        b64(&bytes)
    }

    fn webp(chunk: &[u8; 4], fill: impl FnOnce(&mut [u8])) -> String {
        let mut bytes = vec![0u8; 32];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(chunk);
        fill(&mut bytes);
        b64(&bytes)
    }

    #[test]
    fn compact_bytes_and_tokens_match_escaped_json_and_nested_images() {
        let mut payload = json!({
            "clé\n\"": [null, true, false, -2, 0.125, 1e25, {}, [], "😀\\\r\t\u{001f}".repeat(8192)],
            "items": [
                {"type":"image", "data":png(400,870), "meta":{"type":"image","data":"unchanged"}},
                {"type":"image", "data":"bad\n\"\\😀"},
                {"type":"image", "data":{"type":"image","data":gif(28,56)}},
                {"type":"text", "data":"not an image"}
            ]
        });
        let measured = result_metrics(&payload);
        assert_eq!(measured.bytes, payload.to_string().len() as u64);
        payload["items"][0]["data"] = json!("");
        payload["items"][1]["data"] = json!("");
        payload["items"][2]["data"]["data"] = json!("");
        assert_eq!(
            measured.tokens,
            payload.to_string().len() as f64 / 4.0 + 480.0 + 4784.0 + 2.0
        );
    }

    #[test]
    fn matches_all_client_test_tokens_js_cases() {
        assert_eq!(
            image_size(&png(400, 870)),
            Some(ImageDimensions {
                width: 400,
                height: 870
            })
        );
        assert_eq!(image_tokens(Some(&png(400, 870))), 480);
        assert_eq!(
            image_size(&jpeg(400, 870, 0xc0)),
            Some(ImageDimensions {
                width: 400,
                height: 870
            })
        );
        assert_eq!(
            image_size(&jpeg(640, 480, 0xc2)),
            Some(ImageDimensions {
                width: 640,
                height: 480
            })
        );
        assert_eq!(image_size(&jpeg(640, 480, 0xc4)), None);
        assert_eq!(
            image_size(&gif(28, 56)),
            Some(ImageDimensions {
                width: 28,
                height: 56
            })
        );

        let vp8x = webp(b"VP8X", |b| {
            let w: u32 = 399;
            let h: u32 = 869;
            b[24] = (w & 0xff) as u8;
            b[25] = ((w >> 8) & 0xff) as u8;
            b[26] = ((w >> 16) & 0xff) as u8;
            b[27] = (h & 0xff) as u8;
            b[28] = ((h >> 8) & 0xff) as u8;
            b[29] = ((h >> 16) & 0xff) as u8;
        });
        assert_eq!(
            image_size(&vp8x),
            Some(ImageDimensions {
                width: 400,
                height: 870
            })
        );

        let vp8 = webp(b"VP8 ", |b| {
            b[26..28].copy_from_slice(&400u16.to_le_bytes());
            b[28..30].copy_from_slice(&870u16.to_le_bytes());
        });
        assert_eq!(
            image_size(&vp8),
            Some(ImageDimensions {
                width: 400,
                height: 870
            })
        );

        let vp8l = webp(b"VP8L", |b| {
            let bits: u32 = 399 | (869 << 14);
            b[21..25].copy_from_slice(&bits.to_le_bytes());
        });
        assert_eq!(
            image_size(&vp8l),
            Some(ImageDimensions {
                width: 400,
                height: 870
            })
        );

        assert_eq!(image_size(&webp(b"ALPH", |_| {})), None);

        for unreadable in [None, Some(""), Some(&b64(b"not an image")), Some("AAAA")] {
            assert_eq!(unreadable.and_then(image_size), None);
            assert_eq!(image_tokens(unreadable), 4784);
        }
        assert_eq!(image_tokens(Some(&png(0, 870))), 4784);

        // Full-res iPhone 17 Pro (1206x2622 -> 1185x2576 -> 43*92).
        assert_eq!(image_tokens(Some(&png(1206, 2622))), 43 * 92);
        let square = image_tokens(Some(&png(5000, 5000)));
        assert!(square <= 4784 && square > 4600, "square={square}");

        let shot = png(400, 870);
        let result = json!({
            "content": [
                { "type": "text", "text": "x".repeat(400) },
                { "type": "image", "data": shot, "mimeType": "image/png" }
            ]
        });
        let without_data = json!({
            "content": [
                { "type": "text", "text": "x".repeat(400) },
                { "type": "image", "data": "", "mimeType": "image/png" }
            ]
        });
        let expected = serde_json::to_string(&without_data).unwrap().len() as f64 / 4.0 + 480.0;
        assert_eq!(result_tokens(Some(&result)), expected);

        let plain = json!({"content":[{"type":"text","text":"abcd"}]});
        assert_eq!(
            result_tokens(Some(&plain)),
            serde_json::to_string(&plain).unwrap().len() as f64 / 4.0
        );
        assert_eq!(
            result_tokens(Some(&plain)),
            r#"{"content":[{"type":"text","text":"abcd"}]}"#.len() as f64 / 4.0
        );
        assert_eq!(result_tokens(None), 0.0);
    }
}

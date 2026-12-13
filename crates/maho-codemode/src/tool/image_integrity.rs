//! Encoded-image integrity check (senpi#8092 image-integrity.ts): a displayed PNG, JPEG, GIF or WebP
//! must be structurally complete before it is retained as image content, so a truncated or corrupted
//! payload never reaches the model or the session history. PNG image data is inflated with an output
//! bound derived from the IHDR, so a decompression bomb is rejected without allocating its output.

const MAX_PNG_DIMENSION: u64 = 32_768;
const MAX_PNG_INFLATE_BYTES: u64 = 64 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn png_channels(color_type: u8) -> Option<u64> {
    match color_type {
        0 | 3 => Some(1),
        2 => Some(3),
        4 => Some(2),
        6 => Some(4),
        _ => None,
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc ^ 0xffff_ffff
}

fn byte_at(bytes: &[u8], offset: usize) -> u8 {
    bytes.get(offset).copied().unwrap_or(0)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        byte_at(bytes, offset),
        byte_at(bytes, offset + 1),
        byte_at(bytes, offset + 2),
        byte_at(bytes, offset + 3),
    ])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        byte_at(bytes, offset),
        byte_at(bytes, offset + 1),
        byte_at(bytes, offset + 2),
        byte_at(bytes, offset + 3),
    ])
}

fn read_u16_be(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([byte_at(bytes, offset), byte_at(bytes, offset + 1)])
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([byte_at(bytes, offset), byte_at(bytes, offset + 1)])
}

fn ascii_at(bytes: &[u8], start: usize, length: usize) -> String {
    let end = (start + length).min(bytes.len());
    String::from_utf8_lossy(bytes.get(start..end).unwrap_or_default()).into_owned()
}

/// Inflates a zlib stream to nowhere, failing once more than `max_output` bytes come out or the
/// stream ends before its final block.
fn inflate_bounded(data: &[u8], max_output: u64) -> Result<(), String> {
    let mut inflater = flate2::Decompress::new(true);
    let mut scratch = vec![0_u8; 64 * 1024];
    loop {
        let consumed = inflater.total_in() as usize;
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(
                &data[consumed.min(data.len())..],
                &mut scratch,
                flate2::FlushDecompress::None,
            )
            .map_err(|error| error.to_string())?;
        if inflater.total_out() > max_output {
            return Err("decoded data exceeds the expected size".into());
        }
        if matches!(status, flate2::Status::StreamEnd) {
            return Ok(());
        }
        if inflater.total_in() as usize == consumed && inflater.total_out() == before_out {
            return Err("unexpected end of file".into());
        }
    }
}

fn validate_png(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 33 {
        return Some("truncated PNG".into());
    }
    if bytes[..8] != PNG_SIGNATURE {
        return Some("invalid PNG signature".into());
    }
    let mut offset = 8_usize;
    let mut saw_ihdr = false;
    let mut saw_iend = false;
    let mut max_inflate_bytes = MAX_PNG_INFLATE_BYTES;
    let mut idat = Vec::new();
    while offset + 12 <= bytes.len() {
        let chunk_len = read_u32_be(bytes, offset) as usize;
        let chunk_type = ascii_at(bytes, offset + 4, 4);
        let data_start = offset + 8;
        let data_end = data_start.saturating_add(chunk_len);
        let crc_end = data_end.saturating_add(4);
        if crc_end > bytes.len() {
            return Some(format!("truncated PNG chunk {chunk_type}"));
        }
        if crc32(&bytes[offset + 4..data_end]) != read_u32_be(bytes, data_end) {
            return Some(format!("corrupted PNG chunk {chunk_type}"));
        }
        if offset == 8 {
            if chunk_type != "IHDR" || chunk_len != 13 {
                return Some("invalid PNG IHDR".into());
            }
            let width = u64::from(read_u32_be(bytes, data_start));
            let height = u64::from(read_u32_be(bytes, data_start + 4));
            let bit_depth = byte_at(bytes, data_start + 8);
            let interlace = byte_at(bytes, data_start + 12);
            let Some(channels) = png_channels(byte_at(bytes, data_start + 9)) else {
                return Some("invalid PNG IHDR parameters".into());
            };
            if width == 0
                || height == 0
                || width > MAX_PNG_DIMENSION
                || height > MAX_PNG_DIMENSION
                || ![1, 2, 4, 8, 16].contains(&bit_depth)
                || interlace > 1
            {
                return Some("invalid PNG IHDR parameters".into());
            }
            let row_bytes = (width * channels * u64::from(bit_depth)).div_ceil(8) + 1;
            let passes = if interlace == 1 { 2 } else { 1 };
            let expected = row_bytes * height * passes + 1024;
            if expected > MAX_PNG_INFLATE_BYTES {
                return Some("PNG decoded size exceeds safety limit".into());
            }
            max_inflate_bytes = expected;
            saw_ihdr = true;
        } else if chunk_type == "IDAT" {
            idat.extend_from_slice(&bytes[data_start..data_end]);
        } else if chunk_type == "IEND" {
            if chunk_len != 0 {
                return Some("invalid PNG IEND".into());
            }
            saw_iend = true;
            break;
        }
        offset = crc_end;
    }
    if !saw_ihdr || !saw_iend || idat.is_empty() {
        return Some("incomplete PNG stream".into());
    }
    inflate_bounded(&idat, max_inflate_bytes)
        .err()
        .map(|error| format!("corrupted PNG image data ({error})"))
}

fn is_jpeg_sof(marker: u8) -> bool {
    matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf)
}

fn validate_jpeg(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return Some("invalid JPEG header".into());
    }
    let mut end = bytes.len();
    while end > 2 && bytes[end - 1] == 0x00 {
        end -= 1;
    }
    if end < 4 || bytes[end - 2] != 0xff || bytes[end - 1] != 0xd9 {
        return Some("truncated JPEG (missing EOI)".into());
    }
    let mut offset = 2;
    let mut saw_sof = false;
    while offset + 2 <= end {
        if bytes[offset] != 0xff {
            return Some("malformed JPEG marker".into());
        }
        while offset < end && bytes[offset] == 0xff {
            offset += 1;
        }
        if offset >= end {
            break;
        }
        let marker = bytes[offset];
        offset += 1;
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if offset + 2 > end {
            return Some("truncated JPEG segment".into());
        }
        let segment_len = usize::from(read_u16_be(bytes, offset));
        if segment_len < 2 || offset + segment_len > end {
            return Some("truncated JPEG segment body".into());
        }
        if is_jpeg_sof(marker) {
            if segment_len < 7 {
                return Some("invalid JPEG SOF".into());
            }
            let height = read_u16_be(bytes, offset + 3);
            let width = read_u16_be(bytes, offset + 5);
            if width == 0 || height == 0 {
                return Some("invalid JPEG dimensions".into());
            }
            saw_sof = true;
        }
        offset += segment_len;
    }
    (!saw_sof).then(|| "incomplete JPEG (missing frame header)".into())
}

fn validate_gif(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 14 {
        return Some("truncated GIF".into());
    }
    let header = ascii_at(bytes, 0, 6);
    if header != "GIF87a" && header != "GIF89a" {
        return Some("invalid GIF header".into());
    }
    if read_u16_le(bytes, 6) == 0 || read_u16_le(bytes, 8) == 0 {
        return Some("invalid GIF dimensions".into());
    }
    let mut end = bytes.len();
    while end > 13 && bytes[end - 1] == 0x00 {
        end -= 1;
    }
    (bytes[end - 1] != 0x3b).then(|| "truncated GIF (missing trailer)".into())
}

fn validate_webp(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 20 {
        return Some("truncated WebP".into());
    }
    if ascii_at(bytes, 0, 4) != "RIFF" || ascii_at(bytes, 8, 4) != "WEBP" {
        return Some("invalid WebP header".into());
    }
    let riff_size = u64::from(read_u32_le(bytes, 4));
    if riff_size < 12 || (bytes.len() as u64) < 8 + riff_size {
        return Some("truncated WebP container".into());
    }
    let chunk_type = ascii_at(bytes, 12, 4);
    if chunk_type != "VP8 " && chunk_type != "VP8L" && chunk_type != "VP8X" {
        return Some("invalid WebP chunk".into());
    }
    if 20 + u64::from(read_u32_le(bytes, 16)) > bytes.len() as u64 {
        return Some("truncated WebP chunk".into());
    }
    None
}

/// `validateEncodedImageBytes`: `Some(reason)` when `bytes` are not a complete image of `mime_type`;
/// other MIME types are not checked.
pub fn validate_encoded_image_bytes(bytes: &[u8], mime_type: &str) -> Option<String> {
    match mime_type {
        "image/png" => validate_png(bytes),
        "image/jpeg" => validate_jpeg(bytes),
        "image/gif" => validate_gif(bytes),
        "image/webp" => validate_webp(bytes),
        _ => None,
    }
}

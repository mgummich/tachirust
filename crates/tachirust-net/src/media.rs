use tachirust_domain::{DomainError, DomainResult};

/// Verifies leading magic bytes of an image payload, rejecting HTML/Cloudflare pages and corrupt downloads.
pub fn detect_image_mime(bytes: &[u8]) -> DomainResult<&'static str> {
    if bytes.len() < 6 {
        return Err(DomainError::CorruptMedia(
            "image payload shorter than 6 bytes".to_owned(),
        ));
    }

    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok("image/jpeg");
    }

    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok("image/png");
    }

    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Ok("image/gif");
    }

    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }

    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        match &bytes[8..12] {
            b"avif" | b"avis" => return Ok("image/avif"),
            b"heic" | b"heix" | b"mif1" => return Ok("image/heic"),
            _ => {}
        }
    }

    if bytes.len() >= 14 && bytes.starts_with(b"BM") {
        return Ok("image/bmp");
    }

    Err(DomainError::CorruptMedia(
        "unrecognized image magic bytes (possible HTML error or anti-bot page)".to_owned(),
    ))
}

#[must_use]
pub fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/bmp" => "bmp",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_valid_formats_and_rejects_html() {
        assert_eq!(
            detect_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 16]).ok(),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).ok(),
            Some("image/png")
        );
        assert_eq!(
            detect_image_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 ").ok(),
            Some("image/webp")
        );
        assert!(detect_image_mime(b"<!DOCTYPE html><html>Cloudflare</html>").is_err());
    }
}

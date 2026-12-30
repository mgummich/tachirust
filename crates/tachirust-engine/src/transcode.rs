//! Semaphore-bounded on-the-fly image resizer & WebP/JPEG/PNG transcoder for low-bandwidth & OPDS-PSE readers.

use std::io::Cursor;
use std::sync::Arc;

use bytes::Bytes;
use image::imageops::FilterType;
use image::{ImageFormat, ImageReader, Limits};
use tokio::sync::Semaphore;

use tachirust_domain::{
    DomainError, DomainResult, ImageTransform, MediaPayload, OutputImageFormat,
};
use tachirust_net::compute_etag;

#[derive(Clone)]
pub struct ImageTranscoder {
    semaphore: Arc<Semaphore>,
}

impl ImageTranscoder {
    #[must_use]
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.clamp(1, 8))),
        }
    }

    pub async fn apply(
        &self,
        payload: MediaPayload,
        transform: ImageTransform,
    ) -> DomainResult<MediaPayload> {
        if transform.is_identity() {
            return Ok(payload);
        }

        let target_width = transform.max_width.map(|w| w.clamp(64, 4096));
        if let Some(max_w) = target_width
            && transform.format.is_none()
            && let Some((w, _)) = memory_image_dimensions(&payload.bytes)
            && w <= max_w
        {
            // Fast path: image header is already narrower than `max_width` and no format change was requested.
            return Ok(payload);
        }

        let permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| DomainError::Internal("image transcoder semaphore closed".to_owned()))?;

        let src_bytes = payload.bytes;
        let src_mime = payload.content_type;
        let out_fmt = transform.format;

        tokio::task::spawn_blocking(move || {
            // Held by the decode itself: it keeps running when the client hangs up.
            let _permit = permit;
            let mut reader = ImageReader::new(Cursor::new(&src_bytes))
                .with_guessed_format()
                .map_err(|e| DomainError::CorruptMedia(format!("image format guess error: {e}")))?;

            // Guard against decompression bombs (cap at 16384x16384 & 128 MiB decoded buffer).
            let mut limits = Limits::default();
            limits.max_image_width = Some(16_384);
            limits.max_image_height = Some(16_384);
            limits.max_alloc = Some(128 * 1024 * 1024);
            reader.limits(limits);

            let mut img = reader
                .decode()
                .map_err(|e| DomainError::CorruptMedia(format!("image decode failed: {e}")))?;

            if let Some(max_w) = target_width
                && img.width() > max_w
            {
                let new_h = ((u64::from(img.height()) * u64::from(max_w))
                    / u64::from(img.width().max(1)))
                .max(1) as u32;
                img = img.resize_exact(max_w, new_h, FilterType::Triangle);
            }

            let (img_format, out_mime) = match out_fmt {
                Some(OutputImageFormat::Webp) => (ImageFormat::WebP, "image/webp"),
                Some(OutputImageFormat::Jpeg) => (ImageFormat::Jpeg, "image/jpeg"),
                Some(OutputImageFormat::Png) => (ImageFormat::Png, "image/png"),
                None => match src_mime.as_str() {
                    "image/jpeg" => (ImageFormat::Jpeg, "image/jpeg"),
                    "image/png" => (ImageFormat::Png, "image/png"),
                    _ => (ImageFormat::WebP, "image/webp"),
                },
            };

            // JPEG does not support alpha channel; flatten to RGB8 when targeting JPEG.
            let encode_img = if img_format == ImageFormat::Jpeg {
                image::DynamicImage::ImageRgb8(img.to_rgb8())
            } else {
                img
            };

            let mut out_buf = Cursor::new(Vec::new());
            encode_img
                .write_to(&mut out_buf, img_format)
                .map_err(|e| DomainError::Internal(format!("image encode failed: {e}")))?;

            let encoded = out_buf.into_inner();
            let etag = compute_etag(&encoded);
            Ok(MediaPayload {
                bytes: Bytes::from(encoded),
                content_type: out_mime.to_owned(),
                etag,
            })
        })
        .await
        .map_err(|e| DomainError::Internal(format!("image transcode worker panicked: {e}")))?
    }
}

fn memory_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};

    #[tokio::test]
    async fn hanging_up_keeps_the_permit_until_the_decode_is_done() {
        let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2000, 2000, Rgba([1, 2, 3, 255])));
        let mut png_buf = Cursor::new(Vec::new());
        assert!(img.write_to(&mut png_buf, ImageFormat::Png).is_ok());
        let payload = MediaPayload {
            etag: String::new(),
            bytes: Bytes::from(png_buf.into_inner()),
            content_type: "image/png".to_owned(),
        };
        let transform = ImageTransform {
            max_width: Some(200),
            format: Some(OutputImageFormat::Webp),
        };

        let transcoder = ImageTranscoder::new(1);
        let gave_up = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            transcoder.apply(payload, transform),
        )
        .await;
        assert!(gave_up.is_err());
        assert_eq!(transcoder.semaphore.available_permits(), 0);
    }

    #[tokio::test]
    async fn resizes_and_transcodes_png_to_webp() {
        let img =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(400, 600, Rgba([224, 108, 59, 255])));
        let mut png_buf = Cursor::new(Vec::new());
        assert!(img.write_to(&mut png_buf, ImageFormat::Png).is_ok());
        let raw = png_buf.into_inner();

        let payload = MediaPayload {
            etag: compute_etag(&raw),
            bytes: Bytes::from(raw),
            content_type: "image/png".to_owned(),
        };

        let transcoder = ImageTranscoder::new(2);
        let res = transcoder
            .apply(
                payload,
                ImageTransform {
                    max_width: Some(200),
                    format: Some(OutputImageFormat::Webp),
                },
            )
            .await;
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.content_type, "image/webp");
            assert_eq!(memory_image_dimensions(&out.bytes), Some((200, 300)));
        }
    }
}

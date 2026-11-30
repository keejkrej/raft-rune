use std::{
    fs,
    io::{self, Cursor, Read},
    path::Path,
};

use image::{ImageFormat, ImageReader, Limits};
use serde::Serialize;

pub const MAX_COMMENT_IMAGES: usize = 4;
pub const MAX_COMMENT_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_REVIEW_IMAGES: usize = 30;
pub const MAX_REVIEW_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 20_000_000;

pub struct ArtifactCommentImage {
    pub id: i64,
    pub name: String,
    pub size: i64,
}

#[derive(Clone, Serialize)]
pub struct CommentImageUpload {
    name: String,
    digest: String,
    #[serde(skip)]
    bytes: Vec<u8>,
}

impl CommentImageUpload {
    pub fn read(path: &Path, remaining: usize) -> io::Result<Self> {
        let limit = remaining.min(MAX_COMMENT_IMAGE_BYTES);
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("Select a regular image file."));
        }
        let too_large =
            || io::Error::other("Images are limited to 10 MiB each and 64 MiB per review.");
        if metadata.len() > limit as u64 {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(too_large());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("image");
        Self::from_bytes(name, bytes)
    }

    pub fn from_bytes(name: &str, bytes: Vec<u8>) -> io::Result<Self> {
        let invalid = || io::Error::other("Select a readable PNG, JPEG, WebP, or GIF image.");
        if bytes.len() > MAX_COMMENT_IMAGE_BYTES {
            return Err(io::Error::other("Images are limited to 10 MiB each."));
        }
        let (format, extension) = match image::guess_format(&bytes) {
            Ok(ImageFormat::Png) => (ImageFormat::Png, "png"),
            Ok(ImageFormat::Jpeg) => (ImageFormat::Jpeg, "jpg"),
            Ok(ImageFormat::WebP) => (ImageFormat::WebP, "webp"),
            Ok(ImageFormat::Gif) => (ImageFormat::Gif, "gif"),
            _ => return Err(invalid()),
        };
        let reader = || {
            let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
            let mut limits = Limits::default();
            limits.max_image_width = Some(MAX_PIXELS as u32);
            limits.max_image_height = Some(MAX_PIXELS as u32);
            limits.max_alloc = Some(160_000_000);
            reader.limits(limits);
            reader
        };
        let (width, height) = reader().into_dimensions().map_err(|_| invalid())?;
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(io::Error::other(
                "Comment images are limited to 20 megapixels.",
            ));
        }
        reader().decode().map_err(|_| invalid())?;

        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let stem: String = stem.trim().chars().take(100).collect();
        let name = format!("{stem}.{extension}");
        let name = if stem.is_empty() || name.contains('/') || !super::valid_path(&name) {
            format!("image.{extension}")
        } else {
            name
        };
        let digest = blake3::hash(&bytes).to_hex().to_string();
        Ok(Self {
            name,
            digest,
            bytes,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

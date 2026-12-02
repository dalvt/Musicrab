use std::{borrow::Cow, io::Cursor, path::Path};

use image::{ImageReader, Limits, RgbaImage};
use lofty::{
    config::{GlobalOptions, ParseOptions, apply_global_options},
    file::{TaggedFile, TaggedFileExt},
    picture::PictureType,
    probe::Probe,
    tag::Accessor,
};

const COVER_EDGE: u32 = 384;
const MAX_COVER_EDGE: u32 = 4096;
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub struct TrackMetadata {
    pub title: Option<String>,
    pub artist: String,
    pub album: String,
    pub cover: Option<RgbaImage>,
}

pub fn configure_reader() {
    apply_global_options(GlobalOptions::new().preserve_format_specific_items(false));
}

pub fn read(path: &Path) -> TrackMetadata {
    // Keep text tags available when a file has an oversized or unreadable picture.
    let Some(file) = read_tags(path, true).or_else(|| read_tags(path, false)) else {
        return TrackMetadata::default();
    };
    let mut metadata = text_tags(&file);
    let pictures = || preferred_tags(&file).flat_map(|tag| tag.pictures());
    metadata.cover = pictures()
        .filter(|picture| picture.pic_type() == PictureType::CoverFront)
        .chain(pictures().filter(|picture| picture.pic_type() != PictureType::CoverFront))
        .find_map(|picture| decode_cover(picture.data()));
    metadata
}

pub fn read_text(path: &Path) -> TrackMetadata {
    read_tags(path, false)
        .as_ref()
        .map(text_tags)
        .unwrap_or_default()
}

fn preferred_tags(file: &TaggedFile) -> impl Iterator<Item = &lofty::tag::Tag> {
    let primary = file.primary_tag();
    primary.into_iter().chain(
        file.tags()
            .iter()
            .filter(move |tag| primary.is_none_or(|primary| primary.tag_type() != tag.tag_type())),
    )
}

fn text_tags(file: &TaggedFile) -> TrackMetadata {
    TrackMetadata {
        title: preferred_tags(file).find_map(|tag| clean_text(tag.title())),
        artist: preferred_tags(file)
            .find_map(|tag| clean_text(tag.artist()))
            .unwrap_or_default(),
        album: preferred_tags(file)
            .find_map(|tag| clean_text(tag.album()))
            .unwrap_or_default(),
        cover: None,
    }
}

fn read_tags(path: &Path, cover: bool) -> Option<TaggedFile> {
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(cover);
    Probe::open(path)
        .ok()?
        .guess_file_type()
        .ok()?
        .options(options)
        .read()
        .ok()
}

fn clean_text(value: Option<Cow<'_, str>>) -> Option<String> {
    let value = value?;
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn decode_cover(bytes: &[u8]) -> Option<RgbaImage> {
    if bytes.len() > MAX_COVER_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_COVER_EDGE);
    limits.max_image_height = Some(MAX_COVER_EDGE);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    if image.width().max(image.height()) > COVER_EDGE {
        return Some(image.thumbnail(COVER_EDGE, COVER_EDGE).into_rgba8());
    }
    Some(image.into_rgba8())
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, ImageFormat};

    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(width, height)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn cover_thumbnail_preserves_aspect_ratio() {
        let cover = decode_cover(&png(800, 400)).unwrap();
        assert_eq!(cover.dimensions(), (384, 192));
    }

    #[test]
    fn oversized_or_invalid_artwork_does_not_produce_a_cover() {
        assert!(decode_cover(&png(MAX_COVER_EDGE + 1, 1)).is_none());
        assert!(decode_cover(b"invalid picture").is_none());
    }
}

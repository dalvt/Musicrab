use std::{borrow::Cow, io::Cursor, path::Path};

use image::{ImageReader, Limits, RgbaImage, imageops};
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
const BACKDROP_EDGE: u32 = 96;

pub struct ArtworkTheme {
    pub backdrop: RgbaImage,
    pub accent: [u8; 3],
}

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

pub fn artwork_theme(cover: &RgbaImage) -> ArtworkTheme {
    let mut thumbnail = imageops::resize(
        cover,
        BACKDROP_EDGE,
        BACKDROP_EDGE,
        imageops::FilterType::Triangle,
    );
    let mut weighted_color = [0u32; 3];
    let mut total_weight = 0u32;
    for pixel in thumbnail.pixels_mut() {
        let [red, green, blue, alpha] = pixel.0.map(u32::from);
        let saturation = red.max(green).max(blue) - red.min(green).min(blue);
        let weight = (saturation / 8 + 1) * alpha / 255;
        total_weight += weight;
        for (channel, source) in [red, green, blue].into_iter().enumerate() {
            weighted_color[channel] += source * weight;
            pixel[channel] = (8 + source * alpha * 54 / (255 * 255)) as u8;
        }
        pixel[3] = 255;
    }
    let base = [168, 180, 204];
    let accent = if total_weight == 0 {
        base
    } else {
        std::array::from_fn(|channel| {
            let average = weighted_color[channel] / total_weight;
            ((u32::from(base[channel]) * 3 + average) / 4) as u8
        })
    };
    ArtworkTheme {
        backdrop: imageops::blur(&thumbnail, 12.0),
        accent,
    }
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
    use image::{DynamicImage, ImageFormat, Rgba};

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

    #[test]
    fn cover_colors_tint_a_small_dark_opaque_backdrop() {
        let red = artwork_theme(&RgbaImage::from_pixel(24, 12, Rgba([255, 20, 10, 255])));
        let blue = artwork_theme(&RgbaImage::from_pixel(12, 24, Rgba([10, 20, 255, 255])));

        assert_eq!(red.backdrop.dimensions(), (96, 96));
        assert_eq!(blue.backdrop.dimensions(), (96, 96));
        assert!(red.backdrop.get_pixel(48, 48)[0] > red.backdrop.get_pixel(48, 48)[2]);
        assert!(blue.backdrop.get_pixel(48, 48)[0] < blue.backdrop.get_pixel(48, 48)[2]);
        assert!(red.accent[0] > blue.accent[0]);
        assert!(blue.accent[2] > red.accent[2]);
        for pixel in red.backdrop.pixels().chain(blue.backdrop.pixels()) {
            assert_eq!(pixel[3], 255);
            assert!(pixel.0[..3].iter().all(|&value| value < 70));
        }
    }

    #[test]
    fn transparent_art_does_not_tint_the_background() {
        let theme = artwork_theme(&RgbaImage::from_pixel(1, 1, Rgba([255, 255, 0, 0])));

        assert_eq!(theme.accent, [168, 180, 204]);
        assert!(
            theme
                .backdrop
                .pixels()
                .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2])
        );
    }
}

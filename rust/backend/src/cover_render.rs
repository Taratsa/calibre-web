//! Generated cover card for books without a cover: port of `cps/cover_placeholder.py`.
//!
//! A plain 2:3 typographic card (title, publisher, a short bar and a rule) in Open Sans. The layout algorithm (greedy
//! wrap, soft breaks after `-`, `–`, `—` and `/`, hard splits, ellipsis, margins) is the Python one, with advances taken
//! from the font (no kerning, which is also what Pillow measured for the shipped fonts). The result is visually
//! equivalent to Pillow's card, not byte-identical: glyph rasterisation is `ab_glyph`'s, the JPEG is `image`'s encoder
//! at quality 90, and the WebP encoder of `image` is lossless only (Pillow wrote lossy quality 88).

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use flate2::read::ZlibDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, RgbImage};
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

const ASPECT: (u32, u32) = (2, 3);
/// Height of the card the original (`og`) URLs ask for.
pub const DEFAULT_HEIGHT: u32 = 1020;

const CANVAS: [u8; 3] = [0xf2, 0xf2, 0xf2];
const INK: [u8; 3] = [0x11, 0x11, 0x11];
const MUTED: [u8; 3] = [0x5c, 0x5c, 0x5c];
const RULE: [u8; 3] = [0xc4, 0xc4, 0xc4];
const ELLIPSIS: char = '…';

static BOLD_WOFF: &[u8] = include_bytes!("fonts/open-sans-bold.woff");
static REGULAR_WOFF: &[u8] = include_bytes!("fonts/open-sans-regular.woff");

struct Fonts {
    bold: FontVec,
    regular: FontVec,
}

static FONTS: LazyLock<Option<Fonts>> = LazyLock::new(|| {
    Some(Fonts {
        bold: FontVec::try_from_vec(woff_to_sfnt(BOLD_WOFF)?).ok()?,
        regular: FontVec::try_from_vec(woff_to_sfnt(REGULAR_WOFF)?).ok()?,
    })
});

fn be16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// WOFF1 to a plain sfnt: 44-byte header, 20-byte table entries, a table is zlib-compressed when its compressed
/// length is smaller than its original length. The sfnt gets the 12-byte offset table, a 16-byte directory sorted by tag
/// and every table padded to four bytes.
fn woff_to_sfnt(woff: &[u8]) -> Option<Vec<u8>> {
    if woff.get(..4)? != b"wOFF" {
        return None;
    }
    let flavor = be32(woff, 4)?;
    let count = usize::from(be16(woff, 12)?);
    let mut tables = Vec::with_capacity(count);
    for index in 0..count {
        let entry = 44 + 20 * index;
        let tag: [u8; 4] = woff.get(entry..entry + 4)?.try_into().ok()?;
        let offset = be32(woff, entry + 4)? as usize;
        let compressed = be32(woff, entry + 8)? as usize;
        let original = be32(woff, entry + 12)? as usize;
        let checksum = be32(woff, entry + 16)?;
        let raw = woff.get(offset..offset.checked_add(compressed)?)?;
        let data = if compressed < original {
            let mut out = Vec::with_capacity(original);
            ZlibDecoder::new(raw).read_to_end(&mut out).ok()?;
            if out.len() != original {
                return None;
            }
            out
        } else {
            raw.to_vec()
        };
        tables.push((tag, checksum, data));
    }
    tables.sort_by_key(|table| table.0);

    let entry_selector = usize::BITS - 1 - count.max(1).leading_zeros();
    let search_range = (1usize << entry_selector) * 16;
    let mut out = Vec::new();
    out.extend_from_slice(&flavor.to_be_bytes());
    out.extend_from_slice(&u16::try_from(count).ok()?.to_be_bytes());
    out.extend_from_slice(&u16::try_from(search_range).ok()?.to_be_bytes());
    out.extend_from_slice(&u16::try_from(entry_selector).ok()?.to_be_bytes());
    out.extend_from_slice(&u16::try_from(count * 16 - search_range).ok()?.to_be_bytes());
    let mut offset = 12 + 16 * count;
    for (tag, checksum, data) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&u32::try_from(offset).ok()?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
        offset += data.len().div_ceil(4) * 4;
    }
    for (_, _, data) in &tables {
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(4) * 4, 0);
    }
    Some(out)
}

/// Python's `round()` on a float: half to even.
fn py_round(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// `(width, height)` of a 2:3 card; both even, like the resized real covers.
pub fn size_for(height: u32) -> (u32, u32) {
    let height = if height == 0 { DEFAULT_HEIGHT } else { height };
    let width = height * ASPECT.0 / ASPECT.1;
    (width + width % 2, height + height % 2)
}

/// `html.unescape` for the entities that occur in Calibre titles (numeric ones and the XML five, `&nbsp;`), then
/// slug underscores to spaces and whitespace collapsed.
pub fn clean_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        text.push_str(&rest[..start]);
        rest = &rest[start..];
        let decoded = rest.find(';').filter(|end| *end <= 12).and_then(|end| {
            let name = &rest[1..end];
            let character = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name.strip_prefix('#').and_then(|number| {
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    Some(char::from_u32(code).unwrap_or('\u{fffd}'))
                }),
            };
            character.map(|character| (character, end))
        });
        match decoded {
            Some((character, end)) => {
                text.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                text.push('&');
                rest = &rest[1..];
            }
        }
    }
    text.push_str(rest);
    text.replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// One font at one pixel size (`ImageFont.truetype(path, size)`: `size` is the em height in pixels).
struct Face<'a> {
    font: &'a FontVec,
    size: u32,
}

impl Face<'_> {
    fn scale(&self) -> PxScale {
        let upem = self.font.units_per_em().unwrap_or(1000.0);
        PxScale::from(self.size as f32 * self.font.height_unscaled() / upem)
    }

    fn length(&self, text: &str) -> f32 {
        let scaled = self.font.as_scaled(self.scale());
        text.chars()
            .map(|character| scaled.h_advance(scaled.glyph_id(character)))
            .sum()
    }

    /// Ascent in whole pixels, as FreeType reports it for a sized face.
    fn ascent(&self) -> i32 {
        let scaled = self.font.as_scaled(self.scale());
        scaled.ascent().ceil() as i32
    }

    /// `font.getbbox(line)[0]` clamped to at most 0: how far a glyph overhangs to the left of the pen.
    fn overhang(&self, text: &str) -> i32 {
        let scaled = self.font.as_scaled(self.scale());
        let mut pen = 0.0f32;
        let mut left = 0i32;
        for character in text.chars() {
            let id = scaled.glyph_id(character);
            let glyph = id.with_scale_and_position(self.scale(), point(pen, 0.0));
            if let Some(outline) = self.font.outline_glyph(glyph) {
                left = left.min(outline.px_bounds().min.x.floor() as i32);
            }
            pen += scaled.h_advance(id);
        }
        left
    }
}

fn text_x(face: &Face, line: &str, margin: i32) -> i32 {
    margin - face.overhang(line).min(0)
}

fn hard_split(text: &str, face: &Face, max_width: f32) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if !current.is_empty() && {
            let mut probe = current.clone();
            probe.push(character);
            face.length(&probe) > max_width
        } {
            pieces.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

/// `_SOFT_BREAK.split(word)` without empty parts: break after `-`, `–`, `—` and `/`.
fn soft_parts(word: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, character) in word.char_indices() {
        if matches!(character, '-' | '–' | '—' | '/') {
            let end = index + character.len_utf8();
            parts.push(&word[start..end]);
            start = end;
        }
    }
    if start < word.len() {
        parts.push(&word[start..]);
    }
    parts
}

/// Greedy wrap. Breaks at spaces, after hyphens and slashes, and inside tokens that are wider than a line.
fn wrap(text: &str, face: &Face, max_width: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for (index, word) in text.split(' ').enumerate() {
        for (part_index, part) in soft_parts(word).into_iter().enumerate() {
            let joiner = if part_index == 0 && index > 0 && !line.is_empty() {
                " "
            } else {
                ""
            };
            let candidate = format!("{line}{joiner}{part}");
            if face.length(&candidate) <= max_width {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if face.length(part) <= max_width {
                line = part.to_owned();
                continue;
            }
            let mut pieces = hard_split(part, face, max_width);
            line = pieces.pop().unwrap_or_default();
            lines.extend(pieces);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn ellipsize(line: &str, face: &Face, max_width: f32) -> String {
    let mut line = line.trim_end().to_owned();
    while !line.is_empty() && face.length(&format!("{line}{ELLIPSIS}")) > max_width {
        line.pop();
        line.truncate(line.trim_end().len());
    }
    line.push(ELLIPSIS);
    line
}

fn clamp_lines(
    mut lines: Vec<String>,
    max_lines: usize,
    face: &Face,
    max_width: f32,
) -> Vec<String> {
    if lines.len() <= max_lines {
        return lines;
    }
    let rest = lines.split_off(max_lines);
    let last = lines.pop().unwrap_or_default();
    lines.push(ellipsize(
        &format!("{last} {}", rest.join(" ")),
        face,
        max_width,
    ));
    lines
}
fn draw_text(image: &mut RgbImage, face: &Face<'_>, text: &str, x: i32, top: i32, colour: [u8; 3]) {
    let scale = face.scale();
    let baseline = (top + face.ascent()) as f32;
    let scaled = face.font.as_scaled(scale);
    let mut pen = x as f32;
    for character in text.chars() {
        let id = scaled.glyph_id(character);
        let glyph = id.with_scale_and_position(scale, point(pen, baseline));
        if let Some(outline) = face.font.outline_glyph(glyph) {
            // `draw` reports coordinates relative to the glyph's own pixel bounds, not to the image: without this offset
            // every glyph of every card landed in the top-left corner.
            let bounds = outline.px_bounds();
            let (left, top_edge) = (bounds.min.x.floor() as i64, bounds.min.y.floor() as i64);
            outline.draw(|gx, gy, alpha| {
                let (x, y) = (left + i64::from(gx), top_edge + i64::from(gy));
                if x < 0 || y < 0 || x >= i64::from(image.width()) || y >= i64::from(image.height())
                {
                    return;
                }
                let pixel = image.get_pixel_mut(x as u32, y as u32);
                let opacity = alpha.clamp(0.0, 1.0);
                for (current, source) in pixel.0.iter_mut().zip(colour) {
                    *current = (f32::from(source) * opacity + f32::from(*current) * (1.0 - opacity))
                        .round() as u8;
                }
            });
        }
        pen += scaled.h_advance(id);
    }
}

fn rectangle(image: &mut RgbImage, x0: i32, y0: i32, x1: i32, y1: i32, colour: [u8; 3]) {
    let left = x0.max(0) as u32;
    let top = y0.max(0) as u32;
    let right = x1.min(image.width() as i32) as u32;
    let bottom = y1.min(image.height() as i32) as u32;
    for y in top..bottom {
        for x in left..right {
            image.put_pixel(x, y, image::Rgb(colour));
        }
    }
}

fn fit_title<'a>(
    text: &str,
    max_width: f32,
    max_height: f32,
    width: u32,
    font: &'a FontVec,
) -> (Face<'a>, Vec<String>, i32) {
    let largest = (width as f64 * 0.115).round_ties_even() as u32;
    let largest = largest.max(10);
    let smallest = ((width as f64 * 0.062).round_ties_even() as u32).max(8);
    let step = ((width as f64 * 0.004).round_ties_even() as u32).max(1);
    let mut size = largest;
    while size >= smallest {
        let face = Face { font, size };
        let lines = wrap(text, &face, max_width);
        let line_height = (size as f64 * 1.22).round_ties_even() as i32;
        if lines.len() as f32 * line_height as f32 <= max_height {
            return (face, lines, line_height);
        }
        if size < smallest + step {
            break;
        }
        size -= step;
    }
    let face = Face {
        font,
        size: smallest,
    };
    let line_height = (smallest as f64 * 1.22).round_ties_even() as i32;
    let lines = clamp_lines(
        wrap(text, &face, max_width),
        (max_height / line_height as f32) as usize,
        &face,
        max_width,
    );
    (face, lines, line_height)
}

/// Render one placeholder card. `fmt` is `"webp"` or `"jpeg"` (all other values select JPEG, as Flask does).
#[tracing::instrument(
    level = "debug",
    skip(title, publisher),
    fields(height, format = %fmt, title_bytes = title.len(), publisher_bytes = publisher.len())
)]
pub fn render(title: &str, publisher: &str, height: u32, fmt: &str) -> Result<Vec<u8>, String> {
    let fonts = FONTS
        .as_ref()
        .ok_or_else(|| "embedded Open Sans font could not be loaded".to_owned())?;
    let (width, height) = size_for(height);
    let margin = py_round(f64::from(width) * 0.09) as i32;
    let inner = width as i32 - 2 * margin;
    let mut image = RgbImage::from_pixel(width, height, image::Rgb(CANVAS));

    let bar_height = (f64::from(width) * 0.012).round_ties_even() as i32;
    let bar_height = bar_height.max(2);
    rectangle(
        &mut image,
        margin,
        margin,
        margin + py_round(f64::from(width) * 0.14) as i32,
        margin + bar_height,
        INK,
    );

    let publisher_text = clean_text(publisher);
    let mut bottom = height as i32 - margin;
    if !publisher_text.is_empty() {
        let size = (f64::from(width) * 0.05).round_ties_even() as u32;
        let size = size.max(8);
        let face = Face {
            font: &fonts.regular,
            size,
        };
        let line_height = (f64::from(size) * 1.3).round_ties_even() as i32;
        let lines = clamp_lines(
            wrap(&publisher_text, &face, inner as f32),
            2,
            &face,
            inner as f32,
        );
        let top = bottom - lines.len() as i32 * line_height;
        for (number, line) in lines.iter().enumerate() {
            draw_text(
                &mut image,
                &face,
                line,
                text_x(&face, line, margin),
                top + number as i32 * line_height,
                MUTED,
            );
        }
        let rule_y = top - py_round(f64::from(width) * 0.04) as i32;
        rectangle(
            &mut image,
            margin,
            rule_y,
            width as i32 - margin,
            rule_y + (f64::from(width) * 0.003).round_ties_even().max(1.0) as i32,
            RULE,
        );
        bottom = rule_y;
    }

    let title_top = margin + bar_height + py_round(f64::from(width) * 0.08) as i32;
    let title_box = bottom - py_round(f64::from(width) * 0.05) as i32 - title_top;
    let title_text = {
        let cleaned = clean_text(title);
        if cleaned.is_empty() {
            "—".to_owned()
        } else {
            cleaned
        }
    };
    let (face, lines, line_height) = fit_title(
        &title_text,
        inner as f32,
        title_box as f32,
        width,
        &fonts.bold,
    );
    for (number, line) in lines.iter().enumerate() {
        draw_text(
            &mut image,
            &face,
            line,
            text_x(&face, line, margin),
            title_top + number as i32 * line_height,
            INK,
        );
    }

    let mut output = Vec::new();
    if fmt == "webp" {
        WebPEncoder::new_lossless(&mut output)
            .encode(image.as_raw(), width, height, ExtendedColorType::Rgb8)
            .map_err(|error| error.to_string())?;
    } else {
        JpegEncoder::new_with_quality(&mut output, 90)
            .encode(image.as_raw(), width, height, ExtendedColorType::Rgb8)
            .map_err(|error| error.to_string())?;
    }
    Ok(output)
}

/// Atomically persist a card under the exact cache name used by Flask.
pub fn render_persisted(
    title: &str,
    publisher: &str,
    height: u32,
    fmt: &str,
    cache_dir: &Path,
    name: &str,
) -> Result<Vec<u8>, String> {
    let path = cache_dir.join(name);
    if let Ok(data) = std::fs::read(&path) {
        return Ok(data);
    }
    let data = render(title, publisher, height, fmt)?;
    std::fs::create_dir_all(cache_dir).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|v| v.to_str()).unwrap_or("img"),
        std::process::id()
    ));
    if let Err(error) = std::fs::write(&temporary, &data) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        if let Ok(existing) = std::fs::read(&path) {
            return Ok(existing);
        }
        return Err(error.to_string());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::{render, size_for};
    use image::GenericImageView;
    #[test]
    fn real_titles_are_two_by_three_nonblank_and_deterministic() {
        for (title, publisher) in [
            ("Laskar Pelangi", "Bentang Pustaka"),
            ("Kebijakan &amp; Privasi / Uji", "Penerbit Uji"),
            ("Sejarah Indonesia dan Dunia", "Kompas"),
            ("The Old Man and the Sea", "Charles Scribner's Sons"),
            (
                "Ini adalah judul yang sangat panjang untuk memaksa algoritme membungkus dan menghilangkan sebagian teks",
                "Penerbit Nusantara",
            ),
        ] {
            let first = render(title, publisher, 510, "jpeg").unwrap();
            let second = render(title, publisher, 510, "jpeg").unwrap();
            assert_eq!(first, second);
            assert!(first.len() > 100);
            let image = image::load_from_memory(&first).unwrap();
            assert_eq!(image.dimensions(), size_for(510));
            assert!(
                image
                    .pixels()
                    .any(|(_, _, pixel)| pixel.0[..3] != super::CANVAS)
            );
        }
    }

    /// Rows (top, bottom) of each run of non-canvas pixels, runs separated by more than three blank rows.
    fn ink_runs(image: &image::RgbImage) -> Vec<(u32, u32)> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for y in 0..image.height() {
            let inked = (0..image.width()).any(|x| {
                let pixel = image.get_pixel(x, y).0;
                (i16::from(pixel[0]) - 0xf2).abs() > 40
            });
            if !inked {
                continue;
            }
            match runs.last_mut() {
                Some((_, bottom)) if y - *bottom <= 3 => *bottom = y,
                _ => runs.push((y, y)),
            }
        }
        runs
    }

    /// Reference rows from the original Python renderer (Pillow 12.3.0, same fonts) for the same cards.
    /// Before the glyph-offset fix every glyph sat in the top-left corner: one run at rows 0-79 and nothing at the title
    /// or publisher rows, which a "not blank" check cannot tell from a real card.
    #[test]
    fn text_lands_where_the_python_renderer_put_it() {
        for (title, publisher, height, expected) in [
            (
                "Stirner, Orang yang Bijaksana",
                "Jurnal Bodat",
                1020,
                vec![
                    (61, 68),
                    (148, 225),
                    (258, 320),
                    (337, 415),
                    (888, 889),
                    (926, 957),
                ],
            ),
            (
                "Stirner, Orang yang Bijaksana",
                "Jurnal Bodat",
                510,
                vec![
                    (31, 34),
                    (74, 113),
                    (130, 161),
                    (170, 209),
                    (443, 443),
                    (463, 478),
                ],
            ),
            (
                "Sang Utusan",
                "Talas Press",
                255,
                vec![(15, 16), (38, 57), (224, 224), (234, 239)],
            ),
        ] {
            let bytes = render(title, publisher, height, "webp").unwrap();
            let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
            let runs = ink_runs(&image);
            assert_eq!(runs.len(), expected.len(), "{title} {height}: {runs:?}");
            for (got, want) in runs.iter().zip(&expected) {
                assert!(
                    got.0.abs_diff(want.0) <= 2 && got.1.abs_diff(want.1) <= 2,
                    "{title} {height}: ink rows {runs:?}, Python {expected:?}"
                );
            }
        }
    }
}

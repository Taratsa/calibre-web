//! Port of `_downscaled_pdf_copy` and `_check_pdf_file` from `cps/ocr_service.py`.
//!
//! TurboOCR cannot decode some very large scanned page images. When it fails on a PDF with a decode error the OCR job
//! retries with a copy whose page images are capped at 3000 px height. Only image-only PDFs qualify: every page must
//! carry an image, because a page without one cannot be rebuilt here.
//!
//! Python used pypdf (`page.images[0]`) and PIL. The Rust port reads pages and image XObjects with `lopdf`, decodes
//! with the `image` crate and writes the copy with `lopdf`. Pages are kept as encoded JPEG bytes, so memory stays near
//! one decoded page image plus the encoded pages.
//!
//! Image encodings that cannot be decoded here (JPEG 2000, JBIG2, CCITT, 16-bit samples, Lab/Separation/DeviceN colour
//! spaces, inline images when a page has no image XObject) make [`downscaled_pdf_copy`] return `Ok(false)`: the original
//! OCR error then stands, exactly as when Python could not rebuild the PDF.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{ExtendedColorType, ImageFormat, ImageReader, RgbImage};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use std::borrow::Cow;
use std::io::Cursor;
use std::path::Path;

/// Pages taller than this are resized to exactly this height (`_FALLBACK_MAX_IMAGE_HEIGHT`).
const MAX_IMAGE_HEIGHT: u32 = 3000;
const JPEG_QUALITY: u8 = 85;
/// PIL's `resolution=150` for the PDF writer.
const RESOLUTION: f32 = 150.0;
/// A single decoded stream may not exceed this size (bomb guard).
const MAX_STREAM_BYTES: usize = 1 << 30;
/// Form XObject nesting limit while looking for the first image.
const MAX_FORM_DEPTH: usize = 16;

/// Outcome of `_check_pdf_file`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfCheck {
    Pdf,
    Empty,
    NotPdf,
}

impl PdfCheck {
    /// The `OcrNoTextError` message Python raised, `None` for a PDF.
    pub fn message(&self) -> Option<&'static str> {
        match self {
            PdfCheck::Pdf => None,
            PdfCheck::Empty => Some("File is empty"),
            PdfCheck::NotPdf => Some("File is not a PDF"),
        }
    }
}

/// `%PDF-` must appear in the first 1024 bytes.
pub fn check_pdf_file(path: &Path) -> Result<PdfCheck, std::io::Error> {
    use std::io::Read;
    let mut head = Vec::with_capacity(1024);
    std::fs::File::open(path)?
        .take(1024)
        .read_to_end(&mut head)?;
    Ok(if head.is_empty() {
        PdfCheck::Empty
    } else if head.windows(5).any(|window| window == b"%PDF-") {
        PdfCheck::Pdf
    } else {
        PdfCheck::NotPdf
    })
}

/// Write to `target` a PDF with one page image per page, each capped at 3000 px height (aspect-preserving, Lanczos),
/// re-encoded as JPEG quality 85, page resolution 150 dpi. `Ok(false)` when not possible (a page without an image,
/// an image encoding that cannot be decoded, no pages). `Err` on parse, decode or IO errors.
pub fn downscaled_pdf_copy(source: &Path, target: &Path) -> Result<bool, String> {
    let document = Document::load(source).map_err(|error| error.to_string())?;
    if document.is_encrypted() {
        return Err("PDF is encrypted".to_string());
    }
    let mut pages: Vec<EncodedPage> = Vec::new();
    for (_, page_id) in document.get_pages() {
        let Some(stream) = first_page_image(&document, page_id) else {
            return Ok(false);
        };
        let Some(image) = decode_image(&document, stream)? else {
            return Ok(false);
        };
        pages.push(encode_page(image)?);
    }
    if pages.is_empty() {
        return Ok(false);
    }
    drop(document);
    if let Err(error) = write_pdf(&pages, target) {
        let _ = std::fs::remove_file(target);
        return Err(error);
    }
    Ok(true)
}

struct EncodedPage {
    width: u32,
    height: u32,
    jpeg: Vec<u8>,
}

/// `image.resize` when taller than the cap, then `image.save(buffer, "JPEG", quality=85)`.
fn encode_page(image: RgbImage) -> Result<EncodedPage, String> {
    let image = if image.height() > MAX_IMAGE_HEIGHT {
        let width = capped_width(image.width(), image.height());
        imageops::resize(&image, width, MAX_IMAGE_HEIGHT, FilterType::Lanczos3)
    } else {
        image
    };
    let (width, height) = image.dimensions();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode(image.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|error| error.to_string())?;
    Ok(EncodedPage {
        width,
        height,
        jpeg,
    })
}

/// `max(1, round(width * 3000 / height))` with Python's round-half-to-even, in exact integer arithmetic.
fn capped_width(width: u32, height: u32) -> u32 {
    let numerator = u64::from(width) * u64::from(MAX_IMAGE_HEIGHT);
    let height = u64::from(height);
    let mut quotient = numerator / height;
    let twice_remainder = (numerator % height) * 2;
    if twice_remainder > height || (twice_remainder == height && quotient % 2 == 1) {
        quotient += 1;
    }
    quotient.clamp(1, u64::from(u32::MAX)) as u32
}

/// PIL's PDF writer: one `/Page` per image, MediaBox from pixel size at the page resolution.
fn write_pdf(pages: &[EncodedPage], target: &Path) -> Result<(), String> {
    let mut document = Document::with_version("1.4");
    let pages_id = document.new_object_id();
    let mut kids = Vec::with_capacity(pages.len());
    for page in pages {
        let mut image = Dictionary::new();
        image.set("Type", Object::Name(b"XObject".to_vec()));
        image.set("Subtype", Object::Name(b"Image".to_vec()));
        image.set("Width", i64::from(page.width));
        image.set("Height", i64::from(page.height));
        image.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        image.set("BitsPerComponent", 8i64);
        image.set("Filter", Object::Name(b"DCTDecode".to_vec()));
        let mut image_stream = Stream::new(image, page.jpeg.clone());
        image_stream.allows_compression = false;
        let image_id = document.add_object(image_stream);

        let points_wide = page.width as f32 * 72.0 / RESOLUTION;
        let points_high = page.height as f32 * 72.0 / RESOLUTION;
        let content = format!("q\n{points_wide} 0 0 {points_high} 0 0 cm\n/Im0 Do\nQ").into_bytes();
        let mut content_stream = Stream::new(Dictionary::new(), content);
        content_stream.allows_compression = false;
        let content_id = document.add_object(content_stream);

        let mut xobjects = Dictionary::new();
        xobjects.set("Im0", Object::Reference(image_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut page_dict = Dictionary::new();
        page_dict.set("Type", Object::Name(b"Page".to_vec()));
        page_dict.set("Parent", Object::Reference(pages_id));
        page_dict.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(f64::from(points_wide)),
                Object::Real(f64::from(points_high)),
            ]),
        );
        page_dict.set("Resources", Object::Dictionary(resources));
        page_dict.set("Contents", Object::Reference(content_id));
        kids.push(Object::Reference(document.add_object(page_dict)));
    }
    let mut pages_dict = Dictionary::new();
    pages_dict.set("Type", Object::Name(b"Pages".to_vec()));
    pages_dict.set("Count", kids.len() as i64);
    pages_dict.set("Kids", Object::Array(kids));
    document.set_object(pages_id, Object::Dictionary(pages_dict));
    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", Object::Reference(pages_id));
    let catalog_id = document.add_object(catalog);
    document.trailer.set("Root", Object::Reference(catalog_id));
    document.save(target).map_err(|error| error.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// pypdf `page.images[0]`
// ---------------------------------------------------------------------------------------------------------------------

/// The page's `/Resources`, inherited from the page tree like pypdf's flattened pages.
fn page_resources(document: &Document, page_id: ObjectId) -> Option<&Dictionary> {
    let mut node = document.get_dictionary(page_id).ok()?;
    for _ in 0..64 {
        if let Ok(resources) = node.get(b"Resources") {
            return document.dereference(resources).ok()?.1.as_dict().ok();
        }
        let parent = node.get(b"Parent").ok()?;
        node = document.dereference(parent).ok()?.1.as_dict().ok()?;
    }
    None
}

/// The first image XObject in the page resources' `/XObject` order, descending into forms where they occur, as
/// pypdf's `_get_ids_image` lists them. Inline images (listed after all XObjects by pypdf) are not supported.
fn first_page_image(document: &Document, page_id: ObjectId) -> Option<&Stream> {
    let resources = page_resources(document, page_id)?;
    first_image_in(document, resources, &mut Vec::new(), 0)
}

fn first_image_in<'a>(
    document: &'a Document,
    resources: &'a Dictionary,
    visited: &mut Vec<ObjectId>,
    depth: usize,
) -> Option<&'a Stream> {
    let xobjects = document
        .dereference(resources.get(b"XObject").ok()?)
        .ok()?
        .1
        .as_dict()
        .ok()?;
    for (_, entry) in xobjects {
        let Ok((id, object)) = document.dereference(entry) else {
            continue;
        };
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();
        if subtype == Some(b"Image".as_slice()) {
            return Some(stream);
        }
        if subtype != Some(b"Form".as_slice()) || depth >= MAX_FORM_DEPTH {
            continue;
        }
        if let Some(id) = id {
            if visited.contains(&id) {
                continue;
            }
            visited.push(id);
        }
        let Some(form_resources) = stream
            .dict
            .get(b"Resources")
            .ok()
            .and_then(|resources| document.dereference(resources).ok())
            .and_then(|(_, resources)| resources.as_dict().ok())
        else {
            continue;
        };
        if let Some(found) = first_image_in(document, form_resources, visited, depth + 1) {
            return Some(found);
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------------
// Image decoding (`images[0].image.convert("RGB")`)
// ---------------------------------------------------------------------------------------------------------------------

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    document
        .dereference(object)
        .map_or(object, |(_, object)| object)
}

fn int_entry(document: &Document, dict: &Dictionary, key: &[u8]) -> Option<i64> {
    resolve(document, dict.get(key).ok()?).as_i64().ok()
}

fn filter_names(document: &Document, dict: &Dictionary) -> Vec<Vec<u8>> {
    match dict.get(b"Filter").map(|filter| resolve(document, filter)) {
        Ok(Object::Name(name)) => vec![name.clone()],
        Ok(Object::Array(names)) => names
            .iter()
            .filter_map(|name| resolve(document, name).as_name().ok().map(<[u8]>::to_vec))
            .collect(),
        _ => Vec::new(),
    }
}

/// `Ok(None)` when the encoding is not supported here.
fn decode_image(document: &Document, stream: &Stream) -> Result<Option<RgbImage>, String> {
    let filters = filter_names(document, &stream.dict);
    let (jpeg, plain_filters) = match filters.split_last() {
        Some((last, rest)) if last == b"DCTDecode" => (true, rest),
        _ => (false, filters.as_slice()),
    };
    if plain_filters.iter().any(|name| {
        !matches!(
            name.as_slice(),
            b"FlateDecode"
                | b"LZWDecode"
                | b"ASCII85Decode"
                | b"ASCIIHexDecode"
                | b"RunLengthDecode"
        )
    }) {
        return Ok(None);
    }
    let data = stream_bytes(document, stream, plain_filters.len())?;
    if jpeg {
        return decode_jpeg(&data).map(Some);
    }
    decode_raw(document, stream, &data)
}

/// Bytes of the stream after its first `count` filters (all of them for the raw case, those before `DCTDecode` for
/// JPEG data). `/Filter` and `/DecodeParms` may be indirect, which lopdf's decoder does not resolve, so those streams
/// are rebuilt with direct values first.
fn stream_bytes<'a>(
    document: &Document,
    stream: &'a Stream,
    count: usize,
) -> Result<Cow<'a, [u8]>, String> {
    if count == 0 {
        return Ok(Cow::Borrowed(&stream.content));
    }
    let names = filter_names(document, &stream.dict);
    let mut dict = Dictionary::new();
    dict.set(
        "Filter",
        Object::Array(names[..count].iter().cloned().map(Object::Name).collect()),
    );
    if let Ok(parms) = stream.dict.get(b"DecodeParms") {
        let direct = |object: &Object| match resolve(document, object) {
            Object::Dictionary(dict) => Object::Dictionary(dict.clone()),
            _ => Object::Null,
        };
        let parms = match resolve(document, parms) {
            Object::Array(items) => Object::Array(items.iter().take(count).map(direct).collect()),
            other => Object::Array(vec![direct(other)]),
        };
        dict.set("DecodeParms", parms);
    }
    let rebuilt = Stream::new(dict, stream.content.clone());
    rebuilt
        .decompressed_content_with_limit(MAX_STREAM_BYTES)
        .map(Cow::Owned)
        .map_err(|error| error.to_string())
}

fn decode_jpeg(data: &[u8]) -> Result<RgbImage, String> {
    let mut reader = ImageReader::with_format(Cursor::new(data), ImageFormat::Jpeg);
    reader.no_limits();
    reader
        .decode()
        .map(|image| image.into_rgb8())
        .map_err(|error| error.to_string())
}

#[derive(Clone)]
enum ColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Indexed {
        base: Box<ColorSpace>,
        hival: usize,
        lookup: Vec<u8>,
    },
}

impl ColorSpace {
    fn components(&self) -> usize {
        match self {
            ColorSpace::Gray | ColorSpace::Indexed { .. } => 1,
            ColorSpace::Rgb => 3,
            ColorSpace::Cmyk => 4,
        }
    }
}

fn parse_color_space(document: &Document, object: &Object, depth: usize) -> Option<ColorSpace> {
    if depth > 4 {
        return None;
    }
    match resolve(document, object) {
        Object::Name(name) => match name.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" => Some(ColorSpace::Gray),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(ColorSpace::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(ColorSpace::Cmyk),
            _ => None,
        },
        Object::Array(items) => {
            let name = resolve(document, items.first()?).as_name().ok()?;
            match name {
                b"CalGray" => Some(ColorSpace::Gray),
                b"CalRGB" => Some(ColorSpace::Rgb),
                b"ICCBased" => {
                    let profile = resolve(document, items.get(1)?).as_stream().ok()?;
                    match int_entry(document, &profile.dict, b"N")? {
                        1 => Some(ColorSpace::Gray),
                        3 => Some(ColorSpace::Rgb),
                        4 => Some(ColorSpace::Cmyk),
                        _ => None,
                    }
                }
                b"Indexed" | b"I" => {
                    let base = parse_color_space(document, items.get(1)?, depth + 1)?;
                    if matches!(base, ColorSpace::Indexed { .. }) {
                        return None;
                    }
                    let hival =
                        usize::try_from(resolve(document, items.get(2)?).as_i64().ok()?).ok()?;
                    let lookup = match resolve(document, items.get(3)?) {
                        Object::String(bytes, _) => bytes.clone(),
                        Object::Stream(stream) => stream
                            .decompressed_content_with_limit(MAX_STREAM_BYTES)
                            .ok()?,
                        _ => return None,
                    };
                    Some(ColorSpace::Indexed {
                        base: Box::new(base),
                        hival: hival.min(255),
                        lookup,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn mul_div_255(a: u8, b: u8) -> u8 {
    let tmp = u32::from(a) * u32::from(b) + 128;
    ((tmp + (tmp >> 8)) >> 8) as u8
}

/// PIL's CMYK to RGB conversion.
fn cmyk_to_rgb(c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
    let nk = 255 - k;
    [c, m, y].map(|channel| nk - mul_div_255(channel, nk))
}

/// One pixel of `space` from its component bytes (already scaled to 0..=255) as RGB.
fn to_rgb(space: &ColorSpace, samples: &[u8]) -> [u8; 3] {
    match space {
        ColorSpace::Gray => [samples[0]; 3],
        ColorSpace::Rgb => [samples[0], samples[1], samples[2]],
        ColorSpace::Cmyk => cmyk_to_rgb(samples[0], samples[1], samples[2], samples[3]),
        ColorSpace::Indexed { .. } => unreachable!("indexed pixels are looked up by the caller"),
    }
}

/// Raw (Flate/LZW/...-decoded) sample data to RGB. `Ok(None)` for unsupported colour spaces and bit depths.
fn decode_raw(
    document: &Document,
    stream: &Stream,
    data: &[u8],
) -> Result<Option<RgbImage>, String> {
    let dict = &stream.dict;
    let width = int_entry(document, dict, b"Width").filter(|value| *value > 0);
    let height = int_entry(document, dict, b"Height").filter(|value| *value > 0);
    let (Some(width), Some(height)) = (width, height) else {
        return Err("image has no valid size".to_string());
    };
    let (width, height) = (
        usize::try_from(width).map_err(|error| error.to_string())?,
        usize::try_from(height).map_err(|error| error.to_string())?,
    );
    let is_mask = dict
        .get(b"ImageMask")
        .is_ok_and(|mask| resolve(document, mask).as_bool().unwrap_or(false));
    let bits = if is_mask {
        1
    } else {
        int_entry(document, dict, b"BitsPerComponent").unwrap_or(8)
    };
    let space = if is_mask {
        Some(ColorSpace::Gray)
    } else {
        dict.get(b"ColorSpace")
            .ok()
            .and_then(|space| parse_color_space(document, space, 0))
    };
    let (Some(space), 1 | 2 | 4 | 8) = (space, bits) else {
        return Ok(None);
    };
    let bits = bits as usize;
    let components = space.components();
    if matches!(space, ColorSpace::Rgb | ColorSpace::Cmyk) && bits != 8 {
        return Ok(None);
    }
    let row_bits = width
        .checked_mul(components)
        .and_then(|value| value.checked_mul(bits))
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    let row_bytes = row_bits.div_ceil(8);
    let needed = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    if data.len() < needed {
        return Err("not enough image data".to_string());
    }
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    let pixel_bytes = pixel_count
        .checked_mul(3)
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    let width_u32 = u32::try_from(width).map_err(|error| error.to_string())?;
    let height_u32 = u32::try_from(height).map_err(|error| error.to_string())?;
    let max_sample = (1u32 << bits) - 1;
    let mut pixels = Vec::with_capacity(pixel_bytes);
    let mut samples = [0u8; 4];
    for row in data.chunks(row_bytes).take(height) {
        for x in 0..width {
            for (slot, sample) in samples.iter_mut().zip(0..components) {
                let index = x * components + sample;
                *slot = if bits == 8 {
                    row[index]
                } else {
                    let bit = index * bits;
                    let raw = (row[bit / 8] >> (8 - bits - bit % 8)) & max_sample as u8;
                    if matches!(space, ColorSpace::Indexed { .. }) {
                        raw
                    } else {
                        (u32::from(raw) * 255 / max_sample) as u8
                    }
                };
            }
            let rgb = match &space {
                ColorSpace::Indexed {
                    base,
                    hival,
                    lookup,
                } => {
                    let entry = usize::from(samples[0]).min(*hival);
                    let size = base.components();
                    let mut palette = [0u8; 4];
                    for (offset, slot) in palette.iter_mut().enumerate().take(size) {
                        *slot = lookup.get(entry * size + offset).copied().unwrap_or(0);
                    }
                    to_rgb(base, &palette)
                }
                other => to_rgb(other, &samples),
            };
            pixels.extend_from_slice(&rgb);
        }
    }
    RgbImage::from_raw(width_u32, height_u32, pixels)
        .map(Some)
        .ok_or_else(|| "image size overflows".to_string())
}

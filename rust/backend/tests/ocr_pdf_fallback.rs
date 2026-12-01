//! `downscaled_pdf_copy` and `check_pdf_file` against generated PDFs and, when present, real library PDFs.

use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, RgbImage};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};
use std::path::{Path, PathBuf};
use taratsa_backend::ocr_pdf_fallback::{PdfCheck, check_pdf_file, downscaled_pdf_copy};

fn gradient(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x * 255 / width) as u8, (y * 255 / height) as u8, 90])
    })
}

fn jpeg(image: &RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 90)
        .encode(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgb8,
        )
        .unwrap();
    out
}

fn zlib(raw: Vec<u8>) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&raw).unwrap();
    encoder.finish().unwrap()
}

struct Builder {
    doc: Document,
    pages_id: lopdf::ObjectId,
    kids: Vec<Object>,
}

impl Builder {
    fn new() -> Self {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        Builder {
            doc,
            pages_id,
            kids: Vec::new(),
        }
    }

    fn image_page(&mut self, mut dict: Dictionary, content: Vec<u8>) {
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        let mut stream = Stream::new(dict, content);
        stream.allows_compression = false;
        let image_id = self.doc.add_object(stream);
        let contents = self.doc.add_object(Stream::new(
            Dictionary::new(),
            b"q 100 0 0 100 0 0 cm /Im0 Do Q".to_vec(),
        ));
        let page = dictionary! {
            "Type" => "Page",
            "Parent" => self.pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => image_id } },
            "Contents" => contents,
        };
        let id = self.doc.add_object(page);
        self.kids.push(id.into());
    }

    fn jpeg_page(&mut self, width: u32, height: u32) {
        let data = jpeg(&gradient(width, height));
        self.image_page(
            dictionary! {
                "Width" => i64::from(width), "Height" => i64::from(height),
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode",
            },
            data,
        );
    }

    fn flate_rgb_page(&mut self, width: u32, height: u32) {
        let raw = gradient(width, height).into_raw();
        let mut stream = Stream::new(
            dictionary! {
                "Width" => i64::from(width), "Height" => i64::from(height),
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "FlateDecode",
            },
            Vec::new(),
        );
        stream.content = zlib(raw);
        self.image_page(stream.dict, stream.content);
    }

    fn empty_page(&mut self) {
        let page = dictionary! {
            "Type" => "Page", "Parent" => self.pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        };
        let id = self.doc.add_object(page);
        self.kids.push(id.into());
    }

    fn save(mut self, path: &Path) {
        let pages = dictionary! {
            "Type" => "Pages", "Count" => self.kids.len() as i64, "Kids" => self.kids.clone(),
        };
        self.doc.set_object(self.pages_id, pages);
        let catalog = self
            .doc
            .add_object(dictionary! { "Type" => "Catalog", "Pages" => self.pages_id });
        self.doc.trailer.set("Root", catalog);
        self.doc.save(path).unwrap();
    }
}

struct PageInfo {
    width: i64,
    height: i64,
    filter: Vec<u8>,
    media_box: Vec<f32>,
    jpeg: Vec<u8>,
}

fn read_pages(path: &Path) -> Vec<PageInfo> {
    let doc = Document::load(path).unwrap();
    let mut pages = Vec::new();
    for (_, page_id) in doc.get_pages() {
        let page = doc.get_dictionary(page_id).unwrap();
        let media_box = page
            .get(b"MediaBox")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_float().unwrap())
            .collect();
        let images = doc.get_page_images(page_id).unwrap();
        assert_eq!(images.len(), 1);
        let image = &images[0];
        let stream = doc.get_object(image.id).unwrap().as_stream().unwrap();
        pages.push(PageInfo {
            width: image.width,
            height: image.height,
            filter: stream
                .dict
                .get(b"Filter")
                .unwrap()
                .as_name()
                .unwrap()
                .to_vec(),
            media_box,
            jpeg: stream.content.clone(),
        });
    }
    pages
}

#[test]
fn three_page_pdf_is_downscaled() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.pdf");
    let target = dir.path().join("out.pdf");
    let mut builder = Builder::new();
    builder.jpeg_page(4000, 5600);
    builder.jpeg_page(800, 600);
    builder.flate_rgb_page(500, 3500);
    builder.save(&source);

    assert_eq!(downscaled_pdf_copy(&source, &target), Ok(true));
    let pages = read_pages(&target);
    assert_eq!(pages.len(), 3);
    // 4000 * 3000 / 5600 = 2142.857 -> 2143
    assert_eq!((pages[0].width, pages[0].height), (2143, 3000));
    assert_eq!((pages[1].width, pages[1].height), (800, 600));
    // 500 * 3000 / 3500 = 428.57 -> 429
    assert_eq!((pages[2].width, pages[2].height), (429, 3000));
    for page in &pages {
        assert_eq!(page.filter, b"DCTDecode");
        let decoded =
            image::load_from_memory_with_format(&page.jpeg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!(i64::from(decoded.width()), page.width);
        assert_eq!(i64::from(decoded.height()), page.height);
        assert_eq!(page.media_box[0], 0.0);
        assert_eq!(page.media_box[1], 0.0);
        assert!((page.media_box[2] - page.width as f32 * 72.0 / 150.0).abs() < 1e-3);
        assert!((page.media_box[3] - page.height as f32 * 72.0 / 150.0).abs() < 1e-3);
    }
    // The image content survives the resize: the top-left is dark blue-green, the gradient grows to the right.
    let decoded = image::load_from_memory(&pages[0].jpeg).unwrap().into_rgb8();
    let (left, right) = (
        decoded.get_pixel(100, 1500)[0],
        decoded.get_pixel(2000, 1500)[0],
    );
    assert!(right > left + 100, "{left} {right}");
    if let Ok(output) = std::process::Command::new("pdfinfo").arg(&target).output() {
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{text} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("Pages:           3"), "{text}");
        assert!(text.contains("1028.64 x 1440 pts"), "{text}");
    }
}

#[test]
fn page_without_image_returns_false() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.pdf");
    let target = dir.path().join("out.pdf");
    let mut builder = Builder::new();
    builder.jpeg_page(100, 100);
    builder.empty_page();
    builder.save(&source);
    assert_eq!(downscaled_pdf_copy(&source, &target), Ok(false));
    assert!(!target.exists());
}

#[test]
fn undecodable_image_returns_false_and_garbage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.pdf");
    let target = dir.path().join("out.pdf");
    let mut builder = Builder::new();
    builder.image_page(
        dictionary! {
            "Width" => 8, "Height" => 8, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 1,
            "Filter" => "CCITTFaxDecode",
        },
        vec![0; 16],
    );
    builder.save(&source);
    assert_eq!(downscaled_pdf_copy(&source, &target), Ok(false));

    let garbage = dir.path().join("garbage.pdf");
    std::fs::write(&garbage, b"%PDF-1.4\nnot really").unwrap();
    assert!(downscaled_pdf_copy(&garbage, &target).is_err());
    assert!(downscaled_pdf_copy(&dir.path().join("missing.pdf"), &target).is_err());
}

#[test]
fn indexed_gray_and_cmyk_flate_images() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.pdf");
    let target = dir.path().join("out.pdf");
    let mut builder = Builder::new();
    let compress = zlib;
    // 8x8 indexed, 4 bits per pixel, every pixel index 2 (blue): JPEG chroma subsampling would blur a mixed image.
    builder.image_page(
        dictionary! {
            "Width" => 8, "Height" => 8, "BitsPerComponent" => 4, "Filter" => "FlateDecode",
            "ColorSpace" => vec![
                "Indexed".into(), "DeviceRGB".into(), 3.into(),
                Object::string_literal(vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]),
            ],
        },
        compress(vec![0x22; 32]),
    );
    // 2x1 gray, 8 bits with PNG "Up" predictor (rows prefixed with a filter byte).
    builder.image_page(
        dictionary! {
            "Width" => 2, "Height" => 2, "BitsPerComponent" => 8, "ColorSpace" => "DeviceGray",
            "Filter" => "FlateDecode",
            "DecodeParms" => dictionary! { "Predictor" => 15, "Columns" => 2, "Colors" => 1, "BitsPerComponent" => 8 },
        },
        compress(vec![0, 10, 20, 2, 5, 5]),
    );
    // 1x1 CMYK with only black: white-ish becomes black.
    builder.image_page(
        dictionary! {
            "Width" => 1, "Height" => 1, "BitsPerComponent" => 8, "ColorSpace" => "DeviceCMYK",
            "Filter" => "FlateDecode",
        },
        compress(vec![0, 0, 0, 255]),
    );
    builder.save(&source);
    assert_eq!(downscaled_pdf_copy(&source, &target), Ok(true));
    let pages = read_pages(&target);
    assert_eq!(pages.len(), 3);
    let pixel = |index: usize, x: u32, y: u32| {
        let image = image::load_from_memory(&pages[index].jpeg)
            .unwrap()
            .into_rgb8();
        *image.get_pixel(x, y)
    };
    let close = |a: image::Rgb<u8>, b: [u8; 3]| a.0.iter().zip(b).all(|(x, y)| x.abs_diff(y) < 40);
    assert!(close(pixel(0, 3, 3), [0, 0, 255]));
    assert!(pixel(1, 1, 1)[0].abs_diff(25) < 20);
    assert!(pixel(2, 0, 0)[0] < 20);
}

#[test]
fn inherited_resources_and_form_xobject() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.pdf");
    let target = dir.path().join("out.pdf");
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let data = jpeg(&gradient(64, 48));
    let mut image = Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => 64, "Height" => 48,
            "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode",
        },
        data,
    );
    image.allows_compression = false;
    let image_id = doc.add_object(image);
    let form = Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => image_id } },
        },
        b"/Im0 Do".to_vec(),
    );
    let form_id = doc.add_object(form);
    let page_id = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages_id });
    doc.set_object(
        pages_id,
        dictionary! {
            "Type" => "Pages", "Count" => 1, "Kids" => vec![page_id.into()],
            "MediaBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "Fm0" => form_id } },
        },
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    doc.save(&source).unwrap();
    assert_eq!(downscaled_pdf_copy(&source, &target), Ok(true));
    let pages = read_pages(&target);
    assert_eq!((pages[0].width, pages[0].height), (64, 48));
}

#[test]
fn check_pdf_file_cases() {
    let dir = tempfile::tempdir().unwrap();
    let check = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        check_pdf_file(&path).unwrap()
    };
    assert_eq!(check("empty", b""), PdfCheck::Empty);
    assert_eq!(PdfCheck::Empty.message(), Some("File is empty"));
    assert_eq!(check("text", b"hello world"), PdfCheck::NotPdf);
    assert_eq!(PdfCheck::NotPdf.message(), Some("File is not a PDF"));
    assert_eq!(check("pdf", b"%PDF-1.4\n"), PdfCheck::Pdf);
    assert_eq!(PdfCheck::Pdf.message(), None);

    // `%PDF-` ends exactly at byte 1024 (starts at 1019) is inside; ending at 1025 is outside.
    let mut inside = vec![b' '; 1019];
    inside.extend_from_slice(b"%PDF-");
    assert_eq!(inside.len(), 1024);
    assert_eq!(check("inside", &inside), PdfCheck::Pdf);
    let mut outside = vec![b' '; 1020];
    outside.extend_from_slice(b"%PDF-");
    assert_eq!(check("outside", &outside), PdfCheck::NotPdf);
    // Starting at byte 1023 only four bytes fit: not a match.
    let mut straddle = vec![b' '; 1023];
    straddle.extend_from_slice(b"%PDF-");
    assert_eq!(check("straddle", &straddle), PdfCheck::NotPdf);
    assert!(check_pdf_file(&dir.path().join("missing")).is_err());
}

fn library_pdfs(limit: usize) -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let mut found = Vec::new();
    let Ok(authors) = std::fs::read_dir(&root) else {
        return found;
    };
    'outer: for author in authors.flatten() {
        let Ok(books) = std::fs::read_dir(author.path()) else {
            continue;
        };
        for book in books.flatten() {
            let Ok(files) = std::fs::read_dir(book.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let small = file
                    .metadata()
                    .is_ok_and(|meta| (100_000..3_000_000).contains(&meta.len()));
                if small && path.extension().is_some_and(|extension| extension == "pdf") {
                    found.push(path);
                    if found.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
    }
    found
}

#[test]
fn real_library_pdfs_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let mut verified = 0;
    for source in library_pdfs(60) {
        let target = dir.path().join("out.pdf");
        let Ok(true) = downscaled_pdf_copy(&source, &target) else {
            continue;
        };
        let size = std::fs::metadata(&target).unwrap().len();
        assert!(
            size < 20 * 1024 * 1024,
            "{} is {size} bytes",
            source.display()
        );
        let source_pages = Document::load(&source).unwrap().get_pages().len();
        let pages = read_pages(&target);
        assert_eq!(pages.len(), source_pages);
        assert!(
            pages
                .iter()
                .all(|page| page.height <= 3000 && page.filter == b"DCTDecode")
        );
        verified += 1;
        if verified == 3 {
            break;
        }
    }
    if library_pdfs(1).is_empty() {
        eprintln!("no library PDFs present; real-data check skipped");
    } else {
        assert!(verified >= 1, "no real library PDF could be rebuilt");
    }
}

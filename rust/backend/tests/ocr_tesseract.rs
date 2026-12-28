use lopdf::{Document, Stream, dictionary};
use taratsa_backend::ocr_extract::{Book, Config, Source, extract_book_ocr_sourced};

#[test]
#[ignore = "requires Poppler and Tesseract with English data"]
fn offline_pdf_is_searchable_and_cached_in_page_order() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config {
        library: tmp.path().into(),
        cache_dir: tmp.path().join("cache"),
        index_fulltext: false,
    };
    let book = Book {
        id: 1,
        path: String::new(),
        name: "offline".into(),
    };
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font =
        doc.add_object(dictionary! {"Type"=>"Font", "Subtype"=>"Type1", "BaseFont"=>"Helvetica"});
    let mut kids = Vec::<lopdf::Object>::new();
    for word in ["Library", "History"] {
        let content = doc.add_object(Stream::new(
            dictionary! {},
            format!("BT /F1 36 Tf 40 150 Td (Welcome to {word}) Tj ET").into_bytes(),
        ));
        kids.push(doc.add_object(dictionary!{"Type"=>"Page", "Parent"=>pages, "Contents"=>content, "Resources"=>dictionary!{"Font"=>dictionary!{"F1"=>font}}, "MediaBox"=>vec![0.into(),0.into(),480.into(),300.into()]}).into());
    }
    doc.objects.insert(
        pages,
        dictionary! {"Type"=>"Pages","Kids"=>kids,"Count"=>2}.into(),
    );
    let root = doc.add_object(dictionary! {"Type"=>"Catalog", "Pages"=>pages});
    doc.trailer.set("Root", root);
    doc.save(tmp.path().join("offline.pdf")).unwrap();
    // Dedicated test binary, before spawning workers.
    unsafe {
        std::env::set_var("TURBOOCR_URL", "http://127.0.0.1:9");
        std::env::set_var("TESSERACT_LANGS", "eng");
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (doc, _) = extract_book_ocr_sourced(&cfg, &book, "pdf", None, true).unwrap();
    assert_eq!(doc.page_count, 2);
    let text = &doc.markdown_html;
    assert!(text.find("Library").unwrap() < text.find("History").unwrap());
    let (cached, source) = extract_book_ocr_sourced(&cfg, &book, "pdf", None, false).unwrap();
    assert!(matches!(source, Source::Cached));
    assert_eq!(cached.markdown_html, *text);
}

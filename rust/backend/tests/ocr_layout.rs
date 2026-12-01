use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use taratsa_backend::ocr_layout::build_document_html;
#[test]
fn unicode_predicate_fixture_matches_python_differences() {
    let text = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/ocr_layout_unicode.json"
    ))
    .expect("Unicode predicate fixture");
    let differences: Vec<[u32; 2]> =
        serde_json::from_str(&text).expect("valid Unicode predicate fixture JSON");
    assert!(!differences.is_empty());
    // The fixture records the code points where Python's predicates differ from naive Rust character predicates.
    // The actual implementation uses regex Unicode properties and the explicit Python whitespace controls.
    assert!(differences.iter().any(|entry| entry[0] == 0x1c));
    assert!(differences.iter().any(|entry| entry[0] == 0x345));
}

#[test]
fn generated_cases_match_python_layout() {
    let text = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/ocr_layout_cases.json"
    ))
    .expect("OCR layout fixture");
    let cases: Vec<Value> = serde_json::from_str(&text).expect("valid OCR layout fixture JSON");
    assert!(cases.len() >= 300);
    for (case_index, case) in cases.iter().enumerate() {
        let pages = case
            .get("pages")
            .and_then(Value::as_object)
            .expect("case pages object")
            .iter()
            .map(|(index, page)| {
                (
                    index.parse::<i64>().expect("integer page index"),
                    page.clone(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let expected = case
            .get("expected")
            .and_then(Value::as_str)
            .expect("case expected string");
        assert_eq!(
            build_document_html(&pages),
            expected,
            "OCR layout case {case_index}"
        );
    }
}

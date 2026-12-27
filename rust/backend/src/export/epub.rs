//! Embed Calibre metadata into an EPUB (OPF 2 and OPF 3).
//!
//! Only the OPF metadata (and, when the book has a cover, the cover member) is rewritten; every other ZIP member is
//! copied raw. Unrelated OPF XML (`dc:contributor`, identifiers, refinements, manifest, spine, guide, custom metadata)
//! is preserved.

use super::{Book, escape};
use anyhow::{Context, Result, anyhow, bail};
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::escape::unescape;
use quick_xml::events::Event;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const OPF_NS: &str = "http://www.idpf.org/2007/opf";
const CALIBRE_NS: &str = "https://calibre-ebook.com";
const MAX_XML_DEPTH: usize = 256;
const MAX_XML_NODES: usize = 500_000;
const MAX_ZIP_ENTRIES: usize = 100_000;
const MAX_ZIP_MEMBER_BYTES: u64 = 1 << 30;
const MAX_ZIP_TOTAL_BYTES: u64 = 2 << 30;

// ── small XML DOM that keeps untouched text, entity refs and formatting raw ─────────────────────────────────────────

#[derive(Debug, Clone)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
    empty: bool,
}

#[derive(Debug, Clone)]
enum Node {
    Element(Element),
    /// Raw escaped XML text (entities and all), exactly as it appeared in the source.
    Text(String),
    Comment(String),
    CData(String),
    Decl(String),
    PI(String),
    DocType(String),
}

fn local(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

impl Element {
    fn new(name: &str, attrs: &[(&str, &str)]) -> Self {
        Self {
            name: name.to_owned(),
            attrs: attrs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            children: Vec::new(),
            empty: true,
        }
    }

    fn local(&self) -> &str {
        local(&self.name)
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .or_else(|| {
                // Legacy EPUB 2 files qualify role, scheme and file-as attributes with the OPF namespace.
                matches!(name, "role" | "scheme" | "file-as")
                    .then(|| self.attrs.iter().find(|(key, _)| local(key) == name))
                    .flatten()
            })
            .map(|(_, value)| value.as_str())
    }

    fn set_attr(&mut self, name: &str, value: &str) {
        if let Some((_, current)) = self.attrs.iter_mut().find(|(key, _)| key == name) {
            *current = value.to_owned();
        } else {
            self.attrs.push((name.to_owned(), value.to_owned()));
        }
    }

    fn set_attr_exact(&mut self, name: &str, value: &str) {
        if let Some((_, v)) = self.attrs.iter_mut().find(|(k, _)| k == name) {
            *v = value.to_owned();
        } else {
            self.attrs.push((name.to_owned(), value.to_owned()));
        }
    }

    fn remove_attr(&mut self, name: &str) {
        self.attrs.retain(|(key, _)| key != name);
    }

    fn child(&self, local_name: &str) -> Option<&Element> {
        self.children.iter().find_map(|node| match node {
            Node::Element(el) if el.local() == local_name => Some(el),
            _ => None,
        })
    }

    fn child_mut(&mut self, local_name: &str) -> Option<&mut Element> {
        self.children.iter_mut().find_map(|node| match node {
            Node::Element(el) if el.local() == local_name => Some(el),
            _ => None,
        })
    }

    /// All descendant text, entities decoded.
    fn text(&self) -> String {
        let mut out = String::new();
        collect_text(self, &mut out);
        out
    }
}

fn collect_text(el: &Element, out: &mut String) {
    for child in &el.children {
        match child {
            Node::Text(raw) => out.push_str(&decode(raw)),
            Node::CData(raw) => out.push_str(raw),
            Node::Element(child) => collect_text(child, out),
            _ => {}
        }
    }
}

fn decode(raw: &str) -> String {
    unescape(raw)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| raw.to_owned())
}

fn attach(parent: Option<&mut Element>, roots: &mut Vec<Node>, node: Node) {
    match parent {
        Some(parent) => parent.children.push(node),
        None => roots.push(node),
    }
}

fn append_text(parent: Option<&mut Element>, roots: &mut Vec<Node>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let target = match parent {
        Some(parent) => &mut parent.children,
        None => roots,
    };
    if let Some(Node::Text(text)) = target.last_mut() {
        text.push_str(raw);
    } else {
        target.push(Node::Text(raw.to_owned()));
    }
}

fn start_element(start: &quick_xml::events::BytesStart<'_>) -> Result<Element> {
    let name = start.name().as_ref().to_owned();
    let mut attrs = Vec::new();
    for attr in start.attributes().with_checks(true) {
        let attr = attr.context("malformed OPF attribute")?;
        let key = attr.key.as_ref().to_owned();
        let value = attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned();
        attrs.push((key, value));
    }
    Ok(Element {
        name,
        attrs,
        children: Vec::new(),
        empty: false,
    })
}

fn parse_dom(bytes: &[u8]) -> Result<Vec<Node>> {
    let text = std::str::from_utf8(bytes).context("OPF is not UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // roxmltree checks namespaces, duplicate attributes, end tags and single-root well-formedness.
    roxmltree::Document::parse(text).context("malformed OPF XML")?;
    let mut reader = Reader::from_str(text);
    let mut stack: Vec<Element> = Vec::new();
    let mut roots: Vec<Node> = Vec::new();
    let mut count = 0usize;
    loop {
        let event = reader.read_event().context("malformed OPF XML")?;
        match event {
            Event::Start(start) => {
                count += 1;
                if count > MAX_XML_NODES || stack.len() >= MAX_XML_DEPTH {
                    bail!("OPF XML is too large or too deeply nested");
                }
                stack.push(start_element(&start)?);
            }
            Event::Empty(start) => {
                count += 1;
                if count > MAX_XML_NODES {
                    bail!("OPF XML is too large");
                }
                let mut el = start_element(&start)?;
                el.empty = true;
                attach(stack.last_mut(), &mut roots, Node::Element(el));
            }
            Event::End(_) => {
                let el = stack
                    .pop()
                    .ok_or_else(|| anyhow!("unexpected closing tag in OPF"))?;
                attach(stack.last_mut(), &mut roots, Node::Element(el));
            }
            Event::Text(raw) => append_text(stack.last_mut(), &mut roots, &raw),
            Event::GeneralRef(raw) => {
                let value: &str = &raw;
                append_text(stack.last_mut(), &mut roots, &format!("&{value};"));
            }
            Event::CData(raw) => {
                attach(
                    stack.last_mut(),
                    &mut roots,
                    Node::CData(raw.as_ref().to_owned()),
                );
            }
            Event::Comment(raw) => {
                attach(
                    stack.last_mut(),
                    &mut roots,
                    Node::Comment(raw.as_ref().to_owned()),
                );
            }
            Event::Decl(raw) => {
                attach(
                    stack.last_mut(),
                    &mut roots,
                    Node::Decl(raw.as_ref().to_owned()),
                );
            }
            Event::PI(raw) => {
                attach(
                    stack.last_mut(),
                    &mut roots,
                    Node::PI(raw.as_ref().to_owned()),
                );
            }
            Event::DocType(raw) => {
                attach(
                    stack.last_mut(),
                    &mut roots,
                    Node::DocType(raw.as_ref().to_owned()),
                );
            }
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        bail!("unclosed element in OPF");
    }
    let roots_count = roots
        .iter()
        .filter(|node| matches!(node, Node::Element(_)))
        .count();
    if roots_count != 1 {
        bail!("OPF must have exactly one root element");
    }
    if roots
        .iter()
        .any(|node| matches!(node, Node::Text(raw) if !raw.trim().is_empty()))
    {
        bail!("OPF has text outside the root element");
    }
    Ok(roots)
}

fn write_node(node: &Node, out: &mut String) {
    match node {
        Node::Element(el) => {
            out.push('<');
            out.push_str(&el.name);
            for (key, value) in &el.attrs {
                out.push(' ');
                out.push_str(key);
                out.push_str("=\"");
                out.push_str(&escape(value));
                out.push('"');
            }
            if el.children.is_empty() {
                if el.empty {
                    out.push_str("/>");
                } else {
                    out.push_str("></");
                    out.push_str(&el.name);
                    out.push('>');
                }
            } else {
                out.push('>');
                for child in &el.children {
                    write_node(child, out);
                }
                out.push_str("</");
                out.push_str(&el.name);
                out.push('>');
            }
        }
        Node::Text(raw) => out.push_str(raw),
        Node::Comment(raw) => {
            out.push_str("<!--");
            out.push_str(raw);
            out.push_str("-->");
        }
        Node::CData(raw) => {
            out.push_str("<![CDATA[");
            out.push_str(raw);
            out.push_str("]]>");
        }
        Node::Decl(raw) => {
            out.push_str("<?");
            out.push_str(raw);
            out.push_str("?>");
        }
        Node::PI(raw) => {
            out.push_str("<?");
            out.push_str(raw);
            out.push_str("?>");
        }
        Node::DocType(raw) => {
            out.push_str("<!DOCTYPE ");
            out.push_str(raw);
            out.push('>');
        }
    }
}

fn serialize_dom(roots: &[Node]) -> Vec<u8> {
    let mut out = String::new();
    for node in roots {
        write_node(node, &mut out);
    }
    out.into_bytes()
}

// ── OPF helpers ───────────────────────────────────────────────────────────────────────────────────────────────────────

fn root_element_mut(roots: &mut [Node]) -> Result<&mut Element> {
    roots
        .iter_mut()
        .find_map(|node| match node {
            Node::Element(el) => Some(el),
            _ => None,
        })
        .ok_or_else(|| anyhow!("OPF has no root element"))
}

fn namespace_prefix(scopes: &[&Element], uri: &str) -> Option<String> {
    for scope in scopes {
        for (key, value) in &scope.attrs {
            if value == uri {
                if key == "xmlns" {
                    return Some(String::new());
                }
                if let Some(prefix) = key.strip_prefix("xmlns:") {
                    return Some(prefix.to_owned());
                }
            }
        }
    }
    None
}

fn qname(prefix: &str, local_name: &str) -> String {
    if prefix.is_empty() {
        local_name.to_owned()
    } else {
        format!("{prefix}:{local_name}")
    }
}

fn dc_prefix(root: &Element, metadata: &mut Element) -> String {
    if let Some(prefix) = namespace_prefix(&[&*metadata, root], DC_NS) {
        return prefix;
    }
    metadata.set_attr_exact("xmlns:dc", DC_NS);
    "dc".to_owned()
}

fn opf_prefix(root: &Element) -> String {
    if let Some((prefix, _)) = root.name.split_once(':') {
        return prefix.to_owned();
    }
    String::new()
}

fn opf_attr_name(root: &Element, metadata: &Element, local_name: &str) -> String {
    if let Some(prefix) =
        namespace_prefix(&[metadata, root], OPF_NS).filter(|prefix| !prefix.is_empty())
    {
        return qname(&prefix, local_name);
    }
    if let Some(prefix) = root.name.split_once(':').map(|(prefix, _)| prefix) {
        return qname(prefix, local_name);
    }
    qname("opf", local_name)
}

fn metadata_mut(package: &mut Element) -> &mut Element {
    if let Some(index) = package
        .children
        .iter()
        .position(|node| matches!(node, Node::Element(el) if el.local() == "metadata"))
    {
        return match &mut package.children[index] {
            Node::Element(el) => el,
            _ => unreachable!(),
        };
    }
    let mut metadata = Element::new("metadata", &[]);
    metadata.empty = false;
    let at = package
        .children
        .iter()
        .position(|node| matches!(node, Node::Element(el) if matches!(el.local(), "manifest" | "spine" | "guide")))
        .unwrap_or(0);
    package.children.insert(at, Node::Element(metadata));
    match &mut package.children[at] {
        Node::Element(el) => el,
        _ => unreachable!(),
    }
}

fn make_text_element(name: &str, attrs: &[(&str, &str)], value: &str) -> Element {
    let mut el = Element::new(name, attrs);
    el.empty = false;
    if !value.is_empty() {
        el.children.push(Node::Text(escape(value)));
    }
    el
}

fn all_ids(package: &Element) -> HashSet<String> {
    fn walk(el: &Element, ids: &mut HashSet<String>) {
        if let Some(id) = el.attr("id") {
            ids.insert(id.to_owned());
        }
        for child in &el.children {
            if let Node::Element(child) = child {
                walk(child, ids);
            }
        }
    }
    let mut ids = HashSet::new();
    walk(package, &mut ids);
    ids
}

fn ensure_unique(template: &str, existing: &HashSet<String>) -> String {
    if !existing.contains(template) {
        return template.to_owned();
    }
    let (base, ext) = match template.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() && !ext.is_empty() => (base, format!(".{ext}")),
        _ => (template, String::new()),
    };
    let mut n = 0usize;
    loop {
        n += 1;
        let candidate = format!("{base}-{n}{ext}");
        if !existing.contains(&candidate) {
            return candidate;
        }
    }
}

fn meta_has_name(el: &Element, name: &str) -> bool {
    el.local() == "meta" && el.attr("name") == Some(name)
}

fn remove_children_where(
    metadata: &mut Element,
    predicate: impl Fn(&Element) -> bool,
) -> Vec<usize> {
    let mut removed = Vec::new();
    let mut index = 0usize;
    metadata.children.retain(|node| {
        let keep = !matches!(node, Node::Element(el) if predicate(el));
        if !keep {
            removed.push(index);
        }
        index += 1;
        keep
    });
    removed
}

fn remove_refines_for(metadata: &mut Element, ids: &HashSet<String>) {
    if ids.is_empty() {
        return;
    }
    metadata.children.retain(|node| match node {
        Node::Element(el) if el.local() == "meta" => {
            let target = el.attr("refines").and_then(|value| value.strip_prefix('#'));
            !target.is_some_and(|id| ids.contains(id))
        }
        _ => true,
    });
}

/// Indices of direct child elements of the metadata element matching the predicate.
fn element_indices(metadata: &Element, predicate: impl Fn(&Element) -> bool) -> Vec<usize> {
    metadata
        .children
        .iter()
        .enumerate()
        .filter_map(|(i, node)| match node {
            Node::Element(el) if predicate(el) => Some(i),
            _ => None,
        })
        .collect()
}

fn set_element_text(el: &mut Element, value: &str) {
    el.children.clear();
    el.empty = false;
    if !value.is_empty() {
        el.children.push(Node::Text(escape(value)));
    }
}

fn normalize_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn python_float_str(value: f64) -> String {
    if value.is_finite() && value.fract().abs() < f64::EPSILON {
        format!("{:.1}", value)
    } else {
        format!("{value}")
    }
}

fn fmt_index(value: f64) -> String {
    if !value.is_finite() {
        return "1".to_owned();
    }
    if value.fract().abs() < f64::EPSILON {
        return format!("{}", value as i64);
    }
    let mut text = format!("{value:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

fn author_sorts(author_sort: &str) -> Vec<String> {
    author_sort
        .split('&')
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect()
}

fn w3cdtf(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(value) {
        return parsed
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
    }
    if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f") {
        return parsed.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    }
    value.to_owned()
}

// ── OPF2 (EPUB 2) ─────────────────────────────────────────────────────────────────────────────────────────────────────

fn update_opf2(package: &mut Element, book: &Book) {
    let root_snapshot = package.clone();
    let opf_prefix = opf_prefix(&root_snapshot);
    let metadata = metadata_mut(package);
    let dc = dc_prefix(&root_snapshot, metadata);
    let dc_tag = |name: &str| qname(&dc, name);
    let opf_tag = |name: &str| qname(&opf_prefix, name);
    if namespace_prefix(&[&*metadata, &root_snapshot], OPF_NS)
        .is_none_or(|prefix| prefix.is_empty())
        && !metadata
            .attrs
            .iter()
            .any(|(key, value)| key == "xmlns:opf" && value == OPF_NS)
    {
        metadata.set_attr_exact("xmlns:opf", OPF_NS);
    }
    let scheme_attr = opf_attr_name(&root_snapshot, metadata, "scheme");
    let role_attr = opf_attr_name(&root_snapshot, metadata, "role");
    let file_as_attr = opf_attr_name(&root_snapshot, metadata, "file-as");

    // Title: Calibre's OPF2 writer replaces every dc:title with one element.
    let title = normalize_ws(&book.title);
    let removed = remove_children_where(metadata, |el| el.local() == "title");
    let title_index = removed
        .first()
        .copied()
        .unwrap_or(0)
        .min(metadata.children.len());
    if !title.is_empty() || removed.is_empty() {
        let el = make_text_element(&dc_tag("title"), &[], &title);
        metadata.children.insert(title_index, Node::Element(el));
    }

    // Creators: remove the old authors (or editors when there are no author creators), keep other roles.
    let role_of =
        |el: &Element| -> Option<String> { el.attr("role").map(|role| role.to_ascii_lowercase()) };
    let mut author_indices: Vec<usize> = element_indices(metadata, |el| {
        el.local() == "creator"
            && el
                .attr("role")
                .is_none_or(|role| role.eq_ignore_ascii_case("aut"))
    });
    if author_indices.is_empty() {
        author_indices = element_indices(metadata, |el| {
            el.local() == "creator" && role_of(el).as_deref() == Some("edt")
        });
    }
    let insert_at = author_indices
        .first()
        .copied()
        .unwrap_or(metadata.children.len());
    let mut removed_ids = HashSet::new();
    for (i, node) in metadata.children.iter().enumerate() {
        if author_indices.contains(&i)
            && let Node::Element(el) = node
            && let Some(id) = el.attr("id")
        {
            removed_ids.insert(id.to_owned());
        }
    }
    metadata.children = metadata
        .children
        .drain(..)
        .enumerate()
        .filter_map(|(i, node)| (!author_indices.contains(&i)).then_some(node))
        .collect();
    remove_refines_for(metadata, &removed_ids);
    let mut inserted = 0usize;
    for (i, author) in book.authors.iter().enumerate() {
        if author.trim().is_empty() {
            continue;
        }
        let mut el = make_text_element(&dc_tag("creator"), &[], author);
        el.set_attr_exact(&role_attr, "aut");
        if i == 0 && !book.author_sort.is_empty() {
            el.set_attr_exact(&file_as_attr, &book.author_sort);
        }
        metadata
            .children
            .insert(insert_at + inserted, Node::Element(el));
        inserted += 1;
    }

    // Languages.
    remove_children_where(metadata, |el| el.local() == "language");
    let languages: Vec<String> = book
        .languages
        .iter()
        .map(|lang| lang.trim().to_owned())
        .filter(|lang| !lang.is_empty())
        .collect();
    let languages = if languages.is_empty() {
        vec!["und".to_owned()]
    } else {
        let mut seen = HashSet::new();
        languages
            .into_iter()
            .filter(|lang| seen.insert(lang.clone()))
            .collect()
    };
    for lang in languages {
        let el = make_text_element(&dc_tag("language"), &[], &lang);
        metadata.children.push(Node::Element(el));
    }

    // Date.
    remove_children_where(metadata, |el| el.local() == "date");
    if !book.pubdate.is_empty() {
        let el = make_text_element(&dc_tag("date"), &[], &book.pubdate);
        metadata.children.push(Node::Element(el));
    }

    // Publisher.
    remove_children_where(metadata, |el| el.local() == "publisher");
    if !book.publisher.trim().is_empty() {
        let el = make_text_element(&dc_tag("publisher"), &[], book.publisher.trim());
        metadata.children.push(Node::Element(el));
    }

    // Description (comments). Contributors are unrelated XML and are preserved.
    remove_children_where(metadata, |el| el.local() == "description");
    if !book.comments.trim().is_empty() {
        let el = make_text_element(&dc_tag("description"), &[], &book.comments);
        metadata.children.push(Node::Element(el));
    }

    // Subjects (tags).
    remove_children_where(metadata, |el| el.local() == "subject");
    for tag in &book.tags {
        if tag.trim().is_empty() {
            continue;
        }
        let el = make_text_element(&dc_tag("subject"), &[], tag);
        metadata.children.push(Node::Element(el));
    }

    // Identifiers (Calibre OPF2: calibre scheme holds the UUID; uuid scheme holds the UUID).
    update_identifiers_opf2(metadata, &root_snapshot, book, &dc_tag, &scheme_attr);

    // Calibre series/rating/title_sort metadata.
    remove_children_where(metadata, |el| {
        meta_has_name(el, "calibre:series") || meta_has_name(el, "calibre:series_index")
    });
    if !book.series.trim().is_empty() {
        let series = make_text_element(
            &opf_tag("meta"),
            &[("name", "calibre:series"), ("content", book.series.trim())],
            "",
        );
        let index = make_text_element(
            &opf_tag("meta"),
            &[
                ("name", "calibre:series_index"),
                ("content", &python_float_str(book.series_index)),
            ],
            "",
        );
        metadata.children.push(Node::Element(series));
        metadata.children.push(Node::Element(index));
    }
    remove_children_where(metadata, |el| meta_has_name(el, "calibre:rating"));
    if book.rating > 0 {
        let mut el = Element::new(
            &opf_tag("meta"),
            &[
                ("name", "calibre:rating"),
                ("content", &python_float_str(book.rating as f64)),
            ],
        );
        el.empty = true;
        metadata.children.push(Node::Element(el));
    }
    remove_children_where(metadata, |el| meta_has_name(el, "calibre:title_sort"));
    if !book.title_sort.trim().is_empty() {
        let mut el = Element::new(
            &opf_tag("meta"),
            &[
                ("name", "calibre:title_sort"),
                ("content", book.title_sort.trim()),
            ],
        );
        el.empty = true;
        metadata.children.push(Node::Element(el));
    }
    remove_children_where(metadata, |el| meta_has_name(el, "calibre:timestamp"));
    if !book.timestamp.is_empty() {
        let mut el = Element::new(
            &opf_tag("meta"),
            &[("name", "calibre:timestamp"), ("content", &book.timestamp)],
        );
        el.empty = true;
        metadata.children.push(Node::Element(el));
    }
}

fn identifier_scheme(el: &Element) -> Option<String> {
    el.attr("scheme")
        .map(|scheme| scheme.trim().to_ascii_lowercase())
        .filter(|scheme| !scheme.is_empty())
}

fn update_identifiers_opf2(
    metadata: &mut Element,
    package: &Element,
    book: &Book,
    dc_tag: &dyn Fn(&str) -> String,
    scheme_attr: &str,
) {
    let uid = package.attr("unique-identifier").map(str::to_owned);
    let mut pending: Vec<(String, String)> = book
        .identifiers
        .iter()
        .map(|(scheme, value)| (scheme.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .filter(|(scheme, value)| !scheme.is_empty() && !value.is_empty())
        .collect();
    let mut keep = Vec::with_capacity(metadata.children.len());
    for node in metadata.children.drain(..) {
        let mut el = match node {
            Node::Element(el) => el,
            other => {
                keep.push(other);
                continue;
            }
        };
        if el.local() != "identifier" {
            keep.push(Node::Element(el));
            continue;
        }
        let is_package = uid.as_deref().is_some_and(|uid| el.attr("id") == Some(uid));
        let scheme = identifier_scheme(&el);
        if is_package {
            if let Some(scheme) = &scheme
                && let Some(pos) = pending.iter().position(|(s, _)| s == scheme)
            {
                let (_, value) = pending.remove(pos);
                set_element_text(&mut el, &value);
            }
            keep.push(Node::Element(el));
            continue;
        }
        if let Some(scheme) = scheme
            && scheme != "calibre"
            && scheme != "uuid"
        {
            continue;
        }
        keep.push(Node::Element(el));
    }
    metadata.children = keep;
    for (scheme, value) in pending {
        let mut el = make_text_element(
            &dc_tag("identifier"),
            &[(scheme_attr, &scheme.to_ascii_uppercase())],
            &value,
        );
        el.empty = false;
        metadata.children.push(Node::Element(el));
    }

    // Calibre OPF2 quirk: the `calibre` scheme identifier carries the book UUID, not the book id.
    if !book.uuid.is_empty() {
        let mut reused_id: Option<String> = None;
        let mut keep = Vec::with_capacity(metadata.children.len());
        for node in metadata.children.drain(..) {
            let drop = match &node {
                Node::Element(el) if el.local() == "identifier" => {
                    let scheme = identifier_scheme(el);
                    let matches = scheme
                        .as_deref()
                        .is_some_and(|scheme| matches!(scheme, "calibre" | "libprs500"));
                    if matches && uid.as_deref().is_some_and(|uid| el.attr("id") == Some(uid)) {
                        reused_id = uid.clone();
                    }
                    matches
                }
                _ => false,
            };
            if !drop {
                keep.push(node);
            }
        }
        metadata.children = keep;
        let mut calibre = make_text_element(
            &dc_tag("identifier"),
            &[(scheme_attr, "calibre")],
            &book.uuid,
        );
        calibre.empty = false;
        if let Some(id) = reused_id {
            calibre.set_attr("id", &id);
        }
        metadata.children.push(Node::Element(calibre));

        let uuid_tag = dc_tag("identifier");
        let uuid_index = element_indices(metadata, |el| {
            el.local() == "identifier" && identifier_scheme(el).as_deref() == Some("uuid")
        });
        if let Some(index) = uuid_index.first().copied() {
            if let Node::Element(el) = &mut metadata.children[index] {
                set_element_text(el, &book.uuid);
            }
        } else {
            let mut el = make_text_element(&uuid_tag, &[(scheme_attr, "uuid")], &book.uuid);
            el.empty = false;
            metadata.children.push(Node::Element(el));
        }
    }
}

// ── OPF3 (EPUB 3) ───────────────────────────────────────────────────────────────────────────────────────────────────

fn expand_property(root: &Element, raw: &str) -> String {
    let raw = raw.trim();
    let Some((prefix, rest)) = raw.split_once(':') else {
        return raw.to_ascii_lowercase();
    };
    let uri = match prefix {
        "dcterms" => "http://purl.org/dc/terms/".to_owned(),
        "marc" => "http://id.loc.gov/vocabulary/".to_owned(),
        "schema" => "http://schema.org/".to_owned(),
        "calibre" => CALIBRE_NS.to_owned(),
        "media" => "http://www.idpf.org/epub/vocab/overlays/#".to_owned(),
        "onix" => "http://www.editeur.org/ONIX/book/codelists/current.html#".to_owned(),
        "rendition" => "http://www.idpf.org/vocab/rendition/#".to_owned(),
        other => declared_prefix(root, other).unwrap_or_else(|| other.to_owned()),
    };
    format!("{uri}:{rest}").to_ascii_lowercase()
}

fn declared_prefixes(root: &Element) -> Vec<(String, String)> {
    let Some(attr) = root.attr("prefix") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut pending: Option<String> = None;
    for token in attr.split_whitespace() {
        if let Some(key) = token.strip_suffix(':') {
            pending = Some(key.to_owned());
        } else if let Some(key) = pending.take() {
            out.push((key, token.to_owned()));
        }
    }
    out
}

fn declared_prefix(root: &Element, prefix: &str) -> Option<String> {
    declared_prefixes(root)
        .into_iter()
        .find(|(key, _)| key == prefix)
        .map(|(_, uri)| uri)
}

fn ensure_calibre_prefix(root: &mut Element) {
    let mut prefixes = declared_prefixes(root);
    if let Some((_, uri)) = prefixes.iter_mut().find(|(key, _)| key == "calibre") {
        if uri == CALIBRE_NS {
            return;
        }
        *uri = CALIBRE_NS.to_owned();
    } else {
        prefixes.push(("calibre".to_owned(), CALIBRE_NS.to_owned()));
    }
    let value = prefixes
        .iter()
        .map(|(key, uri)| format!("{key}: {uri}"))
        .collect::<Vec<_>>()
        .join(" ");
    root.set_attr("prefix", &value);
}

type Refines = HashMap<(String, String), String>;

fn refine_map(metadata: &Element, root: &Element) -> Refines {
    let mut out = Refines::new();
    for node in &metadata.children {
        if let Node::Element(el) = node
            && el.local() == "meta"
            && let Some(target) = el.attr("refines").and_then(|value| value.strip_prefix('#'))
            && let Some(property) = el.attr("property")
        {
            out.entry((target.to_owned(), expand_property(root, property)))
                .or_insert_with(|| el.text().trim().to_owned());
        }
    }
    out
}

fn refined<'a>(refines: &'a Refines, id: &str, property: &str) -> Option<&'a str> {
    refines
        .get(&(id.to_owned(), property.to_owned()))
        .map(String::as_str)
}

fn remove_refine_properties(
    metadata: &mut Element,
    root: &Element,
    ids: &HashSet<String>,
    properties: &[&str],
) {
    if ids.is_empty() {
        return;
    }
    metadata.children.retain(|node| match node {
        Node::Element(el) if el.local() == "meta" => {
            let targets_removed_id = el
                .attr("refines")
                .and_then(|value| value.strip_prefix('#'))
                .is_some_and(|id| ids.contains(id));
            if !targets_removed_id {
                return true;
            }
            let property = expand_property(root, el.attr("property").unwrap_or(""));
            !properties.iter().any(|wanted| property == *wanted)
        }
        _ => true,
    });
}

fn append_refine(
    metadata: &mut Element,
    opf_prefix: &str,
    id: &str,
    property: &str,
    value: &str,
    scheme: Option<&str>,
) {
    let refines = format!("#{id}");
    let mut attrs: Vec<(&str, &str)> = vec![("refines", &refines), ("property", property)];
    if let Some(scheme) = scheme {
        attrs.push(("scheme", scheme));
    }
    let el = make_text_element(&qname(opf_prefix, "meta"), &attrs, value.trim());
    metadata.children.push(Node::Element(el));
}

fn creator_role(refines: &Refines, el: &Element) -> Option<String> {
    if let Some(id) = el.attr("id")
        && let Some(role) = refined(refines, id, "role")
        && !role.is_empty()
    {
        return Some(role.to_ascii_lowercase());
    }
    el.attr("role")
        .map(|role| role.trim().to_ascii_lowercase())
        .filter(|role| !role.is_empty())
}

fn update_opf3(package: &mut Element, book: &Book) {
    if book.rating > 0 || !book.timestamp.is_empty() {
        ensure_calibre_prefix(package);
    }
    let root_snapshot = package.clone();
    let opf = opf_prefix(&root_snapshot);
    let uid = root_snapshot.attr("unique-identifier").map(str::to_owned);
    let mut used_ids = all_ids(&root_snapshot);
    let metadata = metadata_mut(package);
    let original_refines = refine_map(metadata, &root_snapshot);
    let dc = dc_prefix(&root_snapshot, metadata);
    let dc_tag = |name: &str| qname(&dc, name);
    let meta_tag = qname(&opf, "meta");

    // ── Title ──
    let title_indices: Vec<usize> = element_indices(metadata, |el| {
        el.local() == "title" && !el.text().trim().is_empty()
    });
    let mut main_index: Option<usize> = None;
    for &index in &title_indices {
        if let Node::Element(el) = &metadata.children[index]
            && let Some(id) = el.attr("id")
            && refined(&original_refines, id, "title-type")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("main"))
        {
            main_index = Some(index);
            break;
        }
    }
    if main_index.is_none() {
        let mut best: Option<(usize, u8)> = None;
        for &index in &title_indices {
            let rank = match &metadata.children[index] {
                Node::Element(el) => {
                    let kind = el
                        .attr("id")
                        .and_then(|id| refined(&original_refines, id, "title-type"))
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if kind.is_empty() {
                        0
                    } else if kind == "expanded" {
                        1
                    } else if kind.contains("subtitle") || kind.contains("sub-title") {
                        3
                    } else {
                        2
                    }
                }
                _ => 0,
            };
            if best.is_none_or(|(_, best_rank)| rank < best_rank) {
                best = Some((index, rank));
            }
        }
        main_index = best.map(|(index, _)| index);
    }
    let main_id: Option<String> = main_index.map(|index| match &mut metadata.children[index] {
        Node::Element(el) => {
            let existing = el.attr("id").filter(|id| !id.is_empty()).map(str::to_owned);
            if let Some(id) = existing {
                id
            } else {
                let id = ensure_unique("id", &used_ids);
                used_ids.insert(id.clone());
                el.set_attr("id", &id);
                id
            }
        }
        _ => unreachable!(),
    });
    let mut removed_ids = HashSet::new();
    let mut remove_indices = HashSet::new();
    for &index in &title_indices {
        if main_index == Some(index) {
            continue;
        }
        if let Node::Element(el) = &metadata.children[index]
            && let Some(id) = el.attr("id")
        {
            let kind = refined(&original_refines, id, "title-type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if kind.contains("subtitle") || kind.contains("sub-title") {
                remove_indices.insert(index);
                removed_ids.insert(id.to_owned());
            }
        }
    }
    if !remove_indices.is_empty() {
        metadata.children = metadata
            .children
            .drain(..)
            .enumerate()
            .filter_map(|(i, node)| (!remove_indices.contains(&i)).then_some(node))
            .collect();
        remove_refines_for(metadata, &removed_ids);
    }
    let title_id = if let Some(id) = main_id {
        let index = metadata.children.iter().position(|node| {
            matches!(node, Node::Element(el) if el.local() == "title" && el.attr("id") == Some(id.as_str()))
        });
        if let Some(index) = index
            && let Node::Element(el) = &mut metadata.children[index]
        {
            set_element_text(el, &book.title);
        }
        id
    } else {
        let id = ensure_unique("id", &used_ids);
        used_ids.insert(id.clone());
        let mut el = make_text_element(&dc_tag("title"), &[("id", &id)], &book.title);
        el.empty = false;
        metadata.children.insert(0, Node::Element(el));
        id
    };
    let title_refs: HashSet<String> = std::iter::once(title_id.clone()).collect();
    remove_refine_properties(
        metadata,
        &root_snapshot,
        &title_refs,
        &["title-type", "file-as"],
    );
    let title_index = metadata
        .children
        .iter()
        .position(|node| {
            matches!(node, Node::Element(el) if el.local() == "title" && el.attr("id") == Some(title_id.as_str()))
        })
        .unwrap_or(0);
    let refines = format!("#{title_id}");
    let title_type = make_text_element(
        &meta_tag,
        &[("refines", &refines), ("property", "title-type")],
        "main",
    );
    metadata.children.insert(
        (title_index + 1).min(metadata.children.len()),
        Node::Element(title_type),
    );
    if !book.title_sort.trim().is_empty() {
        let file_as = make_text_element(
            &meta_tag,
            &[("refines", &refines), ("property", "file-as")],
            book.title_sort.trim(),
        );
        metadata.children.insert(
            (title_index + 2).min(metadata.children.len()),
            Node::Element(file_as),
        );
    }
    remove_children_where(metadata, |el| meta_has_name(el, "calibre:title_sort"));

    // ── Authors: keep existing author elements (and their unrelated refinements) where possible ──
    let creator_indices: Vec<usize> = element_indices(metadata, |el| el.local() == "creator");
    let mut selected: Vec<usize> = creator_indices
        .iter()
        .copied()
        .filter(|&index| match &metadata.children[index] {
            Node::Element(el) => {
                creator_role(&original_refines, el).is_none_or(|role| role == "aut")
            }
            _ => false,
        })
        .collect();
    if selected.is_empty() {
        selected = creator_indices
            .iter()
            .copied()
            .filter(|&index| match &metadata.children[index] {
                Node::Element(el) => creator_role(&original_refines, el).as_deref() == Some("edt"),
                _ => false,
            })
            .collect();
    }
    let authors: Vec<&str> = book
        .authors
        .iter()
        .map(|author| author.trim())
        .filter(|author| !author.is_empty())
        .collect();
    let sorts = author_sorts(&book.author_sort);
    let kept: Vec<usize> = selected.iter().copied().take(authors.len()).collect();
    let remove_set: HashSet<usize> = selected
        .iter()
        .copied()
        .filter(|index| !kept.contains(index))
        .collect();
    // Update retained creators at their original indices before dropping extra creators: removing elements shifts every
    // later sibling index.
    let mut author_ids: Vec<String> = Vec::with_capacity(authors.len());
    for (pos, author) in authors.iter().enumerate() {
        let id = if let Some(&index) = kept.get(pos) {
            let Node::Element(el) = &mut metadata.children[index] else {
                unreachable!("creator indices only select elements")
            };
            set_element_text(el, author);
            let existing = el.attr("id").filter(|id| !id.is_empty()).map(str::to_owned);
            if let Some(id) = existing {
                id
            } else {
                let id = ensure_unique("id", &used_ids);
                used_ids.insert(id.clone());
                el.set_attr("id", &id);
                id
            }
        } else {
            let id = ensure_unique("id", &used_ids);
            used_ids.insert(id.clone());
            let el = make_text_element(&dc_tag("creator"), &[("id", &id)], author);
            metadata.children.push(Node::Element(el));
            id
        };
        author_ids.push(id);
    }
    let mut dropped_ids = HashSet::new();
    for &index in &remove_set {
        if let Some(Node::Element(el)) = metadata.children.get(index)
            && let Some(id) = el.attr("id")
        {
            dropped_ids.insert(id.to_owned());
        }
    }
    if !remove_set.is_empty() {
        metadata.children = metadata
            .children
            .drain(..)
            .enumerate()
            .filter_map(|(i, node)| (!remove_set.contains(&i)).then_some(node))
            .collect();
    }
    remove_refines_for(metadata, &dropped_ids);
    let all_author_ids: HashSet<String> = author_ids.iter().cloned().collect();
    remove_refine_properties(
        metadata,
        &root_snapshot,
        &all_author_ids,
        &["role", "file-as"],
    );
    for (pos, id) in author_ids.iter().enumerate() {
        append_refine(metadata, &opf, id, "role", "aut", Some("marc:relators"));
        if let Some(sort) = sorts.get(pos).filter(|sort| !sort.is_empty()) {
            append_refine(metadata, &opf, id, "file-as", sort, None);
        }
    }

    // ── Languages ──
    let lang_ids: HashSet<String> = element_indices(metadata, |el| el.local() == "language")
        .into_iter()
        .filter_map(|i| match &metadata.children[i] {
            Node::Element(el) => el.attr("id").map(str::to_owned),
            _ => None,
        })
        .collect();
    remove_children_where(metadata, |el| el.local() == "language");
    remove_refines_for(metadata, &lang_ids);
    let mut seen = HashSet::new();
    let mut languages: Vec<String> = book
        .languages
        .iter()
        .map(|lang| lang.trim().to_owned())
        .filter(|lang| !lang.is_empty() && seen.insert(lang.clone()))
        .collect();
    if languages.is_empty() {
        languages.push("und".to_owned());
    }
    for lang in languages {
        metadata.children.push(Node::Element(make_text_element(
            &dc_tag("language"),
            &[],
            &lang,
        )));
    }

    // ── Date, publisher, description, subjects ──
    let collect_ids =
        |metadata: &Element, predicate: &dyn Fn(&Element) -> bool| -> HashSet<String> {
            element_indices(metadata, predicate)
                .into_iter()
                .filter_map(|index| match &metadata.children[index] {
                    Node::Element(el) => el.attr("id").map(str::to_owned),
                    _ => None,
                })
                .collect()
        };
    let ids = collect_ids(metadata, &|el| el.local() == "date");
    remove_children_where(metadata, |el| el.local() == "date");
    remove_refines_for(metadata, &ids);
    if !book.pubdate.is_empty() {
        metadata.children.push(Node::Element(make_text_element(
            &dc_tag("date"),
            &[],
            &book.pubdate,
        )));
    }
    let ids = collect_ids(metadata, &|el| el.local() == "publisher");
    remove_children_where(metadata, |el| el.local() == "publisher");
    remove_refines_for(metadata, &ids);
    let publisher = normalize_ws(&book.publisher);
    if !publisher.is_empty() {
        metadata.children.push(Node::Element(make_text_element(
            &dc_tag("publisher"),
            &[],
            &publisher,
        )));
    }
    let ids = collect_ids(metadata, &|el| el.local() == "description");
    remove_children_where(metadata, |el| el.local() == "description");
    remove_refines_for(metadata, &ids);
    let comments = book.comments.trim();
    if !comments.is_empty() {
        metadata.children.push(Node::Element(make_text_element(
            &dc_tag("description"),
            &[],
            comments,
        )));
    }
    let ids = collect_ids(metadata, &|el| el.local() == "subject");
    remove_children_where(metadata, |el| el.local() == "subject");
    remove_refines_for(metadata, &ids);
    let mut seen_tags = HashSet::new();
    for tag in &book.tags {
        let tag = normalize_ws(tag);
        if !tag.is_empty() && seen_tags.insert(tag.clone()) {
            metadata.children.push(Node::Element(make_text_element(
                &dc_tag("subject"),
                &[],
                &tag,
            )));
        }
    }

    // ── Rating ──
    let rating_key = format!("{CALIBRE_NS}:rating");
    remove_children_where(metadata, |el| {
        meta_has_name(el, "calibre:rating")
            || (el.local() == "meta"
                && el.attr("property").is_some_and(|property| {
                    expand_property(&root_snapshot, property) == rating_key
                }))
    });
    if book.rating > 0 {
        let mut meta = make_text_element(
            &meta_tag,
            &[("property", "calibre:rating")],
            &book.rating.to_string(),
        );
        meta.empty = false;
        metadata.children.push(Node::Element(meta));
    }

    // ── Series ──
    let current_refines = refine_map(metadata, &root_snapshot);
    let is_series_collection = |el: &Element| {
        if el.local() != "meta" || el.attr("property") != Some("belongs-to-collection") {
            return false;
        }
        el.attr("id").is_none_or(|id| {
            refined(&current_refines, id, "collection-type")
                .is_none_or(|kind| kind.eq_ignore_ascii_case("series"))
        })
    };
    let series_ids: HashSet<String> = element_indices(metadata, |el| {
        meta_has_name(el, "calibre:series")
            || meta_has_name(el, "calibre:series_index")
            || is_series_collection(el)
    })
    .into_iter()
    .filter_map(|index| match &metadata.children[index] {
        Node::Element(el) => el.attr("id").map(str::to_owned),
        _ => None,
    })
    .collect();
    remove_children_where(metadata, |el| {
        meta_has_name(el, "calibre:series")
            || meta_has_name(el, "calibre:series_index")
            || is_series_collection(el)
    });
    remove_refines_for(metadata, &series_ids);
    if !book.series.trim().is_empty() {
        let id = ensure_unique("id", &used_ids);
        used_ids.insert(id.clone());
        let refines = format!("#{id}");
        let series = make_text_element(
            &meta_tag,
            &[("property", "belongs-to-collection"), ("id", &id)],
            &normalize_ws(&book.series),
        );
        metadata.children.push(Node::Element(series));
        let kind = make_text_element(
            &meta_tag,
            &[("refines", &refines), ("property", "collection-type")],
            "series",
        );
        metadata.children.push(Node::Element(kind));
        let position = make_text_element(
            &meta_tag,
            &[("refines", &refines), ("property", "group-position")],
            &fmt_index(book.series_index),
        );
        metadata.children.push(Node::Element(position));
    }

    // ── Identifiers ──
    update_identifiers_opf3(metadata, uid.as_deref(), book, &dc_tag);

    // ── Timestamp and dcterms:modified ──
    let timestamp_key = format!("{CALIBRE_NS}:timestamp");
    remove_children_where(metadata, |el| {
        meta_has_name(el, "calibre:timestamp")
            || (el.local() == "meta"
                && el.attr("property").is_some_and(|property| {
                    expand_property(&root_snapshot, property) == timestamp_key
                }))
    });
    if !book.timestamp.is_empty() {
        let el = make_text_element(
            &meta_tag,
            &[
                ("property", "calibre:timestamp"),
                ("scheme", "dcterms:W3CDTF"),
            ],
            &w3cdtf(&book.timestamp),
        );
        metadata.children.push(Node::Element(el));
    }
    if !book.modified.is_empty() {
        let modified_key = "http://purl.org/dc/terms/:modified";
        let modified = w3cdtf(&book.modified);
        let existing = metadata.children.iter().position(|node| match node {
            Node::Element(el) if el.local() == "meta" => el
                .attr("property")
                .is_some_and(|property| expand_property(&root_snapshot, property) == modified_key),
            _ => false,
        });
        if let Some(index) = existing {
            if let Node::Element(el) = &mut metadata.children[index] {
                set_element_text(el, &modified);
            }
        } else {
            let el = make_text_element(
                &meta_tag,
                &[
                    ("property", "dcterms:modified"),
                    ("scheme", "dcterms:W3CDTF"),
                ],
                &modified,
            );
            metadata.children.push(Node::Element(el));
        }
    }
}

fn parse_identifier_value(el: &Element, value: &str) -> Option<(String, String)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if let Some(scheme) = el.attr("scheme") {
        let scheme = scheme.trim().to_ascii_lowercase();
        if !scheme.is_empty() && !lower.starts_with("urn:") {
            if scheme == "http" || scheme == "https" {
                return None;
            }
            if scheme == "isbn" {
                let cleaned = value.rsplit(':').next().unwrap_or(value);
                return Some(("isbn".to_owned(), cleaned.to_owned()));
            }
            return Some((scheme, value.to_owned()));
        }
    }
    let body = value
        .strip_prefix("urn:")
        .or_else(|| value.strip_prefix("URN:"))
        .unwrap_or(value);
    let (prefix, rest) = body.split_once(':')?;
    let scheme = prefix.to_ascii_lowercase();
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    if scheme == "http" || scheme == "https" {
        return Some(("url".to_owned(), format!("{scheme}:{rest}")));
    }
    if scheme == "isbn" {
        return Some((
            "isbn".to_owned(),
            rest.rsplit(':').next().unwrap_or(rest).to_owned(),
        ));
    }
    Some((scheme, rest.to_owned()))
}

fn identifier_scheme_of(el: &Element) -> Option<String> {
    parse_identifier_value(el, &el.text()).map(|(scheme, _)| scheme)
}

fn insert_identifier(metadata: &mut Element, uid: Option<&str>, el: Element) {
    let package_index = uid.and_then(|uid| {
        metadata.children.iter().position(|node| {
            matches!(node, Node::Element(existing) if existing.local() == "identifier" && existing.attr("id") == Some(uid))
        })
    });
    match package_index {
        Some(index) => metadata.children.insert(index, Node::Element(el)),
        None => metadata.children.push(Node::Element(el)),
    }
}

fn update_identifiers_opf3(
    metadata: &mut Element,
    uid: Option<&str>,
    book: &Book,
    dc_tag: &dyn Fn(&str) -> String,
) {
    let mut pending: Vec<(String, String)> = book
        .identifiers
        .iter()
        .map(|(scheme, value)| (scheme.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .filter(|(scheme, value)| !scheme.is_empty() && !value.is_empty())
        .collect();
    let pending_schemes: HashSet<String> =
        pending.iter().map(|(scheme, _)| scheme.clone()).collect();

    // Drop old non-package identifiers for schemes we are about to replace (and empty ones).
    let mut dropped_ids = HashSet::new();
    let mut keep = Vec::with_capacity(metadata.children.len());
    for node in metadata.children.drain(..) {
        let el = match node {
            Node::Element(el) => el,
            other => {
                keep.push(other);
                continue;
            }
        };
        if el.local() != "identifier" {
            keep.push(Node::Element(el));
            continue;
        }
        let is_package = uid.is_some_and(|uid| el.attr("id") == Some(uid));
        if is_package {
            keep.push(Node::Element(el));
            continue;
        }
        let text = el.text();
        let scheme = identifier_scheme_of(&el);
        if text.trim().is_empty()
            || scheme
                .as_deref()
                .is_some_and(|scheme| pending_schemes.contains(scheme))
        {
            if let Some(id) = el.attr("id") {
                dropped_ids.insert(id.to_owned());
            }
            continue;
        }
        keep.push(Node::Element(el));
    }
    metadata.children = keep;
    remove_refines_for(metadata, &dropped_ids);

    for (scheme, value) in pending.drain(..) {
        let mut el = make_text_element(&dc_tag("identifier"), &[], &format!("{scheme}:{value}"));
        el.empty = false;
        insert_identifier(metadata, uid, el);
    }

    // `calibre:<book_id>`.
    let package_value = uid.and_then(|uid| {
        metadata.children.iter().find_map(|node| match node {
            Node::Element(el) if el.local() == "identifier" && el.attr("id") == Some(uid) => {
                Some((el.clone(), el.text()))
            }
            _ => None,
        })
    });
    let package_matches = |scheme: &str, value: &str| -> bool {
        package_value.as_ref().is_some_and(|(el, text)| {
            parse_identifier_value(el, text).is_some_and(|(found_scheme, found_value)| {
                found_scheme == scheme && found_value == value
            })
        })
    };
    let mut keep = Vec::with_capacity(metadata.children.len());
    let mut dropped_ids = HashSet::new();
    for node in metadata.children.drain(..) {
        let drop = match &node {
            Node::Element(el) if el.local() == "identifier" => {
                let is_package = uid.is_some_and(|uid| el.attr("id") == Some(uid));
                let text = el.text();
                let lower = text.trim().to_ascii_lowercase();
                !is_package
                    && (identifier_scheme_of(el).as_deref() == Some("calibre")
                        || lower.starts_with("calibre:")
                        || el
                            .attr("scheme")
                            .is_some_and(|s| s.eq_ignore_ascii_case("calibre")))
            }
            _ => false,
        };
        if drop {
            if let Node::Element(el) = &node
                && let Some(id) = el.attr("id")
            {
                dropped_ids.insert(id.to_owned());
            }
        } else {
            keep.push(node);
        }
    }
    metadata.children = keep;
    remove_refines_for(metadata, &dropped_ids);
    if book.id != 0 && !package_matches("calibre", &book.id.to_string()) {
        let mut el = make_text_element(&dc_tag("identifier"), &[], &format!("calibre:{}", book.id));
        el.empty = false;
        insert_identifier(metadata, uid, el);
    }

    // `uuid:<uuid>`.
    let package_value = uid.and_then(|uid| {
        metadata.children.iter().find_map(|node| match node {
            Node::Element(el) if el.local() == "identifier" && el.attr("id") == Some(uid) => {
                Some((el.clone(), el.text()))
            }
            _ => None,
        })
    });
    let package_matches_uuid = package_value.as_ref().is_some_and(|(el, text)| {
        parse_identifier_value(el, text)
            .is_some_and(|(scheme, value)| scheme == "uuid" && value == book.uuid)
    });
    if !book.uuid.is_empty() {
        let mut keep = Vec::with_capacity(metadata.children.len());
        let mut dropped_ids = HashSet::new();
        for node in metadata.children.drain(..) {
            let drop = match &node {
                Node::Element(el) if el.local() == "identifier" => {
                    let is_package = uid.is_some_and(|uid| el.attr("id") == Some(uid));
                    let text = el.text();
                    let lower = text.trim().to_ascii_lowercase();
                    !is_package
                        && (identifier_scheme_of(el).as_deref() == Some("uuid")
                            || lower.starts_with("uuid:")
                            || el
                                .attr("scheme")
                                .is_some_and(|s| s.eq_ignore_ascii_case("uuid")))
                }
                _ => false,
            };
            if drop {
                if let Node::Element(el) = &node
                    && let Some(id) = el.attr("id")
                {
                    dropped_ids.insert(id.to_owned());
                }
            } else {
                keep.push(node);
            }
        }
        metadata.children = keep;
        remove_refines_for(metadata, &dropped_ids);
        if !package_matches_uuid {
            let mut el =
                make_text_element(&dc_tag("identifier"), &[], &format!("uuid:{}", book.uuid));
            el.empty = false;
            insert_identifier(metadata, uid, el);
        }
    }
}

// ── Cover ────────────────────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoverFormat {
    Jpeg,
    Png,
}

fn detect_cover(bytes: &[u8]) -> Option<CoverFormat> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(CoverFormat::Jpeg)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(CoverFormat::Png)
    } else {
        None
    }
}

fn encode_cover(bytes: &[u8], source: CoverFormat, target: CoverFormat) -> Result<Vec<u8>> {
    if source == target {
        return Ok(bytes.to_vec());
    }
    let image = image::load_from_memory(bytes).context("cannot decode the cover image")?;
    let mut out = Cursor::new(Vec::new());
    let format = match target {
        CoverFormat::Jpeg => image::ImageFormat::Jpeg,
        CoverFormat::Png => image::ImageFormat::Png,
    };
    image
        .write_to(&mut out, format)
        .context("cannot convert the cover image")?;
    Ok(out.into_inner())
}

fn media_type(format: CoverFormat) -> &'static str {
    match format {
        CoverFormat::Jpeg => "image/jpeg",
        CoverFormat::Png => "image/png",
    }
}

fn cover_format_of_item(item: &Element) -> Option<CoverFormat> {
    if let Some(kind) = item.attr("media-type") {
        let kind = kind.trim().to_ascii_lowercase();
        if kind.starts_with("image/") {
            return match kind.as_str() {
                "image/jpeg" | "image/jpg" => Some(CoverFormat::Jpeg),
                "image/png" => Some(CoverFormat::Png),
                _ => None,
            };
        }
    }
    let href = item.attr("href")?;
    let href = href
        .split(['?', '#'])
        .next()
        .unwrap_or(href)
        .to_ascii_lowercase();
    if href.ends_with(".jpg") || href.ends_with(".jpeg") {
        Some(CoverFormat::Jpeg)
    } else if href.ends_with(".png") {
        Some(CoverFormat::Png)
    } else {
        None
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|byte| (*byte as char).to_digit(16));
            let low = bytes
                .get(index + 2)
                .and_then(|byte| (*byte as char).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return None;
            };
            out.push((high << 4 | low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn resolve_member(opf_path: &str, href: &str) -> Result<String> {
    let href = href.split(['?', '#']).next().unwrap_or(href);
    if href.is_empty()
        || href.starts_with('/')
        || href.contains(['\\', '\0'])
        || href
            .split('/')
            .next()
            .is_some_and(|first| first.contains(':'))
    {
        bail!("unsafe EPUB resource reference {href:?}");
    }
    let href = percent_decode(href).context("invalid percent escape in EPUB resource reference")?;
    if href.is_empty() || href.starts_with('/') || href.contains(['\\', '\0']) {
        bail!("unsafe EPUB resource reference {href:?}");
    }
    let mut parts: Vec<&str> = dir_of(opf_path)
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in href.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    bail!("EPUB resource reference escapes the archive: {href:?}");
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        bail!("empty EPUB resource reference");
    }
    Ok(parts.join("/"))
}

fn cover_path_matches(path: &str, format: CoverFormat) -> bool {
    let lower = path.to_ascii_lowercase();
    match format {
        CoverFormat::Jpeg => lower.ends_with(".jpg") || lower.ends_with(".jpeg"),
        CoverFormat::Png => lower.ends_with(".png"),
    }
}

fn reserved_member(path: &str, opf_path: &str) -> bool {
    matches!(
        path,
        "mimetype" | "META-INF/container.xml" | "META-INF/encryption.xml"
    ) || path == opf_path
}

fn find_cover_item(package: &Element) -> Option<(usize, Element)> {
    let manifest = package.child("manifest")?;
    let items: Vec<(usize, &Element)> = manifest
        .children
        .iter()
        .enumerate()
        .filter_map(|(index, node)| match node {
            Node::Element(el) if el.local() == "item" => Some((index, el)),
            _ => None,
        })
        .collect();
    let raster = |item: &Element| {
        item.attr("media-type").is_none_or(|kind| {
            let kind = kind.to_ascii_lowercase();
            !kind.contains("xml") && !kind.contains("html")
        })
    };
    let find = |predicate: &dyn Fn(&Element) -> bool| -> Option<(usize, Element)> {
        items
            .iter()
            .find(|(_, el)| raster(el) && predicate(el))
            .map(|(index, el)| (*index, (*el).clone()))
    };
    if let Some(found) = find(&|el| {
        el.attr("properties").is_some_and(|props| {
            props
                .split_whitespace()
                .any(|p| p.eq_ignore_ascii_case("cover-image"))
        })
    }) {
        return Some(found);
    }
    let named = package.child("metadata").and_then(|metadata| {
        metadata.children.iter().find_map(|node| match node {
            Node::Element(el) if meta_has_name(el, "cover") => {
                el.attr("content").map(str::to_owned)
            }
            _ => None,
        })
    });
    if let Some(named) = named
        && let Some(found) = find(&|el| {
            el.attr("id") == Some(named.as_str()) || el.attr("href") == Some(named.as_str())
        })
    {
        return Some(found);
    }
    if let Some(found) = find(&|el| el.attr("id") == Some("cover-image")) {
        return Some(found);
    }
    if let Some(guide) = package.child("guide") {
        for href in guide.children.iter().filter_map(|node| match node {
            Node::Element(el)
                if el.local() == "reference"
                    && el
                        .attr("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("cover")) =>
            {
                el.attr("href").map(str::to_owned)
            }
            _ => None,
        }) {
            if let Some(found) = find(&|el| el.attr("href") == Some(href.as_str())) {
                return Some(found);
            }
        }
    }
    None
}

struct CoverMember {
    path: String,
    bytes: Vec<u8>,
}

fn update_cover(
    package: &mut Element,
    opf_path: &str,
    source: &Option<(Vec<u8>, CoverFormat)>,
    archive_names: &HashSet<String>,
) -> Result<Option<CoverMember>> {
    let Some((bytes, source_format)) = source.as_ref() else {
        return Ok(None);
    };
    let existing = find_cover_item(package);
    if let Some((_, item)) = existing {
        let Some(target) = cover_format_of_item(&item) else {
            return Ok(None);
        };
        let href = item
            .attr("href")
            .context("existing cover item has no href")?;
        let path = resolve_member(opf_path, href)?;
        if reserved_member(&path, opf_path) || !cover_path_matches(&path, target) {
            bail!("existing cover reference targets an unrelated EPUB member: {path}");
        }
        let encoded = encode_cover(bytes, *source_format, target)?;
        return Ok(Some(CoverMember {
            path,
            bytes: encoded,
        }));
    }
    let mut used_paths = archive_names.clone();
    if let Some(manifest) = package.child("manifest") {
        for node in &manifest.children {
            if let Node::Element(el) = node
                && el.local() == "item"
                && let Some(href) = el.attr("href")
            {
                used_paths.insert(resolve_member(opf_path, href)?);
            }
        }
    }
    let mut ids = all_ids(package);
    let major = package
        .attr("version")
        .and_then(|v| v.trim().split('.').next())
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(2);
    let opf = opf_prefix(package);
    let item_tag = qname(&opf, "item");
    let meta_tag = qname(&opf, "meta");
    let (base_name, extension) = match source_format {
        CoverFormat::Jpeg => ("cover", "jpg"),
        CoverFormat::Png => ("cover", "png"),
    };
    let (href, path) = (0usize..10_000)
        .find_map(|counter| {
            let href = if counter == 0 {
                format!("{base_name}.{extension}")
            } else {
                format!("{base_name}-{counter}.{extension}")
            };
            let path = resolve_member(opf_path, &href).ok()?;
            (!used_paths.contains(&path) && !reserved_member(&path, opf_path))
                .then_some((href, path))
        })
        .context("cannot allocate an EPUB cover member name")?;
    let item_id = ensure_unique("cover", &ids);
    ids.insert(item_id.clone());
    let manifest = package
        .child_mut("manifest")
        .context("OPF has no manifest")?;
    if major >= 3 {
        for node in &mut manifest.children {
            if let Node::Element(el) = node
                && el.local() == "item"
                && let Some(properties) = el.attr("properties").map(str::to_owned)
            {
                let kept: Vec<&str> = properties
                    .split_whitespace()
                    .filter(|property| !property.eq_ignore_ascii_case("cover-image"))
                    .collect();
                if kept.is_empty() {
                    el.remove_attr("properties");
                } else {
                    el.set_attr("properties", &kept.join(" "));
                }
            }
        }
    }
    let mut item = Element::new(
        &item_tag,
        &[
            ("id", &item_id),
            ("href", &href),
            ("media-type", media_type(*source_format)),
        ],
    );
    item.empty = true;
    if major >= 3 {
        item.set_attr("properties", "cover-image");
    }
    manifest.children.push(Node::Element(item));
    if let Some(metadata) = package.child_mut("metadata") {
        remove_children_where(metadata, |el| meta_has_name(el, "cover"));
        if major < 3 {
            let mut cover_meta =
                Element::new(&meta_tag, &[("name", "cover"), ("content", &item_id)]);
            cover_meta.empty = true;
            metadata.children.push(Node::Element(cover_meta));
        }
    }
    Ok(Some(CoverMember {
        path,
        bytes: bytes.clone(),
    }))
}

// ── ZIP rewrite ──────────────────────────────────────────────────────────────────────────────────────────────────────

fn valid_member_name(name: &str) -> bool {
    let name = name.strip_suffix('/').unwrap_or(name);
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains(['\\', '\0'])
        && !name
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
}

/// Read every member through the CRC-checking reader before copying any bytes. Encrypted books and damaged or
/// duplicate members are refused.
fn validate_archive(archive: &mut ZipArchive<std::fs::File>) -> Result<HashSet<String>> {
    if archive.len() > MAX_ZIP_ENTRIES {
        bail!("EPUB has too many ZIP members");
    }
    let mut names = HashSet::with_capacity(archive.len());
    let mut total = 0u64;
    for index in 0..archive.len() {
        let mut member = archive
            .by_index(index)
            .with_context(|| format!("cannot read EPUB member {index}"))?;
        if member.encrypted() {
            bail!("refusing an encrypted EPUB member");
        }
        let name = member
            .name()
            .with_context(|| format!("EPUB member {index} has an invalid name"))?
            .into_owned();
        if !valid_member_name(&name) {
            bail!("unsafe EPUB member name {name:?}");
        }
        if name == "META-INF/encryption.xml" {
            bail!("refusing an EPUB that declares encrypted resources");
        }
        if member.size() > MAX_ZIP_MEMBER_BYTES {
            bail!("EPUB member {name} is too large");
        }
        total = total
            .checked_add(member.size())
            .filter(|size| *size <= MAX_ZIP_TOTAL_BYTES)
            .context("EPUB uncompressed size is too large")?;
        if !names.insert(name.clone()) {
            bail!("EPUB contains duplicate member {name}");
        }
        std::io::copy(&mut member, &mut std::io::sink())
            .with_context(|| format!("EPUB member {name} is damaged"))?;
    }
    Ok(names)
}

fn validate_mimetype(archive: &mut ZipArchive<std::fs::File>) -> Result<()> {
    let mut member = archive
        .by_name("mimetype")
        .context("EPUB has no mimetype member")?;
    let mut value = Vec::new();
    member
        .by_ref()
        .take(64)
        .read_to_end(&mut value)
        .context("cannot read EPUB mimetype")?;
    if value != b"application/epub+zip" {
        bail!("EPUB mimetype is not application/epub+zip");
    }
    Ok(())
}

fn validate_package(
    package: &Element,
    opf_path: &str,
    archive_names: &HashSet<String>,
) -> Result<()> {
    if package.local() != "package" {
        bail!("OPF root is not <package>");
    }
    package
        .child("metadata")
        .context("OPF has no metadata section")?;
    let manifest = package.child("manifest").context("OPF has no manifest")?;
    let spine = package.child("spine").context("OPF has no spine")?;
    let mut items = HashMap::new();
    for node in &manifest.children {
        let Node::Element(item) = node else {
            continue;
        };
        if item.local() != "item" {
            continue;
        }
        let id = item.attr("id").context("manifest item has no id")?;
        let href = item.attr("href").context("manifest item has no href")?;
        let path = resolve_member(opf_path, href)?;
        if !valid_member_name(&path) || items.insert(id.to_owned(), path.clone()).is_some() {
            bail!("invalid or duplicate EPUB manifest item {id}");
        }
    }
    let mut page_count = 0usize;
    for node in &spine.children {
        let Node::Element(itemref) = node else {
            continue;
        };
        if itemref.local() != "itemref" {
            continue;
        }
        let idref = itemref
            .attr("idref")
            .context("spine itemref has no idref")?;
        // A stale itemref is ignored by readers (book 1405); ignore it here too as long as the spine has readable
        // pages left. Existing manifest resources are still required to be present in the archive.
        let Some(path) = items.get(idref) else {
            continue;
        };
        if !archive_names.contains(path) {
            bail!("spine resource {path} is missing from the EPUB");
        }
        page_count += 1;
    }
    if page_count == 0 {
        bail!("EPUB spine is empty");
    }
    Ok(())
}

pub(super) fn write(
    source: &Path,
    target: &Path,
    book: &Book,
    cover_path: Option<&Path>,
) -> Result<()> {
    let file = std::fs::File::open(source)
        .with_context(|| format!("cannot open EPUB {}", source.display()))?;
    let mut archive = ZipArchive::new(file).context("not a valid EPUB ZIP archive")?;
    let archive_names = validate_archive(&mut archive)?;
    validate_mimetype(&mut archive)?;
    let opf_path = crate::meta::opf_path(&mut archive)
        .ok_or_else(|| anyhow!("EPUB has no META-INF/container.xml OPF reference"))?;
    if !archive_names.contains(&opf_path) {
        bail!("EPUB OPF {opf_path} is missing from the archive");
    }
    let opf_bytes = crate::meta::read_member(&mut archive, &opf_path)
        .ok_or_else(|| anyhow!("EPUB OPF {opf_path} is missing or too large"))?;
    let mut roots = parse_dom(&opf_bytes)?;
    let package = root_element_mut(&mut roots)?;
    validate_package(package, &opf_path, &archive_names)?;
    let major = package
        .attr("version")
        .and_then(|value| value.trim().split('.').next())
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(2);
    if major >= 3 {
        update_opf3(package, book);
    } else {
        update_opf2(package, book);
    }
    let cover_source = if book.has_cover {
        match cover_path {
            Some(cover_path) => match std::fs::read(cover_path) {
                Ok(bytes) => Some((
                    bytes.clone(),
                    detect_cover(&bytes).context("cover.jpg is neither JPEG nor PNG")?,
                )),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot read cover {}", cover_path.display()));
                }
            },
            None => None,
        }
    } else {
        None
    };
    let cover = update_cover(package, &opf_path, &cover_source, &archive_names)?;
    let new_opf = serialize_dom(&roots);

    let target_file = std::fs::File::create(target)
        .with_context(|| format!("cannot create {}", target.display()))?;
    let mut writer = ZipWriter::new(target_file);
    let mut opf_written = false;
    let mut cover_written = false;
    for index in 0..archive.len() {
        let raw = archive
            .by_index_raw(index)
            .with_context(|| format!("cannot read EPUB member {index}"))?;
        let name = raw.name().map(|name| name.into_owned()).unwrap_or_default();
        if name == opf_path {
            let options = raw.options();
            drop(raw);
            writer.start_file(name.as_str(), options)?;
            writer.write_all(&new_opf)?;
            opf_written = true;
            continue;
        }
        if let Some(cover) = &cover
            && name == cover.path
        {
            let options = raw.options();
            drop(raw);
            writer.start_file(name.as_str(), options)?;
            writer.write_all(&cover.bytes)?;
            cover_written = true;
            continue;
        }
        writer.raw_copy_file(raw)?;
    }
    if !opf_written {
        bail!("OPF member {opf_path} vanished while copying");
    }
    if let Some(cover) = &cover
        && !cover_written
    {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated);
        writer.start_file(cover.path.as_str(), options)?;
        writer.write_all(&cover.bytes)?;
    }
    writer.finish().context("cannot finish EPUB ZIP")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::Path;
    use tempfile::TempDir;

    const CONTAINER: &str = r##"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"##;

    const OPF2: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="uuid_id" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:identifier id="uuid_id" opf:scheme="uuid">old-uuid</dc:identifier>
    <dc:identifier opf:scheme="calibre">old-uuid</dc:identifier>
    <dc:title>Old Title</dc:title>
    <dc:creator opf:file-as="Old, Author" opf:role="aut">Old Author</dc:creator>
    <dc:contributor opf:role="bkp">calibre (9.0) [https://calibre-ebook.com]</dc:contributor>
    <dc:language>id</dc:language>
    <dc:date>2000-01-01T00:00:00+00:00</dc:date>
    <dc:publisher>Old Publisher</dc:publisher>
    <dc:description>Old description</dc:description>
    <dc:subject>Old Tag</dc:subject>
    <meta name="calibre:series" content="Old Series"/>
    <meta name="calibre:series_index" content="1.0"/>
    <meta name="custom:keep" content="yes"/>
  </metadata>
  <manifest>
    <item id="cover" href="cover.jpg" media-type="image/jpeg"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
  <guide><reference type="cover" title="Cover" href="cover.jpg"/></guide>
</package>"##;

    const OPF3: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="BookId" prefix="schema: http://schema.org/">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title id="title">Old Title</dc:title>
    <meta refines="#title" property="title-type">main</meta>
    <meta refines="#title" property="file-as">Old Title Sort</meta>
    <dc:creator id="creator">Old Author</dc:creator>
    <meta refines="#creator" property="role" scheme="marc:relators">aut</meta>
    <meta refines="#creator" property="file-as">Old, Author</meta>
    <meta refines="#creator" property="schema:birthDate">1970</meta>
    <dc:contributor id="trc">Real Contributor</dc:contributor>
    <meta refines="#trc" property="role" scheme="marc:relators">trc</meta>
    <meta property="schema:firstPublished">1999</meta>
    <dc:language>id</dc:language>
    <dc:date>2000-01-01</dc:date>
    <dc:publisher>Old Publisher</dc:publisher>
    <dc:description>Old description</dc:description>
    <dc:subject>Old Tag</dc:subject>
    <dc:identifier id="BookId">urn:uuid:old-uuid</dc:identifier>
    <meta property="dcterms:modified">2000-01-01T00:00:00Z</meta>
    <meta name="cover" content="cover-img"/>
  </metadata>
  <manifest>
    <item id="cover-img" href="images/cover.png" media-type="image/png"/>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"##;

    fn book() -> Book {
        Book {
            id: 42,
            title: "New & Title".to_owned(),
            title_sort: "New Title Sort".to_owned(),
            author_sort: "Doe, Jane & Roe, Richard".to_owned(),
            uuid: "new-uuid".to_owned(),
            pubdate: "2024-06-01T00:00:00+00:00".to_owned(),
            timestamp: "2026-05-25T06:32:33+00:00".to_owned(),
            modified: "2026-05-25T07:00:00+00:00".to_owned(),
            comments: "New <description>".to_owned(),
            publisher: "New Publisher".to_owned(),
            series: "New Series".to_owned(),
            series_index: 2.5,
            rating: 8,
            authors: vec!["Jane Doe".to_owned(), "Richard Roe".to_owned()],
            tags: vec!["Tag One".to_owned(), "Tag Two".to_owned()],
            languages: vec!["en".to_owned()],
            identifiers: vec![("isbn".to_owned(), "978-1".to_owned())],
            has_cover: true,
        }
    }

    fn make_epub(dir: &Path, opf: &str, extra: &[(&str, &[u8])]) -> std::path::PathBuf {
        let source = dir.join("book.epub");
        let file = std::fs::File::create(&source).unwrap();
        let mut zip = ZipWriter::new(file);
        let stored =
            zip::write::SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", stored).unwrap();
        zip.write_all(CONTAINER.as_bytes()).unwrap();
        zip.start_file("OEBPS/content.opf", stored).unwrap();
        zip.write_all(opf.as_bytes()).unwrap();
        for (name, bytes) in extra {
            zip.start_file(*name, stored).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        source
    }

    fn read_member(path: &Path, name: &str) -> Vec<u8> {
        let file = std::fs::File::open(path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut data = Vec::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        data
    }

    const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46];

    #[test]
    fn opf2_metadata_uid_contributor_and_cover_are_updated() {
        let dir = TempDir::new().unwrap();
        let source = make_epub(
            dir.path(),
            OPF2,
            &[
                ("OEBPS/cover.jpg", &b"old-cover"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep me</html>"[..]),
            ],
        );
        std::fs::write(dir.path().join("cover.jpg"), JPEG).unwrap();
        let target = dir.path().join("out.epub");
        let cover = dir.path().join("cover.jpg");
        write(&source, &target, &book(), Some(&cover)).unwrap();

        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert!(opf.contains("New &amp; Title"), "{opf}");
        assert!(opf.contains("new-uuid"), "{opf}");
        assert!(opf.contains("content=\"New Series\""), "{opf}");
        assert!(opf.contains("content=\"2.5\""), "{opf}");
        assert!(opf.contains("content=\"8.0\""), "{opf}");
        assert!(opf.contains("content=\"New Title Sort\""), "{opf}");
        assert!(opf.contains("opf:scheme=\"calibre\">new-uuid<"), "{opf}");
        assert!(opf.contains("opf:scheme=\"uuid\">new-uuid<"), "{opf}");
        assert!(opf.contains("opf:scheme=\"ISBN\">978-1<"), "{opf}");
        assert!(
            opf.contains("Real") || opf.contains("calibre (9.0)"),
            "{opf}"
        );
        assert!(opf.contains("custom:keep"), "{opf}");
        assert!(opf.contains("unique-identifier=\"uuid_id\""), "{opf}");
        assert!(
            opf.contains("dc:description>New &lt;description&gt;"),
            "{opf}"
        );
        assert!(opf.contains("<dc:language>en</dc:language>"), "{opf}");
        assert!(opf.contains("dc:date>2024-06-01T00:00:00+00:00<"), "{opf}");
        assert!(
            opf.contains("meta name=\"calibre:timestamp\" content=\"2026-05-25T06:32:33+00:00\""),
            "{opf}"
        );
        assert_eq!(read_member(&target, "OEBPS/cover.jpg").as_slice(), JPEG);
        assert_eq!(
            read_member(&target, "OEBPS/text/ch1.xhtml").as_slice(),
            &b"<html>keep me</html>"[..]
        );
        let file = std::fs::File::open(&target).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        assert_eq!(
            archive.by_index(0).unwrap().name().unwrap().into_owned(),
            "mimetype"
        );
        assert_eq!(
            archive.by_index(0).unwrap().compression(),
            CompressionMethod::Stored
        );
    }

    #[test]
    fn opf3_refinements_identifiers_and_contributors_are_updated() {
        let dir = TempDir::new().unwrap();
        let source = make_epub(
            dir.path(),
            OPF3,
            &[
                ("OEBPS/images/cover.png", &b"old-png"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep me</html>"[..]),
            ],
        );
        let png: &[u8] = b"\x89PNG\r\n\x1a\nold-cover-format";
        std::fs::write(dir.path().join("cover.jpg"), png).unwrap();
        let target = dir.path().join("out.epub");
        let cover = dir.path().join("cover.jpg");
        write(&source, &target, &book(), Some(&cover)).unwrap();

        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert!(opf.contains("calibre: https://calibre-ebook.com"), "{opf}");
        assert!(opf.contains("New &amp; Title"), "{opf}");
        assert!(opf.contains("property=\"calibre:rating\">8<"), "{opf}");
        assert!(opf.contains("property=\"calibre:timestamp\""), "{opf}");
        assert!(opf.contains("2026-05-25T07:00:00Z"), "{opf}");
        assert!(opf.contains("belongs-to-collection"), "{opf}");
        assert!(
            opf.contains("property=\"collection-type\">series<"),
            "{opf}"
        );
        assert!(opf.contains("property=\"group-position\">2.5<"), "{opf}");
        assert!(opf.contains(">calibre:42<"), "{opf}");
        assert!(opf.contains(">uuid:new-uuid<"), "{opf}");
        assert!(opf.contains("Real Contributor"), "{opf}");
        assert!(opf.contains("refines=\"#trc\""), "{opf}");
        assert!(opf.contains("schema:firstPublished"), "{opf}");
        assert!(opf.contains("schema:birthDate"), "{opf}");
        assert!(opf.contains("New Publisher"), "{opf}");
        assert!(opf.contains("Tag Two"), "{opf}");
        assert!(opf.contains("2024-06-01T00:00:00+00:00"), "{opf}");
        assert!(opf.contains(">Jane Doe<"), "{opf}");
        assert!(opf.contains(">Richard Roe<"), "{opf}");
        assert!(opf.contains("property=\"file-as\">Doe, Jane<"), "{opf}");
        assert!(opf.contains("property=\"file-as\">Roe, Richard<"), "{opf}");
        assert_eq!(
            read_member(&target, "OEBPS/images/cover.png").as_slice(),
            png
        );
    }

    #[test]
    fn webp_cover_is_preserved_and_missing_cover_is_added() {
        let dir = TempDir::new().unwrap();
        let opf3 = OPF3.replace(
            "<item id=\"cover-img\" href=\"images/cover.png\" media-type=\"image/png\"/>",
            "<item id=\"cover-img\" href=\"images/cover.webp\" media-type=\"image/webp\" properties=\"cover-image\"/>",
        );
        let source = make_epub(
            dir.path(),
            &opf3,
            &[
                ("OEBPS/images/cover.webp", &b"webp-bytes"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        std::fs::write(dir.path().join("cover.jpg"), JPEG).unwrap();
        let target = dir.path().join("out.epub");
        let cover = dir.path().join("cover.jpg");
        write(&source, &target, &book(), Some(&cover)).unwrap();
        assert_eq!(
            read_member(&target, "OEBPS/images/cover.webp").as_slice(),
            &b"webp-bytes"[..]
        );
        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert!(!opf.contains("cover.jpg"), "{opf}");

        let dir2 = TempDir::new().unwrap();
        let opf2_without_cover = OPF2.replace(
            "<item id=\"cover\" href=\"cover.jpg\" media-type=\"image/jpeg\"/>",
            "",
        );
        let source2 = make_epub(
            dir2.path(),
            &opf2_without_cover,
            &[("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..])],
        );
        std::fs::write(dir2.path().join("cover.jpg"), JPEG).unwrap();
        let target2 = dir2.path().join("out.epub");
        let cover2 = dir2.path().join("cover.jpg");
        write(&source2, &target2, &book(), Some(&cover2)).unwrap();
        let opf = String::from_utf8(read_member(&target2, "OEBPS/content.opf")).unwrap();
        assert!(opf.contains("id=\"cover\""), "{opf}");
        assert!(opf.contains("href=\"cover.jpg\""), "{opf}");
        assert!(opf.contains("name=\"cover\" content=\"cover\""), "{opf}");
        assert_eq!(read_member(&target2, "OEBPS/cover.jpg").as_slice(), JPEG);
    }

    #[test]
    fn refuses_unsafe_cover_references_and_missing_package_parts() {
        let dir = TempDir::new().unwrap();
        let unsafe_cover = OPF2.replace(
            "<item id=\"cover\" href=\"cover.jpg\" media-type=\"image/jpeg\"/>",
            "<item id=\"cover\" href=\"../META-INF/container.xml\" media-type=\"image/jpeg\" properties=\"cover-image\"/>",
        );
        let source = make_epub(
            dir.path(),
            &unsafe_cover,
            &[
                ("OEBPS/cover.jpg", &b"old"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        std::fs::write(dir.path().join("cover.jpg"), JPEG).unwrap();
        let target = dir.path().join("out.epub");
        assert!(
            write(
                &source,
                &target,
                &book(),
                Some(&dir.path().join("cover.jpg"))
            )
            .is_err()
        );
        assert!(!target.exists());

        let no_spine = OPF2.replace("<spine><itemref idref=\"c1\"/></spine>", "");
        let source = make_epub(
            dir.path(),
            &no_spine,
            &[
                ("OEBPS/cover.jpg", &b"old"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        assert!(write(&source, &target, &book(), None).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn refuses_encrypted_or_corrupt_zip_members() {
        let dir = TempDir::new().unwrap();
        let source = make_epub(
            dir.path(),
            OPF2,
            &[
                ("META-INF/encryption.xml", &b"<encryption/>"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep me</html>"[..]),
            ],
        );
        let target = dir.path().join("out.epub");
        assert!(write(&source, &target, &book(), None).is_err());
        assert!(!target.exists());

        let mut bytes = std::fs::read(&source).unwrap();
        let position = bytes
            .windows(7)
            .position(|window| window == b"keep me")
            .unwrap();
        bytes[position + 5] = b'X';
        std::fs::write(&source, bytes).unwrap();
        assert!(write(&source, &target, &book(), None).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn preserves_collections_and_removes_replaced_identifier_refinements() {
        let dir = TempDir::new().unwrap();
        let opf = OPF3
            .replace(
                "<dc:title id=\"title\">Old Title</dc:title>",
                "<dc:title id=\"title\"><![CDATA[Old Title]]></dc:title>",
            )
            .replace(
                "<dc:identifier id=\"BookId\">urn:uuid:old-uuid</dc:identifier>",
                "<dc:identifier id=\"BookId\">urn:uuid:old-uuid</dc:identifier>
    <dc:identifier id=\"isbn-ref\">urn:isbn:OLDISBN</dc:identifier>
    <meta refines=\"#isbn-ref\" property=\"identifier-type\" scheme=\"onix:codelist5\">15</meta>
    <meta property=\"belongs-to-collection\" id=\"boxset\">Boxed Set</meta>
    <meta refines=\"#boxset\" property=\"collection-type\">set</meta>",
            );
        let source = make_epub(
            dir.path(),
            &opf,
            &[
                ("OEBPS/images/cover.png", &b"old-png"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        let target = dir.path().join("out.epub");
        write(&source, &target, &book(), None).unwrap();
        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert_eq!(opf.matches("<dc:title").count(), 1, "{opf}");
        assert!(opf.contains(">New &amp; Title</dc:title>"), "{opf}");
        assert!(opf.contains(">Boxed Set<"), "{opf}");
        assert!(opf.contains("property=\"collection-type\">set<"), "{opf}");
        assert!(
            opf.contains("property=\"collection-type\">series<"),
            "{opf}"
        );
        assert!(!opf.contains("isbn-ref"), "{opf}");
        assert!(!opf.contains("OLDISBN"), "{opf}");
    }

    #[test]
    fn tolerates_duplicate_manifest_hrefs_and_stale_spine_refs() {
        let dir = TempDir::new().unwrap();
        let opf = OPF2
            .replace(
                "<item id=\"c1\" href=\"text/ch1.xhtml\" media-type=\"application/xhtml+xml\"/>",
                "<item id=\"c1\" href=\"text/ch1.xhtml\" media-type=\"application/xhtml+xml\"/>
    <item id=\"dup\" href=\"text/ch1.xhtml\" media-type=\"application/xhtml+xml\"/>",
            )
            .replace(
                "<spine><itemref idref=\"c1\"/></spine>",
                "<spine><itemref idref=\"c1\"/><itemref idref=\"stale-item\"/></spine>",
            );
        let source = make_epub(
            dir.path(),
            &opf,
            &[
                ("OEBPS/cover.jpg", &b"old"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        let target = dir.path().join("out.epub");
        write(&source, &target, &book(), None).unwrap();
        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert!(opf.contains("id=\"dup\""), "{opf}");
        assert!(opf.contains("idref=\"stale-item\""), "{opf}");
        assert_eq!(
            read_member(&target, "OEBPS/text/ch1.xhtml").as_slice(),
            &b"<html>keep</html>"[..]
        );
    }

    #[test]
    fn opf2_without_an_opf_prefix_declares_one_for_its_attributes() {
        let dir = TempDir::new().unwrap();
        let opf = OPF2
            .replace(" xmlns:opf=\"http://www.idpf.org/2007/opf\"", "")
            .replace("opf:file-as=", "file-as=")
            .replace("opf:role=", "role=")
            .replace("opf:scheme=", "scheme=");
        let source = make_epub(
            dir.path(),
            &opf,
            &[
                ("OEBPS/cover.jpg", &b"old"[..]),
                ("OEBPS/text/ch1.xhtml", &b"<html>keep</html>"[..]),
            ],
        );
        let target = dir.path().join("out.epub");
        write(&source, &target, &book(), None).unwrap();
        let opf = String::from_utf8(read_member(&target, "OEBPS/content.opf")).unwrap();
        assert!(
            opf.contains("xmlns:opf=\"http://www.idpf.org/2007/opf\""),
            "{opf}"
        );
        assert!(!opf.contains(" opf:role=\"Old"), "{opf}");
        assert!(opf.contains("opf:role=\"aut\""), "{opf}");
        assert!(opf.contains("opf:scheme=\"ISBN\""), "{opf}");
        assert!(opf.contains("opf:file-as="), "{opf}");
    }
}

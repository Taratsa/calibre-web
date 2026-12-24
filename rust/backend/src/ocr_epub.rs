//! EPUB spine extraction and HTML sanitisation.
//!
//! EPUB markup is XML in practice, but the reader has always used libxml2's recovering parser.  This small parser keeps
//! the recovery deliberately boring: comments, processing instructions and doctypes are skipped, malformed end tags
//! close the nearest matching element, and text/attribute entities are decoded without fetching external resources.
//! It is sufficient for the XHTML produced by Calibre and, importantly, never interprets an EPUB as executable HTML.

use ammonia::{Builder, UrlRelative};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EpubError {
    NoText(String),
    Unavailable(String),
}

impl fmt::Display for EpubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoText(message) | Self::Unavailable(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for EpubError {}

#[derive(Debug, Clone)]
pub struct Extracted {
    pub content: String,
    pub page_count: usize,
}

// A hostile EPUB is tiny compressed and huge expanded: every member read is capped, as is the parsed tree.
const MAX_CONTAINER_BYTES: usize = 1024 * 1024;
const MAX_OPF_BYTES: usize = 8 * 1024 * 1024;
const MAX_SPINE_MEMBER_BYTES: usize = 32 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: usize = 64 * 1024 * 1024;
const MAX_XML_DEPTH: usize = 256;
const MAX_NODES: usize = 1_000_000;

/// Read at most `limit` bytes; a member that claims or expands to more is refused before it fills memory.
fn read_capped<R: Read>(reader: R, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ZIP member exceeds the size limit",
        ));
    }
    Ok(data)
}

/// The name of a comment node (never a valid element name).
const COMMENT: &str = "#comment";

#[derive(Debug, Clone)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Node>,
    tails: Vec<String>,
    /// The default namespace in scope (`xmlns="…"`, inherited); `None` for no namespace.
    default_ns: Option<String>,
    /// `xmlns:prefix` declarations in scope, inherited.
    prefixes: Vec<(String, String)>,
}

impl Node {
    fn new(name: String, attrs: Vec<(String, String)>) -> Self {
        Self {
            name,
            attrs,
            text: String::new(),
            children: Vec::new(),
            tails: Vec::new(),
            default_ns: None,
            prefixes: Vec::new(),
        }
    }
    /// Inherit the namespace scope of `parent`, then apply this element's own `xmlns` attributes.
    fn scope_from(&mut self, parent: Option<&Node>) {
        if let Some(parent) = parent {
            self.default_ns.clone_from(&parent.default_ns);
            self.prefixes.clone_from(&parent.prefixes);
        }
        for (key, value) in &self.attrs {
            if key == "xmlns" {
                self.default_ns = if value.is_empty() {
                    None
                } else {
                    Some(value.clone())
                };
            } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                self.prefixes.retain(|(p, _)| p != prefix);
                self.prefixes.push((prefix.to_owned(), value.clone()));
            }
        }
    }
    /// Does libxml2 give this element a namespace? An undeclared prefix stays part of the name, with no namespace.
    fn namespaced(&self) -> bool {
        match self.name.split_once(':') {
            Some((prefix, _)) => prefix == "xml" || self.prefixes.iter().any(|(p, _)| p == prefix),
            None => self.default_ns.is_some(),
        }
    }
    fn is_comment(&self) -> bool {
        self.name == COMMENT
    }
    fn local(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name || key.rsplit(':').next() == Some(name))
            .map(|(_, value)| value.as_str())
    }
    fn iter<'a>(&'a self, out: &mut Vec<&'a Node>) {
        out.push(self);
        for child in &self.children {
            child.iter(out);
        }
    }
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(rel) = text[at..].find('&') {
        let start = at + rel;
        out.push_str(&text[at..start]);
        let Some(end_rel) = text[start..].find(';') else {
            out.push('&');
            at = start + 1;
            continue;
        };
        let end = start + end_rel;
        let entity = &text[start + 1..end];
        let replacement = match entity {
            "amp" => Some("&".to_owned()),
            "lt" => Some("<".to_owned()),
            "gt" => Some(">".to_owned()),
            "quot" => Some("\"".to_owned()),
            "apos" => Some("'".to_owned()),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
            }
            _ if entity.starts_with('#') => entity[1..]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string()),
            _ => None,
        };
        if let Some(value) = replacement {
            out.push_str(&value);
        } else {
            out.push_str(&text[start..=end]);
        }
        at = end + 1;
    }
    out.push_str(&text[at..]);
    out
}

fn parse_attrs(mut source: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    while !source.trim_start().is_empty() {
        source = source.trim_start();
        if source.starts_with('/') {
            break;
        }
        let name_end = source
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(source.len());
        if name_end == 0 {
            break;
        }
        let name = source[..name_end].to_owned();
        source = &source[name_end..];
        source = source.trim_start();
        if !source.starts_with('=') {
            attrs.push((name, String::new()));
            continue;
        }
        source = source[1..].trim_start();
        let value;
        if let Some(quote @ ('\'' | '"')) = source.chars().next() {
            source = &source[quote.len_utf8()..];
            if let Some(end) = source.find(quote) {
                value = source[..end].to_owned();
                source = &source[end + 1..];
            } else {
                value = source.to_owned();
                source = "";
            }
        } else {
            let end = source.find(char::is_whitespace).unwrap_or(source.len());
            value = source[..end].to_owned();
            source = &source[end..];
        }
        let value: String = value
            .chars()
            .map(|c| {
                if matches!(c, '\t' | '\n' | '\r') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        attrs.push((name, decode_entities(&value)));
    }
    attrs
}

/// Recovering enough XML for EPUB XHTML. The caller gets `None` only for a wholly empty/broken document.
fn parse_document(bytes: &[u8]) -> Option<Node> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return None;
    }
    // XML line-end normalisation: CRLF and a lone CR are one LF, before anything else reads the text.
    let source = String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut root = Node::new("__root".to_owned(), Vec::new());
    let mut stack: Vec<Node> = Vec::new();
    let mut at = 0usize;
    let mut node_count = 0usize;
    let append_text = |text: &str, stack: &mut Vec<Node>, root: &mut Node| {
        let text = decode_entities(text);
        if text.is_empty() {
            return;
        }
        if let Some(parent) = stack.last_mut() {
            if parent.children.is_empty() {
                parent.text.push_str(&text);
            } else if let Some(tail) = parent.tails.last_mut() {
                tail.push_str(&text);
            }
        } else {
            root.text.push_str(&text);
        }
    };
    while at < source.len() {
        let Some(rel) = source[at..].find('<') else {
            append_text(&source[at..], &mut stack, &mut root);
            break;
        };
        let pos = at + rel;
        append_text(&source[at..pos], &mut stack, &mut root);
        if source[pos..].starts_with("<!--") {
            at = source[pos + 4..]
                .find("-->")
                .map_or(source.len(), |e| pos + 4 + e + 3);
            // lxml keeps a comment as a sibling node: it takes the text after it as its tail (which matters when the
            // element before it is removed, and is dropped at the top level of the body).
            if !stack.is_empty() {
                append_child(
                    Node::new(COMMENT.to_owned(), Vec::new()),
                    &mut stack,
                    &mut root,
                );
            }
            continue;
        }
        if source[pos..].starts_with("<![CDATA[") {
            let begin = pos + 9;
            if let Some(end) = source[begin..].find("]]>") {
                append_text(&source[begin..begin + end], &mut stack, &mut root);
                at = begin + end + 3;
            } else {
                append_text(&source[begin..], &mut stack, &mut root);
                break;
            }
            continue;
        }
        if source[pos..].starts_with("<?") || source[pos..].starts_with("<!") {
            at = source[pos..]
                .find('>')
                .map_or(source.len(), |e| pos + e + 1);
            continue;
        }
        let Some(end_rel) = source[pos..].find('>') else {
            break;
        };
        let end = pos + end_rel;
        let mut inside = source[pos + 1..end].trim();
        if let Some(closing) = inside.strip_prefix('/') {
            let close = closing
                .split_whitespace()
                .next()
                .unwrap_or("")
                .split(':')
                .next_back()
                .unwrap_or("");
            if let Some(index) = stack
                .iter()
                .rposition(|n| n.local().eq_ignore_ascii_case(close))
            {
                while stack.len() > index + 1 {
                    let child = stack.pop().unwrap();
                    append_child(child, &mut stack, &mut root);
                }
                let child = stack.pop().unwrap();
                append_child(child, &mut stack, &mut root);
            }
            at = end + 1;
            continue;
        }
        let self_close = inside.ends_with('/');
        if self_close {
            inside = inside[..inside.len() - 1].trim_end();
        }
        let name_end = inside.find(char::is_whitespace).unwrap_or(inside.len());
        let name = inside[..name_end].to_owned();
        if name.is_empty() {
            at = end + 1;
            continue;
        }
        node_count += 1;
        if node_count > MAX_NODES || stack.len() >= MAX_XML_DEPTH {
            return None;
        }
        let mut node = Node::new(name, parse_attrs(&inside[name_end..]));
        node.scope_from(stack.last());
        if self_close || is_void(node.local()) {
            append_child(node, &mut stack, &mut root);
        } else {
            stack.push(node);
        }
        at = end + 1;
    }
    while let Some(child) = stack.pop() {
        append_child(child, &mut stack, &mut root);
    }
    root.children.into_iter().next()
}

fn append_child(child: Node, stack: &mut [Node], root: &mut Node) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(child);
        parent.tails.push(String::new());
    } else {
        root.children.push(child);
    }
}
fn is_void(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "br" | "hr"
            | "img"
            | "meta"
            | "link"
            | "input"
            | "area"
            | "base"
            | "embed"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn escape_attr(value: &str) -> String {
    escape_html(value).replace('"', "&quot;")
}
fn serialize(node: &Node, out: &mut String) {
    if node.is_comment() {
        return;
    }
    out.push('<');
    out.push_str(&node.name);
    for (key, value) in &node.attrs {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&escape_attr(value));
        out.push('"');
    }
    out.push('>');
    out.push_str(&escape_html(&node.text));
    for (i, child) in node.children.iter().enumerate() {
        serialize(child, out);
        if let Some(tail) = node.tails.get(i) {
            out.push_str(&escape_html(tail));
        }
    }
    // lxml's HTML serialiser writes `<br></br>` for an element in a namespace (XHTML), `<br>` for a plain HTML one.
    // The sanitiser then reads `</br>` as a second `<br>`, so this has to be reproduced.
    if node.namespaced() || !is_void(node.local()) {
        out.push_str("</");
        out.push_str(&node.name);
        out.push('>');
    }
}

fn remove_node(parent: &mut Node, index: usize) {
    let tail = parent.tails.get(index).cloned().unwrap_or_default();
    parent.children.remove(index);
    parent.tails.remove(index);
    if !tail.is_empty() {
        if index > 0 {
            parent.tails[index - 1].push_str(&tail);
        } else {
            parent.text.push_str(&tail);
        }
    }
}
fn remove_matching(node: &mut Node, unwanted: &dyn Fn(&Node) -> bool) {
    let mut i = 0;
    while i < node.children.len() {
        if unwanted(&node.children[i]) {
            remove_node(node, i);
        } else {
            remove_matching(&mut node.children[i], unwanted);
            i += 1;
        }
    }
}

fn epub_path(rootfile: &str, href: &str) -> Option<String> {
    let path = href.split(['#', '?']).next().unwrap_or("");
    let mut parts: Vec<&str> = rootfile
        .rsplit_once('/')
        .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect());
    let decoded = percent_decode(path);
    for component in decoded.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}
fn percent_decode(value: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high << 4 | low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rootfile_and_spine(archive: &mut ZipArchive<File>) -> Result<(String, Vec<String>), EpubError> {
    let container = archive
        .by_name("META-INF/container.xml")
        .map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let bytes = read_capped(container, MAX_CONTAINER_BYTES)
        .map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let container = parse_document(&bytes)
        .ok_or_else(|| EpubError::Unavailable("EPUB container has no rootfile".to_owned()))?;
    let mut nodes = Vec::new();
    container.iter(&mut nodes);
    let rootfile = nodes
        .iter()
        .find(|n| n.local() == "rootfile")
        .and_then(|n| n.attr("full-path"))
        .ok_or_else(|| EpubError::Unavailable("EPUB container has no OPF path".to_owned()))?
        .to_owned();
    let opf = percent_decode(rootfile.trim_start_matches('/'));
    if archive.by_name(&opf).is_err() {
        return Err(EpubError::Unavailable(
            "EPUB OPF file is missing".to_owned(),
        ));
    }
    let opf_file = archive
        .by_name(&opf)
        .map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let data =
        read_capped(opf_file, MAX_OPF_BYTES).map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let package = parse_document(&data)
        .ok_or_else(|| EpubError::Unavailable("EPUB OPF file is missing".to_owned()))?;
    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    let mut nodes = Vec::new();
    package.iter(&mut nodes);
    for item in nodes.iter().filter(|n| n.local() == "item") {
        if let (Some(id), Some(href)) = (item.attr("id"), item.attr("href")) {
            manifest.insert(
                id.to_owned(),
                (
                    item.attr("media-type").unwrap_or("").to_lowercase(),
                    href.to_owned(),
                ),
            );
        }
    }
    let mut paths = Vec::new();
    for itemref in nodes.iter().filter(|n| n.local() == "itemref") {
        if let Some(idref) = itemref.attr("idref")
            && let Some((media, href)) = manifest.get(idref)
            && is_xhtml(media, href)
            && let Some(path) = epub_path(&opf, href)
            && archive.by_name(&path).is_ok()
        {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        for (media, href) in manifest.values() {
            if is_xhtml(media, href)
                && let Some(path) = epub_path(&opf, href)
                && archive.by_name(&path).is_ok()
            {
                paths.push(path);
            }
        }
    }
    Ok((opf, paths))
}
fn is_xhtml(media: &str, href: &str) -> bool {
    matches!(media, "application/xhtml+xml" | "text/html")
        || href
            .to_ascii_lowercase()
            .split('?')
            .next()
            .unwrap_or("")
            .ends_with(".xhtml")
        || href
            .to_ascii_lowercase()
            .split('?')
            .next()
            .unwrap_or("")
            .ends_with(".html")
        || href
            .to_ascii_lowercase()
            .split('?')
            .next()
            .unwrap_or("")
            .ends_with(".htm")
}

/// URL path of a zip member on the reader's Readium route, which serves the member's bytes to the same visitors who may
/// read the text (`/show/readium/<book>/<member>`). `/` stays, everything outside `A-Za-z0-9_.-~` is percent-encoded.
fn member_url(book_id: i64, member: &str) -> String {
    let mut out = format!("/show/readium/{book_id}/");
    for byte in member.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Point every `<img>` that names an EPUB member at the Readium route; any other non-`http(s)` `src` is dropped, so
/// the image is removed below. Only URLs written here start with `/show/readium/`.
fn rewrite_images(node: &mut Node, resolve: &dyn Fn(&str) -> Option<String>) {
    if node.local().eq_ignore_ascii_case("img") {
        let src = node.attr("src").map(str::to_owned);
        let keep = src
            .as_deref()
            .is_some_and(|v| v.starts_with("http://") || v.starts_with("https://"));
        if !keep {
            let resolved = src.as_deref().and_then(resolve);
            node.attrs
                .retain(|(key, _)| key.rsplit(':').next() != Some("src"));
            if let Some(url) = resolved {
                node.attrs.push(("src".to_owned(), url));
            }
        }
        // An image the book did not describe gets an empty alt, so screen readers skip it instead of reading the URL.
        if node.attr("alt").is_none() {
            node.attrs.push(("alt".to_owned(), String::new()));
        }
    }
    for child in &mut node.children {
        rewrite_images(child, resolve);
    }
}

fn fragment(payload: &[u8], resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let Some(mut document) = parse_document(payload) else {
        return String::new();
    };
    let has_body = find_mut(&mut document, "body").is_some();
    let body = if has_body {
        find_mut(&mut document, "body").unwrap_or_else(|| unreachable!())
    } else {
        &mut document
    };
    rewrite_images(body, resolve);
    remove_matching(body, &|node| {
        let local = node.local();
        local.eq_ignore_ascii_case("script")
            || local.eq_ignore_ascii_case("style")
            || local.eq_ignore_ascii_case("noscript")
            || local.eq_ignore_ascii_case("template")
            || node.attr("hidden").is_some()
            || (local.eq_ignore_ascii_case("nav")
                && node.attr("type").is_some_and(|v| v == "landmarks"))
            || local.eq_ignore_ascii_case("svg")
            || local.eq_ignore_ascii_case("image")
            || (local.eq_ignore_ascii_case("img")
                && node.attr("src").is_none_or(|v| {
                    !(v.starts_with("http://")
                        || v.starts_with("https://")
                        || v.starts_with("/show/readium/"))
                }))
    });
    fix_headings(body);
    remove_empty_blocks(body);
    let mut out = String::new();
    if !body.text.trim().is_empty() {
        out.push_str("<p>");
        out.push_str(&escape_html(body.text.trim()));
        out.push_str("</p>");
    }
    for (i, child) in body.children.iter().enumerate() {
        if child.is_comment() {
            continue;
        }
        serialize(child, &mut out);
        if let Some(tail) = body.tails.get(i) {
            out.push_str(&escape_html(tail));
        }
    }
    if out.is_empty() {
        let text = body_text(body);
        if !text.trim().is_empty() {
            out = format!("<p>{}</p>", escape_html(text.trim()));
        }
    }
    out.trim().to_owned()
}
/// Python: every heading whose text is blank takes its `title` attribute as text, or goes (its tail stays).
fn fix_headings(node: &mut Node) {
    let mut i = 0;
    while i < node.children.len() {
        let child = &mut node.children[i];
        if matches!(
            child.local().to_ascii_lowercase().as_str(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        ) && body_text(child).trim().is_empty()
        {
            if let Some(title) = child
                .attr("title")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
            {
                child.children.clear();
                child.tails.clear();
                child.text = title;
            } else {
                remove_node(node, i);
                continue;
            }
        } else {
            fix_headings(child);
        }
        i += 1;
    }
}
fn find_mut<'a>(node: &'a mut Node, local: &str) -> Option<&'a mut Node> {
    if node.local().eq_ignore_ascii_case(local) {
        return Some(node);
    }
    for child in &mut node.children {
        if let Some(found) = find_mut(child, local) {
            return Some(found);
        }
    }
    None
}
fn body_text(node: &Node) -> String {
    let mut out = node.text.clone();
    for (i, child) in node.children.iter().enumerate() {
        out.push_str(&body_text(child));
        if let Some(tail) = node.tails.get(i) {
            out.push_str(tail);
        }
    }
    out
}
fn remove_empty_blocks(node: &mut Node) {
    for child in &mut node.children {
        remove_empty_blocks(child);
    }
    let mut i = 0;
    while i < node.children.len() {
        let child = &node.children[i];
        let local = child.local();
        if ["p", "div", "section"].contains(&local)
            && body_text(child).trim().is_empty()
            && !has_keep(child)
        {
            remove_node(node, i);
        } else {
            i += 1;
        }
    }
}
fn has_keep(node: &Node) -> bool {
    if ["table", "hr", "img"].contains(&node.local()) {
        return true;
    }
    node.children.iter().any(has_keep)
}

/// One raster image an EPUB shows, in reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpubImage {
    /// The member path inside the archive.
    pub member: String,
    /// The author's own description: the `alt` of the first `<img>` that shows it, else its `<figure>` caption, else its
    /// `title`. Empty when the markup has none, or only a file name.
    pub alt: String,
}

const MAX_ALT_CHARS: usize = 500;
/// More images than this in one book is a scanned book or a comic, not a handful of illustrations.
const MAX_IMAGES_LISTED: usize = 2000;

/// The raster images (`jpg`, `png`, `webp`) the spine documents show, in reading order, each member once.
///
/// The manifest's cover image and a cover page's picture are left out: every book already has its cover, and a gallery
/// of covers says nothing. A reference to a member the archive does not hold is ignored. Nothing is decoded here.
pub fn epub_images(path: &Path) -> Result<Vec<EpubImage>, EpubError> {
    let file = File::open(path).map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let (opf, spine) = rootfile_and_spine(&mut archive)?;
    let covers = cover_members(&mut archive, &opf);
    let members: HashSet<String> = archive
        .file_names()
        .filter_map(|name| name.ok().map(|name| name.into_owned()))
        .collect();
    let mut images: Vec<EpubImage> = Vec::new();
    for document in spine {
        if is_cover_document(&document) {
            continue;
        }
        let file = archive
            .by_name(&document)
            .map_err(|e| EpubError::Unavailable(e.to_string()))?;
        let Ok(bytes) = read_capped(file, MAX_SPINE_MEMBER_BYTES) else {
            continue;
        };
        let Some(root) = parse_document(&bytes) else {
            continue;
        };
        let mut found = Vec::new();
        collect_images(&root, "", &mut found);
        for (src, alt) in found {
            let Some(member) = epub_path(&document, &src).filter(|member| members.contains(member))
            else {
                continue;
            };
            if covers.contains(&member) || !is_raster(&member) {
                continue;
            }
            let alt = clean_alt(&alt);
            match images.iter_mut().find(|image| image.member == member) {
                Some(known) => {
                    if known.alt.is_empty() {
                        known.alt = alt;
                    }
                }
                None => images.push(EpubImage { member, alt }),
            }
            if images.len() >= MAX_IMAGES_LISTED {
                return Ok(images);
            }
        }
    }
    Ok(images)
}

fn is_raster(member: &str) -> bool {
    let lower = member.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".webp"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// `cover.xhtml`, `cover1.html`, `cover_page.xhtml`: the page that only holds the cover picture.
fn is_cover_document(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.starts_with("cover") && !name.starts_with("coverage")
}

/// Manifest members that are the book's cover: `properties="cover-image"`, an item with the id `cover-image`, or the
/// item `<meta name="cover" content="<id>">` names.
fn cover_members(archive: &mut ZipArchive<File>, opf: &str) -> HashSet<String> {
    let mut covers = HashSet::new();
    let Ok(file) = archive.by_name(opf) else {
        return covers;
    };
    let Ok(data) = read_capped(file, MAX_OPF_BYTES) else {
        return covers;
    };
    let Some(package) = parse_document(&data) else {
        return covers;
    };
    let mut nodes = Vec::new();
    package.iter(&mut nodes);
    let named = nodes
        .iter()
        .find(|n| n.local() == "meta" && n.attr("name") == Some("cover"))
        .and_then(|n| n.attr("content"));
    for item in nodes.iter().filter(|n| n.local() == "item") {
        let flagged = item
            .attr("properties")
            .is_some_and(|properties| properties.split_whitespace().any(|p| p == "cover-image"))
            || item.attr("id") == Some("cover-image")
            || (named.is_some() && item.attr("id") == named);
        if flagged
            && let Some(href) = item.attr("href")
            && let Some(member) = epub_path(opf, href)
        {
            covers.insert(member);
        }
    }
    covers
}

/// Every `<img src>` and SVG `<image href>` under `node` as `(src, description)`; the description is the nearest
/// `<figure>`'s caption when the picture has no `alt` of its own.
fn collect_images(node: &Node, caption: &str, out: &mut Vec<(String, String)>) {
    if node.is_comment() {
        return;
    }
    let figure_caption;
    let caption = if node.local() == "figure" {
        figure_caption = figcaption_text(node);
        figure_caption.as_str()
    } else {
        caption
    };
    let source = match node.local() {
        "img" => node.attr("src"),
        "image" => node.attr("href"),
        _ => None,
    };
    if let Some(src) = source.filter(|src| !src.trim().is_empty() && !src.starts_with("data:")) {
        let own = node.attr("alt").map(str::trim).unwrap_or_default();
        let described = [own, caption, node.attr("title").unwrap_or_default().trim()]
            .into_iter()
            .find(|text| !clean_alt(text).is_empty())
            .unwrap_or_default();
        out.push((src.to_owned(), described.to_owned()));
    }
    for child in &node.children {
        collect_images(child, caption, out);
    }
}

fn figcaption_text(figure: &Node) -> String {
    let mut nodes = Vec::new();
    figure.iter(&mut nodes);
    nodes
        .into_iter()
        .find(|n| n.local() == "figcaption")
        .map(plain_text)
        .unwrap_or_default()
}

fn plain_text(node: &Node) -> String {
    let mut text = node.text.clone();
    for (index, child) in node.children.iter().enumerate() {
        if !child.is_comment() {
            text.push_str(&plain_text(child));
        }
        if let Some(tail) = node.tails.get(index) {
            text.push_str(tail);
        }
    }
    text
}

/// One line of text; empty for what is not a description: nothing, a single character, or a file name (`image3.png`,
/// `20180227_023550`, `13043485_1020_n (1)`), which a screen reader would only spell out.
fn clean_alt(alt: &str) -> String {
    let text: String = alt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if text.chars().count() < 2 || looks_like_a_file_name(&text) {
        return String::new();
    }
    match text.char_indices().nth(MAX_ALT_CHARS) {
        Some((cut, _)) => text[..cut].trim_end().to_owned(),
        None => text,
    }
}

/// A single token with an image extension, or an export/camera name: digits mixed with `_`/`-`, as in `IMG_0042`,
/// `20180227_023550`, `14542544_1036993449746974_4443364972569517121_o`. A browser's `name (1)` copy suffix is ignored.
fn looks_like_a_file_name(text: &str) -> bool {
    let mut stem = text.trim();
    if let Some(open) = stem.rfind(" (")
        && stem.ends_with(')')
        && stem[open + 2..stem.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        stem = stem[..open].trim_end();
    }
    if stem.contains(char::is_whitespace) {
        return false;
    }
    let lower = stem.to_ascii_lowercase();
    if [".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg", ".bmp"]
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return true;
    }
    let digits = stem.chars().filter(char::is_ascii_digit).count();
    let separators = stem.chars().filter(|c| matches!(c, '_' | '-')).count();
    digits > 0 && (separators > 0 || digits * 2 > stem.chars().count())
}

/// Extract the XHTML fragments in OPF spine order.
pub fn extract_epub(path: &Path, book_id: i64) -> Result<Extracted, EpubError> {
    let file = File::open(path).map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let mut archive = ZipArchive::new(file).map_err(|e| EpubError::Unavailable(e.to_string()))?;
    let (_, paths) = rootfile_and_spine(&mut archive)?;
    let members: HashSet<String> = archive
        .file_names()
        .filter_map(|name| name.ok().map(|name| name.into_owned()))
        .collect();
    let mut fragments = Vec::new();
    let mut extracted = 0usize;
    for name in paths {
        let file = archive
            .by_name(&name)
            .map_err(|e| EpubError::Unavailable(e.to_string()))?;
        let bytes = match read_capped(file, MAX_SPINE_MEMBER_BYTES) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!("skipping oversized EPUB member {name}: {error}");
                continue;
            }
        };
        // An image is kept only when its member exists in this EPUB (a dangling `src` would show a broken icon).
        let value = fragment(&bytes, &|src| {
            epub_path(&name, src)
                .filter(|member| members.contains(member))
                .map(|member| member_url(book_id, &member))
        });
        if value.is_empty() {
            continue;
        }
        extracted += value.len();
        if extracted > MAX_EXTRACTED_BYTES {
            return Err(EpubError::Unavailable(
                "EPUB text exceeds the extraction limit".to_owned(),
            ));
        }
        fragments.push(value);
    }
    if fragments.is_empty() {
        return Err(EpubError::NoText(
            "EPUB contains no readable text".to_owned(),
        ));
    }
    Ok(Extracted {
        page_count: fragments.len(),
        content: fragments.join("\n<hr>\n"),
    })
}

fn clean_builder() -> Builder<'static> {
    let tags: HashSet<&'static str> = [
        "a",
        "abbr",
        "acronym",
        "area",
        "article",
        "aside",
        "b",
        "bdi",
        "bdo",
        "blockquote",
        "br",
        "caption",
        "center",
        "cite",
        "code",
        "col",
        "colgroup",
        "data",
        "dd",
        "del",
        "details",
        "dfn",
        "div",
        "dl",
        "dt",
        "em",
        "figcaption",
        "figure",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hgroup",
        "hr",
        "i",
        "img",
        "ins",
        "kbd",
        "li",
        "map",
        "mark",
        "nav",
        "ol",
        "p",
        "pre",
        "q",
        "rp",
        "rt",
        "rtc",
        "ruby",
        "s",
        "samp",
        "small",
        "span",
        "strike",
        "strong",
        "sub",
        "summary",
        "sup",
        "table",
        "tbody",
        "td",
        "th",
        "thead",
        "time",
        "tr",
        "tt",
        "u",
        "ul",
        "var",
        "wbr",
    ]
    .into_iter()
    .collect();
    let generic: HashSet<&'static str> = ["class", "style", "id"].into_iter().collect();
    let mut attrs: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
    attrs.insert(
        "a",
        ["href", "hreflang", "title", "rel"].into_iter().collect(),
    );
    attrs.insert(
        "img",
        ["align", "alt", "height", "src", "width", "title"]
            .into_iter()
            .collect(),
    );
    {
        let tag = "bdo";
        attrs.insert(tag, ["dir"].into_iter().collect());
    }
    {
        let tag = "blockquote";
        attrs.insert(tag, ["cite"].into_iter().collect());
    }
    for tag in ["col", "colgroup"] {
        attrs.insert(
            tag,
            ["align", "char", "charoff", "span"].into_iter().collect(),
        );
    }
    for tag in ["del", "ins"] {
        attrs.insert(tag, ["cite", "datetime"].into_iter().collect());
    }
    attrs.insert("hr", ["align", "size", "width"].into_iter().collect());
    attrs.insert("ol", ["start"].into_iter().collect());
    attrs.insert("q", ["cite"].into_iter().collect());
    attrs.insert(
        "table",
        ["align", "char", "charoff", "summary"]
            .into_iter()
            .collect(),
    );
    attrs.insert("tbody", ["align", "char", "charoff"].into_iter().collect());
    attrs.insert("tfoot", ["align", "char", "charoff"].into_iter().collect());
    attrs.insert("thead", ["align", "char", "charoff"].into_iter().collect());
    attrs.insert("tr", ["align", "char", "charoff"].into_iter().collect());
    attrs.insert(
        "td",
        ["align", "char", "charoff", "colspan", "headers", "rowspan"]
            .into_iter()
            .collect(),
    );
    attrs.insert(
        "th",
        [
            "align", "char", "charoff", "colspan", "headers", "rowspan", "scope",
        ]
        .into_iter()
        .collect(),
    );
    let mut builder = Builder::default();
    builder
        .tags(tags)
        .generic_attributes(generic)
        .tag_attributes(attrs)
        .link_rel(None)
        .url_relative(UrlRelative::PassThrough)
        .clean_content_tags(["script", "style"].into_iter().collect());
    builder
}

/// Port of `clean_html.clean_string`: control characters are removed before nh3/ammonia's HTML5 sanitizer.
pub fn clean_string(input: &str) -> String {
    let normalized: String = input
        .chars()
        .filter(|&c| !matches!(c as u32, 0..=8 | 11..=12 | 14..=31 | 127))
        .collect();
    clean_builder().clean(&normalized).to_string()
}

#[cfg(test)]
mod tests {
    use super::{clean_alt, clean_string, epub_images, epub_path, fragment, member_url};
    #[test]
    fn keeps_epub_images_through_the_readium_route() {
        let resolve = |src: &str| {
            epub_path("EPUB/text/ch1.xhtml", src)
                .filter(|member| member == "EPUB/media/a b.webp")
                .map(|member| member_url(7, &member))
        };
        let html = fragment(
            br#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
            <p>Text</p>
            <img src="../media/a%20b.webp" alt="Foto"/>
            <img src="../media/missing.webp"/>
            <img src="/show/readium/99/secret.png"/>
            <img src="data:image/png;base64,AAAA"/>
            <img src="https://example.org/x.png"/>
            <svg xmlns="http://www.w3.org/2000/svg"><image href="../media/a b.webp"/></svg>
            </body></html>"#,
            &resolve,
        );
        let cleaned = clean_string(&html);
        assert!(
            cleaned.contains(r#"src="/show/readium/7/EPUB/media/a%20b.webp""#),
            "{cleaned}"
        );
        assert!(cleaned.contains(r#"alt="Foto""#), "{cleaned}");
        assert!(
            cleaned.contains(r#"src="https://example.org/x.png""#),
            "{cleaned}"
        );
        assert!(cleaned.contains(r#"alt="""#), "{cleaned}");
        // Dangling, root-relative (cannot reach another book's route), data: and svg wrappers are gone.
        assert!(!cleaned.contains("missing.webp"), "{cleaned}");
        assert!(!cleaned.contains("secret.png"), "{cleaned}");
        assert!(!cleaned.contains("data:"), "{cleaned}");
        assert!(!cleaned.contains("<svg"), "{cleaned}");
        assert_eq!(cleaned.matches("<img").count(), 2, "{cleaned}");
    }
    #[test]
    fn paths() {
        assert_eq!(
            epub_path("OEBPS/content.opf", "Text/a.xhtml#x"),
            Some("OEBPS/Text/a.xhtml".to_owned())
        );
        assert_eq!(epub_path("content.opf", "../x"), Some("x".to_owned()));
        // A percent sign before a non-ASCII byte must not panic (was a byte-index slice into a char boundary).
        assert_eq!(
            epub_path("OEBPS/content.opf", "text/ch1%C3%A9.xhtml"),
            Some("OEBPS/text/ch1é.xhtml".to_owned())
        );
        assert_eq!(
            epub_path("OEBPS/content.opf", "text/a%aé.xhtml"),
            Some("OEBPS/text/a%aé.xhtml".to_owned())
        );
    }
    #[test]
    fn sanitizer() {
        assert_eq!(
            clean_string("<script>x</script><p class='a' onclick='x'>A &amp; B</p>"),
            "<p class=\"a\">A &amp; B</p>"
        );
    }
    #[test]
    fn keeps_fragment_ids_for_footnote_links_and_removes_event_handlers() {
        assert_eq!(
            clean_string(
                r##"<p><a href="#fn15" id="fn_back15" onclick="run()">[15]</a></p><p><a href="#fn_back15" id="fn15">[15] note</a></p>"##
            ),
            r##"<p><a href="#fn15" id="fn_back15">[15]</a></p><p><a href="#fn_back15" id="fn15">[15] note</a></p>"##
        );
    }

    fn epub_with(files: &[(&str, &str)]) -> tempfile::NamedTempFile {
        use std::io::Write;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        file
    }

    const CONTAINER: &str = r#"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    const OPF: &str = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><meta name="cover" content="coverimg"/></metadata><manifest>
        <item id="coverimg" href="images/cover.jpg" media-type="image/jpeg"/>
        <item id="cover" href="cover.xhtml" media-type="application/xhtml+xml"/>
        <item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
        <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/></manifest>
        <spine><itemref idref="cover"/><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#;

    #[test]
    fn epub_images_come_in_reading_order_with_the_authors_description_and_without_covers() {
        let epub = epub_with(&[
            ("META-INF/container.xml", CONTAINER),
            ("OEBPS/content.opf", OPF),
            (
                "OEBPS/cover.xhtml",
                r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><img src="images/cover.jpg" alt="Sampul"/></body></html>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
                <p>teks</p><img src="images/a.png" alt="  Rapat   umum&#10;di Jakarta "/>
                <figure><img src="images/b.jpg"/><figcaption>Foto <em>massa</em> 1998</figcaption></figure>
                <img src="images/cover.jpg" alt="again the cover"/>
                <img src="images/missing.png" alt="no such member"/>
                <img src="images/a.png" alt="second use"/></body></html>"#,
            ),
            (
                "OEBPS/text/ch2.xhtml",
                r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:svg="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><body>
                <img src="../images/c.webp" alt="image3.png"/><img src="../images/d.gif" alt="gif is not raster here"/>
                <svg:svg><svg:image xlink:href="../images/e.png"/></svg:svg></body></html>"#,
            ),
            ("OEBPS/images/a.png", "x"),
            ("OEBPS/images/b.jpg", "x"),
            ("OEBPS/images/c.webp", "x"),
            ("OEBPS/images/d.gif", "x"),
            ("OEBPS/images/e.png", "x"),
            ("OEBPS/images/cover.jpg", "x"),
        ]);
        let images = epub_images(epub.path()).unwrap();
        let listed: Vec<(&str, &str)> = images
            .iter()
            .map(|image| (image.member.as_str(), image.alt.as_str()))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("OEBPS/images/a.png", "Rapat umum di Jakarta"),
                ("OEBPS/images/b.jpg", "Foto massa 1998"),
                // A file name is not a description.
                ("OEBPS/images/c.webp", ""),
                ("OEBPS/images/e.png", ""),
            ]
        );
    }

    #[test]
    fn a_description_is_one_clean_line_or_nothing() {
        assert_eq!(clean_alt("  Rapat \n umum "), "Rapat umum");
        for empty in [
            "",
            "   ",
            "x",
            "foto-12.JPG",
            "cover.png",
            "20180227_023550",
            "IMG_0042",
            "14542544_1036993449746974_4443364972569517121_o",
            "13043485_1020_n (1)",
            "1998",
        ] {
            assert_eq!(clean_alt(empty), "", "{empty:?}");
        }
        assert_eq!(clean_alt("foto 12.png dari desa"), "foto 12.png dari desa");
        // Words with a year or a number are descriptions.
        assert_eq!(clean_alt("Demo buruh 1998"), "Demo buruh 1998");
        assert_eq!(
            clean_alt("Mahasiswa-mahasiswi di DPR"),
            "Mahasiswa-mahasiswi di DPR"
        );
        assert_eq!(clean_alt(&"é".repeat(900)).chars().count(), 500);
    }
}

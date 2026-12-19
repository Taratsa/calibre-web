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
    let mut out = String::new();
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&value[i + 1..i + 3], 16)
        {
            out.push(v as char);
            i += 3;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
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
    use super::{clean_string, epub_path, fragment, member_url};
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
}

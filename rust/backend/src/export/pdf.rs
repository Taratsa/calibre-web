//! Native PDF metadata embedding, replacing a `calibredb export` for PDF downloads.
//!
//! The Info dictionary gets Title, Author and Keywords; the document's XMP packet gets the Dublin Core fields,
//! identifiers and Calibre's namespace (sorts, timestamp, series, rating). Unrelated Info entries and XMP
//! properties are kept, and the page objects are not touched. Lopdf's incremental writer appends the update so the
//! original bytes stay a prefix of the output. Owner-password-only PDFs (empty user password) are updated and keep
//! their encryption; encrypted PDFs that need a user password are refused. A PDF whose cross-reference table cannot be
//! read is repaired into a rewritten copy only after the rewritten file reloads with the same page count.

use super::Book;
use anyhow::{Context, Result, anyhow, bail};
use lopdf::{Dictionary, Document, IncrementalDocument, Object, ObjectId, Stream, text_string};
use quick_xml::XmlVersion;
use quick_xml::events::{BytesEnd, BytesStart, Event, attributes::Attribute};
use quick_xml::name::{QName, ResolveResult};
use quick_xml::reader::NsReader;
use quick_xml::writer::Writer;
use std::borrow::Cow;
use std::io::{BufWriter, Write};
use std::path::Path;

const MAX_XMP_BYTES: usize = 16 << 20;

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const XMP_NS: &str = "http://ns.adobe.com/xap/1.0/";
const PRISM_NS: &str = "http://prismstandard.org/namespaces/basic/2.0/";
const PDFX_NS: &str = "http://ns.adobe.com/pdfx/1.3/";
const CALIBRE_NS: &str = "http://calibre-ebook.com/xmp-namespace";

const XMP_HEADER: &str = "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n";
const XMP_FOOTER: &str = "\n<?xpacket end=\"w\"?>";

/// Write to `target` a copy of `source` with `book`'s metadata embedded.
pub(super) fn write(source: &Path, target: &Path, book: &Book) -> Result<()> {
    let bytes =
        std::fs::read(source).with_context(|| format!("cannot read {}", source.display()))?;
    if !bytes[..bytes.len().min(1024)]
        .windows(5)
        .any(|window| window == b"%PDF-")
    {
        bail!("malformed PDF {}: missing %PDF- header", source.display());
    }
    validate_eof(&bytes, source)?;
    let mut document = Document::load_mem(&bytes)
        .map_err(|error| anyhow!("malformed PDF {}: {error}", source.display()))?;
    // lopdf already decrypts an owner-password-only PDF with its empty user password while loading; that leaves a
    // recorded encryption state the incremental writer uses to re-encrypt the new objects. A still-encrypted trailer
    // means a user password is required, which we cannot ask for on a download.
    if document.trailer.has(b"Encrypt") || document.is_encrypted() {
        bail!(
            "refusing encrypted PDF {} that requires a user password",
            source.display()
        );
    }
    let decrypted = document.was_encrypted();
    validate_document(&document, source)?;

    let root_id = document_root(&document)?;
    let info_location = locate_info(&document)?;
    let metadata = {
        let catalog = document
            .get_dictionary(root_id)
            .context("malformed PDF: catalog is not a dictionary")?;
        locate_metadata(&document, catalog)?
    };
    let existing_xmp = match metadata {
        MetadataLocation::Missing => None,
        MetadataLocation::Reference(id) => Some(metadata_content(&document, id)?),
    };
    let packet = xmp_packet(book, existing_xmp.as_deref())?;
    let info = build_info_dictionary(&document, info_location, book)?;

    // An incremental update relies on the original cross-reference data. A reconstructed table cannot be appended to;
    // rewrite the parsed document and verify the result before publishing it. A decrypted PDF stays on the incremental
    // path so lopdf can re-encrypt the appended objects with the original security handler.
    if document.xref_recovery.is_some() || document.xref_start == 0 {
        if decrypted {
            bail!(
                "refusing damaged encrypted PDF {} with a damaged cross-reference table",
                source.display()
            );
        }
        let expected_pages = document.get_pages().len();
        apply_full(
            &mut document,
            root_id,
            info_location,
            info,
            metadata,
            packet,
        )?;
        save_full(&mut document, target)?;
        validate_rewritten(target, expected_pages, source)?;
        return Ok(());
    }
    let mut incremental = IncrementalDocument::create_from(bytes, document);
    apply_incremental(
        &mut incremental,
        root_id,
        info_location,
        info,
        metadata,
        packet,
    )?;
    save_incremental(&mut incremental, target)
}

fn validate_eof(bytes: &[u8], source: &Path) -> Result<()> {
    const EOF: &[u8] = b"%%EOF";
    let tail_start = bytes.len().saturating_sub(4096);
    let Some(position) = bytes[tail_start..]
        .windows(EOF.len())
        .rposition(|window| window == EOF)
    else {
        bail!("malformed PDF {}: missing %%EOF marker", source.display());
    };
    let trailing = &bytes[tail_start + position + EOF.len()..];
    if trailing
        .iter()
        .any(|byte| !matches!(byte, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' '))
    {
        bail!(
            "malformed PDF {}: unexpected data after %%EOF",
            source.display()
        );
    }
    Ok(())
}

fn validate_document(document: &Document, source: &Path) -> Result<()> {
    if document.trailer.has(b"Encrypt") || document.is_encrypted() {
        bail!("refusing encrypted PDF {}", source.display());
    }
    let root = document_root(document)?;
    let catalog = document.get_dictionary(root).map_err(|error| {
        anyhow!(
            "malformed PDF {}: invalid catalog: {error}",
            source.display()
        )
    })?;
    match catalog.get(b"Pages") {
        Ok(Object::Reference(_)) | Ok(Object::Dictionary(_)) => {}
        Ok(_) => bail!(
            "malformed PDF {}: page tree is not a dictionary",
            source.display()
        ),
        Err(_) => bail!("malformed PDF {}: missing page tree", source.display()),
    }
    let pages = document.get_pages();
    if pages.is_empty() {
        bail!("malformed PDF {}: no pages", source.display());
    }
    for page_id in pages.values() {
        let page = document.get_dictionary(*page_id).map_err(|_| {
            anyhow!(
                "malformed PDF {}: page {:?} is missing or not a dictionary",
                source.display(),
                page_id
            )
        })?;
        if let Ok(contents) = page.get(b"Contents") {
            validate_contents(document, contents, 0, source)?;
        }
    }
    if let Ok(info) = document.trailer.get(b"Info") {
        match info {
            Object::Reference(id) if document.get_dictionary(*id).is_ok() => {}
            Object::Dictionary(_) => {}
            _ => bail!(
                "malformed PDF {}: Info is not a dictionary",
                source.display()
            ),
        }
    }
    Ok(())
}

fn validate_contents(
    document: &Document,
    contents: &Object,
    depth: usize,
    source: &Path,
) -> Result<()> {
    if depth > 16 {
        bail!("malformed PDF {}: cyclic page contents", source.display());
    }
    match contents {
        // Some older producers put a resource-like dictionary among a page's content streams (book 40778).
        // It paints nothing; keep the page bytes untouched instead of refusing the whole book.
        Object::Null | Object::Stream(_) | Object::Dictionary(_) => Ok(()),
        Object::Reference(id) => {
            let target = document.get_object(*id).map_err(|_| {
                anyhow!(
                    "malformed PDF {}: page content reference {:?} is missing",
                    source.display(),
                    id
                )
            })?;
            validate_contents(document, target, depth + 1, source)
        }
        Object::Array(items) => {
            for item in items {
                match item {
                    Object::Reference(_)
                    | Object::Stream(_)
                    | Object::Array(_)
                    | Object::Null
                    | Object::Dictionary(_) => {
                        validate_contents(document, item, depth + 1, source)?;
                    }
                    _ => bail!(
                        "malformed PDF {}: page contents array contains a non-stream",
                        source.display()
                    ),
                }
            }
            Ok(())
        }
        _ => bail!(
            "malformed PDF {}: page Contents is not a stream or array",
            source.display()
        ),
    }
}

fn document_root(document: &Document) -> Result<ObjectId> {
    match document.trailer.get(b"Root") {
        Ok(Object::Reference(id)) => Ok(*id),
        Ok(_) => bail!("malformed PDF: catalog is not an indirect reference"),
        Err(_) => bail!("malformed PDF: missing catalog"),
    }
}

#[derive(Clone, Copy)]
enum InfoLocation {
    Missing,
    Direct,
    Reference(ObjectId),
}

fn locate_info(document: &Document) -> Result<InfoLocation> {
    match document.trailer.get(b"Info") {
        Err(_) => Ok(InfoLocation::Missing),
        Ok(Object::Reference(id)) => {
            document
                .get_dictionary(*id)
                .map_err(|error| anyhow!("malformed PDF: invalid Info dictionary: {error}"))?;
            Ok(InfoLocation::Reference(*id))
        }
        Ok(Object::Dictionary(_)) => Ok(InfoLocation::Direct),
        Ok(_) => bail!("malformed PDF: Info is not a dictionary"),
    }
}

#[derive(Clone, Copy)]
enum MetadataLocation {
    Missing,
    Reference(ObjectId),
}

fn locate_metadata(document: &Document, catalog: &Dictionary) -> Result<MetadataLocation> {
    let metadata = match catalog.get(b"Metadata") {
        Ok(metadata) => metadata,
        Err(_) => return Ok(MetadataLocation::Missing),
    };
    let Object::Reference(id) = metadata else {
        bail!("malformed PDF: catalog Metadata is not an indirect stream");
    };
    let object = document
        .get_object(*id)
        .map_err(|error| anyhow!("malformed PDF: invalid Metadata reference: {error}"))?;
    let stream = object
        .as_stream()
        .map_err(|_| anyhow!("malformed PDF: catalog Metadata is not a stream"))?;
    if let Ok(kind) = stream.dict.get(b"Type")
        && kind.as_name().ok() != Some(b"Metadata".as_slice())
    {
        bail!("malformed PDF: Metadata stream has the wrong Type");
    }
    if let Ok(subtype) = stream.dict.get(b"Subtype")
        && subtype.as_name().ok() != Some(b"XML".as_slice())
    {
        bail!("malformed PDF: Metadata stream has the wrong Subtype");
    }
    Ok(MetadataLocation::Reference(*id))
}

fn metadata_content(document: &Document, id: ObjectId) -> Result<Vec<u8>> {
    let object = document
        .get_object(id)
        .map_err(|error| anyhow!("malformed PDF: invalid Metadata reference: {error}"))?;
    let stream = object
        .as_stream()
        .map_err(|_| anyhow!("malformed PDF: Metadata is not a stream"))?;
    stream
        .decompressed_content_with_limit(MAX_XMP_BYTES)
        .map_err(|error| anyhow!("malformed PDF: cannot decode Metadata stream: {error}"))
}

fn build_info_dictionary(
    document: &Document,
    location: InfoLocation,
    book: &Book,
) -> Result<Dictionary> {
    let mut info = match location {
        InfoLocation::Missing => Dictionary::new(),
        InfoLocation::Direct => match document.trailer.get(b"Info") {
            Ok(Object::Dictionary(info)) => info.clone(),
            _ => bail!("malformed PDF: Info is not a dictionary"),
        },
        InfoLocation::Reference(id) => document
            .get_dictionary(id)
            .map_err(|error| anyhow!("malformed PDF: invalid Info dictionary: {error}"))?
            .clone(),
    };
    set_info_text(&mut info, b"Title", &book.title);
    set_info_text(&mut info, b"Author", &book.authors.join(" & "));
    set_info_text(&mut info, b"Keywords", &book.tags.join(", "));
    Ok(info)
}

fn set_info_text(info: &mut Dictionary, key: &[u8], value: &str) {
    if value.is_empty() {
        info.remove(key);
    } else {
        info.set(key.to_vec(), text_string(value));
    }
}

fn metadata_stream(packet: Vec<u8>) -> Stream {
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"Metadata".to_vec()));
    dict.set("Subtype", Object::Name(b"XML".to_vec()));
    Stream::new(dict, packet).with_compression(false)
}

fn set_metadata_stream(stream: &mut Stream, packet: Vec<u8>) {
    stream.set_plain_content(packet);
    stream.dict.set("Type", Object::Name(b"Metadata".to_vec()));
    stream.dict.set("Subtype", Object::Name(b"XML".to_vec()));
}

fn apply_incremental(
    document: &mut IncrementalDocument,
    root_id: ObjectId,
    info_location: InfoLocation,
    info: Dictionary,
    metadata_location: MetadataLocation,
    packet: Vec<u8>,
) -> Result<()> {
    match info_location {
        InfoLocation::Missing => {
            let id = document
                .new_document
                .try_add_object(Object::Dictionary(info))
                .map_err(lopdf_error)?;
            document
                .new_document
                .trailer
                .set("Info", Object::Reference(id));
        }
        InfoLocation::Direct => {
            document.new_document.trailer.set("Info", info);
        }
        InfoLocation::Reference(id) => {
            document
                .opt_clone_object_to_new_document(id)
                .map_err(lopdf_error)?;
            let dictionary = document
                .new_document
                .get_dictionary_mut(id)
                .map_err(lopdf_error)?;
            *dictionary = info;
        }
    }
    match metadata_location {
        MetadataLocation::Reference(id) => {
            document
                .opt_clone_object_to_new_document(id)
                .map_err(lopdf_error)?;
            let stream = document
                .new_document
                .get_object_mut(id)
                .map_err(lopdf_error)?
                .as_stream_mut()
                .map_err(|_| anyhow!("malformed PDF: Metadata is not a stream"))?;
            set_metadata_stream(stream, packet);
        }
        MetadataLocation::Missing => {
            let stream_id = document
                .new_document
                .try_add_object(Object::Stream(metadata_stream(packet)))
                .map_err(lopdf_error)?;
            document
                .opt_clone_object_to_new_document(root_id)
                .map_err(lopdf_error)?;
            document
                .new_document
                .get_dictionary_mut(root_id)
                .context("malformed PDF: catalog is not a dictionary")?
                .set("Metadata", Object::Reference(stream_id));
        }
    }
    Ok(())
}

fn lopdf_error(error: lopdf::Error) -> anyhow::Error {
    anyhow!("cannot update PDF objects: {error}")
}

fn apply_full(
    document: &mut Document,
    root_id: ObjectId,
    info_location: InfoLocation,
    info: Dictionary,
    metadata_location: MetadataLocation,
    packet: Vec<u8>,
) -> Result<()> {
    match info_location {
        InfoLocation::Missing => {
            let id = document
                .try_add_object(Object::Dictionary(info))
                .map_err(lopdf_error)?;
            document.trailer.set("Info", Object::Reference(id));
        }
        InfoLocation::Direct => {
            document.trailer.set("Info", Object::Dictionary(info));
        }
        InfoLocation::Reference(id) => {
            *document
                .get_dictionary_mut(id)
                .map_err(|error| anyhow!("malformed PDF: invalid Info dictionary: {error}"))? =
                info;
        }
    }
    match metadata_location {
        MetadataLocation::Reference(id) => {
            let stream = document
                .get_object_mut(id)
                .map_err(|error| anyhow!("malformed PDF: invalid Metadata reference: {error}"))?
                .as_stream_mut()
                .map_err(|_| anyhow!("malformed PDF: Metadata is not a stream"))?;
            set_metadata_stream(stream, packet);
        }
        MetadataLocation::Missing => {
            let stream_id = document
                .try_add_object(Object::Stream(metadata_stream(packet)))
                .map_err(lopdf_error)?;
            document
                .get_dictionary_mut(root_id)
                .context("malformed PDF: catalog is not a dictionary")?
                .set("Metadata", Object::Reference(stream_id));
        }
    }
    // One fresh cross-reference section replaces the damaged one.
    document.trailer.remove(b"Prev");
    document.trailer.remove(b"XRefStm");
    Ok(())
}

fn save_full(document: &mut Document, target: &Path) -> Result<()> {
    let mut writer = BufWriter::new(
        std::fs::File::create(target)
            .with_context(|| format!("cannot create {}", target.display()))?,
    );
    let result = (|| -> Result<()> {
        document
            .save_to(&mut writer)
            .map_err(|error| anyhow!("cannot write {}: {error}", target.display()))?;
        writer
            .flush()
            .map_err(|error| anyhow!("cannot write {}: {error}", target.display()))
    })();
    finish_target(result, target)
}

fn validate_rewritten(target: &Path, expected_pages: usize, source: &Path) -> Result<()> {
    let result = (|| -> Result<()> {
        let bytes = std::fs::read(target)
            .with_context(|| format!("cannot read repaired PDF {}", target.display()))?;
        validate_eof(&bytes, target)?;
        let document = Document::load_mem(&bytes)
            .map_err(|error| anyhow!("repaired PDF {} is unreadable: {error}", target.display()))?;
        if document.xref_recovery.is_some() || document.xref_start == 0 {
            bail!(
                "repaired PDF {} still has a damaged cross-reference table",
                target.display()
            );
        }
        if document.get_pages().len() != expected_pages {
            bail!(
                "repaired PDF {} changed page count ({} instead of {expected_pages})",
                target.display(),
                document.get_pages().len()
            );
        }
        validate_document(&document, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(target);
    }
    result.map_err(|error| error.context(format!("cannot repair damaged PDF {}", source.display())))
}

fn save_incremental(document: &mut IncrementalDocument, target: &Path) -> Result<()> {
    let mut writer = BufWriter::new(
        std::fs::File::create(target)
            .with_context(|| format!("cannot create {}", target.display()))?,
    );
    let result = (|| -> Result<()> {
        document
            .save_to(&mut writer)
            .map_err(|error| anyhow!("cannot write {}: {error}", target.display()))?;
        writer
            .flush()
            .map_err(|error| anyhow!("cannot write {}: {error}", target.display()))
    })();
    finish_target(result, target)
}

fn finish_target(result: Result<()>, target: &Path) -> Result<()> {
    if result.is_err() {
        let _ = std::fs::remove_file(target);
    }
    result
}

fn xmp_packet(book: &Book, existing: Option<&[u8]>) -> Result<Vec<u8>> {
    let fragment = xmp_fragment(book);
    let packet = match existing {
        None => format!(
            "{XMP_HEADER}<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n  <rdf:RDF xmlns:rdf=\"{RDF_NS}\">\n{fragment}  </rdf:RDF>\n</x:xmpmeta>{XMP_FOOTER}"
        ),
        Some(bytes) => merge_xmp(bytes, &fragment)?,
    };
    Ok(packet.into_bytes())
}

fn xml(value: &str) -> String {
    let clean: String = value
        .chars()
        .filter(|ch| {
            matches!(ch, '\t' | '\n' | '\r')
                || (*ch >= '\u{20}' && *ch != '\u{7f}' && *ch != '\u{fffe}' && *ch != '\u{ffff}')
        })
        .collect();
    super::escape(&clean)
}

fn xmp_fragment(book: &Book) -> String {
    let mut out = String::new();

    if !book.title.is_empty()
        || !book.comments.is_empty()
        || !book.authors.is_empty()
        || !book.tags.is_empty()
        || !book.publisher.is_empty()
        || !book.pubdate.is_empty()
        || !book.languages.is_empty()
        || !book.identifiers.is_empty()
    {
        out.push_str(&format!(
            "    <rdf:Description xmlns:rdf=\"{RDF_NS}\" xmlns:dc=\"{DC_NS}\" rdf:about=\"\">\n"
        ));
        if !book.title.is_empty() {
            out.push_str(
                "      <dc:title>\n        <rdf:Alt>\n          <rdf:li xml:lang=\"x-default\">",
            );
            out.push_str(&xml(&book.title));
            out.push_str("</rdf:li>\n        </rdf:Alt>\n      </dc:title>\n");
        }
        if !book.comments.is_empty() {
            out.push_str("      <dc:description>\n        <rdf:Alt>\n          <rdf:li xml:lang=\"x-default\">");
            out.push_str(&xml(&book.comments));
            out.push_str("</rdf:li>\n        </rdf:Alt>\n      </dc:description>\n");
        }
        if !book.authors.is_empty() {
            out.push_str("      <dc:creator>\n        <rdf:Seq>\n");
            for author in &book.authors {
                out.push_str("          <rdf:li>");
                out.push_str(&xml(author));
                out.push_str("</rdf:li>\n");
            }
            out.push_str("        </rdf:Seq>\n      </dc:creator>\n");
        }
        if !book.tags.is_empty() {
            out.push_str("      <dc:subject>\n        <rdf:Bag>\n");
            for tag in &book.tags {
                out.push_str("          <rdf:li>");
                out.push_str(&xml(tag));
                out.push_str("</rdf:li>\n");
            }
            out.push_str("        </rdf:Bag>\n      </dc:subject>\n");
        }
        if !book.publisher.is_empty() {
            out.push_str("      <dc:publisher>\n        <rdf:Bag>\n          <rdf:li>");
            out.push_str(&xml(&book.publisher));
            out.push_str("</rdf:li>\n        </rdf:Bag>\n      </dc:publisher>\n");
        }
        if !book.pubdate.is_empty() {
            out.push_str("      <dc:date>\n        <rdf:Seq>\n          <rdf:li>");
            out.push_str(&xml(&book.pubdate));
            out.push_str("</rdf:li>\n        </rdf:Seq>\n      </dc:date>\n");
        }
        if !book.languages.is_empty() {
            out.push_str("      <dc:language>\n        <rdf:Bag>\n");
            for language in &book.languages {
                out.push_str("          <rdf:li>");
                out.push_str(&xml(language));
                out.push_str("</rdf:li>\n");
            }
            out.push_str("        </rdf:Bag>\n      </dc:language>\n");
        }
        let identifiers: Vec<_> = book
            .identifiers
            .iter()
            .filter(|(scheme, value)| !scheme.is_empty() && !value.is_empty())
            .collect();
        if !identifiers.is_empty() {
            out.push_str("      <dc:identifier>\n        <rdf:Bag>\n");
            for (_, value) in &identifiers {
                out.push_str("          <rdf:li>");
                out.push_str(&xml(value));
                out.push_str("</rdf:li>\n");
            }
            out.push_str("        </rdf:Bag>\n      </dc:identifier>\n");
        }
        out.push_str("    </rdf:Description>\n");
    }

    let metadata_date = if !book.modified.is_empty() {
        &book.modified
    } else {
        &book.timestamp
    };
    let identifiers: Vec<_> = book
        .identifiers
        .iter()
        .filter(|(scheme, value)| !scheme.is_empty() && !value.is_empty())
        .collect();
    if !identifiers.is_empty() || !metadata_date.is_empty() {
        out.push_str(&format!(
            "    <rdf:Description xmlns:rdf=\"{RDF_NS}\" xmlns:xmp=\"{XMP_NS}\" xmlns:xmpidq=\"http://ns.adobe.com/xmp/Identifier/qual/1.0/\" rdf:about=\"\">\n"
        ));
        if !identifiers.is_empty() {
            out.push_str("      <xmp:Identifier>\n        <rdf:Bag>\n");
            for (scheme, value) in &identifiers {
                out.push_str(
                    "          <rdf:li rdf:parseType=\"Resource\">\n            <xmpidq:Scheme>",
                );
                out.push_str(&xml(scheme));
                out.push_str("</xmpidq:Scheme>\n            <rdf:value>");
                out.push_str(&xml(value));
                out.push_str("</rdf:value>\n          </rdf:li>\n");
            }
            out.push_str("        </rdf:Bag>\n      </xmp:Identifier>\n");
        }
        if !metadata_date.is_empty() {
            out.push_str("      <xmp:MetadataDate>");
            out.push_str(&xml(metadata_date));
            out.push_str("</xmp:MetadataDate>\n");
        }
        out.push_str("    </rdf:Description>\n");
    }

    let isbn = book
        .identifiers
        .iter()
        .find(|(scheme, value)| scheme.eq_ignore_ascii_case("isbn") && !value.is_empty())
        .map(|(_, value)| value);
    let doi = book
        .identifiers
        .iter()
        .find(|(scheme, value)| scheme.eq_ignore_ascii_case("doi") && !value.is_empty())
        .map(|(_, value)| value);
    if isbn.is_some() || doi.is_some() {
        out.push_str(&format!(
            "    <rdf:Description xmlns:rdf=\"{RDF_NS}\" xmlns:prism=\"{PRISM_NS}\" rdf:about=\"\">\n"
        ));
        if let Some(isbn) = isbn {
            out.push_str("      <prism:isbn>");
            out.push_str(&xml(isbn));
            out.push_str("</prism:isbn>\n");
        }
        if let Some(doi) = doi {
            out.push_str("      <prism:doi>");
            out.push_str(&xml(doi));
            out.push_str("</prism:doi>\n");
        }
        out.push_str("    </rdf:Description>\n");
        out.push_str(&format!(
            "    <rdf:Description xmlns:rdf=\"{RDF_NS}\" xmlns:pdfx=\"{PDFX_NS}\" rdf:about=\"\">\n"
        ));
        if let Some(isbn) = isbn {
            out.push_str("      <pdfx:isbn>");
            out.push_str(&xml(isbn));
            out.push_str("</pdfx:isbn>\n");
        }
        if let Some(doi) = doi {
            out.push_str("      <pdfx:doi>");
            out.push_str(&xml(doi));
            out.push_str("</pdfx:doi>\n");
        }
        out.push_str("    </rdf:Description>\n");
    }

    if book.rating > 0
        || !book.series.is_empty()
        || !book.timestamp.is_empty()
        || !book.title_sort.is_empty()
        || !book.author_sort.is_empty()
    {
        out.push_str(&format!(
            "    <rdf:Description xmlns:rdf=\"{RDF_NS}\" xmlns:calibre=\"{CALIBRE_NS}\" xmlns:calibreSI=\"http://calibre-ebook.com/xmp-namespace-series-index\" xmlns:calibreCC=\"http://calibre-ebook.com/xmp-namespace-custom-columns\" rdf:about=\"\">\n"
        ));
        if book.rating > 0 {
            out.push_str("      <calibre:rating>");
            out.push_str(&book.rating.to_string());
            out.push_str("</calibre:rating>\n");
        }
        if !book.series.is_empty() {
            out.push_str("      <calibre:series rdf:parseType=\"Resource\">\n        <rdf:value>");
            out.push_str(&xml(&book.series));
            out.push_str("</rdf:value>\n        <calibreSI:series_index>");
            out.push_str(&format!("{:.2}", book.series_index));
            out.push_str("</calibreSI:series_index>\n      </calibre:series>\n");
        }
        if !book.timestamp.is_empty() {
            out.push_str("      <calibre:timestamp>");
            out.push_str(&xml(&book.timestamp));
            out.push_str("</calibre:timestamp>\n");
        }
        if !book.title_sort.is_empty() {
            out.push_str("      <calibre:title_sort>");
            out.push_str(&xml(&book.title_sort));
            out.push_str("</calibre:title_sort>\n");
        }
        if !book.author_sort.is_empty() {
            out.push_str("      <calibre:author_sort>");
            out.push_str(&xml(&book.author_sort));
            out.push_str("</calibre:author_sort>\n");
        }
        out.push_str("    </rdf:Description>\n");
    }

    out
}

fn merge_xmp(existing: &[u8], fragment: &str) -> Result<String> {
    let text = std::str::from_utf8(existing)
        .map_err(|_| anyhow!("malformed XMP metadata: not valid UTF-8"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = NsReader::from_str(text);
    let mut writer = Writer::new(Vec::with_capacity(text.len() + fragment.len() + 128));
    writer
        .get_mut()
        .write_all(XMP_HEADER.as_bytes())
        .context("cannot build XMP packet")?;

    let mut stack: Vec<Role> = Vec::new();
    let mut skip_depth = 0usize;
    let mut saw_rdf = false;
    let mut inserted = false;

    loop {
        let event = reader
            .read_event()
            .map_err(|error| anyhow!("malformed XMP metadata: {error}"))?;
        match event {
            Event::Start(start) => {
                let name = resolve_name(&reader, start.name());
                let parent = stack.last().copied().unwrap_or(Role::Other);
                if skip_depth > 0 {
                    skip_depth += 1;
                    stack.push(Role::Other);
                    continue;
                }
                if parent == Role::TopDescription && is_managed_property(&name) {
                    skip_depth = 1;
                    stack.push(Role::Other);
                    continue;
                }
                let role = if is_rdf(&name) {
                    saw_rdf = true;
                    Role::Rdf
                } else if parent == Role::Rdf && is_description(&name) {
                    Role::TopDescription
                } else {
                    Role::Other
                };
                if role == Role::TopDescription {
                    let filtered = filter_attributes(&reader, &start)?;
                    writer
                        .write_event(Event::Start(filtered))
                        .context("cannot build XMP packet")?;
                } else {
                    writer
                        .write_event(Event::Start(start))
                        .context("cannot build XMP packet")?;
                }
                stack.push(role);
            }
            Event::Empty(start) => {
                if skip_depth > 0 {
                    continue;
                }
                let name = resolve_name(&reader, start.name());
                let parent = stack.last().copied().unwrap_or(Role::Other);
                if parent == Role::TopDescription && is_managed_property(&name) {
                    continue;
                }
                if is_rdf(&name) && !inserted {
                    saw_rdf = true;
                    let qname = start.name().0.to_owned();
                    writer
                        .write_event(Event::Start(start))
                        .context("cannot build XMP packet")?;
                    writer
                        .get_mut()
                        .write_all(fragment.as_bytes())
                        .context("cannot build XMP packet")?;
                    writer
                        .write_event(Event::End(BytesEnd::new(qname)))
                        .context("cannot build XMP packet")?;
                    inserted = true;
                } else if parent == Role::Rdf && is_description(&name) {
                    let filtered = filter_attributes(&reader, &start)?;
                    writer
                        .write_event(Event::Empty(filtered))
                        .context("cannot build XMP packet")?;
                } else {
                    writer
                        .write_event(Event::Empty(start))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::End(end) => {
                let role = stack.pop().unwrap_or(Role::Other);
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                if role == Role::Rdf && !inserted {
                    writer
                        .get_mut()
                        .write_all(fragment.as_bytes())
                        .context("cannot build XMP packet")?;
                    inserted = true;
                }
                writer
                    .write_event(Event::End(end))
                    .context("cannot build XMP packet")?;
            }
            Event::Decl(_) => {}
            Event::PI(pi) => {
                if skip_depth == 0 && pi.target() != "xpacket" {
                    writer
                        .write_event(Event::PI(pi))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::Text(text) => {
                if skip_depth == 0 {
                    writer
                        .write_event(Event::Text(text))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::CData(data) => {
                if skip_depth == 0 {
                    writer
                        .write_event(Event::CData(data))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::Comment(comment) => {
                if skip_depth == 0 {
                    writer
                        .write_event(Event::Comment(comment))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::GeneralRef(reference) => {
                if skip_depth == 0 {
                    writer
                        .write_event(Event::GeneralRef(reference))
                        .context("cannot build XMP packet")?;
                }
            }
            Event::DocType(_) => {
                if skip_depth == 0 {
                    bail!("malformed XMP metadata: DOCTYPE is not allowed");
                }
            }
            Event::Eof => break,
        }
    }
    if !saw_rdf || !inserted || !stack.is_empty() {
        bail!("malformed XMP metadata: incomplete rdf:RDF document");
    }
    writer
        .get_mut()
        .write_all(XMP_FOOTER.as_bytes())
        .context("cannot build XMP packet")?;
    String::from_utf8(writer.into_inner())
        .map_err(|_| anyhow!("cannot build XMP packet: invalid UTF-8"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Other,
    Rdf,
    TopDescription,
}

fn resolve_name(reader: &NsReader<&[u8]>, name: QName<'_>) -> (Option<String>, String) {
    let (resolved, local) = reader.resolver().resolve_element(name);
    let namespace = match resolved {
        ResolveResult::Bound(namespace) => Some(namespace.into_inner().to_owned()),
        _ => None,
    };
    (namespace, local.into_inner().to_owned())
}

fn is_rdf(name: &(Option<String>, String)) -> bool {
    name.0.as_deref() == Some(RDF_NS) && name.1 == "RDF"
}

fn is_description(name: &(Option<String>, String)) -> bool {
    name.0.as_deref() == Some(RDF_NS) && name.1 == "Description"
}

fn is_managed_property(name: &(Option<String>, String)) -> bool {
    let (namespace, local) = (name.0.as_deref(), name.1.as_str());
    match namespace {
        Some(DC_NS) => matches!(
            local,
            "title"
                | "creator"
                | "date"
                | "description"
                | "language"
                | "publisher"
                | "subject"
                | "identifier"
        ),
        Some(XMP_NS) => matches!(local, "Identifier" | "MetadataDate"),
        Some(CALIBRE_NS) => matches!(
            local,
            "rating" | "series" | "timestamp" | "title_sort" | "author_sort"
        ),
        Some(PRISM_NS) | Some(PDFX_NS) => matches!(local, "isbn" | "url" | "doi"),
        _ => false,
    }
}

fn filter_attributes(
    reader: &NsReader<&[u8]>,
    start: &BytesStart<'_>,
) -> Result<BytesStart<'static>> {
    let mut filtered = BytesStart::new(start.name().0.to_owned());
    for attribute in start.attributes() {
        let attribute = attribute.context("malformed XMP metadata: invalid attribute")?;
        let managed = match reader.resolver().resolve_attribute(attribute.key).0 {
            ResolveResult::Bound(namespace) => is_managed_property(&(
                Some(namespace.into_inner().to_owned()),
                attribute.key.local_name().into_inner().to_owned(),
            )),
            _ => false,
        };
        if !managed {
            let decoded = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .context("malformed XMP metadata: invalid attribute value")?;
            let escaped = super::escape(&decoded);
            filtered.push_attribute(Attribute {
                key: attribute.key,
                value: Cow::Owned(escaped),
            });
        }
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{EncryptionState, EncryptionVersion, Permissions, dictionary};
    use std::path::PathBuf;

    const OLD_XMP: &str = r#"<?xpacket begin="\u{feff}" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:xmpidq="http://ns.adobe.com/xmp/Identifier/qual/1.0/" xmlns:pdf="http://ns.adobe.com/pdf/1.3/" rdf:about="" pdf:Trapped="False">
      <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Old Title</rdf:li></rdf:Alt></dc:title>
      <dc:creator><rdf:Seq><rdf:li>Old Author</rdf:li></rdf:Seq></dc:creator>
      <xmp:CreateDate>2010-11-11T21:31:17+02:00</xmp:CreateDate>
      <xmp:Identifier><rdf:Bag><rdf:li rdf:parseType="Resource"><xmpidq:Scheme>old</xmpidq:Scheme><rdf:value>old-id</rdf:value></rdf:li></rdf:Bag></xmp:Identifier>
      <pdf:Producer>Old PDF Producer</pdf:Producer>
    </rdf:Description>
    <rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:calibre="http://calibre-ebook.com/xmp-namespace" rdf:about="" dc:title="Old Attr Title">
      <calibre:title_sort>Old Sort</calibre:title_sort>
      <calibre:custom_note>keep me</calibre:custom_note>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

    const PAGE_TEXT: &[u8] = b"BT /F1 12 Tf (Original page text) Tj ET";

    fn sample_book() -> Book {
        Book {
            id: 7,
            title: "Café & <Co>".to_owned(),
            title_sort: "Cafe and Co".to_owned(),
            author_sort: "Doe, Jane & Roe, Richard".to_owned(),
            uuid: "11111111-2222-3333-4444-555555555555".to_owned(),
            pubdate: "2020-02-03T00:00:00Z".to_owned(),
            timestamp: "2020-01-02T03:04:05+00:00".to_owned(),
            modified: "2020-06-07T08:09:10+00:00".to_owned(),
            comments: "A <remark> & more".to_owned(),
            publisher: "Pub & Co".to_owned(),
            series: "Series <One>".to_owned(),
            series_index: 2.5,
            rating: 8,
            authors: vec!["Jane Doe".to_owned(), "Richard Roe".to_owned()],
            tags: vec!["Ficción".to_owned(), "Sci & Fi".to_owned()],
            languages: vec!["en".to_owned(), "id".to_owned()],
            identifiers: vec![
                ("isbn".to_owned(), "9781234567890".to_owned()),
                ("doi".to_owned(), "10.1000/xyz".to_owned()),
                ("pub-id".to_owned(), "urn:uuid:abc".to_owned()),
            ],
            ..Book::default()
        }
    }

    fn sample_pdf(path: &Path, info: Option<Dictionary>, xmp: Option<&str>, table: bool) {
        let mut document = Document::with_version("1.7");
        if table {
            document.reference_table.cross_reference_type =
                lopdf::xref::XrefType::CrossReferenceTable;
        }
        let pages_id = document.new_object_id();
        let contents = document.add_object(Stream::new(Dictionary::new(), PAGE_TEXT.to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => contents,
        });
        document.set_object(
            pages_id,
            dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            },
        );
        let mut catalog = dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        };
        if let Some(xmp) = xmp {
            let mut stream = Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                xmp.as_bytes().to_vec(),
            );
            stream.allows_compression = false;
            let metadata_id = document.add_object(stream);
            catalog.set("Metadata", Object::Reference(metadata_id));
        }
        let catalog_id = document.add_object(catalog);
        document.trailer.set("Root", catalog_id);
        if let Some(info) = info {
            let info_id = document.add_object(info);
            document.trailer.set("Info", info_id);
        }
        document.save(path).unwrap();
    }

    fn encrypted_sample(path: &Path, user_password: &str) {
        let mut document = Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let contents = document.add_object(Stream::new(Dictionary::new(), PAGE_TEXT.to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => contents,
        });
        document.set_object(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let id = Object::string_literal(b"0123456789abcdef".to_vec());
        document.trailer.set("ID", vec![id.clone(), id]);
        let state = EncryptionState::try_from(EncryptionVersion::V2 {
            document: &document,
            owner_password: "owner",
            user_password,
            key_length: 128,
            permissions: Permissions::all(),
        })
        .unwrap();
        document.encrypt(&state).unwrap();
        document.save(path).unwrap();
    }

    fn target_path(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        dir.path().join(name)
    }

    fn info_string(document: &Document, key: &[u8]) -> String {
        let info = match document.trailer.get(b"Info").unwrap() {
            Object::Reference(id) => document.get_dictionary(*id).unwrap(),
            Object::Dictionary(dict) => dict,
            other => panic!("unexpected Info object: {other:?}"),
        };
        lopdf::decode_text_string(info.get(key).unwrap()).unwrap()
    }

    fn xmp_text(document: &Document) -> String {
        let catalog = document.catalog().unwrap();
        let id = catalog.get(b"Metadata").unwrap().as_reference().unwrap();
        let stream = document.get_object(id).unwrap().as_stream().unwrap();
        String::from_utf8(stream.decompressed_content().unwrap()).unwrap()
    }

    fn page_text(document: &Document) -> Vec<u8> {
        let (_, page_id) = document.get_pages().into_iter().next().unwrap();
        document
            .get_page_contents(page_id)
            .into_iter()
            .flat_map(|id| {
                document
                    .get_object(id)
                    .unwrap()
                    .as_stream()
                    .unwrap()
                    .content
                    .clone()
            })
            .collect()
    }

    fn old_info() -> Dictionary {
        dictionary! {
            "Title" => Object::String(b"Old Title".to_vec(), lopdf::StringFormat::Literal),
            "Author" => Object::String(b"Old Author".to_vec(), lopdf::StringFormat::Literal),
            "Keywords" => Object::String(b"Old Keywords".to_vec(), lopdf::StringFormat::Literal),
            "Subject" => Object::String(b"Keep Subject".to_vec(), lopdf::StringFormat::Literal),
            "Producer" => Object::String(b"Keep Producer".to_vec(), lopdf::StringFormat::Literal),
            "Custom" => Object::String(b"Keep Custom".to_vec(), lopdf::StringFormat::Literal),
            "ModDate" => Object::String(b"D:20100101000000Z".to_vec(), lopdf::StringFormat::Literal),
        }
    }

    #[test]
    fn roundtrip_embeds_metadata_incrementally_and_preserves_pages() {
        let dir = tempfile::tempdir().unwrap();
        let source = target_path(&dir, "source.pdf");
        let target = target_path(&dir, "target.pdf");
        let again = target_path(&dir, "again.pdf");
        sample_pdf(&source, Some(old_info()), Some(OLD_XMP), false);
        let original = std::fs::read(&source).unwrap();

        let book = sample_book();
        write(&source, &target, &book).unwrap();
        let output = std::fs::read(&target).unwrap();
        assert!(
            output.starts_with(&original),
            "valid xref must use the incremental writer"
        );

        let document = Document::load(&target).unwrap();
        assert_eq!(document.get_pages().len(), 1);
        assert_eq!(page_text(&document), PAGE_TEXT);
        assert_eq!(info_string(&document, b"Title"), book.title);
        assert_eq!(info_string(&document, b"Author"), "Jane Doe & Richard Roe");
        assert_eq!(info_string(&document, b"Keywords"), "Ficción, Sci & Fi");
        assert_eq!(info_string(&document, b"Subject"), "Keep Subject");
        assert_eq!(info_string(&document, b"Producer"), "Keep Producer");
        assert_eq!(info_string(&document, b"Custom"), "Keep Custom");
        assert_eq!(info_string(&document, b"ModDate"), "D:20100101000000Z");

        let xmp = xmp_text(&document);
        for expected in [
            "<dc:title>",
            "Café &amp; &lt;Co&gt;",
            "A &lt;remark&gt; &amp; more",
            "<dc:creator>",
            "Jane Doe",
            "Richard Roe",
            "<dc:subject>",
            "Ficción",
            "Sci &amp; Fi",
            "<dc:publisher>",
            "Pub &amp; Co",
            "<dc:date>",
            "2020-02-03T00:00:00Z",
            "<dc:language>",
            "<rdf:li>id</rdf:li>",
            "<xmpidq:Scheme>isbn</xmpidq:Scheme>",
            "<rdf:value>9781234567890</rdf:value>",
            "<xmpidq:Scheme>doi</xmpidq:Scheme>",
            "<xmpidq:Scheme>pub-id</xmpidq:Scheme>",
            "<prism:isbn>9781234567890</prism:isbn>",
            "<pdfx:doi>10.1000/xyz</pdfx:doi>",
            "<calibre:series rdf:parseType=\"Resource\">",
            "Series &lt;One&gt;",
            "<calibreSI:series_index>2.50</calibreSI:series_index>",
            "<calibre:rating>8</calibre:rating>",
            "<calibre:timestamp>2020-01-02T03:04:05+00:00</calibre:timestamp>",
            "<calibre:title_sort>Cafe and Co</calibre:title_sort>",
            "<calibre:author_sort>Doe, Jane &amp; Roe, Richard</calibre:author_sort>",
            "<xmp:MetadataDate>2020-06-07T08:09:10+00:00</xmp:MetadataDate>",
            "2010-11-11T21:31:17+02:00",
            "Old PDF Producer",
            "keep me",
            "pdf:Trapped=\"False\"",
        ] {
            assert!(xmp.contains(expected), "missing {expected:?} in:\n{xmp}");
        }
        for gone in [
            "Old Title",
            "Old Author",
            "Old Attr Title",
            "old-id",
            "Old Sort",
            "<xmpidq:Scheme>old</xmpidq:Scheme>",
        ] {
            assert!(!xmp.contains(gone), "stale {gone:?} survived in:\n{xmp}");
        }

        let meta = crate::meta::pdf(&target).unwrap();
        assert_eq!(meta.title, book.title);
        assert_eq!(meta.description, book.comments);
        assert_eq!(meta.publisher, book.publisher);
        assert_eq!(meta.pubdate, "2020-02-03");

        write(&source, &again, &book).unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), output);
    }

    #[test]
    fn roundtrip_classic_xref_table_and_missing_info_and_xmp() {
        let dir = tempfile::tempdir().unwrap();
        let source = target_path(&dir, "source.pdf");
        let target = target_path(&dir, "target.pdf");
        sample_pdf(&source, None, None, true);
        let original = std::fs::read(&source).unwrap();

        let mut book = sample_book();
        book.comments.clear();
        book.publisher.clear();
        book.pubdate.clear();
        book.languages.clear();
        book.identifiers.clear();
        book.series.clear();
        book.rating = 0;
        write(&source, &target, &book).unwrap();
        let output = std::fs::read(&target).unwrap();
        assert!(output.starts_with(&original));

        let document = Document::load(&target).unwrap();
        assert_eq!(page_text(&document), PAGE_TEXT);
        assert_eq!(info_string(&document, b"Title"), book.title);
        assert_eq!(info_string(&document, b"Author"), "Jane Doe & Richard Roe");
        let xmp = xmp_text(&document);
        assert!(xmp.contains("<dc:title>"));
        assert!(xmp.contains("<calibre:title_sort>Cafe and Co</calibre:title_sort>"));
        assert!(!xmp.contains("dc:description"));
        assert!(!xmp.contains("calibre:series"));
        assert!(!xmp.contains("calibre:rating"));
        assert!(!xmp.contains("xmp:Identifier"));
        assert!(xmp.contains("<xmp:MetadataDate>2020-06-07T08:09:10+00:00</xmp:MetadataDate>"));
    }

    #[test]
    fn owner_password_only_pdfs_are_updated_and_keep_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let source = target_path(&dir, "encrypted.pdf");
        let target = target_path(&dir, "target.pdf");
        encrypted_sample(&source, "");
        let book = sample_book();

        write(&source, &target, &book).unwrap();
        let output = Document::load(&target).unwrap();
        assert!(output.was_encrypted(), "output must keep the encryption");
        assert_eq!(page_text(&output), PAGE_TEXT);
        assert_eq!(info_string(&output, b"Title"), book.title);
    }

    #[test]
    fn refuses_encrypted_pdfs_that_need_a_user_password() {
        let dir = tempfile::tempdir().unwrap();
        let source = target_path(&dir, "secret.pdf");
        let target = target_path(&dir, "target.pdf");
        encrypted_sample(&source, "secret");
        let error = write(&source, &target, &sample_book()).unwrap_err();
        assert!(error.to_string().contains("encrypted"), "{error:#}");
        assert!(!target.exists());
    }

    #[test]
    fn refuses_malformed_pdfs_without_creating_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_path(&dir, "target.pdf");
        let book = sample_book();

        let garbage = target_path(&dir, "garbage.pdf");
        std::fs::write(&garbage, b"not a pdf at all").unwrap();
        let error = write(&garbage, &target, &book).unwrap_err();
        assert!(error.to_string().contains("malformed"), "{error:#}");
        assert!(!target.exists());

        let truncated = target_path(&dir, "truncated.pdf");
        std::fs::write(&truncated, b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog").unwrap();
        let error = write(&truncated, &target, &book).unwrap_err();
        assert!(error.to_string().contains("malformed"), "{error:#}");
        assert!(!target.exists());

        let no_catalog = target_path(&dir, "no-catalog.pdf");
        let mut document = Document::with_version("1.7");
        document.save(&no_catalog).unwrap();
        let error = write(&no_catalog, &target, &book).unwrap_err();
        assert!(error.to_string().contains("malformed"), "{error:#}");
        assert!(!target.exists());
    }

    #[test]
    fn refuses_truncated_recovered_and_dangling_content_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_path(&dir, "target.pdf");
        let book = sample_book();

        let source = target_path(&dir, "source.pdf");
        sample_pdf(&source, None, None, true);
        let complete = std::fs::read(&source).unwrap();
        let truncated = target_path(&dir, "truncated.pdf");
        std::fs::write(&truncated, &complete[..complete.len() - 8]).unwrap();
        let error = write(&truncated, &target, &book).unwrap_err();
        assert!(error.to_string().contains("EOF"), "{error:#}");
        assert!(!target.exists());

        let broken_xref = target_path(&dir, "broken-xref.pdf");
        let mut damaged = complete.clone();
        let marker = damaged
            .windows(b"startxref".len())
            .rposition(|window| window == b"startxref")
            .unwrap();
        let digits = marker + b"startxref".len();
        let first_digit = damaged[digits..]
            .iter()
            .position(u8::is_ascii_digit)
            .unwrap()
            + digits;
        damaged[first_digit] = b'9';
        std::fs::write(&broken_xref, damaged).unwrap();
        write(&broken_xref, &target, &book).unwrap();
        let repaired = Document::load(&target).unwrap();
        assert!(repaired.xref_recovery.is_none());
        assert_eq!(repaired.get_pages().len(), 1);
        assert_eq!(info_string(&repaired, b"Title"), book.title);
        std::fs::remove_file(&target).unwrap();

        let dangling = target_path(&dir, "dangling.pdf");
        let mut document = Document::with_version("1.7");
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => Object::Reference((999, 0)),
        });
        document.set_object(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
        );
        let catalog_id =
            document.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        document.trailer.set("Root", catalog_id);
        document.save(&dangling).unwrap();
        let error = write(&dangling, &target, &book).unwrap_err();
        assert!(error.to_string().contains("content reference"), "{error:#}");
        assert!(!target.exists());
    }

    #[test]
    fn rejects_incomplete_xmp_and_escapes_retained_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_path(&dir, "target.pdf");
        let book = sample_book();

        let source = target_path(&dir, "incomplete-xmp.pdf");
        let incomplete = OLD_XMP.replace("</x:xmpmeta>", "");
        sample_pdf(&source, None, Some(&incomplete), true);
        let error = write(&source, &target, &book).unwrap_err();
        assert!(error.to_string().contains("incomplete"), "{error:#}");
        assert!(!target.exists());

        let quoted = OLD_XMP.replace(
            "pdf:Trapped=\"False\"",
            "pdf:Custom='A \"quoted\" value &amp; more'",
        );
        sample_pdf(&source, None, Some(&quoted), true);
        write(&source, &target, &book).unwrap();
        let document = Document::load(&target).unwrap();
        let xmp = xmp_text(&document);
        assert!(
            xmp.contains("pdf:Custom=\"A &quot;quoted&quot; value &amp; more\""),
            "{xmp}"
        );
        let mut reader = quick_xml::Reader::from_str(&xmp);
        loop {
            match reader.read_event() {
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(error) => panic!("written XMP is malformed: {error}\n{xmp}"),
            }
        }
    }
}

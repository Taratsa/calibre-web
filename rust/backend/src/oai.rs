//! OAI-PMH 2.0 (`/oai`) with the mandatory `oai_dc` metadata format.
//!
//! The repository is derived from Calibre's `metadata.db`; nothing is stored for OAI. Records are the books the
//! anonymous guest may see (guest language and tag filters), datestamps are Calibre's `last_modified`, and deletions
//! are not tracked (`deletedRecord=no`): Calibre is the source of truth and a deleted book simply stops being listed.
//!
//! Supported verbs: Identify, ListMetadataFormats, ListSets (`noSetHierarchy`), GetRecord, ListIdentifiers and
//! ListRecords, with `from`/`until` and stateless resumption tokens.

use crate::opds::{Book, Refuse, atom_time};
use crate::settings;
use crate::{AppState, library};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{NaiveDate, NaiveDateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use std::path::Path;
use std::sync::Arc;

const PROTOCOL: &str = "http://www.openarchives.org/OAI/2.0/";
const OAI_DC: &str = "http://www.openarchives.org/OAI/2.0/oai_dc/";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const SCHEMA: &str = "http://www.openarchives.org/OAI/2.0/";
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";
const REPOSITORY_ID: &str = "pustaka.taratsa.id";
/// Records per response. A token continues the same query at the next offset.
const PAGE_SIZE: i64 = 100;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/oai", get(handle_get).post(handle_post))
        .route("/oai/", get(handle_get).post(handle_post))
}

async fn handle_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let pairs = form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    respond(state, headers, pairs).await
}

async fn handle_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let pairs = form_urlencoded::parse(&body).into_owned().collect();
    respond(state, headers, pairs).await
}

async fn respond(
    state: Arc<AppState>,
    headers: HeaderMap,
    pairs: Vec<(String, String)>,
) -> Response {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("oai settings unavailable: {error}");
            return unavailable();
        }
    };
    // The guest's restricted column is a visibility rule this endpoint cannot model; refuse rather than leak.
    if settings.restricted_column != 0 {
        return unavailable();
    }
    let base_url = base_url(&headers);
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let repository_name = repository_name(&settings.title);
    let admin_email = std::env::var("OAI_ADMIN_EMAIL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "redaksi@taratsa.id".to_owned());
    let app_db = state.app_db.clone();
    let metadata_db = settings.metadata_db();
    let result = tokio::task::spawn_blocking(move || {
        serve(
            &app_db,
            &metadata_db,
            RequestArgs::parse(pairs),
            &now,
            &base_url,
            &repository_name,
            &admin_email,
        )
    })
    .await;
    let body = match result {
        Ok(Ok(body)) => body,
        Ok(Err(Failure::Protocol(code, message))) => {
            tracing::error!("oai protocol error escaped: {code} {message}");
            return unavailable();
        }
        Ok(Err(Failure::Unavailable(error))) => {
            tracing::error!("oai unavailable: {error}");
            return unavailable();
        }
        Err(error) => {
            tracing::error!("oai task failed: {error}");
            return unavailable();
        }
    };
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/xml; charset=utf-8".parse().unwrap(),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}

fn unavailable() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        "The library catalogue is unavailable\n",
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}

fn repository_name(title: &str) -> String {
    match title.trim() {
        "" => "Pustaka Taratsa".to_owned(),
        value => value.to_owned(),
    }
}

/// The absolute repository URL. Behind Caddy the request is plain HTTP, so `X-Forwarded-Proto` supplies the scheme.
fn base_url(headers: &HeaderMap) -> String {
    if let Some(value) = std::env::var("OAI_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
    {
        return value;
    }
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("localhost");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https");
    format!("{scheme}://{host}/oai")
}

/// The site root (the base URL without its `/oai` suffix).
fn site_url(base_url: &str) -> &str {
    base_url.strip_suffix("/oai").unwrap_or(base_url)
}

/// The verb and its arguments as sent, after rejecting unknown or repeated names.
#[derive(Debug, Default)]
struct RequestArgs {
    values: Vec<(String, String)>,
}

impl RequestArgs {
    fn parse(pairs: Vec<(String, String)>) -> Result<Self, Failure> {
        const ALLOWED: [&str; 7] = [
            "verb",
            "identifier",
            "metadataPrefix",
            "from",
            "until",
            "set",
            "resumptionToken",
        ];
        for (name, _) in &pairs {
            if !ALLOWED.contains(&name.as_str()) {
                return Err(protocol("badArgument", format!("Unknown argument: {name}")));
            }
            if pairs.iter().filter(|(other, _)| other == name).count() > 1 {
                return Err(protocol(
                    "badArgument",
                    format!("Repeated argument: {name}"),
                ));
            }
        }
        Ok(RequestArgs { values: pairs })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn verb(&self) -> Option<&str> {
        self.get("verb").filter(|value| !value.is_empty())
    }

    /// `badArgument` when any argument outside `allowed` is present.
    fn only(&self, allowed: &[&str]) -> Result<(), Failure> {
        for (name, _) in &self.values {
            if !allowed.contains(&name.as_str()) {
                return Err(protocol(
                    "badArgument",
                    format!("Argument {name} is not allowed for this verb"),
                ));
            }
        }
        Ok(())
    }

    /// The `<request>` element attributes, in the order they were sent.
    fn attributes(&self) -> String {
        let mut out = String::new();
        for (name, value) in &self.values {
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            escape_into(&mut out, value);
            out.push('"');
        }
        out
    }
}

#[derive(Debug)]
enum Failure {
    Protocol(&'static str, String),
    Unavailable(String),
}

fn protocol(code: &'static str, message: impl Into<String>) -> Failure {
    Failure::Protocol(code, message.into())
}

/// `from`/`until` bounds in Calibre's `YYYY-MM-DD hh:mm:ss` shape.
#[derive(Debug, Default)]
struct Bounds {
    from: Option<String>,
    until: Option<String>,
}

impl Bounds {
    fn encode(&self, offset: i64) -> String {
        let compact = |value: &Option<String>| match value {
            Some(value) => value.replace(['-', ' ', ':'], ""),
            None => "-".to_owned(),
        };
        format!(
            "v1.{offset}.{}.{}",
            compact(&self.from),
            compact(&self.until)
        )
    }

    fn decode(token: &str) -> Option<(i64, Bounds)> {
        let mut parts = token.split('.');
        if parts.next()? != "v1" {
            return None;
        }
        let offset = parts.next()?.parse::<i64>().ok()?;
        if offset <= 0 {
            return None;
        }
        let restore = |value: &str| -> Option<Option<String>> {
            if value == "-" {
                return Some(None);
            }
            if value.len() != 14 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let normalized = format!(
                "{}-{}-{} {}:{}:{}",
                &value[0..4],
                &value[4..6],
                &value[6..8],
                &value[8..10],
                &value[10..12],
                &value[12..14]
            );
            NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S").ok()?;
            Some(Some(normalized))
        };
        let from = restore(parts.next()?)?;
        let until = restore(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some((offset, Bounds { from, until }))
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    app_db: &Path,
    metadata_db: &Path,
    args: Result<RequestArgs, Failure>,
    now: &str,
    base_url: &str,
    repository_name: &str,
    admin_email: &str,
) -> Result<String, Failure> {
    let args = match args {
        Ok(args) => args,
        Err(Failure::Protocol(code, message)) => {
            return Ok(error_response(now, base_url, &message, code, &[]));
        }
        Err(Failure::Unavailable(error)) => return Err(Failure::Unavailable(error)),
    };
    let outcome = dispatch(
        app_db,
        metadata_db,
        &args,
        base_url,
        repository_name,
        admin_email,
    );
    match outcome {
        Ok(body) => Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<OAI-PMH xmlns=\"{PROTOCOL}\" xmlns:xsi=\"{XSI}\" xsi:schemaLocation=\"{SCHEMA} {SCHEMA}OAI-PMH.xsd\">\n  <responseDate>{now}</responseDate>\n  <request{}>{}</request>\n{body}</OAI-PMH>\n",
            args.attributes(),
            escape(base_url)
        )),
        Err(Failure::Protocol(code, message)) => {
            Ok(error_response(now, base_url, &message, code, &args.values))
        }
        Err(Failure::Unavailable(error)) => Err(Failure::Unavailable(error)),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    app_db: &Path,
    metadata_db: &Path,
    args: &RequestArgs,
    base_url: &str,
    repository_name: &str,
    admin_email: &str,
) -> Result<String, Failure> {
    let verb = args
        .verb()
        .ok_or_else(|| protocol("badVerb", "Missing or empty verb"))?;
    match verb {
        "Identify" => {
            args.only(&["verb"])?;
            let earliest = earliest_datestamp(metadata_db)?;
            Ok(identify(base_url, repository_name, admin_email, &earliest))
        }
        "ListMetadataFormats" => {
            args.only(&["verb", "identifier"])?;
            if args.get("identifier").is_some_and(str::is_empty) {
                return Err(protocol("badArgument", "Empty identifier"));
            }
            if let Some(identifier) = args.get("identifier") {
                get_book_for_identifier(app_db, metadata_db, identifier)?;
            }
            Ok(metadata_formats())
        }
        "ListSets" => {
            args.only(&["verb", "resumptionToken"])?;
            if let Some(token) = args.get("resumptionToken")
                && !token.is_empty()
                && Bounds::decode(token).is_none()
            {
                return Err(protocol("badResumptionToken", "Invalid resumption token"));
            }
            Err(protocol(
                "noSetHierarchy",
                "This repository does not support sets",
            ))
        }
        "GetRecord" => {
            args.only(&["verb", "identifier", "metadataPrefix"])?;
            let identifier = args
                .get("identifier")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| protocol("badArgument", "Missing identifier"))?;
            require_oai_dc(args.get("metadataPrefix"))?;
            let (conn, book) = get_book_for_identifier(app_db, metadata_db, identifier)?;
            let record = render_record(&conn, &book, site_url(base_url))?;
            Ok(format!("  <GetRecord>\n{record}  </GetRecord>\n"))
        }
        "ListIdentifiers" | "ListRecords" => {
            let listing = listing(app_db, metadata_db, args)?;
            let mut body = String::new();
            body.push_str(if verb == "ListIdentifiers" {
                "  <ListIdentifiers>\n"
            } else {
                "  <ListRecords>\n"
            });
            for book in &listing.books {
                if verb == "ListIdentifiers" {
                    body.push_str(&header(book));
                } else {
                    body.push_str(&render_record(&listing.conn, book, site_url(base_url))?);
                }
            }
            if let Some(token) = &listing.token {
                body.push_str(&format!(
                    "    <resumptionToken completeListSize=\"{}\" cursor=\"{}\">{}</resumptionToken>\n",
                    listing.total,
                    listing.offset,
                    escape(token)
                ));
            }
            body.push_str(if verb == "ListIdentifiers" {
                "  </ListIdentifiers>\n"
            } else {
                "  </ListRecords>\n"
            });
            Ok(body)
        }
        _ => Err(protocol("badVerb", format!("Unknown verb: {verb}"))),
    }
}

fn require_oai_dc(prefix: Option<&str>) -> Result<(), Failure> {
    match prefix {
        Some("oai_dc") => Ok(()),
        Some(other) if !other.is_empty() => Err(protocol(
            "cannotDisseminateFormat",
            format!("Unsupported metadataPrefix: {other}"),
        )),
        _ => Err(protocol("badArgument", "Missing metadataPrefix")),
    }
}

struct Listing {
    conn: Connection,
    books: Vec<Book>,
    total: i64,
    offset: i64,
    token: Option<String>,
}

fn listing(app_db: &Path, metadata_db: &Path, args: &RequestArgs) -> Result<Listing, Failure> {
    let (offset, bounds) = if let Some(token) = args.get("resumptionToken") {
        args.only(&["verb", "resumptionToken"])?;
        if token.is_empty() {
            return Err(protocol("badResumptionToken", "Empty resumption token"));
        }
        Bounds::decode(token)
            .ok_or_else(|| protocol("badResumptionToken", "Invalid resumption token"))?
    } else {
        args.only(&["verb", "metadataPrefix", "from", "until", "set"])?;
        require_oai_dc(args.get("metadataPrefix"))?;
        if args.get("set").is_some_and(|value| !value.is_empty()) {
            return Err(protocol(
                "badArgument",
                "This repository does not support sets",
            ));
        }
        let from = parse_bound(args.get("from"), false)?;
        let until = parse_bound(args.get("until"), true)?;
        if let (Some(from), Some(until)) = (&from, &until)
            && from > until
        {
            return Err(protocol("badArgument", "from is later than until"));
        }
        (0, Bounds { from, until })
    };
    let access = settings::load_guest_access(app_db)
        .map_err(|error| Failure::Unavailable(format!("app.db: {error}")))?;
    let conn = settings::open_read_only(metadata_db)
        .map_err(|error| Failure::Unavailable(format!("metadata.db: {error}")))?;
    let (visibility, values) =
        library::visibility_clause(&access.language, &access.denied, &access.allowed);
    let mut where_sql = format!(" WHERE 1 = 1{visibility}");
    let mut params = values;
    if let Some(from) = &bounds.from {
        where_sql.push_str(" AND substr(b.last_modified, 1, 19) >= ?");
        params.push(from.clone().into());
    }
    if let Some(until) = &bounds.until {
        where_sql.push_str(" AND substr(b.last_modified, 1, 19) <= ?");
        params.push(until.clone().into());
    }
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM books b{where_sql}"),
            rusqlite::params_from_iter(params.iter()),
            |row| row.get(0),
        )
        .map_err(|error| Failure::Unavailable(format!("count: {error}")))?;
    if total == 0 {
        return Err(protocol("noRecordsMatch", "No records match the request"));
    }
    if offset >= total {
        return Err(protocol(
            "badResumptionToken",
            "Resumption token is past the end",
        ));
    }
    let mut page_params = params;
    page_params.push(PAGE_SIZE.into());
    page_params.push(offset.into());
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, ''), b.timestamp
         FROM books b{where_sql} ORDER BY b.id LIMIT ? OFFSET ?"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Failure::Unavailable(format!("books: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(page_params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|error| Failure::Unavailable(format!("books: {error}")))?;
    let mut books = Vec::with_capacity(PAGE_SIZE as usize);
    let mut timestamps = Vec::with_capacity(PAGE_SIZE as usize);
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort, timestamp) =
            row.map_err(|error| Failure::Unavailable(format!("books: {error}")))?;
        let updated = atom_time(last_modified.as_deref()).ok_or_else(|| {
            Failure::Unavailable(format!("book {id}: last_modified {last_modified:?}"))
        })?;
        let published = atom_time(pubdate.as_deref()).unwrap_or_default();
        books.push(Book {
            id,
            title,
            uuid,
            updated,
            published,
            author_sort,
            series_index,
            ..Book::default()
        });
        timestamps.push(timestamp.unwrap_or_default());
    }
    if !books.is_empty() {
        let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
        crate::opds::fill_relationships(&conn, &mut books, &ids)
            .map_err(|Refuse(error)| Failure::Unavailable(error))?;
        for (book, timestamp) in books.iter_mut().zip(timestamps) {
            book.rating = None;
            book.published = reliable_pubdate(book, &timestamp).unwrap_or_default();
        }
    }
    let token = if offset + PAGE_SIZE < total {
        Some(bounds.encode(offset + PAGE_SIZE))
    } else {
        None
    };
    drop(statement);
    Ok(Listing {
        conn,
        books,
        total,
        offset,
        token,
    })
}

/// `reliablePubdate()` from the frontend: Calibre writes the import date when a book has no real publication date.
fn reliable_pubdate(book: &Book, timestamp: &str) -> Option<String> {
    let date = book.published.get(0..10)?;
    if date == "0101-01-01" {
        return None;
    }
    let published = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let imported = NaiveDate::parse_from_str(timestamp.get(0..10)?, "%Y-%m-%d").ok();
    match imported {
        Some(imported) if (imported - published).num_days() <= 31 => None,
        _ => Some(date.to_owned()),
    }
}

/// `from`/`until`: `YYYY-MM-DD` or `YYYY-MM-DDThh:mm:ssZ`, compared against Calibre's UTC timestamp text.
fn parse_bound(value: Option<&str>, until: bool) -> Result<Option<String>, Failure> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Err(protocol("badArgument", "Empty date argument"));
    }
    if value.len() == 10 {
        let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .map_err(|_| protocol("badArgument", format!("Bad date: {value}")))?;
        return Ok(Some(if until {
            format!("{date} 23:59:59")
        } else {
            format!("{date} 00:00:00")
        }));
    }
    if value.len() == 20
        && let Some(head) = value.strip_suffix('Z')
    {
        let at = NaiveDateTime::parse_from_str(head, "%Y-%m-%dT%H:%M:%S")
            .map_err(|_| protocol("badArgument", format!("Bad timestamp: {value}")))?;
        return Ok(Some(at.format("%Y-%m-%d %H:%M:%S").to_string()));
    }
    Err(protocol("badArgument", format!("Bad date: {value}")))
}

fn earliest_datestamp(metadata_db: &Path) -> Result<String, Failure> {
    let conn = settings::open_read_only(metadata_db)
        .map_err(|error| Failure::Unavailable(format!("metadata.db: {error}")))?;
    let value: Option<String> = conn
        .query_row(
            "SELECT MIN(substr(last_modified, 1, 19)) FROM books",
            [],
            |row| row.get(0),
        )
        .map_err(|error| Failure::Unavailable(format!("earliest: {error}")))?;
    Ok(value
        .and_then(|value| atom_time(Some(&value)))
        .map(|value| value.replace("+00:00", "Z"))
        .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()))
}

fn get_book_for_identifier(
    app_db: &Path,
    metadata_db: &Path,
    identifier: &str,
) -> Result<(Connection, Book), Failure> {
    let prefix = format!("oai:{REPOSITORY_ID}:");
    let id = identifier
        .strip_prefix(&prefix)
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| protocol("idDoesNotExist", "No record with this identifier"))?;
    let access = settings::load_guest_access(app_db)
        .map_err(|error| Failure::Unavailable(format!("app.db: {error}")))?;
    let conn = settings::open_read_only(metadata_db)
        .map_err(|error| Failure::Unavailable(format!("metadata.db: {error}")))?;
    let (visibility, values) =
        library::visibility_clause(&access.language, &access.denied, &access.allowed);
    let mut params: Vec<rusqlite::types::Value> = vec![id.into()];
    params.extend(values);
    let found = conn
        .query_row(
            &format!(
                "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                        b.series_index, COALESCE(b.author_sort, ''), b.timestamp
                 FROM books b WHERE b.id = ?1{visibility}"
            ),
            rusqlite::params_from_iter(params.iter()),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|error| Failure::Unavailable(format!("book: {error}")))?;
    let Some((id, title, uuid, last_modified, pubdate, series_index, author_sort, timestamp)) =
        found
    else {
        return Err(protocol("idDoesNotExist", "No record with this identifier"));
    };
    let updated = atom_time(last_modified.as_deref()).ok_or_else(|| {
        Failure::Unavailable(format!("book {id}: last_modified {last_modified:?}"))
    })?;
    let published = atom_time(pubdate.as_deref()).unwrap_or_default();
    let mut book = Book {
        id,
        title,
        uuid,
        updated,
        published,
        author_sort,
        series_index,
        ..Book::default()
    };
    crate::opds::fill_relationships(&conn, std::slice::from_mut(&mut book), &[id])
        .map_err(|Refuse(error)| Failure::Unavailable(error))?;
    book.published =
        reliable_pubdate(&book, timestamp.as_deref().unwrap_or_default()).unwrap_or_default();
    Ok((conn, book))
}

fn identify(base_url: &str, repository_name: &str, admin_email: &str, earliest: &str) -> String {
    format!(
        "  <Identify>\n\
         \x20   <repositoryName>{}</repositoryName>\n\
         \x20   <baseURL>{}</baseURL>\n\
         \x20   <protocolVersion>2.0</protocolVersion>\n\
         \x20   <adminEmail>{}</adminEmail>\n\
         \x20   <earliestDatestamp>{}</earliestDatestamp>\n\
         \x20   <deletedRecord>no</deletedRecord>\n\
         \x20   <granularity>YYYY-MM-DDThh:mm:ssZ</granularity>\n\
         \x20 </Identify>\n",
        escape(repository_name),
        escape(base_url),
        escape(admin_email),
        escape(earliest)
    )
}

fn metadata_formats() -> String {
    format!(
        "  <ListMetadataFormats>\n\
         \x20   <metadataFormat>\n\
         \x20     <metadataPrefix>oai_dc</metadataPrefix>\n\
         \x20     <schema>http://www.openarchives.org/OAI/2.0/oai_dc.xsd</schema>\n\
         \x20     <metadataNamespace>{OAI_DC}</metadataNamespace>\n\
         \x20   </metadataFormat>\n\
         \x20 </ListMetadataFormats>\n"
    )
}

fn header(book: &Book) -> String {
    let datestamp = book
        .updated
        .strip_suffix("+00:00")
        .map(|value| format!("{value}Z"))
        .unwrap_or_else(|| book.updated.clone());
    format!(
        "    <header>\n\
         \x20     <identifier>oai:{REPOSITORY_ID}:{}</identifier>\n\
         \x20     <datestamp>{}</datestamp>\n\
         \x20   </header>\n",
        book.id,
        escape(&datestamp)
    )
}

fn render_record(conn: &Connection, book: &Book, site: &str) -> Result<String, Failure> {
    let mut out = String::from("  <record>\n");
    out.push_str(&header(book));
    out.push_str(&format!(
        "    <metadata>\n      <oai_dc:dc xmlns:oai_dc=\"{OAI_DC}\" xmlns:dc=\"{DC}\" xmlns:xsi=\"{XSI}\" xsi:schemaLocation=\"{OAI_DC} http://www.openarchives.org/OAI/2.0/oai_dc.xsd\">\n"
    ));
    dc(&mut out, "dc:title", &book.title);
    for author in &book.authors {
        dc(&mut out, "dc:creator", author);
    }
    for tag in &book.tags {
        dc(&mut out, "dc:subject", tag);
    }
    if let Some(comment) = &book.comment {
        dc(&mut out, "dc:description", comment);
    }
    if let Some(publisher) = &book.publisher {
        dc(&mut out, "dc:publisher", publisher);
    }
    if !book.published.is_empty() {
        dc(&mut out, "dc:date", &book.published);
    }
    dc(&mut out, "dc:type", "Text");
    let mut formats: Vec<&str> = book
        .formats
        .iter()
        .map(|(format, _)| crate::mime::for_format(&format.to_lowercase()))
        .collect();
    formats.sort_unstable();
    formats.dedup();
    for format in formats {
        dc(&mut out, "dc:format", format);
    }
    dc(
        &mut out,
        "dc:identifier",
        &format!("{site}/book/{}/", book.id),
    );
    for (kind, value) in identifiers(conn, book.id)? {
        let value = match kind.to_ascii_lowercase().as_str() {
            "isbn" => format!("urn:isbn:{value}"),
            "issn" => format!("urn:issn:{value}"),
            "doi" => format!("urn:doi:{value}"),
            _ => value,
        };
        dc(&mut out, "dc:identifier", &value);
    }
    for language in &book.languages {
        dc(&mut out, "dc:language", language);
    }
    if let Some(series) = &book.series {
        let relation = match book.series_index {
            Some(index) => format!("{series}; {index}"),
            None => series.clone(),
        };
        dc(&mut out, "dc:relation", &relation);
    }
    out.push_str("      </oai_dc:dc>\n    </metadata>\n  </record>\n");
    Ok(out)
}

fn identifiers(conn: &Connection, book_id: i64) -> Result<Vec<(String, String)>, Failure> {
    let mut statement = conn
        .prepare("SELECT type, val FROM identifiers WHERE book = ?1 ORDER BY id")
        .map_err(|error| Failure::Unavailable(format!("identifiers: {error}")))?;
    let rows = statement
        .query_map([book_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })
        .map_err(|error| Failure::Unavailable(format!("identifiers: {error}")))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Failure::Unavailable(format!("identifiers: {error}")))
}

fn dc(out: &mut String, name: &str, value: &str) {
    out.push_str("        <");
    out.push_str(name);
    out.push('>');
    escape_into(out, value);
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn error_response(
    now: &str,
    base_url: &str,
    message: &str,
    code: &str,
    values: &[(String, String)],
) -> String {
    let mut attributes = String::new();
    for (name, value) in values {
        attributes.push(' ');
        attributes.push_str(name);
        attributes.push_str("=\"");
        escape_into(&mut attributes, value);
        attributes.push('"');
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<OAI-PMH xmlns=\"{PROTOCOL}\" xmlns:xsi=\"{XSI}\" xsi:schemaLocation=\"{SCHEMA} {SCHEMA}OAI-PMH.xsd\">\n  <responseDate>{now}</responseDate>\n  <request{attributes}>{}</request>\n  <error code=\"{}\">{}</error>\n</OAI-PMH>\n",
        escape(base_url),
        escape(code),
        escape(message)
    )
}

/// XML text: characters XML 1.0 forbids removed, then escaped (`&`, `<`, `>`, `"` and `'`).
pub(crate) fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    escape_into(&mut out, value);
    out
}

fn escape_into(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '\u{0}'..='\u{8}'
            | '\u{b}'
            | '\u{c}'
            | '\u{e}'..='\u{1f}'
            | '\u{fffe}'
            | '\u{ffff}' => {}
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_reject_malformed_input() {
        let bounds = Bounds {
            from: Some("2026-01-02 00:00:00".to_owned()),
            until: None,
        };
        let token = bounds.encode(200);
        assert_eq!(token, "v1.200.20260102000000.-");
        let (offset, decoded) = Bounds::decode(&token).unwrap();
        assert_eq!(offset, 200);
        assert_eq!(decoded.from.as_deref(), Some("2026-01-02 00:00:00"));
        assert!(decoded.until.is_none());
        for bad in [
            "",
            "v1",
            "v2.100.-.-",
            "v1.0.-.-",
            "v1.x.-.-",
            "v1.100.2026.-",
            "v1.100.20261340000000.-",
        ] {
            assert!(Bounds::decode(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn bounds_follow_the_two_granularities() {
        assert_eq!(
            parse_bound(Some("2026-01-02"), false).unwrap().as_deref(),
            Some("2026-01-02 00:00:00")
        );
        assert_eq!(
            parse_bound(Some("2026-01-02"), true).unwrap().as_deref(),
            Some("2026-01-02 23:59:59")
        );
        assert_eq!(
            parse_bound(Some("2026-01-02T03:04:05Z"), false)
                .unwrap()
                .as_deref(),
            Some("2026-01-02 03:04:05")
        );
        assert!(parse_bound(Some("2026-02-30"), false).is_err());
        assert!(parse_bound(Some("2026-01-02T03:04:05"), false).is_err());
    }

    #[test]
    fn xml_removes_illegal_characters_and_escapes_markup() {
        assert_eq!(
            escape("A & B <x> \"y\" 'z'\u{1}\u{fffe}"),
            "A &amp; B &lt;x&gt; &quot;y&quot; &apos;z&apos;"
        );
    }
}

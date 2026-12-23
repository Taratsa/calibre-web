//! OPDS 1.2 (Atom) feeds for the anonymous guest: a port of `cps/opds.py` and `cps/templates/{feed,index,osd}.xml`.
//!
//! Rust answers the feeds the anonymous visitor can open on an unrestricted library (no custom columns), preserving
//! the catalog's translations and book-entry semantics while emitting valid OPDS 1.2 feed/media types, stable IRIs,
//! Atom-required navigation metadata, Dublin Core publisher/issued elements and acquisition links.
//!
//! Identity follows the product boundary: a verified session cookie is that user (role, language and tag filters,
//! sidebar bits, archived books), a cookie that does not verify is the anonymous visitor, `Authorization: Basic` is
//! checked against the user table (a wrong password is `401` with a Basic challenge, an account with two-step
//! verification is refused with the 403 of [`crate::opds_guard`]) and anonymous browsing off without an identity is that
//! same `401`. Reverse-proxy login, Google Drive, a restricted column and custom columns are answered `501`; a feed whose
//! sidebar bit is off for the identity is a plain 404, as is every id that is not a number. Books the identity archived
//! are left out of the feeds. A locale outside `en`/`id` is negotiated to `en`. `/opds/hot` reads download counts
//! without Flask's stale-row cleanup; `/opds/discover` uses a read-only random query. `/opds/search/<q>` is rendered
//! here as well.

use crate::download::escape_html as e;
use crate::opds_guard::{self, BasicOutcome};
use crate::{AppState, analytics, locale, mime, plain, session, settings};
use axum::Router;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const ROLE_ANONYMOUS: i64 = 1 << 5;
pub const SIDEBAR_LANGUAGE: i64 = 1 << 1;
pub const SIDEBAR_SERIES: i64 = 1 << 2;
pub const SIDEBAR_CATEGORY: i64 = 1 << 3;
pub const SIDEBAR_RANDOM: i64 = 1 << 5;
pub const SIDEBAR_AUTHOR: i64 = 1 << 6;
pub const SIDEBAR_BEST_RATED: i64 = 1 << 7;
pub const SIDEBAR_READ_AND_UNREAD: i64 = 1 << 8;
pub const SIDEBAR_PUBLISHER: i64 = 1 << 12;
pub const SIDEBAR_RATING: i64 = 1 << 13;
pub const SIDEBAR_FORMAT: i64 = 1 << 14;
pub const SIDEBAR_HOT: i64 = 1 << 4;

/// Stable catalog identifier kept for the root feed for client continuity.
pub const FEED_ID: &str = "urn:uuid:2853dacf-ed79-42f5-8e8a-a7bb3d1ae6a2";
const ATOM_NAV: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
const ATOM_ACQUISITION: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";
const BISAC: &str = "http://www.bisg.org/standards/bisac_subject/index.html";

fn root_feed_type(href: &str) -> &'static str {
    match href {
        "/opds/new" | "/opds/hot" | "/opds/discover" | "/opds/rated" => ATOM_ACQUISITION,
        _ => ATOM_NAV,
    }
}

fn subsection_type(_folder: &str) -> &'static str {
    ATOM_ACQUISITION
}

fn letter_type(folder: &str) -> &'static str {
    if folder == "books/letter" {
        ATOM_ACQUISITION
    } else {
        ATOM_NAV
    }
}

/// A GET route (HEAD comes with it); any other method is a plain 405.
fn read<H, T>(handler: H) -> MethodRouter<Arc<AppState>>
where
    H: axum::handler::Handler<T, Arc<AppState>>,
    T: 'static,
{
    get(handler).fallback(other_method)
}

async fn other_method() -> Response {
    plain::method_not_allowed("GET, HEAD, OPTIONS")
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/opds", read(root))
        .route("/opds/", read(root))
        .route("/opds/osd", read(osd))
        .route("/opds/new", read(new_feed))
        .route("/opds/hot", read(hot_feed))
        .route("/opds/discover", read(discover_feed))
        .route("/opds/rated", read(rated_feed))
        .route("/opds/stats", read(stats))
        .route("/opds/books", read(books_index))
        .route("/opds/books/letter/{letter}", read(books_letter))
        .route("/opds/author", read(author_index))
        .route("/opds/author/letter/{letter}", read(author_letter))
        .route("/opds/author/{id}", read(author_dataset))
        .route("/opds/publisher", read(publisher_index))
        .route("/opds/publisher/{id}", read(publisher_dataset))
        .route("/opds/category", read(category_index))
        .route("/opds/category/letter/{letter}", read(category_letter))
        .route("/opds/category/{id}", read(category_dataset))
        .route("/opds/series", read(series_index))
        .route("/opds/series/letter/{letter}", read(series_letter))
        .route("/opds/series/{id}", read(series_dataset))
        .route("/opds/formats", read(formats_index))
        .route("/opds/ratings", read(ratings_index))
        .route("/opds/ratings/{id}", read(ratings_dataset))
        .route("/opds/language", read(language_index))
        .route("/opds/language/", read(language_index))
        .route("/opds/language/{id}", read(language_dataset))
        .route("/opds/formats/{format}", read(formats_dataset))
        .route("/opds/shelfindex", read(shelf_index))
        .route("/opds/shelf/{id}", read(shelf_dataset))
        .route("/opds/search", read(search_redirect))
        .route("/opds/search/{*query}", read(search_feed))
}

/// The feed a URL names; it decides the query, the pagination base and the sidebar bit that must be set.
#[derive(Debug, Clone)]
pub enum Feed {
    Root,
    Osd,
    New,
    Hot,
    Discover,
    /// `/opds/rated`: books with a rating above 9 (Calibre stores stars × 2, so more than 4 stars).
    Rated,
    BooksIndex,
    BooksLetter(String),
    AuthorIndex,
    AuthorLetter(String),
    AuthorDataset(i64),
    PublisherIndex,
    PublisherDataset(i64),
    CategoryIndex,
    CategoryLetter(String),
    CategoryDataset(i64),
    SeriesIndex,
    SeriesLetter(String),
    SeriesDataset(i64),
    FormatsIndex,
    FormatsDataset(String),
    RatingsIndex,
    RatingsDataset(i64),
    /// `/opds/language[/]`: the languages of the visible books, named in the request's locale.
    LanguageIndex,
    LanguageDataset(i64),
    /// `/opds/search/<q>` (`None` when the path had no query at all): rendered by [`crate::opds_search`].
    ShelfIndex,
    ShelfDataset(i64),
    Search(String),
}

impl Feed {
    /// A stable low-cardinality span field; search terms are deliberately not recorded.
    fn kind(&self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Osd => "osd",
            Self::New => "new",
            Self::Hot => "hot",
            Self::Discover => "discover",
            Self::Rated => "rated",
            Self::BooksIndex | Self::BooksLetter(_) => "books",
            Self::AuthorIndex | Self::AuthorLetter(_) | Self::AuthorDataset(_) => "author",
            Self::PublisherIndex | Self::PublisherDataset(_) => "publisher",
            Self::CategoryIndex | Self::CategoryLetter(_) | Self::CategoryDataset(_) => "category",
            Self::SeriesIndex | Self::SeriesLetter(_) | Self::SeriesDataset(_) => "series",
            Self::FormatsIndex | Self::FormatsDataset(_) => "formats",
            Self::RatingsIndex | Self::RatingsDataset(_) => "ratings",
            Self::LanguageIndex | Self::LanguageDataset(_) => "language",
            Self::ShelfIndex | Self::ShelfDataset(_) => "shelf",
            Self::Search(_) => "search",
        }
    }

    /// The OPDS 1.2 media type for this feed's own and pagination links.
    fn atom_type(&self) -> &'static str {
        match self {
            Self::Root
            | Self::BooksIndex
            | Self::AuthorIndex
            | Self::AuthorLetter(_)
            | Self::PublisherIndex
            | Self::CategoryIndex
            | Self::CategoryLetter(_)
            | Self::SeriesIndex
            | Self::SeriesLetter(_)
            | Self::FormatsIndex
            | Self::RatingsIndex
            | Self::LanguageIndex
            | Self::ShelfIndex => ATOM_NAV,
            Self::Osd => ATOM_NAV,
            Self::New
            | Self::Hot
            | Self::Discover
            | Self::Rated
            | Self::BooksLetter(_)
            | Self::AuthorDataset(_)
            | Self::PublisherDataset(_)
            | Self::CategoryDataset(_)
            | Self::SeriesDataset(_)
            | Self::FormatsDataset(_)
            | Self::RatingsDataset(_)
            | Self::LanguageDataset(_)
            | Self::ShelfDataset(_)
            | Self::Search(_) => ATOM_ACQUISITION,
        }
    }

    /// The sidebar bit Flask's view checks, `0` for the always-available ones.
    fn visibility(&self) -> i64 {
        match self {
            Feed::Search(_) => 0,
            Feed::Root | Feed::Osd | Feed::New | Feed::BooksIndex | Feed::BooksLetter(_) => 0,
            Feed::Rated => SIDEBAR_BEST_RATED,
            Feed::Hot => SIDEBAR_HOT,
            Feed::Discover => SIDEBAR_RANDOM,
            Feed::AuthorIndex | Feed::AuthorLetter(_) | Feed::AuthorDataset(_) => SIDEBAR_AUTHOR,
            Feed::PublisherIndex | Feed::PublisherDataset(_) => SIDEBAR_PUBLISHER,
            Feed::CategoryIndex | Feed::CategoryLetter(_) | Feed::CategoryDataset(_) => {
                SIDEBAR_CATEGORY
            }
            Feed::SeriesIndex | Feed::SeriesLetter(_) | Feed::SeriesDataset(_) => SIDEBAR_SERIES,
            Feed::FormatsIndex | Feed::FormatsDataset(_) => SIDEBAR_FORMAT,
            Feed::RatingsIndex | Feed::RatingsDataset(_) => SIDEBAR_RATING,
            Feed::LanguageIndex | Feed::LanguageDataset(_) => SIDEBAR_LANGUAGE,
            Feed::ShelfIndex | Feed::ShelfDataset(_) => 0,
        }
    }
}

async fn root(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::Root).await
}

async fn osd(State(state): State<Arc<AppState>>, uri: OriginalUri, headers: HeaderMap) -> Response {
    serve(state, uri, headers, Feed::Osd).await
}

async fn new_feed(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::New).await
}

async fn rated_feed(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::Rated).await
}

async fn hot_feed(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::Hot).await
}

async fn discover_feed(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::Discover).await
}

async fn stats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let ctx = match gate(&state, &headers, &Feed::Root).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let metadata_db = ctx.settings.metadata_db();
    let counts = tokio::task::spawn_blocking(move || database_stats(&metadata_db)).await;
    let (books, authors, categories, series) = match counts {
        Ok(Ok(counts)) => counts,
        Ok(Err(error)) => {
            tracing::error!("opds stats: {error}");
            return plain::internal_error();
        }
        Err(error) => {
            tracing::error!("opds stats task failed: {error}");
            return plain::internal_error();
        }
    };
    let mut response = (
        StatusCode::OK,
        format!(
            "{{\"authors\":{authors},\"books\":{books},\"categories\":{categories},\"series\":{series}}}\n"
        ),
    )
        .into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response_headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    response
}

fn database_stats(metadata_db: &FsPath) -> rusqlite::Result<(i64, i64, i64, i64)> {
    let conn = settings::open_read_only(metadata_db)?;
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM books), (SELECT COUNT(*) FROM authors),
                (SELECT COUNT(*) FROM tags), (SELECT COUNT(*) FROM series)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
}

async fn books_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::BooksIndex).await
}

async fn books_letter(
    State(state): State<Arc<AppState>>,
    Path(letter): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::BooksLetter(letter)).await
}

async fn author_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::AuthorIndex).await
}

async fn author_letter(
    State(state): State<Arc<AppState>>,
    Path(letter): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::AuthorLetter(letter)).await
}

async fn author_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::AuthorDataset(id)).await
}

async fn publisher_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::PublisherIndex).await
}

async fn publisher_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::PublisherDataset(id)).await
}

async fn category_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::CategoryIndex).await
}

async fn category_letter(
    State(state): State<Arc<AppState>>,
    Path(letter): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::CategoryLetter(letter)).await
}

async fn category_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::CategoryDataset(id)).await
}

async fn series_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::SeriesIndex).await
}

async fn series_letter(
    State(state): State<Arc<AppState>>,
    Path(letter): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::SeriesLetter(letter)).await
}

async fn series_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::SeriesDataset(id)).await
}

async fn formats_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::FormatsIndex).await
}

async fn formats_dataset(
    State(state): State<Arc<AppState>>,
    Path(format): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::FormatsDataset(format)).await
}

async fn ratings_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::RatingsIndex).await
}

/// Flask's `<int:book_id>` converters match a run of ASCII digits; anything else (or a value that does not fit) is a
/// 404.
fn numeric_id(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

/// `/opds/ratings/<book_id>` takes any string and compares it with `ratings.id`: a non-number matches no row.
async fn ratings_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::RatingsDataset(id)).await
}

async fn language_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::LanguageIndex).await
}

async fn language_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::LanguageDataset(id)).await
}

async fn shelf_index(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::ShelfIndex).await
}

async fn shelf_dataset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(id) = numeric_id(&id) else {
        return plain::not_found();
    };
    serve(state, uri, headers, Feed::ShelfDataset(id)).await
}

fn request_path(uri: &axum::http::Uri) -> String {
    uri.path_and_query()
        .map_or_else(|| uri.path().to_owned(), |v| v.as_str().to_owned())
}

/// Everything one feed render needs, resolved once.
pub struct Ctx {
    pub settings: Arc<settings::Settings>,
    pub access: settings::Access,
    pub labels: Labels,
    /// `current_time`: Flask formats "now" in the server's clock, which is UTC in the image.
    pub now: String,
    /// The gettext locale `labels` was loaded for (`en` or `id`); it also picks the ISO language names.
    pub locale: String,
}

/// The translations Flask would render (`Babel.gettext`), for the two catalogs Rust answers.
pub enum Labels {
    English,
    /// `cps/translations/<locale>/LC_MESSAGES/messages.mo`.
    Catalog(Arc<Catalog>),
}

impl Labels {
    /// The catalog of `<translations dir>/<locale>/LC_MESSAGES/messages.mo`, or English when it is missing.
    pub fn for_locale(translations: &FsPath, locale: &str) -> Labels {
        if locale.is_empty() || locale == "en" {
            return Labels::English;
        }
        catalog_at(&translations.join(locale).join("LC_MESSAGES/messages.mo"))
            .map_or(Labels::English, Labels::Catalog)
    }

    /// `gettext(msgid)` for a message that is not a `'static` literal; an empty translation stays English.
    pub fn text<'a>(&'a self, msgid: &'a str) -> &'a str {
        match self {
            Labels::English => msgid,
            Labels::Catalog(catalog) => catalog
                .messages
                .get(msgid)
                .map(String::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or(msgid),
        }
    }

    pub fn get(&self, msgid: &'static str) -> &str {
        match self {
            Labels::English => msgid,
            Labels::Catalog(catalog) => catalog.messages.get(msgid).map_or(msgid, String::as_str),
        }
    }
}

/// A gettext `.mo` catalog (`cps/translations/*/LC_MESSAGES/messages.mo`). Contextual msgids (separated by `\x04`) are
/// dropped: the feeds use plain `_()` calls only.
pub struct Catalog {
    messages: HashMap<String, String>,
}

impl Catalog {
    fn parse(data: &[u8]) -> Option<Catalog> {
        if data.len() < 28 {
            return None;
        }
        // 0x950412de in the file's own byte order: `de 12 04 95` is little-endian.
        let little = data[..4] == [0xde, 0x12, 0x04, 0x95];
        if !little && data[..4] != [0x95, 0x04, 0x12, 0xde] {
            return None;
        }
        let word = |at: usize| -> Option<u32> {
            data.get(at..at + 4).map(|b| {
                if little {
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                } else {
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                }
            })
        };
        let strings = word(8)? as usize;
        let originals = word(12)? as usize;
        let translations = word(16)? as usize;
        if strings == 0
            || originals + strings * 8 > data.len()
            || translations + strings * 8 > data.len()
        {
            return None;
        }
        let mut messages = HashMap::with_capacity(strings);
        for index in 0..strings {
            let entry = originals + index * 8;
            let translated = translations + index * 8;
            let slice = |at: usize| -> Option<String> {
                let length = word(at)? as usize;
                let offset = word(at + 4)? as usize;
                let bytes = data.get(offset..offset + length)?;
                std::str::from_utf8(bytes).ok().map(str::to_owned)
            };
            let (Some(msgid), Some(text)) = (slice(entry), slice(translated)) else {
                continue;
            };
            if msgid.is_empty() || msgid.contains('\u{4}') {
                continue;
            }
            messages.insert(msgid, text);
        }
        Some(Catalog { messages })
    }
}

/// Catalogs read from disk, by path, so a feed does not re-parse 50 KB every request.
static CATALOGS: LazyLock<Mutex<HashMap<PathBuf, Arc<Catalog>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn catalog_at(path: &FsPath) -> Option<Arc<Catalog>> {
    let mut catalogs = CATALOGS.lock().ok()?;
    if let Some(found) = catalogs.get(path) {
        return Some(found.clone());
    }
    let data = std::fs::read(path).ok()?;
    let parsed = Arc::new(Catalog::parse(&data)?);
    catalogs.insert(path.to_owned(), parsed.clone());
    Some(parsed)
}

/// The gettext locale Flask renders for this request: every account uses its own locale except the Guest account
/// (the one with the anonymous role), which negotiates `Accept-Language` against the shipped catalogs. Rust carries
/// `en` and `id`; any other locale is negotiated to `en`.
fn labels_for(
    state: &AppState,
    access: &settings::Access,
    accept_language: Option<&str>,
) -> (Labels, String) {
    let locale: String = if access.role & ROLE_ANONYMOUS != 0 {
        locale::select(accept_language).unwrap_or("en").to_owned()
    } else {
        access.locale.replace('-', "_").to_ascii_lowercase()
    };
    if locale == "id"
        && let Some(catalog) = catalog_at(
            &state
                .assets_directory
                .join("translations/id/LC_MESSAGES/messages.mo"),
        )
    {
        return (Labels::Catalog(catalog), locale);
    }
    (Labels::English, "en".to_owned())
}

pub fn translate_pick(labels: &Labels, msgid: &'static str) -> String {
    labels.get(msgid).to_owned()
}

/// The identity and settings a feed render needs, or the response that refuses the request.
#[allow(clippy::result_large_err)]
pub async fn gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    feed: &Feed,
) -> Result<Ctx, Response> {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!("opds settings unavailable: {error}");
            return Err(plain::internal_error());
        }
    };
    let basic = opds_guard::basic_identity(state, headers).await;
    let (access, signed_in) = match basic {
        BasicOutcome::User(access) => (access, true),
        BasicOutcome::Invalid => return Err(plain::basic_challenge()),
        BasicOutcome::TwoFactor(refusal) => return Err(refusal),
        // A cookie that does not verify is the anonymous visitor, as in Flask.
        BasicOutcome::Absent => match session::identify(state, &settings, headers).await {
            Ok(session::Who::User(access)) => (access, true),
            Ok(session::Who::Anonymous(access)) => (access, false),
            Err(_) => {
                let app_db = state.app_db.clone();
                match tokio::task::spawn_blocking(move || settings::load_guest_access(&app_db))
                    .await
                {
                    Ok(Ok(access)) => (access, false),
                    _ => return Err(plain::internal_error()),
                }
            }
        },
    };
    if !signed_in && !settings.anonymous_browse {
        return Err(plain::basic_challenge());
    }
    // Inactive in production: refuse loudly instead of answering with the wrong rules.
    if settings.reverse_proxy_login
        || settings.use_google_drive
        || settings.restricted_column != 0
        || settings.custom_columns
    {
        return Err(plain::not_supported(
            "This library setting is not supported\n",
        ));
    }
    // OPDS is a public reader interface: do not turn a settings toggle into a login wall. A valid Basic credential
    // may identify an account, and a verified account with 2FA is refused before feed rendering.
    let bit = feed.visibility();
    if bit != 0 && access.sidebar_view & bit == 0 {
        return Err(plain::not_found());
    }
    let accept_language = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok());
    let (labels, locale) = labels_for(state, &access, accept_language);
    Ok(Ctx {
        settings,
        access,
        labels,
        locale,
        now: flask_time(chrono::Utc::now()),
    })
}

/// `datetime.now().strftime("%Y-%m-%dT%H:%M:%S+00:00")` for the UTC clock the image runs on.
pub fn flask_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

/// A Calibre `TIMESTAMP` text as Flask's `strftime("%Y-%m-%dT%H:%M:%S+00:00")` prints it, or `None` when the value is
/// not a shape this module models (then the feed goes to Flask rather than printing something else).
pub fn atom_time(value: Option<&str>) -> Option<String> {
    let value = value?;
    let normalised = value.trim();
    let head: String = normalised
        .chars()
        .take(19)
        .map(|c| if c == ' ' { 'T' } else { c })
        .collect();
    let bytes = head.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7 | 10 | 13 | 16) || b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{head}+00:00"))
}

#[derive(Debug, Clone, Copy)]
pub struct Pagination {
    pub page: i64,
    pub per_page: i64,
    pub total: i64,
}

impl Pagination {
    pub fn new(page: i64, per_page: i64, total: i64) -> Self {
        Pagination {
            page,
            per_page,
            total,
        }
    }

    fn pages(&self) -> i64 {
        // `ceil(total / per_page)` on floats, as `cps/pagination.py` does.
        (self.total as f64 / self.per_page as f64).ceil() as i64
    }

    fn has_prev(&self) -> bool {
        self.page > 1
    }

    fn has_next(&self) -> bool {
        self.page < self.pages()
    }

    fn next_offset(&self) -> i64 {
        self.page * self.per_page
    }

    fn previous_offset(&self) -> i64 {
        (self.page - 2) * self.per_page
    }
}

/// `int(request.args.get("offset") or 0)`: anything Flask would fail to convert (`ValueError` → 500) is `None` here,
/// and the caller answers an explicit 500.
pub fn offset_of(uri: &axum::http::Uri) -> Option<i64> {
    let query = uri.query().unwrap_or("");
    for pair in query.split('&') {
        if let Some((name, value)) = pair.split_once('=')
            && name == "offset"
        {
            let value = value.replace('+', " ");
            if value.is_empty() {
                return Some(0);
            }
            return value.trim().parse::<i64>().ok();
        }
    }
    Some(0)
}

fn page_of(offset: i64, per_page: i64) -> i64 {
    offset / per_page + 1
}

#[derive(Debug, Default, Clone)]
pub struct Book {
    pub id: i64,
    pub title: String,
    pub uuid: String,
    pub updated: String,
    pub published: String,
    pub author_sort: String,
    pub authors: Vec<String>,
    pub publisher: Option<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub series_index: Option<f64>,
    pub languages: Vec<String>,
    pub rating: Option<i64>,
    pub comment: Option<String>,
    pub formats: Vec<(String, i64)>,
}

#[derive(Debug, Clone)]
pub struct Element {
    pub id: String,
    pub name: String,
}

/// What a feed renders.
pub enum Page {
    Root,
    Osd,
    Books {
        books: Vec<Book>,
        pagination: Pagination,
    },
    Elements {
        elements: Vec<Element>,
        pagination: Pagination,
        /// `render_element_index` (distinct letters) rather than an entity list.
        letters: bool,
    },
    Search {
        books: Vec<Book>,
        pagination: Pagination,
        /// `url_for('opds.feed_cc_search', query=term)`: the pagination base of a search.
        link_query: String,
    },
}

/// Why a render gave up; the request goes to Flask.
#[derive(Debug)]
pub struct Refuse(pub String);

type Render = Result<Page, Refuse>;

/// The SQL a feed runs: a `WHERE` tail over `books b`, its values, the order, and `None` for element indexes.
struct Query {
    filter: &'static str,
    values: Vec<rusqlite::types::Value>,
    order: &'static str,
}

fn book_query(feed: &Feed) -> Option<Query> {
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let filter: &'static str = match feed {
        Feed::New => "1 = 1",
        Feed::Rated => {
            "EXISTS (SELECT 1 FROM books_ratings_link l JOIN ratings r ON r.id = l.rating
                     WHERE l.book = b.id AND r.rating > 9)"
        }
        Feed::BooksLetter(letter) if letter == "00" => "1 = 1",
        Feed::BooksLetter(letter) => {
            values.push(letter_pattern(letter).into());
            "UPPER(COALESCE(b.sort, '')) LIKE ? ESCAPE '\\'"
        }
        Feed::AuthorDataset(_) => {
            "EXISTS (SELECT 1 FROM books_authors_link l WHERE l.book = b.id AND l.author = ?)"
        }
        Feed::PublisherDataset(_) => {
            "EXISTS (SELECT 1 FROM books_publishers_link l WHERE l.book = b.id AND l.publisher = ?)"
        }
        Feed::CategoryDataset(_) => {
            "EXISTS (SELECT 1 FROM books_tags_link l WHERE l.book = b.id AND l.tag = ?)"
        }
        Feed::SeriesDataset(_) => {
            "EXISTS (SELECT 1 FROM books_series_link l WHERE l.book = b.id AND l.series = ?)"
        }
        Feed::LanguageDataset(_) => {
            "EXISTS (SELECT 1 FROM books_languages_link l WHERE l.book = b.id AND l.lang_code = ?)"
        }
        Feed::RatingsDataset(_) => {
            "EXISTS (SELECT 1 FROM books_ratings_link l JOIN ratings r ON r.id = l.rating
                     WHERE l.book = b.id AND r.id = ?)"
        }
        Feed::FormatsDataset(format) => {
            values.push(format.to_uppercase().into());
            "EXISTS (SELECT 1 FROM data d WHERE d.book = b.id AND d.format = ?)"
        }
        _ => return None,
    };
    match feed {
        Feed::AuthorDataset(id)
        | Feed::PublisherDataset(id)
        | Feed::CategoryDataset(id)
        | Feed::SeriesDataset(id)
        | Feed::RatingsDataset(id)
        | Feed::LanguageDataset(id) => values.push((*id).into()),
        _ => {}
    }
    let order = match feed {
        Feed::BooksLetter(_) | Feed::BooksIndex => "b.sort ASC",
        Feed::SeriesDataset(_) => "b.series_index ASC",
        _ => "b.timestamp DESC",
    };
    Some(Query {
        filter,
        values,
        order,
    })
}

/// `common_filters()`: the language and tag rules of the identity, and the books it archived left out (`get_filtered_book`
/// hides them). The archived ids are integers read from `app.db`, so they go into the SQL as literals and add no
/// placeholders.
pub(crate) fn visible(
    app_db: &FsPath,
    access: &settings::Access,
) -> Result<(String, Vec<rusqlite::types::Value>), Refuse> {
    let (mut clause, values) =
        crate::library::visibility_clause(&access.language, &access.denied, &access.allowed);
    if access.has_archived {
        let conn =
            settings::open_read_only(app_db).map_err(|error| Refuse(format!("app.db: {error}")))?;
        let mut statement = conn
            .prepare("SELECT book_id FROM archived_book WHERE user_id = ?1 AND is_archived")
            .map_err(|error| Refuse(format!("archived: {error}")))?;
        let ids = statement
            .query_map([access.id], |row| row.get::<_, Option<i64>>(0))
            .map_err(|error| Refuse(format!("archived: {error}")))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("archived: {error}")))?;
        let ids: Vec<i64> = ids.into_iter().flatten().collect();
        if !ids.is_empty() {
            let ids = ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            clause.push_str(&format!(" AND b.id NOT IN ({ids})"));
        }
    }
    Ok((clause, values))
}

/// Builds the page inside `spawn_blocking`. `None` feeds are handled by [`Page::Root`]/[`Page::Osd`].
#[allow(clippy::too_many_arguments)]
pub fn build(
    app_db: &FsPath,
    metadata_db: &FsPath,
    feed: &Feed,
    access: &settings::Access,
    per_page: i64,
    offset: i64,
    all_label: &str,
    stars_label: &str,
    locale: &str,
) -> Render {
    match feed {
        Feed::Root => return Ok(Page::Root),
        Feed::Osd => return Ok(Page::Osd),
        Feed::ShelfIndex => return shelf_index_page(app_db, per_page, offset),
        Feed::ShelfDataset(id) => {
            return shelf_dataset_page(app_db, metadata_db, *id, access, per_page, offset);
        }
        Feed::Hot => return hot_page(app_db, metadata_db, access, per_page, offset),
        Feed::Discover => return discover_page(app_db, metadata_db, access, per_page),
        _ => {}
    }
    let mut conn = settings::read_only_reader(metadata_db)
        .map_err(|error| Refuse(format!("metadata.db: {error}")))?;
    let (visibility, mut values) = visible(app_db, access)?;
    if let Some(query) = book_query(feed) {
        // The filter's placeholders come before the visibility clause's in the SQL.
        let mut ordered = query.values.clone();
        ordered.append(&mut values);
        let result = book_page(&conn, feed, query, &visibility, ordered, per_page, offset);
        if result.is_ok() && !matches!(feed, Feed::Search(_)) {
            conn.success();
        }
        return result;
    }
    let result = element_page(
        &conn,
        feed,
        &visibility,
        values,
        per_page,
        offset,
        all_label,
        stars_label,
        locale,
        &access.language,
    );
    if result.is_ok() {
        conn.success();
    }
    result
}

fn shelf_index_page(app_db: &FsPath, per_page: i64, offset: i64) -> Render {
    let conn =
        settings::open_read_only(app_db).map_err(|error| Refuse(format!("app.db: {error}")))?;
    let mut statement = conn
        .prepare("SELECT id, COALESCE(name, '') FROM shelf WHERE is_public = 1 ORDER BY name")
        .map_err(|error| Refuse(format!("shelves: {error}")))?;
    let rows = statement
        .query_map([], |row| {
            Ok(Element {
                id: row.get::<_, i64>(0)?.to_string(),
                name: format!("{} (Public)", row.get::<_, String>(1)?),
            })
        })
        .map_err(|error| Refuse(format!("shelves: {error}")))?;
    let elements = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Refuse(format!("shelves: {error}")))?;
    let total = elements.len() as i64;
    Ok(Page::Elements {
        elements,
        // Flask exposes the complete shelf list and only paginates the header metadata.
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        letters: false,
    })
}

fn shelf_dataset_page(
    app_db: &FsPath,
    metadata_db: &FsPath,
    shelf_id: i64,
    access: &settings::Access,
    per_page: i64,
    offset: i64,
) -> Render {
    let app =
        settings::open_read_only(app_db).map_err(|error| Refuse(format!("app.db: {error}")))?;
    let public: bool = app
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM shelf WHERE id = ?1 AND is_public = 1)",
            [shelf_id],
            |row| row.get(0),
        )
        .map_err(|error| Refuse(format!("shelf: {error}")))?;
    if !public {
        return Ok(Page::Books {
            books: Vec::new(),
            pagination: Pagination::new(page_of(offset, per_page), per_page, 0),
        });
    }
    let mut links_statement = app
        .prepare("SELECT book_id FROM book_shelf_link WHERE shelf = ?1 ORDER BY \"order\" ASC")
        .map_err(|error| Refuse(format!("shelf links: {error}")))?;
    let links = links_statement
        .query_map([shelf_id], |row| row.get::<_, Option<i64>>(0))
        .map_err(|error| Refuse(format!("shelf links: {error}")))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Refuse(format!("shelf links: {error}")))?;
    let ids: Vec<i64> = links.into_iter().flatten().collect();
    if ids.is_empty() {
        return Ok(Page::Books {
            books: Vec::new(),
            pagination: Pagination::new(page_of(offset, per_page), per_page, 0),
        });
    }
    let metadata = settings::open_read_only(metadata_db)
        .map_err(|error| Refuse(format!("metadata.db: {error}")))?;
    let (visibility, visibility_values) = visible(app_db, access)?;
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, '')
         FROM books b WHERE b.id IN ({}){}",
        in_list(&ids),
        visibility
    );
    let mut params: Vec<rusqlite::types::Value> = ids.iter().map(|id| (*id).into()).collect();
    params.extend(visibility_values);
    let mut statement = metadata
        .prepare(&sql)
        .map_err(|error| Refuse(format!("shelf books: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| Refuse(format!("shelf books: {error}")))?;
    let mut found = HashMap::with_capacity(ids.len());
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort) =
            row.map_err(|error| Refuse(format!("shelf books: {error}")))?;
        let updated = atom_time(last_modified.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: last_modified {last_modified:?}")))?;
        let published = atom_time(pubdate.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: pubdate {pubdate:?}")))?;
        found.insert(
            id,
            Book {
                id,
                title,
                uuid,
                updated,
                published,
                author_sort,
                series_index,
                ..Book::default()
            },
        );
    }
    let total = found.len() as i64;
    let start = offset.max(0) as usize;
    let end = (start + per_page.max(0) as usize).min(total as usize);
    let mut books = Vec::with_capacity(end.saturating_sub(start));
    for id in ids.into_iter().skip(start).take(end.saturating_sub(start)) {
        if let Some(book) = found.remove(&id) {
            books.push(book);
        }
    }
    if !books.is_empty() {
        let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
        fill_relationships(&metadata, &mut books, &ids)?;
    }
    Ok(Page::Books {
        books,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
    })
}

/// The hot feed reads the global download counters from `app.db` but never cleans stale rows. Flask applies the offset
/// and limit before checking that each book still exists, then applies the guest's common visibility filters. Its
/// pagination total is the number of entries left on this page, not the number of counter rows.
fn hot_page(
    app_db: &FsPath,
    metadata_db: &FsPath,
    access: &settings::Access,
    per_page: i64,
    offset: i64,
) -> Render {
    let app =
        settings::open_read_only(app_db).map_err(|error| Refuse(format!("app.db: {error}")))?;
    let ids: Vec<i64> = {
        let mut statement = app
            .prepare(
                "SELECT book_id
                 FROM downloads
                 GROUP BY book_id
                 ORDER BY SUM(COALESCE(hit_count, 1)) DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|error| Refuse(format!("downloads: {error}")))?;
        let rows = statement
            .query_map(rusqlite::params![per_page.max(0), offset.max(0)], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|error| Refuse(format!("downloads: {error}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("downloads: {error}")))?
            .into_iter()
            .flatten()
            .collect()
    };
    let metadata = settings::open_read_only(metadata_db)
        .map_err(|error| Refuse(format!("metadata.db: {error}")))?;
    if ids.is_empty() {
        return Ok(Page::Books {
            books: Vec::new(),
            pagination: Pagination::new(page_of(offset, per_page), per_page, 0),
        });
    }
    let (visibility, visibility_values) = visible(app_db, access)?;
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, '')
         FROM books b WHERE b.id IN ({}){}",
        in_list(&ids),
        visibility
    );
    let mut values: Vec<rusqlite::types::Value> = ids.iter().map(|id| (*id).into()).collect();
    values.extend(visibility_values);
    let mut statement = metadata
        .prepare(&sql)
        .map_err(|error| Refuse(format!("hot books: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| Refuse(format!("hot books: {error}")))?;
    let mut found = HashMap::with_capacity(ids.len());
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort) =
            row.map_err(|error| Refuse(format!("hot books: {error}")))?;
        let updated = atom_time(last_modified.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: last_modified {last_modified:?}")))?;
        let published = atom_time(pubdate.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: pubdate {pubdate:?}")))?;
        found.insert(
            id,
            Book {
                id,
                title,
                uuid,
                updated,
                published,
                author_sort,
                series_index,
                ..Book::default()
            },
        );
    }
    let mut books = Vec::with_capacity(found.len());
    for id in ids {
        if let Some(book) = found.remove(&id) {
            books.push(book);
        }
    }
    if !books.is_empty() {
        let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
        fill_relationships(&metadata, &mut books, &ids)?;
    }
    let total = books.len() as i64;
    Ok(Page::Books {
        books,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
    })
}

/// Flask's discover feed ignores `offset`, chooses visible books randomly, and reports one full page in its
/// pagination object even when fewer books exist. Keep the random selection in SQLite and read metadata only.
fn discover_page(
    app_db: &FsPath,
    metadata_db: &FsPath,
    access: &settings::Access,
    per_page: i64,
) -> Render {
    let conn = settings::open_read_only(metadata_db)
        .map_err(|error| Refuse(format!("metadata.db: {error}")))?;
    let (visibility, mut values) = visible(app_db, access)?;
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, '')
         FROM books b WHERE 1 = 1{visibility}
         ORDER BY RANDOM() LIMIT ?",
    );
    values.push(per_page.max(0).into());
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("discover: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| Refuse(format!("discover: {error}")))?;
    let mut books = Vec::new();
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort) =
            row.map_err(|error| Refuse(format!("discover: {error}")))?;
        let updated = atom_time(last_modified.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: last_modified {last_modified:?}")))?;
        let published = atom_time(pubdate.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: pubdate {pubdate:?}")))?;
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
    }
    if !books.is_empty() {
        let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
        fill_relationships(&conn, &mut books, &ids)?;
    }
    Ok(Page::Books {
        books,
        pagination: Pagination::new(1, per_page, per_page),
    })
}

fn book_page(
    conn: &Connection,
    feed: &Feed,
    query: Query,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    per_page: i64,
    offset: i64,
) -> Render {
    let count_sql = format!(
        "SELECT COUNT(*) FROM books b WHERE {}{visibility}",
        query.filter
    );
    let total: i64 = conn
        .query_row(
            &count_sql,
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )
        .map_err(|error| Refuse(format!("count: {error}")))?;
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, '')
         FROM books b WHERE {}{visibility}
         ORDER BY {} LIMIT ? OFFSET ?",
        query.filter, query.order
    );
    let mut params = values;
    params.push(per_page.into());
    params.push(offset.max(0).into());
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("books: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| Refuse(format!("books: {error}")))?;
    let mut books = Vec::new();
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort) =
            row.map_err(|error| Refuse(format!("books: {error}")))?;
        let updated = atom_time(last_modified.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: last_modified {last_modified:?}")))?;
        let published = atom_time(pubdate.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: pubdate {pubdate:?}")))?;
        books.push(Book {
            id,
            title,
            uuid,
            updated,
            published,
            author_sort,
            authors: Vec::new(),
            publisher: None,
            tags: Vec::new(),
            series: None,
            series_index,
            languages: Vec::new(),
            rating: None,
            comment: None,
            formats: Vec::new(),
        });
    }
    if books.is_empty() {
        let _ = feed;
        return Ok(Page::Books {
            books,
            pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        });
    }
    let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
    fill_relationships(conn, &mut books, &ids)?;
    Ok(Page::Books {
        books,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
    })
}

fn in_list(ids: &[i64]) -> String {
    ids.iter().map(|_| "?").collect::<Vec<_>>().join(",")
}

pub(crate) fn fill_relationships(
    conn: &Connection,
    books: &mut [Book],
    ids: &[i64],
) -> Result<(), Refuse> {
    let mut index: HashMap<i64, usize> = HashMap::with_capacity(ids.len());
    for (position, book) in books.iter().enumerate() {
        index.insert(book.id, position);
    }
    let list = in_list(ids);
    let params: Vec<rusqlite::types::Value> = ids.iter().map(|id| (*id).into()).collect();
    let collect = |sql: &str| -> Result<Vec<(i64, String)>, Refuse> {
        let mut statement = conn
            .prepare(sql)
            .map_err(|error| Refuse(format!("{sql}: {error}")))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| Refuse(format!("{sql}: {error}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("{sql}: {error}")))
    };
    // authors, sorted afterwards with `order_authors`' rule (author_sort, then the rest by id)
    let authors = collect(&format!(
        "SELECT l.book, a.id || char(9) || a.name || char(9) || COALESCE(a.sort, '')
         FROM books_authors_link l JOIN authors a ON a.id = l.author
         WHERE l.book IN ({list}) ORDER BY l.id"
    ))?;
    for (book, authors) in group_authors(&books[..], authors) {
        if let Some(position) = index.get(&book) {
            books[*position].authors = authors;
        }
    }
    let publishers = collect(&format!(
        "SELECT l.book, p.name FROM books_publishers_link l JOIN publishers p ON p.id = l.publisher
         WHERE l.book IN ({list}) ORDER BY l.id"
    ))?;
    for (book, name) in publishers {
        if let Some(position) = index.get(&book) {
            let entry = &mut books[*position];
            if entry.publisher.is_none() {
                entry.publisher = Some(name);
            }
        }
    }
    let tags = collect(&format!(
        "SELECT l.book, t.name FROM books_tags_link l JOIN tags t ON t.id = l.tag
         WHERE l.book IN ({list}) ORDER BY l.book, t.name, t.id"
    ))?;
    for (book, name) in tags {
        if let Some(position) = index.get(&book) {
            books[*position].tags.push(name);
        }
    }
    let series = collect(&format!(
        "SELECT l.book, s.name FROM books_series_link l JOIN series s ON s.id = l.series
         WHERE l.book IN ({list}) ORDER BY l.id"
    ))?;
    for (book, name) in series {
        if let Some(position) = index.get(&book) {
            let entry = &mut books[*position];
            if entry.series.is_none() {
                entry.series = Some(name);
            }
        }
    }
    let languages = collect(&format!(
        "SELECT l.book, lang.lang_code FROM books_languages_link l JOIN languages lang ON lang.id = l.lang_code
         WHERE l.book IN ({list}) ORDER BY l.id"
    ))?;
    for (book, code) in languages {
        if let Some(position) = index.get(&book) {
            books[*position].languages.push(code);
        }
    }
    let comments = collect(&format!(
        "SELECT c.book, c.text FROM comments c WHERE c.book IN ({list}) ORDER BY c.id"
    ))?;
    for (book, text) in comments {
        if let Some(position) = index.get(&book) {
            let entry = &mut books[*position];
            if entry.comment.is_none() {
                entry.comment = Some(crate::description::to_plain(&text));
            }
        }
    }
    let ratings = {
        let mut statement = conn
            .prepare(&format!(
                "SELECT l.book, r.rating FROM books_ratings_link l JOIN ratings r ON r.id = l.rating
                 WHERE l.book IN ({list}) ORDER BY l.id"
            ))
            .map_err(|error| Refuse(format!("ratings: {error}")))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .map_err(|error| Refuse(format!("ratings: {error}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("ratings: {error}")))?
    };
    for (book, rating) in ratings {
        if let Some(position) = index.get(&book)
            && let Some(rating) = rating
        {
            let entry = &mut books[*position];
            if entry.rating.is_none() {
                entry.rating = Some(rating);
            }
        }
    }
    let formats = {
        let mut statement = conn
            .prepare(&format!(
                "SELECT d.book, d.format, d.uncompressed_size FROM data d
                 WHERE d.book IN ({list}) ORDER BY d.id"
            ))
            .map_err(|error| Refuse(format!("data: {error}")))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .map_err(|error| Refuse(format!("data: {error}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("data: {error}")))?
    };
    for (book, format, size) in formats {
        if let Some(position) = index.get(&book) {
            let Some(size) = size else {
                return Err(Refuse(format!("book {book}: format {format} has no size")));
            };
            books[*position].formats.push((format, size));
        }
    }
    Ok(())
}

/// `order_authors`: sort by `author_sort` (`&`-separated, matched against `authors.sort`), then the remaining authors
/// in link order. `rows` is `book\tauthor id\tname\tsort` in link order.
fn group_authors(books: &[Book], rows: Vec<(i64, String)>) -> Vec<(i64, Vec<String>)> {
    let mut by_book: Vec<(i64, Vec<(String, String)>)> = Vec::new();
    for (book, packed) in rows {
        let mut parts = packed.splitn(3, '\t');
        let (Some(_id), Some(name), Some(sort)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        match by_book.last_mut() {
            Some((current, list)) if *current == book => {
                list.push((name.to_owned(), sort.to_owned()));
            }
            _ => by_book.push((book, vec![(name.to_owned(), sort.to_owned())])),
        }
    }
    by_book
        .into_iter()
        .map(|(book, authors)| {
            let author_sort = books
                .iter()
                .find(|entry| entry.id == book)
                .map(|entry| entry.author_sort.clone())
                .unwrap_or_default();
            let mut ordered: Vec<String> = Vec::new();
            let mut remaining: Vec<usize> = (0..authors.len()).collect();
            for sort in author_sort.split('&') {
                let wanted = strip_whitespace(sort);
                // `authors_by_sort[author.sort] = author` keeps the LAST author carrying a sort value.
                if let Some(position) = remaining.iter().rposition(|at| authors[*at].1 == wanted) {
                    ordered.push(authors[remaining[position]].0.clone());
                    remaining.remove(position);
                }
            }
            for position in remaining {
                ordered.push(authors[position].0.clone());
            }
            (book, ordered)
        })
        .collect()
}

/// `strip_whitespaces` (`cps/string_helper.py`): trim spaces and zero-width characters.
fn strip_whitespace(text: &str) -> String {
    text.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\u{200b}'..='\u{200d}' | '\u{feff}')
    })
    .to_owned()
}

/// Python's `list[start:stop]` for the letter index slice (`render_element_index`).
fn py_slice(len: usize, start: i64, stop: i64) -> (usize, usize) {
    let len_i = len as i64;
    let norm = |value: i64| {
        if value < 0 {
            (len_i + value).max(0)
        } else {
            value.min(len_i)
        }
    };
    let start = norm(start);
    let stop = norm(stop);
    if stop < start {
        (start as usize, start as usize)
    } else {
        (start as usize, stop as usize)
    }
}

#[allow(clippy::too_many_arguments)]
fn element_page(
    conn: &Connection,
    feed: &Feed,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    per_page: i64,
    offset: i64,
    all_label: &str,
    stars_label: &str,
    locale: &str,
    access_language: &str,
) -> Render {
    match feed {
        Feed::BooksIndex => letters(
            conn, visibility, values, "b.sort", "books b", None, per_page, offset, all_label,
        ),
        Feed::AuthorIndex => letters(
            conn,
            visibility,
            values,
            "a.sort",
            "authors a",
            Some((
                "a",
                "books_authors_link l JOIN books b ON b.id = l.book",
                "l.author",
            )),
            per_page,
            offset,
            all_label,
        ),
        Feed::CategoryIndex => letters(
            conn,
            visibility,
            values,
            "t.name",
            "tags t",
            Some((
                "t",
                "books_tags_link l JOIN books b ON b.id = l.book",
                "l.tag",
            )),
            per_page,
            offset,
            all_label,
        ),
        Feed::SeriesIndex => letters(
            conn,
            visibility,
            values,
            "s.sort",
            "series s",
            Some((
                "s",
                "books_series_link l JOIN books b ON b.id = l.book",
                "l.series",
            )),
            per_page,
            offset,
            all_label,
        ),
        Feed::AuthorLetter(letter) => entities(
            conn,
            visibility,
            values,
            letter,
            "authors a",
            "authors a JOIN books_authors_link l ON l.author = a.id JOIN books b ON b.id = l.book",
            "l.author",
            "a.sort",
            per_page,
            offset,
            None,
        ),
        Feed::CategoryLetter(letter) => entities(
            conn,
            visibility,
            values,
            letter,
            "tags t",
            "tags t JOIN books_tags_link l ON l.tag = t.id JOIN books b ON b.id = l.book",
            "l.tag",
            "t.name",
            per_page,
            offset,
            None,
        ),
        Feed::SeriesLetter(letter) => entities(
            conn,
            visibility,
            values,
            letter,
            "series s",
            "series s JOIN books_series_link l ON l.series = s.id JOIN books b ON b.id = l.book",
            "l.series",
            "s.sort",
            per_page,
            offset,
            None,
        ),
        // No letter route: one page of every publisher linked to a visible book, paginated by the count of ALL
        // publishers (Flask counts `db.Publishers` unfiltered).
        Feed::PublisherIndex => entities(
            conn,
            visibility,
            values,
            "",
            "publishers p",
            "publishers p JOIN books_publishers_link l ON l.publisher = p.id JOIN books b ON b.id = l.book",
            "l.publisher",
            "p.sort",
            per_page,
            offset,
            Some("publishers"),
        ),
        Feed::FormatsIndex => formats(conn, visibility, values),
        Feed::RatingsIndex => ratings(conn, visibility, values, per_page, offset, stars_label),
        Feed::LanguageIndex => languages(
            conn,
            visibility,
            values,
            per_page,
            offset,
            access_language,
            locale,
        ),
        _ => Err(Refuse(format!("no element feed for {feed:?}"))),
    }
}

/// `render_element_index`: distinct first letters, with the "All" element first on the first page.
#[allow(clippy::too_many_arguments)]
fn letters(
    conn: &Connection,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    column: &str,
    from: &str,
    link: Option<(&str, &str, &str)>,
    per_page: i64,
    offset: i64,
    all_label: &str,
) -> Render {
    let expression = format!("UPPER(SUBSTR({column}, 1, 1))");
    let sql = match link {
        Some((alias, links, link_column)) => format!(
            "SELECT DISTINCT {expression} FROM {from} WHERE EXISTS (SELECT 1 FROM {links}
             WHERE {link_column} = {alias}.id{visibility}) ORDER BY {expression}"
        ),
        None => format!(
            "SELECT DISTINCT {expression} FROM {from} WHERE 1 = 1{visibility} ORDER BY {expression}"
        ),
    };
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("letters: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            row.get::<_, Option<String>>(0)
        })
        .map_err(|error| Refuse(format!("letters: {error}")))?;
    let mut found: Vec<String> = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Refuse(format!("letters: {error}")))?
        .into_iter()
        .flatten()
        .filter(|letter| !letter.is_empty())
        .collect();
    let total = found.len() as i64 + 1;
    let mut elements = Vec::new();
    let mut shift = 0_i64;
    if offset == 0 && !found.is_empty() {
        elements.push(Element {
            id: "00".to_owned(),
            name: all_label.to_owned(),
        });
        shift = 1;
    }
    let (start, stop) = py_slice(found.len(), offset + shift - 1, offset + per_page - shift);
    for letter in found.drain(start..stop) {
        elements.push(Element {
            name: letter.clone(),
            id: letter,
        });
    }
    Ok(Page::Elements {
        elements,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        letters: true,
    })
}

/// `LIKE` pattern for "starts with this letter": `%` and `_` in the letter are the characters themselves, not
/// wildcards (the `%` letter feed listed every entity), so they and the escape character are escaped.
fn letter_pattern(letter: &str) -> String {
    let mut pattern = String::with_capacity(letter.len() + 1);
    for ch in letter.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

/// The entity lists behind a letter route (and the publisher index).
#[allow(clippy::too_many_arguments)]
fn entities(
    conn: &Connection,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    letter: &str,
    table: &str,
    from: &str,
    link_column: &str,
    order: &str,
    per_page: i64,
    offset: i64,
    total_table: Option<&str>,
) -> Render {
    let filter = if letter.is_empty() || letter == "00" {
        "1 = 1".to_owned()
    } else {
        // The letter filters the entity's sort/name column, which is what `render_element_index` paginates.
        format!(
            "UPPER({}) LIKE ? ESCAPE '\\'",
            order.split_whitespace().next().unwrap_or(order)
        )
    };
    let mut values = values;
    if !(letter.is_empty() || letter == "00") {
        values.push(letter_pattern(letter).into());
    }
    let alias = table.split_whitespace().last().unwrap_or("a");
    let total: i64 = if let Some(total_table) = total_table {
        conn.query_row(&format!("SELECT COUNT(*) FROM {total_table}"), [], |row| {
            row.get(0)
        })
        .map_err(|error| Refuse(format!("count: {error}")))?
    } else {
        let count_sql =
            format!("SELECT COUNT(DISTINCT {link_column}) FROM {from} WHERE {filter}{visibility}");
        conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )
        .map_err(|error| Refuse(format!("count: {error}")))?
    };
    let sql = format!(
        "SELECT {alias}.id, {alias}.name FROM {from} WHERE {filter}{visibility}
         GROUP BY {link_column} ORDER BY {order} LIMIT ? OFFSET ?"
    );
    let mut params = values;
    params.push(per_page.into());
    params.push(offset.max(0).into());
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("elements: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(Element {
                id: row.get::<_, i64>(0)?.to_string(),
                name: row.get::<_, String>(1)?,
            })
        })
        .map_err(|error| Refuse(format!("elements: {error}")))?;
    let elements = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Refuse(format!("elements: {error}")))?;
    Ok(Page::Elements {
        elements,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        letters: false,
    })
}

/// `feed_formatindex`: every format with a visible book, all on one page (Flask paginates the header only).
fn formats(conn: &Connection, visibility: &str, values: Vec<rusqlite::types::Value>) -> Render {
    let sql = format!(
        "SELECT d.format FROM data d JOIN books b ON b.id = d.book WHERE 1 = 1{visibility}
         GROUP BY d.format ORDER BY d.format"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("formats: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| Refuse(format!("formats: {error}")))?;
    let elements: Vec<Element> = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Refuse(format!("formats: {error}")))?
        .into_iter()
        .map(|format| Element {
            id: format.clone(),
            name: format,
        })
        .collect();
    let total = elements.len() as i64;
    Ok(Page::Elements {
        elements,
        pagination: Pagination::new(1, 30, total),
        letters: false,
    })
}

/// `feed_languagesindex`: for the guest with `default_language` `all`, every language of a visible book named in the
/// request's locale (`isoLanguages.get_language_name`, "Unknown" for a code outside the table) and sorted by that name
/// as Python sorts strings; for a guest bound to one language, only that language's row, which Flask names the same way
/// but never filters by visible books. All on one page (Flask paginates the header only). A missing row is Flask's
/// `IndexError` (500), which Flask must answer.
fn languages(
    conn: &Connection,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    per_page: i64,
    offset: i64,
    access_language: &str,
    locale: &str,
) -> Render {
    let rows: Vec<(i64, String)> = if access_language == "all" {
        let sql = format!(
            "SELECT l.id, l.lang_code FROM languages l JOIN books_languages_link bl ON bl.lang_code = l.id
             JOIN books b ON b.id = bl.book WHERE 1 = 1{visibility} GROUP BY bl.lang_code"
        );
        let mut statement = conn
            .prepare(&sql)
            .map_err(|error| Refuse(format!("languages: {error}")))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| Refuse(format!("languages: {error}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("languages: {error}")))?
    } else {
        let mut statement = conn
            .prepare("SELECT id, lang_code FROM languages WHERE lang_code = ?1")
            .map_err(|error| Refuse(format!("languages: {error}")))?;
        let rows = statement
            .query_map([access_language], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| Refuse(format!("languages: {error}")))?;
        let rows = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| Refuse(format!("languages: {error}")))?;
        if rows.is_empty() {
            return Err(Refuse(format!("no language row for {access_language}")));
        }
        rows
    };
    let names = crate::suggest::names_for(locale);
    let mut elements: Vec<Element> = rows
        .into_iter()
        .map(|(id, code)| Element {
            id: id.to_string(),
            name: names
                .iter()
                .find(|(known, _)| *known == code)
                .map_or("Unknown", |(_, name)| name)
                .to_owned(),
        })
        .collect();
    elements.sort_by(|a, b| a.name.cmp(&b.name));
    let total = elements.len() as i64;
    Ok(Page::Elements {
        elements,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        letters: false,
    })
}

/// `feed_ratingindex`: every rating linked to a visible book, ascending, all on one page (Flask paginates the header
/// only). The label is `_("{} Stars").format(rating / 2)` where SQLAlchemy yields a `Decimal` with ten places, so a
/// rating of 8 reads `4.0000000000` and 0 reads `0E-10`.
fn ratings(
    conn: &Connection,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    per_page: i64,
    offset: i64,
    stars_label: &str,
) -> Render {
    let sql = format!(
        "SELECT r.id, r.rating FROM ratings r JOIN books_ratings_link l ON l.rating = r.id
         JOIN books b ON b.id = l.book WHERE 1 = 1{visibility}
         GROUP BY l.rating ORDER BY r.rating"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("ratings: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
        })
        .map_err(|error| Refuse(format!("ratings: {error}")))?;
    let mut elements = Vec::new();
    for row in rows {
        let (id, rating) = row.map_err(|error| Refuse(format!("ratings: {error}")))?;
        let stars = match rating {
            Some(0) => "0E-10".to_owned(),
            Some(rating) if rating > 0 => {
                format!(
                    "{}.{}000000000",
                    rating / 2,
                    if rating % 2 == 1 { 5 } else { 0 }
                )
            }
            _ => return Err(Refuse(format!("rating {id}: value {rating:?}"))),
        };
        elements.push(Element {
            id: id.to_string(),
            name: stars_label.replacen("{}", &stars, 1),
        });
    }
    let total = elements.len() as i64;
    Ok(Page::Elements {
        elements,
        pagination: Pagination::new(page_of(offset, per_page), per_page, total),
        letters: false,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------------------------
/// OPDS 1.2 feed header. `self_href` is also the stable feed id input; the root keeps the historical UUID.
fn feed_header(
    ctx: &Ctx,
    self_href: &str,
    pagination: Option<&Pagination>,
    page_base: Option<&str>,
    atom_type: &str,
) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<feed xmlns=\"http://www.w3.org/2005/Atom\" xmlns:dc=\"http://purl.org/dc/terms/\" xmlns:dcterms=\"http://purl.org/dc/terms/\">\n");
    out.push_str("  <icon>/static/favicon.ico</icon>\n");
    // The id hashes the DECODED path, as Flask's `request.full_path` does; the links carry the form a client can follow.
    let (link_path, link_query) = self_href
        .split_once('?')
        .map_or((self_href, ""), |(path, query)| (path, query));
    let id_href = format!("{}?{}", unlink_path(link_path), link_query);
    let feed_id = if id_href == "/opds?" || id_href == "/opds" {
        FEED_ID.to_owned()
    } else {
        catalog_id(&id_href)
    };
    out.push_str(&format!("  <id>{feed_id}</id>\n"));
    out.push_str(&format!("  <updated>{}</updated>\n", ctx.now));
    out.push_str(&format!(
        "  <link rel=\"self\"\n        href=\"{}\"\n        type=\"{atom_type}\"/>\n",
        e(self_href)
    ));
    out.push_str(&format!(
        "  <link rel=\"start\"\n        href=\"/opds\"\n        type=\"{ATOM_NAV}\"/>\n"
    ));
    out.push_str(&format!(
        "  <link rel=\"up\"\n        href=\"/opds\"\n        type=\"{ATOM_NAV}\"/>\n"
    ));
    out.push('\n');
    let base = page_base.map_or_else(|| self_page_base(self_href), str::to_owned);
    let blocks: [Option<String>; 3] = [
        match pagination {
            Some(pagination) if pagination.has_prev() => Some(format!(
                "  <link rel=\"first\"\n        href=\"{}\"\n        type=\"{atom_type}\"/>\n",
                e(&base)
            )),
            _ => None,
        },
        match pagination {
            Some(pagination) if pagination.has_next() => Some(format!(
                "  <link rel=\"next\"\n        title=\"{}\"\n        href=\"{}?offset={}\"\n        type=\"{atom_type}\"/>\n",
                e(ctx.labels.get("Next")),
                e(&base),
                pagination.next_offset()
            )),
            _ => None,
        },
        match pagination {
            Some(pagination) if pagination.has_prev() => Some(format!(
                "  <link rel=\"previous\"\n        href=\"{}?offset={}\"\n        type=\"{atom_type}\"/>\n",
                e(&base),
                pagination.previous_offset()
            )),
            _ => None,
        },
    ];
    for block in blocks {
        if let Some(link) = block {
            out.push('\n');
            out.push_str(&link);
        }
        out.push('\n');
    }
    out.push_str("    <link rel=\"search\"\n      href=\"/opds/osd\"\n      type=\"application/opensearchdescription+xml\"/>\n");
    out.push_str(&format!(
        "  <link type=\"{ATOM_ACQUISITION}\" rel=\"search\" title=\"{}\" href=\"/opds/search/{{searchTerms}}\" />\n",
        e(ctx.labels.get("Search"))
    ));
    out.push_str(&format!("  <title>{}</title>\n", e(&ctx.settings.title)));
    out.push_str("  <author>\n");
    out.push_str(&format!("    <name>{}</name>\n", e(&ctx.settings.title)));
    out.push_str("    <uri>https://github.com/janeczku/calibre-web</uri>\n");
    out.push_str("  </author>\n");
    out
}

/// The characters of a decoded path that would break a link if printed raw: `%` starts an escape, `#` starts a
/// fragment and `?` the query. Everything else stays as Flask prints it, so the feeds that already work keep their bytes.
fn link_path(decoded: &str) -> String {
    let mut out = String::with_capacity(decoded.len());
    for ch in decoded.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            other => out.push(other),
        }
    }
    out
}

/// The exact inverse of [`link_path`], in one pass (`%2523` is the text `%23`, not `#`).
fn unlink_path(link: &str) -> String {
    let mut out = String::with_capacity(link.len());
    let mut rest = link;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let (decoded, length) = match tail.get(..3) {
            Some("%25") => ('%', 3),
            Some("%23") => ('#', 3),
            Some("%3F") => ('?', 3),
            _ => ('%', 1),
        };
        out.push(decoded);
        rest = &tail[length..];
    }
    out.push_str(rest);
    out
}

fn self_page_base(self_href: &str) -> String {
    self_href.split('?').next().unwrap_or(self_href).to_owned()
}

/// One `{% for %}`/`{% if %}` block of `feed.xml`: the literal before the tag, the body repeated per item, the
/// `{% endfor %}`/`{% endif %}` line's leading spaces (part of the body) and its trailing spaces plus newline.
fn block(prefix: &str, items: &[String], _endif_leading: &str, suffix: &str) -> String {
    let mut out = String::from(prefix);
    for item in items {
        out.push_str(item);
    }
    out.push_str(suffix);
    out
}

pub fn book_entry(book: &Book) -> String {
    let mut out = String::with_capacity(1536);
    out.push_str("\n  <entry>\n");
    out.push_str(&format!("    <title>{}</title>\n", e(&book.title)));
    out.push_str(&format!("    <id>urn:uuid:{}</id>\n", e(&book.uuid)));
    out.push_str(&format!("    <updated>{}</updated>\n", book.updated));
    let authors: Vec<String> = book
        .authors
        .iter()
        .map(|author| {
            format!(
                "\n      <author>\n        <name>{}</name>\n      </author>\n    ",
                e(author)
            )
        })
        .collect();
    out.push_str(&block("    ", &authors, "    ", "\n"));
    let publisher: Vec<String> = book
        .publisher
        .iter()
        .map(|publisher| {
            format!(
                "\n      <dc:publisher>{}</dc:publisher>\n    ",
                e(publisher)
            )
        })
        .collect();
    out.push_str(&block("    ", &publisher, "    ", "\n"));
    out.push_str(&format!(
        "    <dcterms:issued>{}</dcterms:issued>\n",
        book.published
    ));
    let languages: Vec<String> = book
        .languages
        .iter()
        .map(|code| {
            format!(
                "\n      <dcterms:language>{}</dcterms:language>\n    ",
                e(code)
            )
        })
        .collect();
    out.push_str(&block("    ", &languages, "    ", "\n"));
    let tags: Vec<String> = book
        .tags
        .iter()
        .map(|tag| {
            format!(
                "\n    <category scheme=\"{BISAC}\"\n              term=\"{}\"\n              label=\"{}\"/>\n    ",
                e(tag),
                e(tag)
            )
        })
        .collect();
    out.push_str(&block("    ", &tags, "    ", "\n"));
    out.push_str("    <content type=\"xhtml\"><div xmlns=\"http://www.w3.org/1999/xhtml\">\n");
    let rating: Vec<String> = book
        .rating
        .iter()
        .map(|rating| {
            let stars = "\u{2605}".repeat((rating / 2).max(0) as usize);
            format!("\n      RATING: {stars}<br/>\n    ")
        })
        .collect();
    out.push_str(&block("    ", &rating, "    ", "\n"));
    let tags_line: Vec<String> = if book.tags.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "\n    TAGS: {}<br/>\n    ",
            book.tags
                .iter()
                .map(|tag| e(tag))
                .collect::<Vec<_>>()
                .join(", ")
        )]
    };
    out.push_str(&block("    ", &tags_line, "    ", "\n"));
    let series: Vec<String> = book
        .series
        .iter()
        .map(|series| {
            format!(
                "\n    SERIES: {} [{}]<br/>\n    ",
                e(series),
                format_float(book.series_index, 2)
            )
        })
        .collect();
    out.push_str(&block("    ", &series, "    ", "\n"));
    out.push('\n');
    // Line 78: no custom columns (the gate refuses them), so the block is empty.
    out.push_str("    \n");
    out.push('\n');
    let comment: Vec<String> = book
        .comment
        .iter()
        .map(|comment| format!("\n        {}\n    ", e(comment)))
        .collect();
    out.push_str(&block("    ", &comment, "    ", "\n"));
    out.push_str("    </div></content>\n");
    out.push_str(&format!(
        "    <link type=\"image/jpeg\" href=\"/opds/cover/{}\" rel=\"http://opds-spec.org/image\"/>\n",
        book.id
    ));
    out.push_str(&format!(
        "    <link type=\"image/jpeg\" href=\"/opds/cover/{}\" rel=\"http://opds-spec.org/image/thumbnail\"/>\n",
        book.id
    ));
    let formats: Vec<String> = book
        .formats
        .iter()
        .map(|(format, size)| {
            let lower = format.to_lowercase();
            format!(
                "\n    <link rel=\"http://opds-spec.org/acquisition\" href=\"/opds/download/{}/{}/\"\n          length=\"{size}\" title=\"{}\" mtime=\"{}\" type=\"{}\"/>\n    ",
                book.id,
                e(&lower),
                e(format),
                book.updated,
                mime::for_format(&lower)
            )
        })
        .collect();
    out.push_str(&block("    ", &formats, "    ", "\n"));
    out.push_str("  </entry>\n  ");
    out
}

/// `formatfloat(value, decimals)`: a fixed-point number whose all-zero fraction is dropped.
pub fn format_float(value: Option<f64>, decimals: usize) -> String {
    // `if not value: return value` prints Python's `0.0`/`None` through Jinja's `str()`.
    let Some(value) = value else {
        return "None".to_owned();
    };
    if value == 0.0 {
        return "0.0".to_owned();
    }
    let formatted = format!("{value:.decimals$}");
    let zeros = "0".repeat(decimals);
    if formatted.ends_with(&format!(".{zeros}")) {
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    } else {
        formatted
    }
}

/// `request.path`: the path as werkzeug decodes it (`/opds/books/letter/%22` → `/opds/books/letter/"`).
pub fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(high), Some(low)) = (hex(bytes[at + 1]), hex(bytes[at + 2])) {
                out.push(((high << 4) | low) as u8);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// werkzeug's `UnicodeConverter.to_url`: `quote(str(value), safe="!$&'()*+,/:;=@")` (UTF-8, upper-case escapes).
pub fn werkzeug_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'.' | b'-' | b'~')
            || b"!$&'()*+,/:;=@".contains(&byte);
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn catalog_id(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    let hex = hex::encode(digest);
    format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `{% for entry in listelements %}`: an author/publisher/category/series index row.
pub fn list_entry(element: &Element, folder: &str, updated: &str) -> String {
    let url = format!("/opds/{folder}/{}", e(&werkzeug_quote(&element.id)));
    format!(
        "\n  <entry>\n    \n    <title>{}</title>\n    \n    <id>{}</id>\n    <updated>{updated}</updated>\n    <link rel=\"subsection\" type=\"{}\" href=\"{url}\"/>\n  </entry>\n  ",
        e(&element.name),
        catalog_id(&url),
        subsection_type(folder)
    )
}

pub fn shelf_list_entry(element: &Element, updated: &str) -> String {
    let url = format!("/opds/shelf/{}", e(&werkzeug_quote(&element.id)));
    format!(
        "\n  <entry>\n    \n    <title>{}</title>\n    \n    <id>{}</id>\n    <updated>{updated}</updated>\n    <link rel=\"subsection\" type=\"{ATOM_ACQUISITION}\" href=\"{url}\"/>\n  </entry>\n  ",
        e(&element.name),
        catalog_id(&url)
    )
}

/// `{% for entry in letterelements %}`: one letter of a letter index.
pub fn letter_entry(element: &Element, folder: &str, updated: &str) -> String {
    let url = format!("/opds/{folder}/{}", e(&werkzeug_quote(&element.id)));
    format!(
        "\n  <entry>\n    <title>{}</title>\n    <id>{}</id>\n    <updated>{updated}</updated>\n    <link rel=\"subsection\" type=\"{}\" href=\"{url}\"/>\n  </entry>\n  ",
        e(&element.name),
        catalog_id(&url),
        letter_type(folder)
    )
}

fn json_response(body: String) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/opds+json"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Accept, Cookie"));
    response
}

fn atom_response(body: String) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/atom+xml; charset=utf-8"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    response
}

#[tracing::instrument(level = "debug", skip(state, uri, headers, feed), fields(feed = feed.kind()))]
async fn serve(state: Arc<AppState>, uri: OriginalUri, headers: HeaderMap, feed: Feed) -> Response {
    let path = request_path(&uri.0);
    let offset = match offset_of(&uri.0) {
        Some(offset) => offset,
        None => return plain::internal_error(),
    };
    let ctx = match gate(&state, &headers, &feed).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if let Feed::Search(term) = &feed
        && term.is_empty()
    {
        // `/opds/search` redirects to the path form; `/opds/search/` is Flask's 404.
        if uri.0.path() == "/opds/search" {
            return redirect_response(&search_location(&uri.0));
        }
        return plain::not_found();
    }
    let metadata_db = ctx.settings.metadata_db();
    let app_db = state.app_db.clone();
    let access = ctx.access.clone();
    let per_page = ctx.settings.books_per_page;
    let task = feed.clone();
    let all_label = ctx.labels.get("All").to_owned();
    let stars_label = ctx.labels.text("{} Stars").to_owned();
    let locale = ctx.locale.clone();
    let search_term = match &feed {
        Feed::Search(term) => Some(term.clone()),
        _ => None,
    };
    let built = tokio::task::spawn_blocking(move || match search_term {
        Some(term) => {
            let conn = settings::open_read_only(&metadata_db)
                .map_err(|error| Refuse(format!("metadata.db: {error}")))?;
            let (visibility, values) = visible(&app_db, &access)?;
            search_page(
                &conn,
                &app_db,
                &metadata_db,
                &visibility,
                values,
                per_page,
                offset,
                &term,
            )
        }
        None => build(
            &app_db,
            &metadata_db,
            &task,
            &access,
            per_page,
            offset,
            &all_label,
            &stars_label,
            &locale,
        ),
    })
    .await;
    let page = match built {
        Ok(Ok(page)) => page,
        Ok(Err(Refuse(reason))) => {
            tracing::error!("opds {path}: {reason}");
            return plain::internal_error();
        }
        Err(error) => {
            tracing::error!("opds {path}: task failed: {error}");
            return plain::internal_error();
        }
    };
    // `request.full_path`: the path, a `?` and the raw query (a `?` even when the query is empty).
    let self_href = format!(
        "{}?{}",
        link_path(&percent_decode(uri.0.path())),
        uri.0.query().unwrap_or("")
    );
    let origin = origin_of(&headers);
    let entries = entry_count(&page);
    let (response, format) = if wants_json(&headers)
        && let Some(body) = json_feed(&ctx, &feed, &page, &self_href, &origin)
    {
        (json_response(body), "opds2")
    } else if let Some(body) = render(&ctx, &feed, &page, &self_href) {
        (atom_response(body), "atom")
    } else {
        return plain::internal_error();
    };
    track_feed(&state, &headers, &feed, format, entries);
    response
}

fn render(ctx: &Ctx, feed: &Feed, page: &Page, self_href: &str) -> Option<String> {
    match page {
        Page::Root => Some(render_root(ctx)),
        Page::Osd => Some(render_osd(ctx)),
        Page::Books { books, pagination } => {
            let shelf_base = match feed {
                Feed::ShelfDataset(id) => Some(format!("/opds/shelf/{id}")),
                _ => None,
            };
            let mut out = feed_header(
                ctx,
                self_href,
                Some(pagination),
                shelf_base.as_deref(),
                feed.atom_type(),
            );
            out.push('\n');
            if books.is_empty() {
                // `{% if entries and entries[0] %}` false: its own line only.
                out.push_str("  \n");
            } else {
                out.push_str("  \n");
                out.push_str("  ");
                for book in books {
                    out.push_str(&book_entry(book));
                }
                out.push('\n');
                out.push_str("  \n");
            }
            // Both list loops are empty on a book feed; each still emits its `{% for %}` line's spaces and newline.
            out.push_str("  \n");
            out.push_str("  \n");
            out.push_str("</feed>");
            Some(out)
        }
        Page::Search {
            books,
            pagination,
            link_query,
        } => {
            let mut out = feed_header(
                ctx,
                self_href,
                Some(pagination),
                Some(link_query),
                feed.atom_type(),
            );
            out.push('\n');
            if books.is_empty() {
                out.push_str("  \n");
            } else {
                out.push_str("  \n");
                out.push_str("  ");
                for book in books {
                    out.push_str(&book_entry(book));
                }
                out.push('\n');
                out.push_str("  \n");
            }
            out.push_str("  \n");
            out.push_str("  \n");
            out.push_str("</feed>");
            Some(out)
        }
        Page::Elements {
            elements,
            pagination,
            letters,
        } => {
            let folder = match feed {
                Feed::BooksIndex | Feed::BooksLetter(_) => "books",
                Feed::AuthorIndex | Feed::AuthorLetter(_) | Feed::AuthorDataset(_) => "author",
                Feed::PublisherIndex | Feed::PublisherDataset(_) => "publisher",
                Feed::CategoryIndex | Feed::CategoryLetter(_) | Feed::CategoryDataset(_) => {
                    "category"
                }
                Feed::SeriesIndex | Feed::SeriesLetter(_) | Feed::SeriesDataset(_) => "series",
                Feed::FormatsIndex | Feed::FormatsDataset(_) => "formats",
                Feed::RatingsIndex | Feed::RatingsDataset(_) => "ratings",
                Feed::LanguageIndex | Feed::LanguageDataset(_) => "language",
                Feed::ShelfIndex => "shelf",
                _ => return None,
            };
            let page_base = match feed {
                Feed::ShelfIndex => Some("/opds/shelfindex"),
                _ => None,
            };
            let mut out = feed_header(
                ctx,
                self_href,
                Some(pagination),
                page_base,
                feed.atom_type(),
            );
            out.push('\n');
            out.push_str("  \n");
            if *letters {
                out.push_str("  \n");
                out.push_str("  ");
                for element in elements {
                    out.push_str(&letter_entry(
                        element,
                        &format!("{folder}/letter"),
                        &ctx.now,
                    ));
                }
                out.push('\n');
            } else {
                out.push_str("  ");
                for element in elements {
                    if matches!(feed, Feed::ShelfIndex) {
                        out.push_str(&shelf_list_entry(element, &ctx.now));
                    } else {
                        out.push_str(&list_entry(element, folder, &ctx.now));
                    }
                }
                out.push('\n');
                out.push_str("  \n");
            }
            out.push_str("</feed>");
            Some(out)
        }
    }
}

async fn search_redirect(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    serve(state, uri, headers, Feed::Search(String::new())).await
}

async fn search_feed(
    State(state): State<Arc<AppState>>,
    Path(query): Path<String>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    // Flask decodes `RAW_URI` after `/opds/search/` with `unquote_plus` (a `+` is a space) and strips it.
    let _ = query;
    let raw = percent_decode_plus(uri.0.path());
    let term = raw
        .split_once("/opds/search/")
        .map_or_else(String::new, |(_, rest)| rest.to_owned());
    serve(state, uri, headers, Feed::Search(term)).await
}

/// `urllib.parse.unquote_plus`: `%XX` first, then `+` as a space.
pub fn percent_decode_plus(text: &str) -> String {
    percent_decode(&text.replace('+', " "))
}

/// `feed_normal_search`: a 302 to the path form, `offset` carried over (default 0).
fn search_location(uri: &axum::http::Uri) -> String {
    let mut term = String::new();
    let mut offset = "0".to_owned();
    for pair in uri.query().unwrap_or("").split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        match name {
            "query" => term = percent_decode_plus(value).trim().to_owned(),
            "offset" => offset = value.to_owned(),
            _ => {}
        }
    }
    format!("/opds/search/{}?offset={offset}", werkzeug_quote(&term))
}

/// werkzeug's `redirect()` body: the target appears (escaped) in the link and as its text.
fn redirect_response(location: &str) -> Response {
    let escaped = e(location);
    let body = format!(
        "<!doctype html>\n<html lang=en>\n<title>Redirecting...</title>\n<h1>Redirecting...</h1>\n<p>You should be redirected automatically to the target URL: <a href=\"{escaped}\">{escaped}</a>. If not, click the link.\n"
    );
    let mut response = (StatusCode::FOUND, body).into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/opds")),
    );
    response
}

pub(crate) fn register_lower(conn: &Connection) -> rusqlite::Result<()> {
    // `calibre_db.create_functions` replaces SQLite's ASCII-only `lower` with Python's `str.lower`, so the search's
    // `lower(...) LIKE lower(...)` folds non-ASCII letters too.
    conn.create_scalar_function(
        "lower",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let text = context.get_raw(0).as_str_or_null()?;
            Ok(text.map(str::to_lowercase))
        },
    )
}

/// `_fts_match_expression`: an FTS5 MATCH expression, or `None` when the term cannot be prefiltered.
fn fts_expression(term: &str) -> Option<String> {
    if term.contains('%') || term.contains('_') || term.chars().any(|c| (c as u32) < 32) {
        return None;
    }
    let words: Vec<&str> = term
        .split([',', ' '])
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() || words.iter().any(|word| word.chars().count() < 3) {
        return None;
    }
    Some(
        words
            .iter()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// `_fts_prefilter`: candidate ids from the trigram index in `app.db`. A stale or missing index is rebuilt first
/// ([`crate::fts_index::ensure_fresh`], the port of `_rebuild_fts_index`); only an index that cannot be built or read
/// is `None`, which is the plain LIKE scan, exactly as in Flask.
pub(crate) fn fts_ids(app_db: &FsPath, metadata_db: &FsPath, term: &str) -> Option<Vec<i64>> {
    let expression = fts_expression(term)?;
    let count = crate::fts_index::ensure_fresh(app_db, metadata_db)
        .map_err(|error| tracing::warn!("[opds] FTS index unavailable, using LIKE: {error}"))
        .ok()?;
    let index = settings::open_read_only(app_db).ok()?;
    let mut statement = index
        .prepare("SELECT rowid FROM books_fts WHERE books_fts MATCH ?1")
        .ok()?;
    let rows = statement
        .query_map([expression], |row| row.get::<_, i64>(0))
        .ok()?;
    let ids: Vec<i64> = rows.filter_map(Result::ok).collect();
    if !ids.is_empty() && ids.len() as i64 * 2 > count {
        return None;
    }
    Some(ids)
}

/// `search_query` + `get_search_results` for the guest: LIKE over title, tags, series, publishers and all author words,
/// narrowed by the trigram index when it is usable, ordered by `books.sort`.
const MAX_SEARCH_CHARS: usize = 200;
const MAX_SEARCH_WORDS: usize = 12;
const MAX_SEARCH_OFFSET: i64 = 10_000;

/// The first [`MAX_SEARCH_CHARS`] characters, cut before the word after the [`MAX_SEARCH_WORDS`]th.
fn capped_term(term: &str) -> String {
    let mut words = 0;
    let mut inside = false;
    let mut out = String::new();
    for character in term.chars().take(MAX_SEARCH_CHARS) {
        let separator = character == ',' || character == ' ';
        if !separator && !inside {
            words += 1;
            if words > MAX_SEARCH_WORDS {
                break;
            }
        }
        inside = !separator;
        out.push(character);
    }
    out.truncate(out.trim_end_matches([',', ' ']).len());
    out
}

#[allow(clippy::too_many_arguments)]
fn search_page(
    conn: &Connection,
    app_db: &FsPath,
    metadata_db: &FsPath,
    visibility: &str,
    values: Vec<rusqlite::types::Value>,
    per_page: i64,
    offset: i64,
    term: &str,
) -> Render {
    register_lower(conn).map_err(|error| Refuse(format!("lower(): {error}")))?;
    // Every word is another LIKE over every author and the offset is how many rows are collected: bound both.
    let term = capped_term(&strip_whitespace(term).to_lowercase());
    let offset = offset.min(MAX_SEARCH_OFFSET);
    let candidates = fts_ids(app_db, metadata_db, &term);
    if candidates.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Page::Search {
            books: Vec::new(),
            pagination: Pagination::new(offset / per_page + 1, per_page, 1),
            link_query: format!("/opds/search/{}", werkzeug_quote(&term)),
        });
    }
    let like = format!("%{term}%");
    let mut params: Vec<rusqlite::types::Value> = values;
    let mut filter = String::from(
        " AND (EXISTS (SELECT 1 FROM books_tags_link l JOIN tags t ON t.id = l.tag WHERE l.book = b.id AND lower(t.name) LIKE ?) \
           OR EXISTS (SELECT 1 FROM books_series_link l JOIN series s ON s.id = l.series WHERE l.book = b.id AND lower(s.name) LIKE ?) \
           OR EXISTS (SELECT 1 FROM books_authors_link l JOIN authors a ON a.id = l.author WHERE l.book = b.id",
    );
    params.push(like.clone().into());
    params.push(like.clone().into());
    for word in term.split([',', ' ']).filter(|word| !word.is_empty()) {
        filter.push_str(" AND lower(a.name) LIKE ?");
        params.push(format!("%{word}%").into());
    }
    filter.push_str(
        ")\
           OR EXISTS (SELECT 1 FROM books_publishers_link l JOIN publishers p ON p.id = l.publisher WHERE l.book = b.id AND lower(p.name) LIKE ?) \
           OR lower(b.title) LIKE ?)",
    );
    params.push(like.clone().into());
    params.push(like.into());
    if let Some(ids) = &candidates {
        filter.push_str(&format!(" AND b.id IN ({})", in_list(ids)));
        params.extend(ids.iter().map(|id| (*id).into()));
    }
    let sql = format!(
        "SELECT b.id, COALESCE(b.title, ''), COALESCE(b.uuid, ''), b.last_modified, b.pubdate,
                b.series_index, COALESCE(b.author_sort, '')
         FROM books b WHERE 1 = 1{visibility}{filter}
         ORDER BY b.sort LIMIT ?",
    );
    let window = offset.max(0) + per_page + 1;
    params.push(window.into());
    let mut statement = conn
        .prepare(&sql)
        .map_err(|error| Refuse(format!("search: {error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| Refuse(format!("search: {error}")))?;
    let mut fetched = Vec::new();
    for row in rows {
        let (id, title, uuid, last_modified, pubdate, series_index, author_sort) =
            row.map_err(|error| Refuse(format!("search: {error}")))?;
        let updated = atom_time(last_modified.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: last_modified {last_modified:?}")))?;
        let published = atom_time(pubdate.as_deref())
            .ok_or_else(|| Refuse(format!("book {id}: pubdate {pubdate:?}")))?;
        fetched.push(Book {
            id,
            title,
            uuid,
            updated,
            published,
            author_sort,
            series_index,
            ..Book::default()
        });
    }
    // `get_search_results`: one extra row tells whether more follow; the total is then an estimate.
    let has_more = fetched.len() as i64 > offset.max(0) + per_page;
    let total = if has_more {
        offset.max(0) + per_page + 1
    } else {
        fetched.len() as i64
    };
    let start = (offset.max(0) as usize).min(fetched.len());
    let end = (start + per_page as usize).min(fetched.len());
    let mut books: Vec<Book> = fetched.drain(start..end).collect();
    if !books.is_empty() {
        let ids: Vec<i64> = books.iter().map(|book| book.id).collect();
        fill_relationships(conn, &mut books, &ids)?;
    }
    Ok(Page::Search {
        books,
        pagination: Pagination::new(offset / per_page + 1, per_page, total.max(1)),
        link_query: format!("/opds/search/{}", werkzeug_quote(&term)),
    })
}

// ---------------------------------------------------------------------------------------------------------------
// OPDS 2.0 (`application/opds+json`), content-negotiated on the same URLs
// ---------------------------------------------------------------------------------------------------------------

fn feed_analytics_path(feed: &Feed) -> String {
    match feed.kind() {
        "root" => "/opds".to_owned(),
        other => format!("/opds/{other}"),
    }
}

fn entry_count(page: &Page) -> usize {
    match page {
        Page::Books { books, .. } | Page::Search { books, .. } => books.len(),
        Page::Elements { elements, .. } => elements.len(),
        _ => 0,
    }
}

fn track_feed(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    feed: &Feed,
    format: &str,
    entries: usize,
) {
    analytics::send_event(
        state,
        headers,
        &feed_analytics_path(feed),
        "opds-feed",
        serde_json::json!({
            "feed": feed.kind(),
            "format": format,
            "entries": entries.to_string(),
            "country": analytics::country(headers),
            "ua": analytics::header_text(headers, header::USER_AGENT),
        }),
        "Calibre-Web/1.0",
    );
}

/// `application/opds+json` beats the Atom type in the `Accept` header. A bare `*/*` (or no header) keeps Atom, the
/// format this catalog has always served. Parameters and `q=0` are honoured the way a client means them.
pub fn wants_json(headers: &HeaderMap) -> bool {
    let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    match (
        media_score(accept, "application/opds+json"),
        media_score(accept, "application/atom+xml"),
    ) {
        (Some(json), Some(atom)) => json > atom,
        (Some(json), None) => json > 0.0,
        _ => false,
    }
}

fn media_score(accept: &str, target: &str) -> Option<f64> {
    let (want_type, want_subtype) = target.split_once('/')?;
    let mut best: Option<f64> = None;
    for item in accept.split(',') {
        let mut pieces = item.split(';');
        let range = pieces.next().unwrap_or("").trim();
        let (range_type, range_subtype) = match range.split_once('/') {
            Some(pair) => pair,
            None => continue,
        };
        let mut quality = 1.0;
        for parameter in pieces {
            let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
            if name.trim().eq_ignore_ascii_case("q") {
                match value.trim().parse::<f64>() {
                    Ok(q) if (0.0..=1.0).contains(&q) => quality = q,
                    _ => {
                        quality = 0.0;
                    }
                }
            }
        }
        let matches = (range_type == "*" || range_type.eq_ignore_ascii_case(want_type))
            && (range_subtype == "*" || range_subtype.eq_ignore_ascii_case(want_subtype));
        if matches && quality > 0.0 {
            best = Some(best.map_or(quality, |current: f64| current.max(quality)));
        }
    }
    best
}

/// `rel` of a free download: the OPDS 1.x `open-access` alias of the spec's `download`, which the published
/// publication schema's enum lists and `download` itself does not.
pub const OPDS_OPEN_ACCESS: &str = "http://opds-spec.org/acquisition/open-access";

/// Calibre stores ISO 639-2/T (`ind`); Readium metadata wants a BCP47 tag. The codes this library uses map to their
/// 639-1 twin; anything else keeps Calibre's code (a valid 639-2 code, not a fabricated tag).
pub fn language_tag(code: &str) -> &str {
    match code {
        "ind" => "id",
        "eng" => "en",
        "msa" => "ms",
        "jav" => "jv",
        "sun" => "su",
        "nld" => "nl",
        "ara" => "ar",
        "deu" => "de",
        "fra" => "fr",
        "ita" => "it",
        "spa" => "es",
        other => other,
    }
}

fn rfc3339(atom: &str) -> String {
    atom.replace("+00:00", "Z")
}

fn origin_of(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| *v == "http" || *v == "https")
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn absolute(origin: &str, href: &str) -> String {
    format!("{origin}{href}")
}

struct Json<'a> {
    ctx: &'a Ctx,
    origin: &'a str,
    self_href: &'a str,
    page_base: &'a str,
    pagination: &'a Pagination,
}

impl Json<'_> {
    fn links(&self) -> Vec<serde_json::Value> {
        let mut links = vec![
            serde_json::json!({"rel": "self", "href": absolute(self.origin, self.self_href), "type": "application/opds+json"}),
            serde_json::json!({"rel": "start", "href": absolute(self.origin, "/opds"), "type": "application/opds+json"}),
            serde_json::json!({"rel": "up", "href": absolute(self.origin, "/opds"), "type": "application/opds+json"}),
            serde_json::json!({
                "rel": "search",
                "href": absolute(self.origin, "/opds/search{?query}"),
                "type": "application/opds+json",
                "templated": true
            }),
        ];
        let pagination = self.pagination;
        if pagination.total > 0 {
            if pagination.has_prev() {
                links.push(serde_json::json!({
                    "rel": ["first", "previous"],
                    "href": format!("{}{}?offset={}", self.origin, self.page_base, pagination.previous_offset()),
                    "type": "application/opds+json"
                }));
            } else {
                links.push(serde_json::json!({
                    "rel": "first",
                    "href": format!("{}{}?offset=0", self.origin, self.page_base),
                    "type": "application/opds+json"
                }));
            }
            if pagination.has_next() {
                links.push(serde_json::json!({
                    "rel": "next",
                    "href": format!("{}{}?offset={}", self.origin, self.page_base, pagination.next_offset()),
                    "type": "application/opds+json"
                }));
            }
            let pages = pagination.pages().max(1);
            links.push(serde_json::json!({
                "rel": "last",
                "href": format!("{}{}?offset={}", self.origin, self.page_base, (pages - 1) * pagination.per_page),
                "type": "application/opds+json"
            }));
        }
        links
    }

    fn metadata(&self, title: &str) -> serde_json::Value {
        serde_json::json!({
            "title": title,
            "modified": rfc3339(&self.ctx.now),
            "numberOfItems": self.pagination.total,
            "itemsPerPage": self.pagination.per_page,
            "currentPage": self.pagination.page
        })
    }

    fn publication(&self, book: &Book) -> serde_json::Value {
        let mut metadata = serde_json::Map::new();
        metadata.insert("@type".into(), "http://schema.org/Book".into());
        metadata.insert(
            "identifier".into(),
            format!("urn:uuid:{}", book.uuid).into(),
        );
        metadata.insert("title".into(), book.title.clone().into());
        let authors: Vec<serde_json::Value> = book
            .authors
            .iter()
            .map(|name| serde_json::json!({"name": name}))
            .collect();
        match authors.len() {
            0 => {}
            1 => {
                metadata.insert("author".into(), authors[0].clone());
            }
            _ => {
                metadata.insert("author".into(), authors.into());
            }
        }
        if let Some(publisher) = &book.publisher {
            metadata.insert("publisher".into(), publisher.clone().into());
        }
        if let Some(language) = book.languages.first() {
            metadata.insert("language".into(), language_tag(language).into());
        }
        metadata.insert("modified".into(), rfc3339(&book.updated).into());
        metadata.insert("published".into(), rfc3339(&book.published).into());
        if !book.tags.is_empty() {
            metadata.insert("subject".into(), book.tags.clone().into());
        }
        if let Some(series) = &book.series {
            let mut belongs = serde_json::Map::new();
            let mut entry = serde_json::json!({"name": series});
            if let Some(position) = book.series_index
                && let Some(object) = entry.as_object_mut()
            {
                object.insert("position".into(), position.into());
            }
            belongs.insert("series".into(), entry);
            metadata.insert("belongsTo".into(), belongs.into());
        }
        if let Some(comment) = &book.comment {
            metadata.insert("description".into(), comment.clone().into());
        }
        let mut links = Vec::new();
        for (format, _size) in &book.formats {
            let lower = format.to_lowercase();
            links.push(serde_json::json!({
                "rel": OPDS_OPEN_ACCESS,
                "href": absolute(self.origin, &format!("/opds/download/{}/{}/", book.id, lower)),
                "type": mime::for_format(&lower)
            }));
        }
        if links.is_empty() {
            links.push(serde_json::json!({
                "rel": OPDS_OPEN_ACCESS,
                "href": absolute(self.origin, &format!("/opds/download/{}/pdf/", book.id)),
                "type": "application/pdf"
            }));
        }
        serde_json::json!({
            "metadata": metadata,
            "links": links,
            "images": [{"href": absolute(self.origin, &format!("/opds/cover/{}", book.id)), "type": "image/jpeg"}]
        })
    }

    fn navigation(&self, items: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({"metadata": self.metadata(&self.metadata_title()), "links": self.links(), "navigation": items})
    }

    fn metadata_title(&self) -> String {
        self.ctx.settings.title.clone()
    }
}

/// The OPDS 2.0 document for a page, or `None` when the URL has no 2.0 form (`/opds/osd`).
pub fn json_feed(
    ctx: &Ctx,
    feed: &Feed,
    page: &Page,
    self_href: &str,
    origin: &str,
) -> Option<String> {
    let base = self_href.split('?').next().unwrap_or(self_href).to_owned();
    match page {
        Page::Osd => None,
        Page::Root => {
            let json = Json {
                ctx,
                origin,
                self_href,
                page_base: "/opds",
                pagination: &Pagination::new(1, 1, 0),
            };
            let view = ctx.access.sidebar_view;
            let mut items = vec![];
            let link = |title: &str, href: &str, items: &mut Vec<serde_json::Value>| {
                items.push(serde_json::json!({
                    "href": absolute(origin, href),
                    "title": title,
                    "type": "application/opds+json"
                }));
            };
            link(
                ctx.labels.get("Alphabetical Books"),
                "/opds/books",
                &mut items,
            );
            if view & SIDEBAR_HOT != 0 {
                link(ctx.labels.get("Hot Books"), "/opds/hot", &mut items);
            }
            if view & SIDEBAR_BEST_RATED != 0 {
                link(ctx.labels.get("Top Rated Books"), "/opds/rated", &mut items);
            }
            link(
                ctx.labels.get("Recently added Books"),
                "/opds/new",
                &mut items,
            );
            if view & SIDEBAR_RANDOM != 0 {
                link(ctx.labels.get("Random Books"), "/opds/discover", &mut items);
            }
            if view & SIDEBAR_AUTHOR != 0 {
                link(ctx.labels.get("Authors"), "/opds/author", &mut items);
            }
            if view & SIDEBAR_PUBLISHER != 0 {
                link(ctx.labels.get("Publishers"), "/opds/publisher", &mut items);
            }
            if view & SIDEBAR_CATEGORY != 0 {
                link(ctx.labels.get("Categories"), "/opds/category", &mut items);
            }
            if view & SIDEBAR_SERIES != 0 {
                link(ctx.labels.get("Series"), "/opds/series", &mut items);
            }
            if view & SIDEBAR_FORMAT != 0 {
                link(ctx.labels.get("File formats"), "/opds/formats", &mut items);
            }
            Some(json.navigation(items).to_string())
        }
        Page::Books { books, pagination } => {
            let shelf_base = match feed {
                Feed::ShelfDataset(id) => format!("/opds/shelf/{id}"),
                _ => base.clone(),
            };
            let json = Json {
                ctx,
                origin,
                self_href,
                page_base: &shelf_base,
                pagination,
            };
            let publications: Vec<serde_json::Value> =
                books.iter().map(|book| json.publication(book)).collect();
            // An empty `publications` array is outside the schema (it needs one non-empty collection): point back at the
            // catalog root instead.
            let body = if publications.is_empty() {
                serde_json::json!({
                    "metadata": json.metadata(&ctx.settings.title),
                    "links": json.links(),
                    "navigation": [{
                        "href": absolute(origin, "/opds"),
                        "title": ctx.settings.title,
                        "type": "application/opds+json"
                    }]
                })
            } else {
                serde_json::json!({
                    "metadata": json.metadata(&ctx.settings.title),
                    "links": json.links(),
                    "publications": publications
                })
            };
            Some(body.to_string())
        }
        Page::Search {
            books,
            pagination,
            link_query,
        } => {
            let json = Json {
                ctx,
                origin,
                self_href,
                page_base: link_query,
                pagination,
            };
            let publications: Vec<serde_json::Value> =
                books.iter().map(|book| json.publication(book)).collect();
            // A feed must contain a non-empty `publications` or `navigation` collection; with no hit, the search link
            // is the one useful thing to offer.
            let body = if publications.is_empty() {
                serde_json::json!({
                    "metadata": json.metadata(&ctx.settings.title),
                    "links": json.links(),
                    "navigation": [{
                        "href": absolute(origin, "/opds/search{?query}"),
                        "title": ctx.labels.get("Search"),
                        "type": "application/opds+json",
                        "templated": true
                    }]
                })
            } else {
                serde_json::json!({
                    "metadata": json.metadata(&ctx.settings.title),
                    "links": json.links(),
                    "publications": publications
                })
            };
            Some(body.to_string())
        }
        Page::Elements {
            elements,
            pagination,
            letters,
        } => {
            let folder = match feed {
                Feed::BooksIndex | Feed::BooksLetter(_) => "books",
                Feed::AuthorIndex | Feed::AuthorLetter(_) | Feed::AuthorDataset(_) => "author",
                Feed::PublisherIndex | Feed::PublisherDataset(_) => "publisher",
                Feed::CategoryIndex | Feed::CategoryLetter(_) | Feed::CategoryDataset(_) => {
                    "category"
                }
                Feed::SeriesIndex | Feed::SeriesLetter(_) | Feed::SeriesDataset(_) => "series",
                Feed::FormatsIndex | Feed::FormatsDataset(_) => "formats",
                Feed::RatingsIndex | Feed::RatingsDataset(_) => "ratings",
                Feed::LanguageIndex | Feed::LanguageDataset(_) => "language",
                Feed::ShelfIndex => "shelf",
                _ => return None,
            };
            let json = Json {
                ctx,
                origin,
                self_href,
                page_base: &base,
                pagination,
            };
            let url_folder = if *letters {
                format!("{folder}/letter")
            } else {
                folder.to_owned()
            };
            let items: Vec<serde_json::Value> = elements
                .iter()
                .map(|element| {
                    serde_json::json!({
                        "href": absolute(origin, &format!("/opds/{url_folder}/{}", werkzeug_quote(&element.id))),
                        "title": element.name,
                        "type": "application/opds+json"
                    })
                })
                .collect();
            Some(json.navigation(items).to_string())
        }
    }
}

fn render_root(ctx: &Ctx) -> String {
    let title = e(&ctx.settings.title);
    let mut out = String::with_capacity(4096);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\">\n");
    out.push_str("  <icon>/static/favicon.ico</icon>\n");
    out.push_str(&format!("  <id>{FEED_ID}</id>\n"));
    out.push_str(&format!("  <updated>{}</updated>\n", ctx.now));
    out.push_str(&format!(
        "  <link rel=\"self\" href=\"/opds\" type=\"{ATOM_NAV}\"/>\n"
    ));
    out.push_str(&format!(
        "  <link rel=\"start\" title=\"{}\" href=\"/opds\"\n        type=\"{ATOM_NAV}\"/>\n",
        e(ctx.labels.get("Start"))
    ));
    out.push_str("  <link rel=\"search\"\n      href=\"/opds/osd\"\n      type=\"application/opensearchdescription+xml\"/>\n");
    out.push_str(&format!(
        "  <link type=\"{ATOM_ACQUISITION}\" rel=\"search\" title=\"{}\" href=\"/opds/search/{{searchTerms}}\" />\n",
        e(ctx.labels.get("Search"))
    ));
    out.push_str(&format!("  <title>{title}</title>\n  <author>\n    <name>{title}</name>\n    <uri>https://github.com/janeczku/calibre-web</uri>\n  </author>\n"));
    // Lines 18-24: the one unconditional entry.
    out.push_str(&format!(
        "  <entry>\n    <title>{}</title>\n    <link href=\"/opds/books\" type=\"{ATOM_NAV}\"/>\n    <id>{}</id>\n    <updated>{}</updated>\n    <content type=\"text\">{}</content>\n  </entry>\n",
        e(ctx.labels.get("Alphabetical Books")),
        catalog_id("/opds/books"),
        ctx.now,
        e(ctx.labels.get("Books sorted alphabetically"))
    ));
    let view = ctx.access.sidebar_view;
    // (bit, text before `{% if %}`, text after the entry and before `{% endif %}` = the endif line's leading
    // spaces, text after `{% endif %}`, the entry, shown). Jinja emits every line's literal text, so a skipped block
    // leaves its prefix and suffix on one line and the endif line's leading spaces belong to the body.
    struct Block {
        prefix: &'static str,
        endif_leading: &'static str,
        suffix: &'static str,
        entry: Option<(&'static str, &'static str, &'static str)>,
        shown: bool,
    }
    let blocks = [
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "  \n",
            entry: Some((
                "Hot Books",
                "Popular publications from this catalog based on Downloads.",
                "/opds/hot",
            )),
            shown: view & SIDEBAR_HOT != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some((
                "Top Rated Books",
                "Popular publications from this catalog based on Rating.",
                "/opds/rated",
            )),
            shown: view & SIDEBAR_BEST_RATED != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Recently added Books", "The latest Books", "/opds/new")),
            shown: true,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "  \n",
            entry: Some(("Random Books", "Show Random Books", "/opds/discover")),
            shown: view & SIDEBAR_RANDOM != 0,
        },
        // `SIDEBAR_READ_AND_UNREAD and not current_user.is_anonymous`: never for the guest, which is all Rust serves.
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: None,
            shown: false,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Authors", "Books ordered by Author", "/opds/author")),
            shown: view & SIDEBAR_AUTHOR != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            // Line 87 of `index.xml` indents this `<entry>` by three spaces.
            entry: Some((
                "Publishers",
                "Books ordered by publisher",
                "/opds/publisher",
            )),
            shown: view & SIDEBAR_PUBLISHER != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Categories", "Books ordered by category", "/opds/category")),
            shown: view & SIDEBAR_CATEGORY != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Series", "Books ordered by series", "/opds/series")),
            shown: view & SIDEBAR_SERIES != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Languages", "Books ordered by Languages", "/opds/language")),
            shown: view & SIDEBAR_LANGUAGE != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: "  ",
            suffix: "\n",
            entry: Some(("Ratings", "Books ordered by Rating", "/opds/ratings")),
            shown: view & SIDEBAR_RATING != 0,
        },
        Block {
            prefix: "  ",
            endif_leading: " ",
            suffix: "\n",
            entry: Some((
                "File formats",
                "Books ordered by file formats",
                "/opds/formats",
            )),
            shown: view & SIDEBAR_FORMAT != 0,
        },
    ];
    for block in blocks {
        out.push_str(block.prefix);
        if let (true, Some((label, content, href))) = (block.shown, block.entry) {
            let indent = if href == "/opds/publisher" {
                "   "
            } else {
                "  "
            };
            out.push_str(&format!(
                "\n{indent}<entry>\n    <title>{}</title>\n    <link href=\"{href}\" type=\"{}\"/>\n    <id>{}</id>\n    <updated>{}</updated>\n    <content type=\"text\">{}</content>\n  </entry>\n",
                e(ctx.labels.get(label)),
                root_feed_type(href),
                catalog_id(href),
                ctx.now,
                e(ctx.labels.get(content))
            ));
        }
        if block.shown {
            out.push_str(block.endif_leading);
        }
        out.push_str(block.suffix);
    }
    // Lines 140-148: the shelf entry (`g.allow_anonymous`, which the gate requires); its link has two spaces and its
    // body starts with the two spaces that end the `{% if %}` line.
    out.push_str(&format!(
        "   \n  <entry>\n    <title>{}</title>\n    <link  href=\"/opds/shelfindex\" type=\"{ATOM_NAV}\"/>\n    <id>{}</id>\n    <updated>{}</updated>\n    <content type=\"text\">{}</content>\n  </entry>\n  \n</feed>",
        e(ctx.labels.get("Shelves")),
        catalog_id("/opds/shelfindex"),
        ctx.now,
        e(ctx.labels.get("Books organized in shelves"))
    ));
    out
}

fn render_osd(ctx: &Ctx) -> String {
    let title = e(&ctx.settings.title);
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\">\n",
            "   <LongName>{title}</LongName>\n",
            "   <ShortName>{title}</ShortName>\n",
            "   <Description>{description}</Description>\n",
            "   <Developer>Janeczku</Developer>\n",
            "   <Contact>https://github.com/janeczku/calibre-web</Contact>\n",
            "   <Url type=\"application/atom+xml;profile=opds-catalog;kind=acquisition\"\n        template=\"/opds/search/{{searchTerms}}\"/>\n",
            "   <Url type=\"application/atom+xml;profile=opds-catalog;kind=acquisition\"\n        template=\"/opds/search?query={{searchTerms}}\"/>\n",
            "   <SyndicationRight>open</SyndicationRight>\n",
            "   <Language>en</Language>\n",
            "   <OutputEncoding>UTF-8</OutputEncoding>\n",
            "   <InputEncoding>UTF-8</InputEncoding>\n",
            "</OpenSearchDescription>"
        ),
        title = title,
        description = e(ctx
            .labels
            .get("Indonesian rare books, zine, and open access ebook archive"))
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_search_term_is_cut_to_twelve_words_and_two_hundred_characters() {
        assert_eq!(super::capped_term("doe, john"), "doe, john");
        assert_eq!(super::capped_term(&"a,".repeat(400)), ["a"; 12].join(","));
        assert_eq!(super::capped_term(&"é".repeat(500)).chars().count(), 200);
    }

    use super::{
        Catalog, Pagination, atom_time, format_float, fts_expression, language_tag, letter_pattern,
        link_path, media_score, percent_decode, percent_decode_plus, py_slice, unlink_path,
        wants_json, werkzeug_quote,
    };
    use axum::http::{HeaderMap, HeaderValue, header};

    #[test]
    fn letter_patterns_match_the_character_not_the_like_wildcard() {
        assert_eq!(letter_pattern("A"), "A%");
        assert_eq!(letter_pattern("%"), "\\%%");
        assert_eq!(letter_pattern("_"), "\\_%");
        assert_eq!(letter_pattern("\\"), "\\\\%");
        assert_eq!(letter_pattern("\u{4eba}"), "\u{4eba}%");
    }

    fn accepts(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn opds_json_wins_only_when_the_client_ranks_it_first() {
        assert!(wants_json(&accepts(
            "application/opds+json;q=1.0, application/atom+xml;profile=opds-catalog;q=0.9, */*;q=0.3"
        )));
        assert!(wants_json(&accepts("application/opds+json")));
        assert!(!wants_json(&accepts("*/*")));
        assert!(!wants_json(&accepts(
            "application/atom+xml;profile=opds-catalog;q=1.0, application/opds+json;q=0.5"
        )));
        assert!(!wants_json(&accepts("application/opds+json;q=0")));
        assert_eq!(
            media_score("application/*;q=0.4", "application/opds+json"),
            Some(0.4)
        );
        assert_eq!(media_score("text/html", "application/opds+json"), None);
    }

    #[test]
    fn the_fts_expression_matches_flasks_rules() {
        assert_eq!(
            fts_expression("buku sekolah").as_deref(),
            Some("\"buku\" \"sekolah\"")
        );
        assert!(fts_expression("100%").is_none());
        assert!(fts_expression("a_b").is_none());
        assert!(
            fts_expression("ab").is_none(),
            "trigram needs three characters"
        );
        assert_eq!(
            fts_expression("buku,sekolah").as_deref(),
            Some("\"buku\" \"sekolah\"")
        );
        assert_eq!(
            fts_expression("say \"hi\"").as_deref(),
            Some("\"say\" \"\"\"hi\"\"\"")
        );
        assert!(fts_expression("a\u{1}b").is_none());
    }

    #[test]
    fn atom_timestamps_and_float_formatting_follow_flask() {
        assert_eq!(
            atom_time(Some("2026-11-29 15:15:20.155143+00:00")).as_deref(),
            Some("2026-11-29T15:15:20+00:00")
        );
        assert!(atom_time(Some("not a date")).is_none());
        assert!(atom_time(None).is_none());
        assert_eq!(format_float(Some(4.0), 2), "4");
        assert_eq!(format_float(Some(4.5), 2), "4.50");
        assert_eq!(format_float(Some(1.25), 2), "1.25");
        assert_eq!(format_float(Some(0.0), 2), "0.0");
        assert_eq!(format_float(None, 2), "None");
    }

    #[test]
    fn paths_and_letters_are_quoted_like_werkzeug() {
        assert_eq!(werkzeug_quote("A"), "A");
        assert_eq!(werkzeug_quote("\""), "%22");
        assert_eq!(werkzeug_quote("#"), "%23");
        assert_eq!(werkzeug_quote("a b"), "a%20b");
        assert_eq!(werkzeug_quote("&'()*+,/:;=@"), "&'()*+,/:;=@");
        assert_eq!(
            percent_decode("/opds/books/letter/%22"),
            "/opds/books/letter/\""
        );
        assert_eq!(percent_decode_plus("buku+sekolah"), "buku sekolah");
    }

    #[test]
    fn link_paths_escape_only_what_breaks_a_link_and_round_trip() {
        assert_eq!(
            link_path("/opds/category/letter/%"),
            "/opds/category/letter/%25"
        );
        assert_eq!(
            link_path("/opds/category/letter/#"),
            "/opds/category/letter/%23"
        );
        // Everything else keeps Flask's bytes.
        assert_eq!(
            link_path("/opds/category/letter/\"&+-"),
            "/opds/category/letter/\"&+-"
        );
        for path in [
            "/opds/books/letter/%",
            "/a%23b",
            "/a#b",
            "/%25",
            "/50%/?x",
            "%%",
        ] {
            assert_eq!(unlink_path(&link_path(path)), path, "{path}");
        }
        // One pass: the text `%23` encodes to `%2523` and decodes back to `%23`, not to `#`.
        assert_eq!(link_path("%23"), "%2523");
        assert_eq!(unlink_path("%2523"), "%23");
    }

    #[test]
    fn pagination_follows_the_flask_object() {
        let pagination = Pagination::new(2, 30, 61);
        assert!(pagination.has_prev());
        assert!(pagination.has_next());
        assert_eq!(pagination.next_offset(), 60);
        assert_eq!(pagination.previous_offset(), 0);
        assert!(Pagination::new(1, 30, 60).has_next(), "page 2 of 60 exists");
        assert!(!Pagination::new(1, 30, 30).has_next());
        assert!(!Pagination::new(1, 30, 0).has_next());
        assert_eq!(py_slice(5, 0, 3), (0, 3));
        assert_eq!(py_slice(5, 3, 9), (3, 5));
        assert_eq!(py_slice(5, 9, 12), (5, 5));
        assert_eq!(py_slice(5, -1, 3), (4, 4));
    }

    #[test]
    fn language_tags_map_calibre_codes() {
        assert_eq!(language_tag("ind"), "id");
        assert_eq!(language_tag("msa"), "ms");
        assert_eq!(
            language_tag("rus"),
            "rus",
            "an unmapped code is kept, never invented"
        );
    }

    #[test]
    fn a_gettext_catalog_is_read_from_both_byte_orders() {
        fn mo(entries: &[(&str, &str)], little: bool) -> Vec<u8> {
            let header_size = 28;
            let data_start = header_size + entries.len() * 16;
            let mut original_table = Vec::new();
            let mut translated_table = Vec::new();
            let mut payload = Vec::new();
            for (id, text) in entries {
                let id_offset = data_start + payload.len();
                payload.extend_from_slice(id.as_bytes());
                payload.push(0);
                let text_offset = data_start + payload.len();
                payload.extend_from_slice(text.as_bytes());
                payload.push(0);
                let (id_length, text_length) = (id.len(), text.len());
                for (table, length, offset) in [
                    (&mut original_table, id_length, id_offset),
                    (&mut translated_table, text_length, text_offset),
                ] {
                    let word = |v: u32| {
                        if little {
                            v.to_le_bytes()
                        } else {
                            v.to_be_bytes()
                        }
                    };
                    table.extend_from_slice(&word(length as u32));
                    table.extend_from_slice(&word(offset as u32));
                }
            }
            let mut out = Vec::new();
            let word = |v: u32| {
                if little {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }
            };
            let originals_offset = header_size;
            let translations_offset = originals_offset + original_table.len();
            out.extend_from_slice(&if little {
                [0xde, 0x12, 0x04, 0x95]
            } else {
                [0x95, 0x04, 0x12, 0xde]
            });
            // magic, revision, nstrings, originals offset, translations offset, hash size, hash offset
            for value in [
                0,
                entries.len() as u32,
                originals_offset as u32,
                translations_offset as u32,
                0,
                0,
            ] {
                out.extend_from_slice(&word(value));
            }
            out.extend_from_slice(&original_table);
            out.extend_from_slice(&translated_table);
            out.extend_from_slice(&payload);
            out
        }
        for little in [true, false] {
            let data = mo(&[("Next", "Selanjutnya"), ("Search", "Telusuri")], little);
            let catalog = Catalog::parse(&data).expect("parses");
            assert_eq!(
                catalog.messages.get("Next").map(String::as_str),
                Some("Selanjutnya")
            );
            assert_eq!(catalog.messages.get("Missing").map(String::as_str), None);
        }
        assert!(Catalog::parse(b"not a catalog").is_none());
    }
}

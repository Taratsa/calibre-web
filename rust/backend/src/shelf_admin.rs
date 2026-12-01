//! Shelf reads and mutations, the Rust port of the useful surface of `cps/shelf.py`.
//!
//! Public shelves are readable by anonymous visitors; private shelves require their owner. Public mutation requires the
//! `edit_shelf_role`, private mutation requires ownership. Every write is an app.db transaction plus an audit row.

use crate::admin::ROLE_ADMIN;
use crate::download::escape_html as e;
use crate::library::visibility_clause;
use crate::twofa::{client_ip, csrf_ok, locale, now, page, parse_form, redirect};
use crate::{AppState, auth_page, authdb, session, settings};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;

const ROLE_EDIT_SHELFS: i64 = 1 << 6;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/shelf/{*rest}", get(show))
        .route("/simpleshelf/{id}", get(simple))
        .route("/shelf/create", get(create_form).post(create))
        .route("/shelf/edit/{id}", get(edit_form).post(edit))
        .route("/shelf/delete/{id}", post(delete))
        .route("/shelf/order/{id}", get(order_form).post(order))
        .route("/shelf/add/{shelf}/{book}", post(add))
        .route("/shelf/remove/{shelf}/{book}", post(remove))
        .route("/shelf/massadd/{id}", post(mass_add))
        .route("/shelf/massremove/{id}", post(mass_remove))
}

#[derive(Clone)]
struct User {
    settings: settings::Settings,
    id: i64,
    role: i64,
    language: String,
    denied: String,
    allowed: String,
    locale: &'static str,
    secret: Vec<u8>,
    name: String,
}

async fn user(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<User, Box<Response>> {
    let settings = state.settings().await.map_err(|_| login(next))?;
    let secret = state.secret(&settings);
    let locale = locale(headers);
    let access = match session::identify(state, &settings, headers).await {
        Ok(session::Who::User(access) | session::Who::Anonymous(access)) => access,
        Err(_) => return Err(login(next)),
    };
    let id = access.id;
    let app_db = state.app_db.clone();
    let name = tokio::task::spawn_blocking(move || authdb::user_name(&app_db, id))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_else(|| "Guest".to_owned());
    Ok(User {
        settings: (*settings).clone(),
        id,
        role: access.role,
        language: access.language,
        denied: access.denied,
        allowed: access.allowed,
        locale,
        secret,
        name,
    })
}

fn login(next: &str) -> Box<Response> {
    let encoded: String = form_urlencoded::byte_serialize(next.as_bytes()).collect();
    Box::new(redirect(&format!("/login?next={encoded}"), None))
}

async fn signed_in_user(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
) -> Result<User, Box<Response>> {
    let user = user(state, headers, next).await?;
    if user.id == 0 || user.role & 32 != 0 {
        return Err(login(next));
    }
    Ok(user)
}

fn can_edit(user: &User, public: bool, owner: i64) -> bool {
    (public && user.role & ROLE_EDIT_SHELFS != 0) || (!public && owner == user.id)
}

fn html(body: String, status: StatusCode) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn parse_id(value: &str) -> Option<i64> {
    value.parse().ok()
}

fn csrf(user: &User, headers: &HeaderMap) -> String {
    session::session_csrf(headers, &user.secret, now())
        .ok()
        .flatten()
        .map(|value| session::csrf_token(&user.secret, &value, now()))
        .unwrap_or_default()
}

async fn shelf_info(
    app_db: &std::path::Path,
    id: i64,
) -> Result<Option<(String, bool, i64, String)>, String> {
    let app_db = app_db.to_owned();
    tokio::task::spawn_blocking(move || {
        let connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        connection
            .query_row(
                "SELECT name,is_public,COALESCE(user_id,0),COALESCE(uuid,'') FROM shelf WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, i64>(1)? != 0,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let rest = uri.path().strip_prefix("/shelf/").unwrap_or("");
    let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    let Some(id) = parts.first().and_then(|value| parse_id(value)) else {
        return page(
            auth_page::notice_page(
                "Pustaka",
                locale(&headers),
                "404",
                "Not found",
                Some(("/", "Home")),
            ),
            StatusCode::NOT_FOUND,
        );
    };
    let sort = parts.get(1).copied().unwrap_or("stored").to_owned();
    let page_number = parts
        .get(2)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1)
        .max(1);
    let user = match user(&state, &headers, "/shelf").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let metadata_db = user.settings.metadata_db();
    let app_db = state.app_db.clone();
    let user_for_query = user.clone();
    let result = tokio::task::spawn_blocking(move || {
        load_books(
            &app_db,
            &metadata_db,
            id,
            &sort,
            page_number,
            &user_for_query,
        )
    })
    .await;
    match result {
        Ok(Ok((name, books, total))) => {
            let mut body = format!(
                "<h1 class=\"plain-title\">{}</h1><p>{} books</p><div class=\"plain-grid\">",
                e(&name),
                total
            );
            for (book_id, title) in books {
                body.push_str(&format!(
                    "<article><a href=\"/book/{book_id}/\"><img src=\"/cover/{book_id}\" alt=\"{}\" loading=\"lazy\"></a><p><a href=\"/book/{book_id}/\">{}</a></p></article>",
                    e(&title),
                    e(&title)
                ));
            }
            body.push_str("</div>");
            html(
                auth_page::layout(
                    &user.settings.title,
                    user.locale,
                    "Shelf",
                    &body,
                    None,
                    Some(&user.name),
                ),
                StatusCode::OK,
            )
        }
        Ok(Err(_)) => page(
            auth_page::notice_page(
                &user.settings.title,
                user.locale,
                "404",
                "Shelf not found",
                Some(("/", "Home")),
            ),
            StatusCode::NOT_FOUND,
        ),
        Err(_) => page(
            auth_page::notice_page(
                &user.settings.title,
                user.locale,
                "500",
                "Could not read shelf",
                Some(("/", "Home")),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

type ShelfBooks = (String, Vec<(i64, String)>, i64);

fn load_books(
    app_db: &std::path::Path,
    metadata_db: &std::path::Path,
    shelf_id: i64,
    sort: &str,
    page: i64,
    user: &User,
) -> Result<ShelfBooks, String> {
    let app = authdb::open(app_db).map_err(|error| error.to_string())?;
    let (name, public, owner, _uuid): (String, bool, i64, String) = app
        .query_row(
            "SELECT name,is_public,COALESCE(user_id,0),COALESCE(uuid,'') FROM shelf WHERE id = ?1",
            [shelf_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)? != 0,
                    row.get(2)?,
                    row.get(3)?,
                ))
            },
        )
        .map_err(|error| error.to_string())?;
    if !public && owner != user.id {
        return Err("not visible".to_owned());
    }
    let metadata = settings::open_read_only(metadata_db).map_err(|error| error.to_string())?;
    let order = match sort {
        "new" => "b.timestamp DESC",
        "old" => "b.timestamp ASC",
        "abc" => "b.sort ASC",
        "zyx" => "b.sort DESC",
        "pubnew" => "b.pubdate DESC",
        "pubold" => "b.pubdate ASC",
        _ => "l.\"order\" ASC",
    };
    let (filter, extra) = visibility_clause(&user.language, &user.denied, &user.allowed);
    let base = format!(
        "FROM book_shelf_link l JOIN books b ON b.id = l.book_id WHERE l.shelf = ?{}",
        filter
    );
    let mut count_values: Vec<rusqlite::types::Value> = vec![shelf_id.into()];
    count_values.extend(extra.clone());
    let total = metadata
        .query_row(
            &format!("SELECT count(*) {base}"),
            rusqlite::params_from_iter(count_values),
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| error.to_string())?;
    let per_page = 60_i64;
    let offset = (page - 1) * per_page;
    let mut values: Vec<rusqlite::types::Value> = vec![shelf_id.into()];
    values.extend(extra);
    values.push(per_page.into());
    values.push(offset.into());
    let mut statement = metadata
        .prepare(&format!(
            "SELECT b.id,b.title {base} ORDER BY {order} LIMIT ? OFFSET ?"
        ))
        .map_err(|error| error.to_string())?;
    let books = statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok((name, books, total))
}

async fn simple(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    show(
        State(state),
        headers,
        OriginalUri(
            format!("/shelf/{id}/stored/1")
                .parse::<axum::http::Uri>()
                .unwrap(),
        ),
    )
    .await
}

async fn create_form(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    form(State(state), headers, None).await
}

async fn edit_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    form(State(state), headers, parse_id(&id)).await
}

async fn form(State(state): State<Arc<AppState>>, headers: HeaderMap, id: Option<i64>) -> Response {
    let user = match signed_in_user(&state, &headers, "/shelf/create").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let values = if let Some(id) = id {
        match shelf_info(&state.app_db, id).await {
            Ok(Some((name, public, owner, _))) if can_edit(&user, public, owner) => {
                Some((name, public, id))
            }
            _ => None,
        }
    } else {
        Some((String::new(), false, 0))
    };
    let Some((name, public, id)) = values else {
        return page(
            auth_page::notice_page(
                &user.settings.title,
                user.locale,
                "403",
                "Not allowed",
                Some(("/", "Home")),
            ),
            StatusCode::FORBIDDEN,
        );
    };
    let token = csrf(&user, &headers);
    let action = if id == 0 {
        "/shelf/create".to_owned()
    } else {
        format!("/shelf/edit/{id}")
    };
    let body = format!(
        "<h1 class=\"plain-title\">Shelf</h1><form method=\"post\" action=\"{action}\" class=\"plain-section\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><label>Name <input name=\"title\" value=\"{}\" required></label><label><input type=\"checkbox\" name=\"is_public\"{}> Public</label><button type=\"submit\">Save</button></form>",
        e(&token),
        e(&name),
        if public { " checked" } else { "" }
    );
    html(
        auth_page::layout(
            &user.settings.title,
            user.locale,
            "Shelf",
            &body,
            None,
            Some(&user.name),
        ),
        StatusCode::OK,
    )
}

async fn create(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    mutate_shelf(state, headers, body, None).await
}

async fn edit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    mutate_shelf(state, headers, body, parse_id(&id)).await
}

async fn mutate_shelf(
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Bytes,
    id: Option<i64>,
) -> Response {
    let user = match signed_in_user(&state, &headers, "/shelf/create").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &user.secret, now()).await {
        return redirect("/shelf/create?error=csrf", None);
    }
    let name = crate::twofa::field(&form, "title")
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return redirect("/shelf/create?error=name", None);
    }
    let public = crate::twofa::field(&form, "is_public").is_some();
    if public && user.role & (ROLE_ADMIN | ROLE_EDIT_SHELFS) == 0 {
        return redirect("/shelf/create?error=permission", None);
    }
    let app_db = state.app_db.clone();
    let uid = user.id;
    let ip = client_ip(&headers);
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(|error| error.to_string())?;
        let shelf_id = if let Some(id) = id {
            let row: Option<(bool, i64)> = transaction
                .query_row(
                    "SELECT is_public,COALESCE(user_id,0) FROM shelf WHERE id=?1",
                    [id],
                    |row| Ok((row.get::<_, i64>(0)? != 0, row.get(1)?)),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let Some((old_public, owner)) = row else {
                return Err("not found".to_owned());
            };
            if !can_edit(&user, old_public, owner) {
                return Err("permission".to_owned());
            }
            let duplicate: i64 = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM shelf WHERE name=?1 AND is_public=?2 AND id<>?3 AND (is_public=1 OR user_id=?4))",
                    params![name, public, id, uid],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if duplicate != 0 {
                return Err("duplicate".to_owned());
            }
            transaction
                .execute(
                    "UPDATE shelf SET name=?1,is_public=?2,last_modified=datetime('now') WHERE id=?3",
                    params![name, public, id],
                )
                .map_err(|error| error.to_string())?;
            id
        } else {
            let duplicate: i64 = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM shelf WHERE name=?1 AND is_public=?2 AND (is_public=1 OR user_id=?3))",
                    params![name, public, uid],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if duplicate != 0 {
                return Err("duplicate".to_owned());
            }
            transaction
                .execute(
                    "INSERT INTO shelf(uuid,name,is_public,user_id,kobo_sync,created,last_modified) VALUES(?1,?2,?3,?4,0,datetime('now'),datetime('now'))",
                    params![uuid::Uuid::new_v4().to_string(), name, public, uid],
                )
                .map_err(|error| error.to_string())?;
            transaction.last_insert_rowid()
        };
        authdb::touch_external(&transaction).map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            uid,
            if id.is_some() { "changed" } else { "created" },
            "shelf",
            Some(&shelf_id.to_string()),
            "Shelf metadata changed",
            &ip,
        );
        Ok::<_, String>(shelf_id)
    })
    .await;
    match result {
        Ok(Ok(id)) => redirect(&format!("/shelf/{id}"), None),
        _ => redirect("/shelf/create?error=save", None),
    }
}

async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Some(id) = parse_id(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match signed_in_user(&state, &headers, "/shelf").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &user.secret, now()).await {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(|error| error.to_string())?;
        let row: Option<(String, bool, i64, String)> = transaction
            .query_row(
                "SELECT name,is_public,COALESCE(user_id,0),COALESCE(uuid,'') FROM shelf WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((name, public, owner, uuid)) = row else {
            return Err("not found".to_owned());
        };
        if !can_edit(&user, public, owner) {
            return Err("permission".to_owned());
        }
        transaction
            .execute("DELETE FROM book_shelf_link WHERE shelf=?1", [id])
            .map_err(|error| error.to_string())?;
        transaction
            .execute("DELETE FROM shelf WHERE id=?1", [id])
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO shelf_archive(uuid,user_id,last_modified) VALUES(?1,?2,datetime('now'))",
                params![uuid, owner],
            )
            .map_err(|error| error.to_string())?;
        authdb::touch_external(&transaction).map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user.id,
            "delete",
            "shelf",
            Some(&id.to_string()),
            &format!("Shelf deleted: {name}"),
            &ip,
        );
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => redirect("/", None),
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn order_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = parse_id(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match signed_in_user(&state, &headers, "/shelf/order").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let app_db = state.app_db.clone();
    let metadata_db = user.settings.metadata_db();
    let user_for_query = user.clone();
    let rows = tokio::task::spawn_blocking(move || {
        load_books(&app_db, &metadata_db, id, "stored", 1, &user_for_query)
    })
    .await;
    let Ok(Ok((name, books, _))) = rows else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let token = csrf(&user, &headers);
    let mut body = format!(
        "<h1>Shelf order: {}</h1><form method=\"post\"><input type=\"hidden\" name=\"csrf_token\" value=\"{}\"><ol>",
        e(&name),
        e(&token)
    );
    for (book_id, title) in books {
        body.push_str(&format!(
            "<li><input type=\"hidden\" name=\"{book_id}\" value=\"{book_id}\">{}</li>",
            e(&title)
        ));
    }
    body.push_str("</ol><button>Save</button></form>");
    html(
        auth_page::layout(
            &user.settings.title,
            user.locale,
            "Shelf order",
            &body,
            None,
            Some(&user.name),
        ),
        StatusCode::OK,
    )
}

async fn order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Some(id) = parse_id(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let user = match signed_in_user(&state, &headers, "/shelf/order").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &user.secret, now()).await {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let row: Option<(bool, i64, String)> = transaction
            .query_row(
                "SELECT is_public,COALESCE(user_id,0),name FROM shelf WHERE id=?1",
                [id],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((public, owner, name)) = row else {
            return Err("not found".to_owned());
        };
        if !can_edit(&user, public, owner) {
            return Err("permission".to_owned());
        }
        for (key, value) in &form {
            if key == "csrf_token" {
                continue;
            }
            if let (Ok(book_id), Ok(order)) = (key.parse::<i64>(), value.parse::<i64>()) {
                transaction
                    .execute(
                        "UPDATE book_shelf_link SET \"order\"=?1 WHERE shelf=?2 AND book_id=?3",
                        params![order, id, book_id],
                    )
                    .map_err(|error| error.to_string())?;
            }
        }
        transaction
            .execute(
                "UPDATE shelf SET last_modified=datetime('now') WHERE id=?1",
                [id],
            )
            .map_err(|error| error.to_string())?;
        authdb::touch_external(&transaction).map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user.id,
            "edit",
            "shelf",
            Some(&id.to_string()),
            &format!("Shelf order changed for: {name}"),
            &ip,
        );
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => redirect(&format!("/shelf/{id}"), None),
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((shelf, book)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    link_change(state, headers, shelf, book, body, true).await
}

async fn remove(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((shelf, book)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    link_change(state, headers, shelf, book, body, false).await
}

async fn link_change(
    state: Arc<AppState>,
    headers: HeaderMap,
    shelf_value: String,
    book_value: String,
    body: Bytes,
    add: bool,
) -> Response {
    let (Some(shelf), Some(book)) = (parse_id(&shelf_value), parse_id(&book_value)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let user = match signed_in_user(&state, &headers, "/shelf").await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let form = parse_form(&String::from_utf8_lossy(&body));
    if !csrf_ok(&state, &headers, &form, &user.secret, now()).await {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let app_db = state.app_db.clone();
    let ip = client_ip(&headers);
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = authdb::open(&app_db).map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(|error| error.to_string())?;
        let row: Option<(bool, i64, String)> = transaction
            .query_row(
                "SELECT is_public,COALESCE(user_id,0),name FROM shelf WHERE id=?1",
                [shelf],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((public, owner, name)) = row else {
            return Err("not found".to_owned());
        };
        if !can_edit(&user, public, owner) {
            return Err("permission".to_owned());
        }
        let exists: i64 = transaction
            .query_row("SELECT EXISTS(SELECT 1 FROM books WHERE id=?1)", [book], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if exists == 0 {
            return Err("book".to_owned());
        }
        if add {
            let duplicate: i64 = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM book_shelf_link WHERE shelf=?1 AND book_id=?2)",
                    params![shelf, book],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if duplicate != 0 {
                return Err("duplicate".to_owned());
            }
            let max: i64 = transaction
                .query_row(
                    "SELECT COALESCE(max(\"order\"),0) FROM book_shelf_link WHERE shelf=?1",
                    [shelf],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "INSERT INTO book_shelf_link(book_id,\"order\",shelf,date_added) VALUES(?1,?2,?3,datetime('now'))",
                    params![book, max + 1, shelf],
                )
                .map_err(|error| error.to_string())?;
        } else {
            let deleted = transaction
                .execute(
                    "DELETE FROM book_shelf_link WHERE shelf=?1 AND book_id=?2",
                    params![shelf, book],
                )
                .map_err(|error| error.to_string())?;
            if deleted == 0 {
                return Err("already removed".to_owned());
            }
        }
        transaction
            .execute("UPDATE shelf SET last_modified=datetime('now') WHERE id=?1", [shelf])
            .map_err(|error| error.to_string())?;
        authdb::touch_external(&transaction).map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        authdb::audit_resource(
            &app_db,
            user.id,
            if add { "create" } else { "delete" },
            "shelf_book",
            Some(&format!("{shelf}:{book}")),
            &format!("Book {book} {} shelf {name}", if add { "added to" } else { "removed from" }),
            &ip,
        );
        Ok::<_, String>(())
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

// The old search page stored its result IDs in Flask process memory. The Astro search has no equivalent state, so these
// two legacy bulk actions remain Flask fallback until the search page exposes a signed selection payload.
async fn mass_add() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}
async fn mass_remove() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

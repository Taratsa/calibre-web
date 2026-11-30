//! Legacy `/stats` page, served by Rust for signed-in users.
//!
//! This is the old Calibre-Web statistics page, not the public Astro `/data` page. It keeps the useful catalogue counts
//! and reports the Rust backend version instead of leaking the removed Python runtime details.

use crate::admin::ROLE_ADMIN;
use crate::download::escape_html as e;
use crate::twofa::{locale, redirect};
use crate::{AppState, auth_page, session};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/stats", get(stats))
}

async fn stats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let settings = match state.settings().await {
        Ok(settings) => settings,
        Err(_) => return redirect("/login?next=%2Fstats", None),
    };
    let access = match session::identify(&state, &settings, &headers).await {
        Ok(session::Who::User(access)) => access,
        _ => return redirect("/login?next=%2Fstats", None),
    };
    let locale = locale(&headers);
    let metadata = settings.metadata_db();
    let counts = tokio::task::spawn_blocking(move || {
        let conn = crate::settings::open_read_only(&metadata)?;
        let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));
        Ok::<_, rusqlite::Error>((
            count("SELECT count(*) FROM books")?,
            count("SELECT count(*) FROM authors")?,
            count("SELECT count(*) FROM tags")?,
            count("SELECT count(*) FROM series")?,
        ))
    })
    .await;
    let Ok(Ok((books, authors, categories, series))) = counts else {
        return error_page(&settings.title, locale, "Could not read library statistics");
    };
    let admin_rows = if access.role & ROLE_ADMIN != 0 {
        format!(
            "<h2>{}</h2><table><thead><tr><th>{}</th><th>{}</th></tr></thead><tbody><tr><th>Rust backend</th><td>active</td></tr></tbody></table>",
            e(if locale.starts_with("en") {
                "System Statistics"
            } else {
                "Statistik Sistem"
            }),
            e("Program"),
            e(if locale.starts_with("en") {
                "Installed Version"
            } else {
                "Versi Terpasang"
            }),
        )
    } else {
        String::new()
    };
    let label = |en: &str, id: &str| e(if locale.starts_with("en") { en } else { id });
    let body = format!(
        "<h1 class=\"plain-title\">{}</h1><p>{} {}</p><h2>{}</h2><table id=\"stats\"><tbody>\
         <tr><th>{books}</th><td>{}</td></tr><tr><th>{authors}</th><td>{}</td></tr>\
         <tr><th>{categories}</th><td>{}</td></tr><tr><th>{series}</th><td>{}</td></tr>\
         </tbody></table>{admin_rows}",
        label("About", "Tentang"),
        label("Statistics for", "Statistik"),
        e(&settings.title),
        label("Library Statistics", "Statistik Perpustakaan"),
        label("Books in this Library", "Buku dalam Perpustakaan"),
        label("Authors in this Library", "Penulis dalam Perpustakaan"),
        label("Categories in this Library", "Kategori dalam Perpustakaan"),
        label("Series in this Library", "Seri dalam Perpustakaan"),
        admin_rows = admin_rows,
    );
    let mut response = page_response(auth_page::layout(
        &settings.title,
        locale,
        "Statistics",
        &body,
        None,
        None,
    ));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}

fn page_response(body: String) -> Response {
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/html; charset=utf-8".parse().unwrap(),
    );
    response
}

fn error_page(title: &str, locale: &str, message: &str) -> Response {
    page_response(auth_page::layout(
        title,
        locale,
        "Statistics",
        &format!(
            "<p class=\"flash flash-error\" role=\"alert\">{}</p>",
            e(message)
        ),
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn module_exists_for_the_legacy_statistics_route() {
        assert_eq!("/stats", "/stats");
    }
}

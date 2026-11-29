//! The signed-in-administrator gate shared by the Rust admin pages (`/admin/clippings`, `/fulltext/run`).
//!
//! Identity and CSRF are the session cookie Flask verifies (`session::identify`, `session::csrf_matches`), the same way
//! `/me/2fa` and `/admin/books` do it; the role check is Flask's `ROLE_ADMIN` bit. Anything else gets the login redirect
//! (anonymous, an unverifiable cookie) or a 403 page (a signed-in account without the role).

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use crate::auth_page;
use crate::twofa::{locale, page, redirect};
use crate::{AppState, authdb, session};

pub const ROLE_ADMIN: i64 = 1;

pub struct Admin {
    pub settings: crate::settings::Settings,
    pub id: i64,
    pub name: String,
    pub secret: Vec<u8>,
    pub locale: &'static str,
}

/// The administrator, or the response to send instead.
pub async fn require_admin(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    next: &str,
    forbidden: (&'static str, &'static str),
) -> Result<Admin, Box<Response>> {
    let target: String = form_urlencoded::byte_serialize(next.as_bytes()).collect();
    let to_login = || Box::new(redirect(&format!("/login?next={target}"), None));
    let settings = state.settings().await.map_err(|_| to_login())?;
    let secret = state.secret(&settings);
    let locale = locale(headers);
    let access = match session::identify(state, &settings, headers).await {
        Ok(session::Who::User(access)) => access,
        _ => return Err(to_login()),
    };
    let (app_db, user_id) = (state.app_db.clone(), access.id);
    let name = tokio::task::spawn_blocking(move || authdb::user_name(&app_db, user_id))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .ok_or_else(to_login)?;
    if access.role & ROLE_ADMIN == 0 {
        let (english, indonesian) = forbidden;
        return Err(Box::new(page(
            auth_page::notice_page(
                &settings.title,
                locale,
                "403",
                if locale.starts_with("en") {
                    english
                } else {
                    indonesian
                },
                Some(("/", "Home")),
            ),
            StatusCode::FORBIDDEN,
        )));
    }
    Ok(Admin {
        settings: (*settings).clone(),
        id: access.id,
        name,
        secret,
        locale,
    })
}

/// The CSRF token a page's forms and `hx-headers`/`fetch` carry for this session.
pub fn csrf_value(admin: &Admin, headers: &HeaderMap) -> String {
    let at = crate::twofa::now();
    session::session_csrf(headers, &admin.secret, at)
        .ok()
        .flatten()
        .map(|value| session::csrf_token(&admin.secret, &value, at))
        .unwrap_or_default()
}

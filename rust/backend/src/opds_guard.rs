//! `/opds/*`: Basic-auth identity for the feeds, the 2FA refusal and the catch-all 404.
//!
//! Flask's Basic auth is a second way into an account: a correct username and password there opens a session cookie
//! that the admin pages accept, which would walk straight past the second factor. So for an account with 2FA enabled a
//! Basic-auth request is refused (403, with a message saying to sign in through the login page). A wrong password is
//! answered `401` with a Basic challenge by the route that needed an identity.
//!
//! Every `/opds/...` path that no Rust route serves is a plain 404 (after the 2FA refusal, so the answer does not
//! reveal which routes exist to a client that cannot use them anyway).

use crate::authdb::{self, LoginUser};
use crate::{AppState, password, plain, settings};
use axum::Router;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/opds/{*rest}", any(guard))
}

/// `Authorization: Basic base64(user:password)` → the two halves.
fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = crate::session::base64_decode(encoded.trim())?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    Some((user.to_owned(), password.to_owned()))
}

/// The catch-all: every `/opds/...` path that no Rust route serves. A Basic-auth request of an account with 2FA still
/// gets the 403 (it must never look like a path that would have accepted the password), everything else is a 404.
async fn guard(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let path = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_owned(), |value| value.as_str().to_owned());
    if let Some(refused) = refuse_two_factor_basic_auth(&state, &headers, &path).await {
        return refused;
    }
    plain::not_found()
}

/// What the request's `Authorization` header amounts to.
pub(crate) enum BasicOutcome {
    /// No `Authorization: Basic` header.
    Absent,
    /// A Basic header whose user or password is wrong (Flask: 401 with a Basic challenge).
    Invalid,
    /// Correct credentials of an account with two-step verification: the 403 to send.
    TwoFactor(Response),
    /// Correct credentials: act as this user.
    User(settings::Access),
}

/// A Basic header together with the account it names, when the password is right.
enum Checked {
    Absent,
    Invalid,
    Verified(LoginUser),
}

/// A hash of a password nobody knows, verified for unknown usernames so the response time does not reveal which
/// accounts exist. Generated once; the cost is one scrypt.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| password::generate("not-a-real-opds-account"));

/// A throwaway hash for equal-time password checks of unknown usernames (login and Basic auth).
pub(crate) fn dummy_hash() -> String {
    DUMMY_HASH.clone()
}
/// scrypt is 32 MiB per attempt: bound how many Basic-auth verifications run at once across the process.
static SCRYPT: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(8));
/// One verification at a time per address and per username (striped, so memory is fixed): checking the counters,
/// verifying and recording the failure must not interleave, or parallel guesses all pass the check.
static IP_LOCKS: [Mutex<()>; 64] = [const { Mutex::const_new(()) }; 64];
static NAME_LOCKS: [Mutex<()>; 64] = [const { Mutex::const_new(()) }; 64];

fn stripe<'a>(locks: &'a [Mutex<()>; 64], key: &str) -> &'a Mutex<()> {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    &locks[(hasher.finish() % 64) as usize]
}

async fn check_basic(state: &Arc<AppState>, headers: &HeaderMap) -> Checked {
    let Some((name, password)) = basic_credentials(headers) else {
        return Checked::Absent;
    };
    let lookup = name.trim().to_lowercase();
    let ip = crate::twofa::client_ip(headers);
    let minute = Duration::from_secs(60);
    let day = Duration::from_secs(86400);
    let name_key = format!("basic-name:{lookup}");
    let day_key = format!("basic-name-day:{lookup}");
    let ip_key = format!("basic-ip:{ip}");
    // Always the address first, then the name, so two requests cannot wait on each other.
    let _ip_turn = stripe(&IP_LOCKS, &ip).lock().await;
    let _name_turn = stripe(&NAME_LOCKS, &lookup).lock().await;
    // Failed attempts only: a working OPDS client keeps its own counters empty.
    if state.limits.blocked(&name_key, 3, minute)
        || state.limits.blocked(&day_key, 40, day)
        || state.limits.blocked(&ip_key, 10, minute)
    {
        return Checked::Invalid;
    }
    if password.len() > 256 {
        return Checked::Invalid;
    }
    let app_db = state.app_db.clone();
    let user = tokio::task::spawn_blocking(move || authdb::find_user(&app_db, &lookup))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    let (stored, known) = match &user {
        Some(user) => (user.password.clone(), true),
        None => (DUMMY_HASH.clone(), false),
    };
    let permit = SCRYPT.acquire().await.ok();
    let verified = tokio::task::spawn_blocking(move || password::verify(&stored, &password))
        .await
        .unwrap_or(false);
    drop(permit);
    if verified && known {
        state.limits.clear(&name_key);
        state.limits.clear(&day_key);
        state.limits.clear(&ip_key);
        Checked::Verified(user.expect("a verified login has a user"))
    } else {
        state.limits.allow(&name_key, 3, minute);
        state.limits.allow(&day_key, 40, day);
        state.limits.allow(&ip_key, 10, minute);
        Checked::Invalid
    }
}

/// `verify_password` of `cps/usermanagement.py` for a request that carries Basic credentials. The Guest account with
/// anonymous browsing on needs no password (Flask returns it as is), which the caller treats as no identity at all.
pub(crate) async fn basic_identity(state: &Arc<AppState>, headers: &HeaderMap) -> BasicOutcome {
    let Some((name, _)) = basic_credentials(headers) else {
        return BasicOutcome::Absent;
    };
    let guest = name.trim().eq_ignore_ascii_case("guest");
    let anonymous_browse =
        matches!(state.settings().await, Ok(settings) if settings.anonymous_browse);
    if guest && anonymous_browse {
        return BasicOutcome::Absent;
    }
    match check_basic(state, headers).await {
        Checked::Absent | Checked::Invalid => BasicOutcome::Invalid,
        Checked::Verified(user) => {
            if user.name.eq_ignore_ascii_case("guest") {
                return BasicOutcome::Invalid;
            }
            if user.has_twofa() {
                return BasicOutcome::TwoFactor(two_factor_refusal(user.id, ""));
            }
            let app_db = state.app_db.clone();
            let id = user.id;
            match tokio::task::spawn_blocking(move || settings::load_access(&app_db, Some(id)))
                .await
            {
                Ok(Ok(Some(access))) => BasicOutcome::User(access),
                _ => BasicOutcome::Invalid,
            }
        }
    }
}

/// 403 when the request carries correct Basic credentials of an account with two-step verification, else `None`.
pub(crate) async fn refuse_two_factor_basic_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    path: &str,
) -> Option<Response> {
    let Checked::Verified(user) = check_basic(state, headers).await else {
        return None;
    };
    if user.name == "Guest" || !user.has_twofa() {
        return None;
    }
    Some(two_factor_refusal(user.id, path))
}

fn two_factor_refusal(user_id: i64, path: &str) -> Response {
    tracing::warn!(
        "refused Basic auth for user {user_id} on {path}: two-step verification is enabled"
    );
    let text = "This account uses two-step verification.\n\
                Sign in at /login with your password and a code from your authenticator app.\n";
    let mut response = (StatusCode::FORBIDDEN, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

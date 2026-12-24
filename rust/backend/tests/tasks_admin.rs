//! `/tasks` and its htmx-compatible rows/cancel endpoints against the Rust queue.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use taratsa_backend::{
    AppState,
    jobs::{Ctx, Job, Queue},
    router,
};
use tempfile::TempDir;
use tokio::time::{Duration, sleep};
use tower::ServiceExt;

const KEY: &[u8] = b"fixture-secret-key-for-the-tasks-tests";
const PASSWORD_HASH: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

struct Fixture {
    app: axum::Router,
    state: Arc<AppState>,
    _dir: TempDir,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(".key"),
        "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=",
    )
    .unwrap();
    let app_db = dir.path().join("app.db");
    let conn = Connection::open(&app_db).unwrap();
    conn.execute_batch(include_str!("data/app_schema.sql"))
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO settings (id, config_calibre_dir, config_calibre_web_title, config_anonbrowse,
             config_default_role, config_default_show, config_default_locale, config_default_language,
             config_books_per_page, config_login_type, mail_server, config_uploading)
         VALUES (1, '{lib}', 'Pustaka', 1, 262, 4217, 'id', 'all', 30, 0, 'mail.example.org', 1);
         INSERT INTO flask_settings (flask_session_key) VALUES (x'0707070707070707070707070707070707070707070707070707070707070707');
         INSERT INTO user (id, name, email, role, password, locale, sidebar_view, default_language, denied_tags, allowed_tags,
                           denied_column_value, allowed_column_value, view_settings, kobo_only_shelves_sync)
           VALUES (0, '__anonymous__', '__anonymous__@invalid', 0, '', 'en', 0, 'all', NULL, NULL, NULL, NULL, '{{}}', 0),
                  (1, 'adminzxc', 'a@example.org', 479, '{hash}', 'en', 4217, 'all', '', '', '', '', '{{}}', 0),
                  (2, 'Guest', '', 290, '', 'id', 20553, 'all', '', '', '', '', '{{}}', 0),
                  (4, 'hermes', 'h@example.org', 260, '{hash}', 'id', 4168, 'all', '', '', '', '', '{{}}', 0);",
        lib = dir.path().join("library").display(),
        hash = PASSWORD_HASH,
    )).unwrap();
    drop(conn);
    taratsa_backend::authdb::ensure_schema(&app_db);
    let mut state = Arc::new(AppState::new(app_db.clone(), 1));
    {
        let state_mut = Arc::get_mut(&mut state).unwrap();
        state_mut.secret_key_override = Some(KEY.to_vec());
        state_mut.umami_url = None;
    }
    Fixture {
        app: router(state.clone()),
        state,
        _dir: dir,
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn cookie(&self) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or("").to_owned())
            .find(|value| !value.ends_with('='))
    }

    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }

    fn csrf(&self) -> String {
        let marker = "name=\"csrf_token\" value=\"";
        let start = self.body.find(marker).expect("CSRF token") + marker.len();
        self.body[start..].split('"').next().unwrap().to_owned()
    }
}

async fn request(
    fixture: &Fixture,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<String>,
) -> Reply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "pustaka.example")
        .header(header::USER_AGENT, "tasks-tests")
        .header("x-forwarded-for", "203.0.113.7");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(body)
        }
        None => Body::empty(),
    };
    let response = fixture
        .app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
    }
}

async fn login(fixture: &Fixture, user: &str) -> String {
    let page = request(fixture, "GET", "/login", None, None).await;
    let anonymous = page
        .cookie()
        .or_else(|| {
            page.headers
                .get(header::SET_COOKIE)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.split(';').next().unwrap_or("").to_owned())
        })
        .unwrap_or_else(|| panic!("anonymous cookie status={} body={}", page.status, page.body));
    let response = request(
        fixture,
        "POST",
        "/login",
        Some(&anonymous),
        Some(format!(
            "username={user}&password=correct+horse&csrf_token={}&next=%2Ftasks",
            page.csrf()
        )),
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND, "{}", response.body);
    assert!(
        response.cookie().is_some(),
        "login response: {}",
        response.body
    );
    response.cookie().unwrap()
}

struct Hold {
    release: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

impl Job for Hold {
    fn name(&self) -> String {
        "Hold job".to_owned()
    }
    fn cancellable(&self) -> bool {
        true
    }
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        self.started.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            if ctx.cancelled() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }
}

async fn wait_started(queue: &Queue, number: u64) {
    for _ in 0..200 {
        if queue
            .tasks()
            .iter()
            .any(|task| task.num == number && task.stat == taratsa_backend::jobs::Stat::Started)
        {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
    panic!("task did not start: {:?}", queue.tasks());
}

#[tokio::test]
async fn tasks_page_has_admin_rows_and_non_admins_only_see_their_tasks() {
    let fixture = fixture();
    let admin_cookie = login(&fixture, "adminzxc").await;
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let hold = fixture.state.queue().add(
        Some("adminzxc"),
        Hold {
            release: release.clone(),
            started: started.clone(),
        },
        false,
    );
    wait_started(fixture.state.queue(), hold).await;
    let admin_page = request(&fixture, "GET", "/tasks", Some(&admin_cookie), None).await;
    assert_eq!(admin_page.status, StatusCode::OK);
    assert!(admin_page.body.contains("Hold job"));
    assert!(admin_page.body.contains("adminzxc"));
    assert!(admin_page.body.contains("Cancel"));
    let hermes_cookie = login(&fixture, "hermes").await;
    let hermes_page = request(&fixture, "GET", "/tasks", Some(&hermes_cookie), None).await;
    assert_eq!(hermes_page.status, StatusCode::OK);
    assert!(!hermes_page.body.contains("Hold job"));
    release.store(true, Ordering::SeqCst);
    sleep(Duration::from_millis(30)).await;
}

struct ProgressHold {
    release: Arc<AtomicBool>,
}

impl Job for ProgressHold {
    fn name(&self) -> String {
        "Progress hold".to_owned()
    }
    fn cancellable(&self) -> bool {
        true
    }
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        ctx.progress(0.25);
        while !self.release.load(Ordering::SeqCst) {
            if ctx.cancelled() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_running_task_with_progress_shows_an_eta() {
    let fixture = fixture();
    let cookie = login(&fixture, "adminzxc").await;
    let release = Arc::new(AtomicBool::new(false));
    let number = fixture.state.queue().add(
        Some("adminzxc"),
        ProgressHold {
            release: release.clone(),
        },
        false,
    );
    for _ in 0..200 {
        if fixture
            .state
            .queue()
            .tasks()
            .iter()
            .any(|task| task.num == number && task.progress == 0.25)
        {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let page = request(&fixture, "GET", "/tasks", Some(&cookie), None).await;
    assert!(page.body.contains("<th>ETA</th>"), "{}", page.body);
    let rows = request(&fixture, "GET", "/tasks/rows", Some(&cookie), None).await;
    assert!(
        rows.body
            .contains(r#"<td>25 %</td><td class="plain-muted">~"#),
        "{}",
        rows.body
    );
    release.store(true, Ordering::SeqCst);
    sleep(Duration::from_millis(30)).await;
}

#[tokio::test]
async fn rows_poll_and_admin_cancel_use_the_same_csrf_contract() {
    let fixture = fixture();
    let cookie = login(&fixture, "adminzxc").await;
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let number = fixture.state.queue().add(
        Some("adminzxc"),
        Hold {
            release: release.clone(),
            started: started.clone(),
        },
        false,
    );
    wait_started(fixture.state.queue(), number).await;
    let page = request(&fixture, "GET", "/tasks", Some(&cookie), None).await;
    let rows = request(&fixture, "GET", "/tasks/rows", Some(&cookie), None).await;
    assert_eq!(rows.status, StatusCode::OK);
    assert!(rows.body.contains("taskrows") && rows.body.contains("Hold job"));
    let bad = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/cancel"),
        Some(&cookie),
        Some("csrf_token=bad".to_owned()),
    )
    .await;
    assert_eq!(bad.status, StatusCode::SEE_OTHER);
    assert_eq!(bad.location(), "/tasks?error=csrf");
    let good = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/cancel"),
        Some(&cookie),
        Some(format!("csrf_token={}", page.csrf())),
    )
    .await;
    assert_eq!(good.status, StatusCode::OK);
    assert!(good.body.contains("Ended") || good.body.contains("Berakhir"));
    for _ in 0..100 {
        if fixture
            .state
            .queue()
            .tasks()
            .iter()
            .any(|task| task.num == number && task.stat.dead())
        {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    assert!(started.load(Ordering::SeqCst));
    release.store(true, Ordering::SeqCst);
}

#[tokio::test]
async fn the_rows_list_the_newest_task_first() {
    let fixture = fixture();
    let cookie = login(&fixture, "adminzxc").await;
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let older = fixture.state.queue().add(
        Some("adminzxc"),
        Hold {
            release: release.clone(),
            started: started.clone(),
        },
        false,
    );
    let newer = fixture.state.queue().add(
        Some("adminzxc"),
        Hold {
            release: release.clone(),
            started: started.clone(),
        },
        false,
    );
    for _ in 0..200 {
        if fixture.state.queue().tasks().len() == 2 {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let rows = request(&fixture, "GET", "/tasks/rows", Some(&cookie), None).await;
    let newer_row = rows.body.find(&format!("/tasks/{newer}/cancel")).unwrap();
    let older_row = rows.body.find(&format!("/tasks/{older}/cancel")).unwrap();
    assert!(newer_row < older_row, "{}", rows.body);
    release.store(true, Ordering::SeqCst);
}

#[tokio::test]
async fn anonymous_and_non_admin_cancel_are_refused() {
    let fixture = fixture();
    let anonymous = request(&fixture, "GET", "/tasks", None, None).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert!(anonymous.location().starts_with("/login?next="));
    let hermes = login(&fixture, "hermes").await;
    let refused = request(
        &fixture,
        "POST",
        "/tasks/1/cancel",
        Some(&hermes),
        Some(String::new()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

struct Pausable {
    steps: Arc<std::sync::atomic::AtomicUsize>,
}

impl Job for Pausable {
    fn name(&self) -> String {
        "Pausable job".to_owned()
    }
    fn cancellable(&self) -> bool {
        true
    }
    fn pausable(&self) -> bool {
        true
    }
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        match self.run_resumable(ctx) {
            taratsa_backend::jobs::JobResult::Completed(result) => result,
            taratsa_backend::jobs::JobResult::Paused(_) => Err("paused".to_owned()),
        }
    }
    fn run_resumable(self: Box<Self>, ctx: &Ctx) -> taratsa_backend::jobs::JobResult {
        while self.steps.load(Ordering::SeqCst) < 200 {
            if ctx.cancelled() {
                return taratsa_backend::jobs::JobResult::Completed(Ok(()));
            }
            if ctx.pause_requested() {
                return taratsa_backend::jobs::JobResult::Paused(self);
            }
            self.steps.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        taratsa_backend::jobs::JobResult::Completed(Ok(()))
    }
}

#[tokio::test]
async fn admin_pauses_and_resumes_a_task_and_others_cannot() {
    let fixture = fixture();
    let cookie = login(&fixture, "adminzxc").await;
    let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let number = fixture.state.queue().add(
        Some("adminzxc"),
        Pausable {
            steps: steps.clone(),
        },
        false,
    );
    wait_started(fixture.state.queue(), number).await;
    let page = request(&fixture, "GET", "/tasks", Some(&cookie), None).await;
    assert!(page.body.contains(&format!("/tasks/{number}/pause")));
    assert!(page.body.contains(&format!("/tasks/{number}/cancel")));
    let token = page.csrf();

    let bad = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/pause"),
        Some(&cookie),
        Some("csrf_token=bad".to_owned()),
    )
    .await;
    assert_eq!(bad.location(), "/tasks?error=csrf");
    let hermes = login(&fixture, "hermes").await;
    let refused = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/pause"),
        Some(&hermes),
        Some(String::new()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let paused = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/pause"),
        Some(&cookie),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(paused.status, StatusCode::OK);
    for _ in 0..200 {
        if fixture.state.queue().tasks()[0].paused {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let rows = request(&fixture, "GET", "/tasks/rows", Some(&cookie), None).await;
    assert!(rows.body.contains("Paused") && rows.body.contains(&format!("/tasks/{number}/resume")));
    assert!(!rows.body.contains(&format!("/tasks/{number}/pause")));
    let at_pause = steps.load(Ordering::SeqCst);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(
        steps.load(Ordering::SeqCst),
        at_pause,
        "no work while paused"
    );

    let resumed = request(
        &fixture,
        "POST",
        &format!("/tasks/{number}/resume"),
        Some(&cookie),
        Some(format!("csrf_token={token}")),
    )
    .await;
    assert_eq!(resumed.status, StatusCode::OK);
    for _ in 0..600 {
        if fixture.state.queue().tasks()[0].stat.dead() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(steps.load(Ordering::SeqCst), 200);
    assert_eq!(
        fixture.state.queue().tasks()[0].stat,
        taratsa_backend::jobs::Stat::Success
    );
}

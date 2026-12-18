//! `POST /metadata_backup`: queue every book for Calibre's metadata backup.
//!
//! Port of `cps/admin.py::queue_metadata_backup` -> `helper.set_all_metadata_dirty` ->
//! `cps/tasks/metadata_backup.py::TaskBackupMetadata(set_dirty=True)`. That task is the only way the application ever
//! ran the backup: it does not write `metadata.opf` files itself, it inserts a `metadata_dirtied` row into
//! `metadata.db` for each book that has none (`CalibreDB.set_metadata_dirty`), and Calibre (desktop or `calibredb`)
//! drains that table by writing the OPF files. The task's other mode (`set_dirty=False`, which generates the OPF with
//! lxml and writes it into the library) has no caller anywhere in `cps/` (`helper.py` is the single construction site
//! and passes `set_dirty=True`; `schedule.get_scheduled_tasks` has no metadata-backup entry, its `schedule_metadata_backup`
//! flag is only stored), so it is deliberately not ported: a Rust path that wrote into `library/` would be new behaviour.
//!
//! The Flask response is `json.dumps({"text": <translated success message>})`, returned as a plain string (so
//! `text/html`); the dashboard's jQuery handler and the plain admin script both read it that way. The message is
//! translated for the signed-in user's stored locale, as `get_locale()` does for a logged-in user.

use crate::AppState;
use crate::admin::require_admin;
use crate::jobs::{Ctx, Job};
use crate::pyjson::{Py, dumps};
use crate::twofa::{csrf_ok, now, parse_form};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const FORBIDDEN: (&str, &str) = (
    "Only administrators can use this maintenance action.",
    "Hanya administrator yang dapat menggunakan tindakan pemeliharaan ini.",
);

const SUCCESS_MSGID: &str =
    "Success! Books queued for Metadata Backup, please check Tasks for result";
const QUEUED_MSGID: &str = "Queue all books for metadata backup";

/// `gettext` of [`SUCCESS_MSGID`] per locale (`cps/translations/*/messages.mo`); a locale without an entry (including
/// `id`, whose translation is empty) shows the English msgid, as gettext does.
const SUCCESS: &[(&str, &str)] = &[
    (
        "ar",
        "تم بنجاح! الكتب في قائمة انتظار النسخ الاحتياطي للبيانات الوصفية، يُرجى مراجعة \"المهام\" لمعرفة النتيجة",
    ),
    (
        "de",
        "Bücher wurden für Metadaten Backup eingereiht, für das Ergebnis bitte Aufgaben überprüfen",
    ),
    (
        "es",
        "Libros en cola para la copia de seguridad de metadatos, por favor verifica las tareas para ver el resultado",
    ),
    (
        "fr",
        "Succès ! Livres mis en file d'attente pour la sauvegarde des métadonnées, veuillez vérifier les tâches pour connaître le résultat.",
    ),
    (
        "gl",
        "Éxito! Libros postos na cola para a copia de seguridade dos metadatos, por favor comproba o resultado nas Tarefas",
    ),
    (
        "it",
        "Tutto OK! Libri in coda per il backup dei metadati, controlla le attività per il risultato",
    ),
    (
        "ko",
        "메타데이터 백업이 작업에 추가되었습니다. 작업 결과를 확인해주세요.",
    ),
    (
        "pl",
        "Sukces! Książki zostały umieszczone w kolejce do utworzenia kopii zapasowej metadanych, sprawdź zakładkę ",
    ),
    (
        "pt_BR",
        "Sucesso! Livros enfileirados para backup de Metadados, por favor verifique Tarefas para o resultado",
    ),
    (
        "sk",
        "Úspech! Knihy boli zaradená do zálohovania metadát, skontrolujte si Úlohy na kontrolu",
    ),
    (
        "sl",
        "Uspeh! Knjige so v čakalni vrsti za varnostno kopiranje metapodatkov, za rezultat preverite opravila",
    ),
    (
        "zh_Hans_CN",
        "成功！书籍已排队进行元数据备份，请检查任务列表以获取结果",
    ),
];

/// `gettext` of [`QUEUED_MSGID`], the task's own message.
const QUEUED: &[(&str, &str)] = &[
    (
        "ar",
        "وضع جميع الكتب في قائمة الانتظار لنسخ البيانات الوصفية احتياطيًا",
    ),
    ("de", "Alle Bücher für Metadaten Backup einreihen"),
    (
        "es",
        "Poner en cola todos los libros para la copia de seguridad de metadatos",
    ),
    (
        "fr",
        "Mettre tous les livres en file d'attente pour la sauvegarde des métadonnées",
    ),
    (
        "gl",
        "Pon todos os libros en cola para a copia de seguridade dos metadatos",
    ),
    ("id", "Antrian semua buku untuk cadangan metadata"),
    (
        "it",
        "Metti in coda tutti i libri per il backup dei metadati",
    ),
    ("ko", "메타데이터 백업이 작업에 추가되었습니다."),
    (
        "nl",
        "Voeg alle boeken toe aan de wachtrij voor het maken van een metagegevens backup",
    ),
    (
        "no",
        "Sett alle bøker i kø for sikkerhetskopiering av metadata",
    ),
    ("pl", "Zaplanuj backup metadanych dla wszystkich książek"),
    (
        "pt",
        "Enviar todos os livros para lista de espera para cópia de segurança de metadados",
    ),
    (
        "pt_BR",
        "Enfileirar todos os livros para backup de Metadados",
    ),
    ("sk", "Zaradiť všetky knihy na zálohovanie metadát"),
    (
        "sl",
        "Vse knjige v vrsti za varnostno kopiranje metapodatkov",
    ),
    ("zh_Hans_CN", "将所有书籍加入元数据备份队列"),
    ("zh_Hant_TW", "將所有書籍排入元數據備份佇列"),
];

fn translate(table: &[(&str, &'static str)], msgid: &'static str, locale: &str) -> String {
    table
        .iter()
        .find(|(code, _)| *code == locale)
        .map_or(msgid, |(_, text)| text)
        .to_owned()
}

/// `TaskBackupMetadata(set_dirty=True)`: one `metadata_dirtied` row for every book that has none.
pub struct QueueAllBooks {
    pub metadata_db: PathBuf,
    /// The enqueuing user's locale, for the task's message.
    pub locale: String,
}

impl Job for QueueAllBooks {
    fn name(&self) -> String {
        "Metadata backup".to_owned()
    }

    fn cancellable(&self) -> bool {
        true
    }

    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
        ctx.message(translate(QUEUED, QUEUED_MSGID, &self.locale));
        mark_all_dirty(&self.metadata_db)
            .map_err(|error| format!("Error adding book for backup: {error}"))?;
        Ok(())
    }
}

/// `set_all_books_dirty`: the existing rows keep their ids; new rows follow in book order. One transaction, so a
/// failure leaves the table untouched (the Python session rolls back).
pub fn mark_all_dirty(metadata_db: &std::path::Path) -> rusqlite::Result<usize> {
    let mut conn = Connection::open_with_flags(
        metadata_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(30))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let added = tx.execute(
        "INSERT OR IGNORE INTO metadata_dirtied (book) SELECT id FROM books ORDER BY id",
        [],
    )?;
    tx.commit()?;
    Ok(added)
}

fn user_locale(app_db: &std::path::Path, user_id: i64) -> String {
    crate::settings::open_read_only(app_db)
        .ok()
        .and_then(|conn| {
            conn.query_row("SELECT locale FROM user WHERE id = ?1", [user_id], |row| {
                row.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
        })
        .filter(|locale| !locale.is_empty())
        .unwrap_or_else(|| "en".to_owned())
}

fn csrf_form(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    let mut form = parse_form(&String::from_utf8_lossy(body));
    if let Some(token) = headers
        .get("x-csrftoken")
        .and_then(|value| value.to_str().ok())
        .filter(|token| !token.is_empty())
    {
        form.push(("csrf_token".to_owned(), token.to_owned()));
    }
    form
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let mut response = (
        status,
        json!({"success": false, "message": message}).to_string(),
    )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// `POST /metadata_backup`: admin + CSRF, queue the job and answer `{"text": "<message>"}` like Flask.
pub async fn run_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let admin = match require_admin(&state, &headers, parts.uri.path(), FORBIDDEN).await {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    if !csrf_ok(
        &state,
        &headers,
        &csrf_form(&headers, &body),
        &admin.secret,
        now(),
    )
    .await
    {
        return error_response(StatusCode::BAD_REQUEST, "CSRF token missing or invalid");
    }
    tracing::warn!("Queuing all books for metadata backup");
    let app_db = state.app_db.clone();
    let user_id = admin.id;
    let locale = tokio::task::spawn_blocking(move || user_locale(&app_db, user_id))
        .await
        .unwrap_or_else(|_| "en".to_owned());
    let job = QueueAllBooks {
        metadata_db: admin.settings.metadata_db(),
        locale: locale.clone(),
    };
    state.queue().add(Some(&admin.name), job, false);
    let text = translate(SUCCESS, SUCCESS_MSGID, &locale);
    // Flask returns the `json.dumps` string as is, so the content type is its default `text/html`.
    let mut response = dumps(&Py::obj([("text", Py::str(text))])).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("metadata.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT);
                 CREATE TABLE metadata_dirtied(id INTEGER PRIMARY KEY,
                                               book INTEGER NOT NULL,
                                               UNIQUE(book));
                 INSERT INTO books VALUES (1, 'a'), (2, 'b'), (3, 'c'), (5, 'e');
                 INSERT INTO metadata_dirtied (book) VALUES (3);",
            )
            .unwrap();
        path
    }

    #[test]
    fn every_book_gets_one_row_and_existing_rows_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = library(dir.path());
        assert_eq!(mark_all_dirty(&path).unwrap(), 3);
        let conn = Connection::open(&path).unwrap();
        let rows: Vec<(i64, i64)> = conn
            .prepare("SELECT id, book FROM metadata_dirtied ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, vec![(1, 3), (2, 1), (3, 2), (4, 5)]);
        // a second run adds nothing
        assert_eq!(mark_all_dirty(&path).unwrap(), 0);
    }

    #[test]
    fn a_missing_table_is_an_error_with_flasks_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE books (id INTEGER PRIMARY KEY)")
            .unwrap();
        assert!(mark_all_dirty(&path).is_err());
    }

    #[test]
    fn messages_follow_the_catalog() {
        assert_eq!(translate(SUCCESS, SUCCESS_MSGID, "id"), SUCCESS_MSGID);
        assert_eq!(translate(SUCCESS, SUCCESS_MSGID, "en"), SUCCESS_MSGID);
        assert!(translate(SUCCESS, SUCCESS_MSGID, "de").starts_with("Bücher"));
        assert_eq!(
            translate(QUEUED, QUEUED_MSGID, "id"),
            "Antrian semua buku untuk cadangan metadata"
        );
    }
}

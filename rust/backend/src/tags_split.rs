//! `taratsa_backend split-tags [--apply]`: split the existing categories whose name holds a `;` into separate ones.
//!
//! The book editor and uploads split a tag string on `,` and `;`, but older imports stored a whole metadata line such as
//! `12p.; 65kb.;.pdf` as ONE category. This turns every such tag into its parts: each book that had it gets a link to
//! each part (an existing category of the same name, in any letter case, is reused as it is; a new one is created) and
//! loses the link to the old tag, which is deleted when nobody uses it any more.
//!
//! Everything runs in ONE transaction, which a preview (no `--apply`) rolls back, so the preview is exactly the run.
//! Touched books get `last_modified` and a `metadata_dirtied` row, like every other catalogue edit, so signed `/files`
//! URLs and exported metadata refresh. `--apply` first takes a `VACUUM INTO` copy next to the other library backups.

use crate::authors::{backup, now_stamp, open_library};
use crate::filename::strip_whitespaces;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

/// What a run did (or, for a preview, would do).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Categories whose name contained `;`.
    pub split_tags: usize,
    /// Books that had at least one of them.
    pub books: usize,
    /// Categories created because no category of that name existed.
    pub created: usize,
    /// Parts that matched an existing category, which is reused as it is.
    pub reused: usize,
    /// Old categories deleted (all of them: none keeps a link).
    pub deleted: usize,
    /// A few `old -> parts` lines for the log.
    pub samples: Vec<String>,
}

/// The parts of a tag name: split on `,` and `;`, whitespace collapsed, empties dropped, same name in another letter
/// case dropped (the link table is UNIQUE per book and tag, and tag names are NOCASE-unique).
pub fn parts(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for piece in name.split([',', ';']) {
        let piece = strip_whitespaces(piece).to_owned();
        if !piece.is_empty()
            && !out
                .iter()
                .any(|seen| seen.to_lowercase() == piece.to_lowercase())
        {
            out.push(piece);
        }
    }
    out
}

/// Run the split on `conn`. With `apply` false the transaction is rolled back and nothing is written.
pub fn split(conn: &mut Connection, apply: bool) -> Result<Report, String> {
    let fail = |error: rusqlite::Error| error.to_string();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(fail)?;
    let mut report = Report::default();

    let old: Vec<(i64, String)> = {
        let mut statement = tx
            .prepare("SELECT id, name FROM tags WHERE name LIKE '%;%' ORDER BY id")
            .map_err(fail)?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(fail)?
            .collect::<Result<_, _>>()
            .map_err(fail)?
    };
    let stamp = now_stamp();
    // lower-cased part -> tag id, so two old tags that share a part share the one new category
    let mut resolved: HashMap<String, i64> = HashMap::new();
    let mut touched: Vec<i64> = Vec::new();

    for (old_id, old_name) in &old {
        let pieces = parts(old_name);
        if pieces.is_empty() {
            return Err(format!(
                "tag {old_id} ({old_name:?}) has no usable part; fix it by hand"
            ));
        }
        let mut targets: Vec<i64> = Vec::new();
        for piece in &pieces {
            let key = piece.to_lowercase();
            let id = match resolved.get(&key) {
                Some(id) => *id,
                None => {
                    // Never match another tag that is itself about to be split: it is deleted below.
                    let found: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE AND name NOT LIKE '%;%'",
                            [piece],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(fail)?;
                    let id = match found {
                        Some(id) => {
                            report.reused += 1;
                            id
                        }
                        None => {
                            tx.execute("INSERT INTO tags (name) VALUES (?1)", [piece])
                                .map_err(fail)?;
                            report.created += 1;
                            tx.last_insert_rowid()
                        }
                    };
                    resolved.insert(key, id);
                    id
                }
            };
            targets.push(id);
        }

        let books: Vec<i64> = {
            let mut statement = tx
                .prepare("SELECT book FROM books_tags_link WHERE tag = ?1 ORDER BY book")
                .map_err(fail)?;
            statement
                .query_map([old_id], |row| row.get(0))
                .map_err(fail)?
                .collect::<Result<_, _>>()
                .map_err(fail)?
        };
        for book in &books {
            for target in &targets {
                tx.execute(
                    "INSERT OR IGNORE INTO books_tags_link (book, tag) VALUES (?1, ?2)",
                    params![book, target],
                )
                .map_err(fail)?;
            }
            tx.execute(
                "DELETE FROM books_tags_link WHERE book = ?1 AND tag = ?2",
                params![book, old_id],
            )
            .map_err(fail)?;
            if !touched.contains(book) {
                touched.push(*book);
            }
        }
        tx.execute("DELETE FROM tags WHERE id = ?1", [old_id])
            .map_err(fail)?;
        report.split_tags += 1;
        report.deleted += 1;
        if report.samples.len() < 10 {
            report.samples.push(format!("{old_name:?} -> {pieces:?}"));
        }
    }

    for book in &touched {
        tx.execute(
            "UPDATE books SET last_modified = ?2 WHERE id = ?1",
            params![book, stamp],
        )
        .map_err(fail)?;
        tx.execute(
            "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
            [book],
        )
        .map_err(fail)?;
    }
    report.books = touched.len();

    if apply {
        tx.commit().map_err(fail)?;
    } else {
        tx.rollback().map_err(fail)?;
    }
    Ok(report)
}

/// The command: open the library of `app_db`, preview or apply, print what happened.
pub fn run(app_db: &Path, apply: bool) -> Result<Report, String> {
    let settings = crate::settings::load(app_db).map_err(|e| e.to_string())?;
    let mut conn = open_library(
        &settings.metadata_db(),
        Some(crate::bookedit::title_regex(app_db)),
    )
    .map_err(|e| e.to_string())?;
    if apply {
        let directory = app_db
            .parent()
            .map(|dir| dir.join("processed_books").join("tag_splits"))
            .ok_or("app.db has no parent directory")?;
        let saved = backup(&conn, &directory)?;
        println!("backup: {}", saved.display());
    }
    let report = split(&mut conn, apply)?;
    if apply && report.split_tags > 0 {
        crate::authdb::audit_resource(
            app_db,
            0,
            "tags_split",
            "tag",
            None,
            &format!(
                "split {} categories on ';' across {} books ({} created, {} reused)",
                report.split_tags, report.books, report.created, report.reused
            ),
            "cli",
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, last_modified TEXT);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL COLLATE NOCASE, UNIQUE (name));
             CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER NOT NULL, tag INTEGER NOT NULL, UNIQUE (book, tag));
             CREATE TABLE metadata_dirtied (id INTEGER PRIMARY KEY, book INTEGER NOT NULL UNIQUE);
             INSERT INTO books (id, title, last_modified) VALUES (1, 'a', 'old'), (2, 'b', 'old'), (3, 'c', 'old');
             INSERT INTO tags (id, name) VALUES (1, 'Monograf'), (2, 'Khastara; monograf'), (3, 'Solo'), (4, '54p.;');
             -- book 1 has the split tag AND already has Monograf; book 2 only the split tag; book 3 an untouched tag
             INSERT INTO books_tags_link (book, tag) VALUES (1, 1), (1, 2), (2, 2), (3, 3), (2, 4);",
        )
        .unwrap();
        conn
    }

    fn names(conn: &Connection, book: i64) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT t.name FROM books_tags_link l JOIN tags t ON t.id = l.tag WHERE l.book = ?1 ORDER BY t.name")
            .unwrap();
        statement
            .query_map([book], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn parts_split_on_both_separators_and_drop_repeats() {
        assert_eq!(parts("12p.; 65kb.;.pdf"), vec!["12p.", "65kb.", ".pdf"]);
        assert_eq!(parts("197p.; 18cm;"), vec!["197p.", "18cm"]);
        assert_eq!(parts("a; A ,b"), vec!["a", "b"]);
        assert!(parts(" ; ,; ").is_empty());
    }

    #[test]
    fn a_preview_changes_nothing_and_matches_the_run() {
        let mut conn = library();
        let preview = split(&mut conn, false).unwrap();
        assert_eq!(names(&conn, 2), vec!["54p.;", "Khastara; monograf"]);
        let applied = split(&mut conn, true).unwrap();
        assert_eq!(preview, applied, "the preview must be exactly the run");
    }

    #[test]
    fn parts_become_separate_categories_and_an_existing_one_is_reused() {
        let mut conn = library();
        let report = split(&mut conn, true).unwrap();
        assert_eq!(report.split_tags, 2);
        assert_eq!(report.books, 2);
        // "monograf" matches the existing "Monograf" (any case): reused, not duplicated or renamed.
        assert_eq!((report.created, report.reused), (2, 1));
        assert_eq!(names(&conn, 1), vec!["Khastara", "Monograf"]);
        assert_eq!(names(&conn, 2), vec!["54p.", "Khastara", "Monograf"]);
        let monograf: i64 = conn
            .query_row(
                "SELECT count(*) FROM tags WHERE name = 'monograf'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(monograf, 1);
        let kept: String = conn
            .query_row("SELECT name FROM tags WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, "Monograf", "an existing category keeps its spelling");
    }

    #[test]
    fn the_old_tags_are_gone_and_touched_books_are_marked() {
        let mut conn = library();
        split(&mut conn, true).unwrap();
        let left: i64 = conn
            .query_row("SELECT count(*) FROM tags WHERE name LIKE '%;%'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
        let dirty: Vec<i64> = {
            let mut statement = conn
                .prepare("SELECT book FROM metadata_dirtied ORDER BY book")
                .unwrap();
            statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(dirty, vec![1, 2], "book 3 was not touched");
        let stamp: String = conn
            .query_row("SELECT last_modified FROM books WHERE id = 3", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stamp, "old");
        // running it again finds nothing to do
        assert_eq!(split(&mut conn, true).unwrap(), Report::default());
    }
}

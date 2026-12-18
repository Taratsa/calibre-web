//! Bulk removal of categories from the selected books (the book manager's "Remove categories" action).
//!
//! A category is named by its text; the names are split on `,` and `;` like everywhere else (`book_create::tag_names`)
//! and matched without regard to letter case, as Calibre's `tags.name` is `COLLATE NOCASE`. Only the SELECTED books lose
//! the link: a book that is not selected keeps the category, and a category nobody uses any more is deleted so it does
//! not linger in the category list. Every book that lost a link gets `last_modified` and a `metadata_dirtied` row, like
//! any other catalogue edit, so signed `/files` URLs and exported metadata refresh.

use crate::authors::now_stamp;
use crate::book_create::tag_names;
use rusqlite::{Connection, OptionalExtension, params};

/// What a removal did, or for a preview what it would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// The books that lost at least one category, in the order given.
    pub books: Vec<i64>,
    /// Category links removed in total.
    pub links: usize,
    /// Category rows deleted because no book uses them any more.
    pub deleted: usize,
    /// The named categories that exist (spelled as stored), so the preview can show what will really go.
    pub found: Vec<String>,
}

/// The distinct names in a typed value: split on `,` and `;`, whitespace collapsed, a name repeated in another letter
/// case dropped.
pub fn names_of(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in tag_names(value) {
        if !out
            .iter()
            .any(|seen| seen.to_lowercase() == name.to_lowercase())
        {
            out.push(name);
        }
    }
    out
}

/// The ids and stored names of the named categories that exist.
fn existing(conn: &Connection, names: &[String]) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut found = Vec::new();
    for name in names {
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT id, name FROM tags WHERE name = ?1 COLLATE NOCASE",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some(row) = row
            && !found.iter().any(|(id, _)| *id == row.0)
        {
            found.push(row);
        }
    }
    Ok(found)
}

/// What removing `names` from `books` would change, without writing anything.
pub fn preview(conn: &Connection, books: &[i64], names: &[String]) -> rusqlite::Result<Removed> {
    let tags = existing(conn, names)?;
    let mut removed = Removed {
        found: tags.iter().map(|(_, name)| name.clone()).collect(),
        ..Removed::default()
    };
    for book in books {
        let mut links = 0usize;
        for (tag, _) in &tags {
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM books_tags_link WHERE book = ?1 AND tag = ?2",
                params![book, tag],
                |row| row.get(0),
            )?;
            links += usize::try_from(count).unwrap_or(0);
        }
        if links > 0 {
            removed.books.push(*book);
            removed.links += links;
        }
    }
    for (tag, _) in &tags {
        let elsewhere: i64 = conn.query_row(
            "SELECT count(*) FROM books_tags_link WHERE tag = ?1 AND book NOT IN (SELECT value FROM json_each(?2))",
            params![tag, serde_json::to_string(books).unwrap_or_else(|_| "[]".into())],
            |row| row.get(0),
        )?;
        if elsewhere == 0 {
            removed.deleted += 1;
        }
    }
    Ok(removed)
}

/// Remove the named categories from `books` in ONE transaction.
pub fn remove(conn: &mut Connection, books: &[i64], names: &[String]) -> rusqlite::Result<Removed> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let tags = existing(&tx, names)?;
    let mut removed = Removed {
        found: tags.iter().map(|(_, name)| name.clone()).collect(),
        ..Removed::default()
    };
    let stamp = now_stamp();
    for book in books {
        let mut links = 0usize;
        for (tag, _) in &tags {
            links += tx.execute(
                "DELETE FROM books_tags_link WHERE book = ?1 AND tag = ?2",
                params![book, tag],
            )?;
        }
        if links > 0 {
            removed.books.push(*book);
            removed.links += links;
            tx.execute(
                "UPDATE books SET last_modified = ?2 WHERE id = ?1",
                params![book, stamp],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO metadata_dirtied (book) VALUES (?1)",
                [book],
            )?;
        }
    }
    for (tag, _) in &tags {
        let left: i64 = tx.query_row(
            "SELECT count(*) FROM books_tags_link WHERE tag = ?1",
            [tag],
            |row| row.get(0),
        )?;
        if left == 0 {
            tx.execute("DELETE FROM tags WHERE id = ?1", [tag])?;
            removed.deleted += 1;
        }
    }
    tx.commit()?;
    Ok(removed)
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
             INSERT INTO books (id, title, last_modified) VALUES (1,'a','old'),(2,'b','old'),(3,'c','old'),(4,'d','old');
             INSERT INTO tags (id, name) VALUES (1,'Zine'),(2,'Monograf'),(3,'Solo');
             -- Zine: books 1,2,3 | Monograf: books 1,4 | Solo: book 2 only
             INSERT INTO books_tags_link (book, tag) VALUES (1,1),(2,1),(3,1),(1,2),(4,2),(2,3);",
        )
        .unwrap();
        conn
    }

    fn tags_of(conn: &Connection, book: i64) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT t.name FROM books_tags_link l JOIN tags t ON t.id = l.tag WHERE l.book = ?1 ORDER BY t.name")
            .unwrap();
        statement
            .query_map([book], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn names_split_on_both_separators_and_ignore_case_repeats() {
        assert_eq!(names_of("Zine; monograf , zine"), vec!["Zine", "monograf"]);
        assert!(names_of(" ; , ").is_empty());
    }

    #[test]
    fn only_the_selected_books_lose_the_category_and_others_keep_it() {
        let mut conn = library();
        let removed = remove(&mut conn, &[1, 2], &names_of("zine")).unwrap();
        assert_eq!(removed.books, vec![1, 2]);
        assert_eq!(removed.links, 2);
        assert_eq!(removed.deleted, 0, "book 3 still uses Zine");
        assert_eq!(tags_of(&conn, 1), vec!["Monograf"]);
        assert_eq!(tags_of(&conn, 2), vec!["Solo"]);
        assert_eq!(tags_of(&conn, 3), vec!["Zine"], "not selected: untouched");
        assert_eq!(
            count(&conn, "SELECT count(*) FROM tags WHERE name = 'Zine'"),
            1
        );
    }

    #[test]
    fn a_category_nobody_uses_any_more_is_deleted() {
        let mut conn = library();
        let removed = remove(&mut conn, &[2], &names_of("Solo")).unwrap();
        assert_eq!((removed.links, removed.deleted), (1, 1));
        assert_eq!(
            count(&conn, "SELECT count(*) FROM tags WHERE name = 'Solo'"),
            0
        );
    }

    #[test]
    fn several_categories_at_once_and_unknown_names_are_ignored() {
        let mut conn = library();
        let removed = remove(&mut conn, &[1], &names_of("Zine; Monograf; Nonexistent")).unwrap();
        assert_eq!(removed.found, vec!["Zine", "Monograf"]);
        assert_eq!((removed.books, removed.links), (vec![1], 2));
        assert!(tags_of(&conn, 1).is_empty());
    }

    #[test]
    fn touched_books_are_stamped_and_untouched_ones_are_not() {
        let mut conn = library();
        // book 4 does not have Zine, so selecting it changes nothing
        let removed = remove(&mut conn, &[1, 4], &names_of("Zine")).unwrap();
        assert_eq!(removed.books, vec![1]);
        let stamped = |id: i64| -> String {
            conn.query_row("SELECT last_modified FROM books WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_ne!(stamped(1), "old");
        assert_eq!(stamped(4), "old");
        assert_eq!(count(&conn, "SELECT count(*) FROM metadata_dirtied"), 1);
    }

    #[test]
    fn the_preview_is_exactly_what_the_run_does_and_writes_nothing() {
        let mut conn = library();
        let names = names_of("Zine; Solo");
        let before = preview(&conn, &[1, 2], &names).unwrap();
        assert_eq!(
            count(&conn, "SELECT count(*) FROM books_tags_link"),
            6,
            "preview wrote nothing"
        );
        let after = remove(&mut conn, &[1, 2], &names).unwrap();
        assert_eq!(before, after);
        assert_eq!(after.deleted, 1, "Solo goes, Zine stays for book 3");
    }

    #[test]
    fn naming_nothing_that_exists_changes_nothing() {
        let mut conn = library();
        let removed = remove(&mut conn, &[1, 2, 3], &names_of("nope")).unwrap();
        assert_eq!(removed, Removed::default());
        assert_eq!(count(&conn, "SELECT count(*) FROM books_tags_link"), 6);
    }
}

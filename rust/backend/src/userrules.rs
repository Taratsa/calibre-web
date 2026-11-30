//! The account rules of `cps/helper.py` and `cps/constants.py`, as pure functions: e-mail validation, role and sidebar
//! bits, the "last admin" guard. Checked against vectors produced by Flask's own code (`tests/data/user_vectors.json`).

use crate::filename::strip_whitespaces;
use std::sync::LazyLock;

pub const ROLE_ADMIN: i64 = 1 << 0;
pub const ROLE_DOWNLOAD: i64 = 1 << 1;
pub const ROLE_UPLOAD: i64 = 1 << 2;
pub const ROLE_EDIT: i64 = 1 << 3;
pub const ROLE_PASSWD: i64 = 1 << 4;
pub const ROLE_ANONYMOUS: i64 = 1 << 5;
pub const ROLE_EDIT_SHELFS: i64 = 1 << 6;
pub const ROLE_DELETE_BOOKS: i64 = 1 << 7;
pub const ROLE_VIEWER: i64 = 1 << 8;

/// `constants.ALL_ROLES`: form field name and bit, in Flask's order.
pub const ROLE_FIELDS: [(&str, i64); 8] = [
    ("admin_role", ROLE_ADMIN),
    ("download_role", ROLE_DOWNLOAD),
    ("upload_role", ROLE_UPLOAD),
    ("edit_role", ROLE_EDIT),
    ("passwd_role", ROLE_PASSWD),
    ("edit_shelf_role", ROLE_EDIT_SHELFS),
    ("delete_role", ROLE_DELETE_BOOKS),
    ("viewer_role", ROLE_VIEWER),
];

pub const DETAIL_RANDOM: i64 = 1 << 0;
/// `SIDEBAR_RECENT`: always visible (`check_visibility`), so Flask clears its bit on every save and nothing notices.
pub const SIDEBAR_RECENT: i64 = 1 << 9;

/// The sidebar entries the editor lists (`get_sidebar_config` entries with `config_show`), in render order, as
/// `(bit, msgid)`. "Books" (recent) is never listed and "Unread" shares the "Read" bit, so neither appears. The
/// labels are translated through the app's gettext catalog at render time (an empty translation stays English, as it
/// does in Flask).
pub const SIDEBAR: [(i64, &str); 13] = [
    (1 << 4, "Show Hot Books"),
    (1 << 16, "Show Downloaded Books"),
    (1 << 7, "Show Top Rated Books"),
    (1 << 8, "Show Read and Unread"),
    (1 << 5, "Show Random Books"),
    (1 << 3, "Show Category Section"),
    (1 << 2, "Show Series Section"),
    (1 << 6, "Show Author Section"),
    (1 << 12, "Show Publisher Section"),
    (1 << 1, "Show Language Section"),
    (1 << 13, "Show Ratings Section"),
    (1 << 14, "Show File Formats Section"),
    (1 << 15, "Show Archived Books"),
];

/// `constants.has_flag`.
pub fn has_flag(value: i64, bit: i64) -> bool {
    bit == (bit & value)
}

/// `constants.selected_roles(form)`: the sum of the bits whose field is present.
pub fn selected_roles(has_field: impl Fn(&str) -> bool) -> i64 {
    ROLE_FIELDS
        .iter()
        .filter(|(name, _)| has_field(name))
        .map(|(_, bit)| bit)
        .sum()
}

static EMAIL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^[\w.!#$%&'*+\\/=?^_`{|}~-]+@[\w](?:[\w-]{0,61}[\w])?(?:\.[\w](?:[\w-]{0,61}[\w])?)*$",
    )
    .expect("the e-mail pattern is valid")
});

/// `helper.valid_email`: comma-separated addresses, each stripped; empty parts vanish. `Err` is the Python
/// `Exception("Invalid Email address format")`. `\n` never matches `$` in Python's `re.search` either, except before a
/// final newline, which `strip_whitespaces` has already removed.
pub fn valid_email(emails: &str) -> Result<String, &'static str> {
    let mut valid = Vec::new();
    for part in emails.split(',') {
        let email = strip_whitespaces(part);
        if email.is_empty() {
            continue;
        }
        if !EMAIL.is_match(email) {
            return Err("Invalid Email address format");
        }
        valid.push(email);
    }
    Ok(valid.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct Vectors {
        email: BTreeMap<String, String>,
        strip: BTreeMap<String, String>,
    }

    fn vectors() -> Vectors {
        serde_json::from_str(include_str!("../tests/data/user_vectors.json")).unwrap()
    }

    #[test]
    fn valid_email_matches_flask_on_every_vector() {
        for (input, expected) in vectors().email {
            let got = match valid_email(&input) {
                Ok(text) => text,
                Err(message) => format!("ERR:{message}"),
            };
            assert_eq!(got, expected, "input {input:?}");
        }
    }

    #[test]
    fn strip_whitespaces_matches_flask_on_every_vector() {
        for (input, expected) in vectors().strip {
            assert_eq!(strip_whitespaces(&input), expected, "input {input:?}");
        }
    }

    #[test]
    fn roles_sum_like_python() {
        let roles =
            selected_roles(|name| matches!(name, "admin_role" | "download_role" | "edit_role"));
        assert_eq!(roles, ROLE_ADMIN | ROLE_DOWNLOAD | ROLE_EDIT);
        assert_eq!(selected_roles(|_| false), 0);
        // 262 is the library's default role: download + upload + viewer (2 + 4 + 256)
        assert!(
            has_flag(262, ROLE_DOWNLOAD)
                && has_flag(262, ROLE_UPLOAD)
                && has_flag(262, ROLE_VIEWER)
        );
        assert!(!has_flag(262, ROLE_ADMIN) && !has_flag(262, ROLE_EDIT_SHELFS));
    }
}

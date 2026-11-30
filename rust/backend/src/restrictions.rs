//! View restrictions: comma lists of allowed/denied tags and custom-column values, kept per user (`user.allowed_tags`
//! and friends). Port of the list helpers in `cps/ub.py` and `restriction_addition`/`restriction_deletion` in
//! `cps/admin.py`. Pure string work; `users_admin` applies it to the columns.
//!
//! A list is split on `,` and each part is `strip_whitespaces`d, so an empty value is `[""]`, not `[]`. The editor's
//! forms name the list and the part's index, so nothing here parses `a0`/`d1` ids.

use crate::filename::strip_whitespaces;

/// `[strip_whitespaces(t) for t in value.split(",")]`.
pub fn list(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(|part| strip_whitespaces(part).to_owned())
        .collect()
}

/// `restriction_addition`: append unless already there; `[""]` starts from nothing.
pub fn add(current: &[String], element: &str) -> String {
    let mut items: Vec<String> = if current == [String::new()] {
        Vec::new()
    } else {
        current.to_vec()
    };
    if !items.iter().any(|existing| existing == element) {
        items.push(element.to_owned());
    }
    items.join(",")
}

/// Drop the part at `index`; `None` when there is no such part.
pub fn remove_at(current: &[String], index: usize) -> Option<String> {
    let mut items = current.to_vec();
    (index < items.len()).then(|| {
        items.remove(index);
        items.join(",")
    })
}

/// Replace the part at `index`; `None` when there is no such part.
pub fn replace_at(current: &[String], index: usize, element: &str) -> Option<String> {
    let mut items = current.to_vec();
    *items.get_mut(index)? = element.to_owned();
    Some(items.join(","))
}

/// The non-empty parts with their index in the full list (the index a form posts back).
pub fn shown(current: &[String]) -> Vec<(usize, &str)> {
    current
        .iter()
        .enumerate()
        .filter(|(_, part)| !part.is_empty())
        .map(|(index, part)| (index, part.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_empty_value_is_one_empty_part_like_python() {
        assert_eq!(list(None), v(&[""]));
        assert_eq!(list(Some("")), v(&[""]));
        assert_eq!(list(Some(" a , b ,\u{200b}c\u{feff}")), v(&["a", "b", "c"]));
        assert_eq!(list(Some("a,,b")), v(&["a", "", "b"]));
    }

    #[test]
    fn adding_skips_duplicates_and_starts_clean() {
        assert_eq!(add(&v(&[""]), "Zine"), "Zine");
        assert_eq!(add(&v(&["Zine"]), "Zine"), "Zine");
        assert_eq!(add(&v(&["Zine"]), "Punk"), "Zine,Punk");
        assert_eq!(add(&v(&["a", "", "b"]), "c"), "a,,b,c");
    }

    #[test]
    fn removing_and_replacing_address_one_index() {
        assert_eq!(remove_at(&v(&["a", "b", "a"]), 0), Some("b,a".into()));
        assert_eq!(remove_at(&v(&["a"]), 0), Some(String::new()));
        assert_eq!(remove_at(&v(&["a"]), 1), None);
        assert_eq!(replace_at(&v(&["a", "b"]), 1, "B"), Some("a,B".into()));
        assert_eq!(replace_at(&v(&["a"]), 3, "x"), None);
    }

    #[test]
    fn shown_keeps_the_index_of_the_full_list() {
        assert_eq!(shown(&v(&["x", "", "y"])), vec![(0, "x"), (2, "y")]);
        assert!(shown(&v(&[""])).is_empty());
    }
}

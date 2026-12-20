//! Names of tables and columns, and how they are written in SQL.

use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;

/// Postgres cuts identifiers after this many bytes.
const MAX_BYTES: usize = 63;

/// Quotes an identifier for use in SQL.
pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes a text value for use in SQL.
pub fn literal(value: &str) -> String {
    if value.contains('\\') {
        format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

/// Shortens a name to what Postgres can store, without splitting a character.
fn truncate(name: &str, max_bytes: usize) -> &str {
    let mut end = name.len().min(max_bytes);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Turns a name from a file into one that needs no quotes in SQL: lower-case, with every
/// character other than a letter, digit or underscore replaced. Letters such as å and ü are kept.
pub fn launder(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.nfc().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    // A trailing separator comes from a replaced character only if the name did not end in one.
    if out.ends_with('_') && !name.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("unnamed");
    }
    if out.starts_with(|c: char| c.is_numeric()) {
        out.insert(0, '_');
    }
    truncate(&out, MAX_BYTES).to_string()
}

/// The name for a new table or column.
pub fn new_name(name: &str, keep: bool) -> String {
    if keep {
        let name: String = name.nfc().collect();
        truncate(&name, MAX_BYTES).to_string()
    } else {
        launder(name)
    }
}

/// Returns `name`, or `name_1`, `name_2` and so on if it is already taken.
pub fn unique(name: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(name) {
        return name.to_string();
    }
    (1..)
        .map(|n| {
            let suffix = format!("_{n}");
            format!("{}{suffix}", truncate(name, MAX_BYTES - suffix.len()))
        })
        .find(|candidate| !taken.contains(candidate))
        .expect("there is always a free number")
}

/// Whether two names mean the same column: equal as they are, or after laundering.
pub fn same(a: &str, b: &str) -> bool {
    a == b || launder(a) == launder(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn laundered_names_need_no_quotes() {
        assert_eq!(launder("SHAPE_Length"), "shape_length");
        assert_eq!(launder("Høyde (moh.)"), "høyde_moh");
        assert_eq!(launder("2024 roads"), "_2024_roads");
        assert_eq!(launder("N50_Samferdsel-senterlinje"), "n50_samferdsel_senterlinje");
        assert_eq!(launder("_private_"), "_private_");
        assert_eq!(launder("!!"), "unnamed");
        // The same letter, written as one character and as two.
        assert_eq!(launder("A\u{30a}s"), launder("\u{c5}s"));
    }

    #[test]
    fn long_names_are_cut_at_a_character() {
        let name = launder(&"å".repeat(40));
        assert_eq!(name, "å".repeat(31));
        assert!(name.len() <= 63);
    }

    #[test]
    fn quoting_survives_quotes() {
        assert_eq!(quote(r#"a"b"#), r#""a""b""#);
        assert_eq!(literal("it's"), "'it''s'");
        assert_eq!(literal(r"a\'b"), r"E'a\\''b'");
    }

    #[test]
    fn taken_names_get_a_number() {
        let taken = HashSet::from(["geom".to_string(), "geom_1".to_string()]);
        assert_eq!(unique("geom", &taken), "geom_2");
        assert_eq!(unique("name", &taken), "name");
        let long = "x".repeat(63);
        let name = unique(&long, &HashSet::from([long.clone()]));
        assert_eq!(name.len(), 63);
        assert!(name.ends_with("_1"));
    }
}

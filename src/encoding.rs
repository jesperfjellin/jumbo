//! Decodes the text in Shapefiles, which can be in any encoding. All other formats use UTF-8.
//!
//! GDAL could do this, but without the iconv library it knows few encodings and reads the rest as
//! if they were Latin-1. Here, every platform gives the same result, and text that cannot be
//! decoded is an error.

use std::borrow::Cow;

use oem_cp::code_table::DECODING_TABLE_CP_MAP;
use oem_cp::code_table_type::TableType;

#[derive(Clone, Copy, Debug)]
pub enum Encoding {
    Utf8,
    /// One that web browsers know, such as windows-1252 and GBK.
    Web(&'static encoding_rs::Encoding),
    /// A code page from the days of DOS.
    Dos(u16, &'static TableType),
}

impl std::fmt::Display for Encoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Encoding::Utf8 => write!(f, "UTF-8"),
            Encoding::Web(encoding) => write!(f, "{}", encoding.name()),
            Encoding::Dos(page, _) => write!(f, "CP{page}"),
        }
    }
}

impl Encoding {
    /// Finds an encoding by any of the names that are used for it in `.cpg` files.
    pub fn named(name: &str) -> Option<Encoding> {
        let name = name.trim().to_lowercase().replace([' ', '_'], "");
        let start = name.find(|c: char| c.is_ascii_digit()).unwrap_or(name.len());
        let (prefix, digits) = name.split_at(start);
        let is_page = ["", "cp", "ansi", "oem", "dos", "ibm", "ms", "windows", "windows-"].contains(&prefix);
        if let (true, Ok(number)) = (is_page, digits.parse()) {
            return Self::page(number);
        }
        Self::web(&name)
    }

    fn web(label: &str) -> Option<Encoding> {
        let encoding = encoding_rs::Encoding::for_label(label.as_bytes())?;
        Some(if encoding == encoding_rs::UTF_8 { Encoding::Utf8 } else { Encoding::Web(encoding) })
    }

    /// Finds an encoding by the number that Windows uses for it.
    fn page(number: u32) -> Option<Encoding> {
        let label = match number {
            65001 => "utf-8",
            874 => "windows-874",
            932 => "shift_jis",
            936 => "gbk",
            949 => "euc-kr",
            950 => "big5",
            10000 => "macintosh",
            20127 => "ascii",
            20866 => "koi8-r",
            21866 => "koi8-u",
            51932 => "euc-jp",
            54936 => "gb18030",
            1250..=1258 => return Self::web(&format!("windows-{number}")),
            28591..=28606 => return Self::web(&format!("iso-8859-{}", number - 28590)),
            88591..=88599 => return Self::web(&format!("iso-8859-{}", number - 88590)),
            885910..=885916 => return Self::web(&format!("iso-8859-{}", number - 885900)),
            _ => {
                let page = u16::try_from(number).ok()?;
                return DECODING_TABLE_CP_MAP.get(&page).map(|table| Encoding::Dos(page, table));
            }
        };
        Self::web(label)
    }

    /// Returns None if the text is not in this encoding.
    ///
    /// Columns in a Shapefile have a fixed width in bytes, and many programs cut text in the middle
    /// of its last character. What is left of such a character is dropped.
    pub fn decode(self, bytes: &[u8]) -> Option<Cow<'_, str>> {
        match self {
            Encoding::Utf8 => match std::str::from_utf8(bytes) {
                Ok(text) => Some(text.into()),
                Err(e) if e.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..e.valid_up_to()]).ok().map(Cow::from)
                }
                Err(_) => None,
            },
            Encoding::Web(encoding) => {
                let decode = |bytes| encoding.decode_without_bom_handling_and_without_replacement(bytes);
                let shorter = || match bytes.split_last() {
                    Some((_, rest)) if !encoding.is_single_byte() => decode(rest),
                    _ => None,
                };
                decode(bytes).or_else(shorter)
            }
            Encoding::Dos(_, table) => table.decode_string_checked(bytes).map(Cow::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(name: &str, bytes: &[u8]) -> Option<String> {
        Encoding::named(name).unwrap_or_else(|| panic!("{name}")).decode(bytes).map(Cow::into_owned)
    }

    #[test]
    fn names_that_are_found_in_files() {
        for (name, expected) in [
            ("UTF-8", "UTF-8"),
            ("utf8", "UTF-8"),
            ("65001", "UTF-8"),
            ("1252", "windows-1252"),
            ("CP1252", "windows-1252"),
            ("ANSI 1251\r\n", "windows-1251"),
            ("Windows-1250", "windows-1250"),
            ("ISO-8859-1", "windows-1252"),
            ("ISO 88591", "windows-1252"),
            ("88592", "ISO-8859-2"),
            ("8859_15", "ISO-8859-15"),
            ("ISO-8859-15", "ISO-8859-15"),
            ("Big5", "Big5"),
            ("936", "GBK"),
            ("CP932", "Shift_JIS"),
            ("OEM 850", "CP850"),
            ("CP437", "CP437"),
            ("KOI8-R", "KOI8-R"),
        ] {
            let found = Encoding::named(name).map(|e| e.to_string());
            assert_eq!(found.as_deref(), Some(expected), "{name}");
        }
        assert!(Encoding::named("nonsense").is_none());
        assert!(Encoding::named("CP99999").is_none());
        assert!(Encoding::named("").is_none());
    }

    #[test]
    fn text_is_decoded() {
        assert_eq!(decode("CP1252", b"Bod\xf8 \x96 \xabx\xbb").as_deref(), Some("Bodø – «x»"));
        assert_eq!(decode("CP850", b"Bod\x9b").as_deref(), Some("Bodø"));
        assert_eq!(decode("CP1251", b"\xcc\xee\xf1\xea\xe2\xe0").as_deref(), Some("Москва"));
        assert_eq!(decode("CP932", b"\x93\x8c\x8b\x9e").as_deref(), Some("東京"));
        assert_eq!(decode("UTF-8", "Bodø".as_bytes()).as_deref(), Some("Bodø"));
    }

    #[test]
    fn half_characters_at_the_end_are_dropped() {
        assert_eq!(decode("UTF-8", b"Bod\xc3").as_deref(), Some("Bod"));
        assert_eq!(decode("CP932", b"\x93\x8c\x8b").as_deref(), Some("東"));
        assert_eq!(decode("UTF-8", b"Bod\xf8x"), None);
    }
}

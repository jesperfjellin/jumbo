//! What a load did, for people and for programs.

use std::fmt::Write;

use serde::Serialize;

#[derive(Serialize, Default, Debug, Clone)]
pub struct Report {
    /// The files and layers that were loaded.
    pub sources: Vec<String>,
    pub schema: String,
    pub table: String,
    pub dry_run: bool,
    /// Whether the table did not exist before.
    pub created: bool,
    /// The key columns, or empty if features were matched in another way.
    pub key: Vec<String>,
    pub matched_by: MatchedBy,
    /// Features in the files.
    pub features: u64,
    pub new: u64,
    pub changed: u64,
    pub unchanged: u64,
    /// Features that the files contain more than once. One of them was loaded.
    pub duplicates_in_files: u64,
    /// Rows of the table that are not in the files.
    pub missing: u64,
    /// Rows of the table that repeat another row.
    pub duplicates_in_table: u64,
    /// How many rows were deleted, or would be in a dry run.
    pub deleted: u64,
    /// For each column, in how many of the changed features it differs.
    pub changed_columns: Vec<ChangedColumn>,
    pub added_columns: Vec<String>,
    /// The coordinate system of the table. 0 if unknown.
    pub srid: Option<i32>,
    /// Coordinate systems of files that were reprojected.
    pub reprojected_from: Vec<String>,
    pub notes: Vec<String>,
    pub seconds: f64,
}

#[derive(Serialize, Default, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MatchedBy {
    Key,
    Geometry,
    #[default]
    Row,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ChangedColumn {
    pub column: String,
    pub rows: u64,
}

#[derive(Serialize, Debug, Clone)]
pub struct Failure {
    pub sources: Vec<String>,
    pub table: String,
    pub error: String,
}

/// A number with separators, such as 1,204,149.
pub fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Report {
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut line = |name: &str, value: &str| {
            let _ = writeln!(out, "  {name:<12}{value}");
        };

        let matched = match self.matched_by {
            MatchedBy::Key => self.key.join(", "),
            MatchedBy::Geometry => "geometry".into(),
            MatchedBy::Row => "whole rows (no geometry and no key)".into(),
        };
        line("matched by", &matched);
        if let (false, Some(srid)) = (self.reprojected_from.is_empty(), self.srid) {
            line("reprojected", &format!("{} to EPSG:{srid}", self.reprojected_from.join(", ")));
        }
        if !self.added_columns.is_empty() && !self.created {
            line("new columns", &self.added_columns.join(", "));
        }

        let counts = [
            self.new,
            self.changed,
            self.unchanged,
            self.missing,
            self.duplicates_in_files,
            self.duplicates_in_table,
        ];
        let width = counts.iter().map(|n| number(*n).len()).max().unwrap_or(1);
        let mut count = |name: &str, n: u64, comment: &str| {
            let value = format!("{:>width$}  {comment}", number(n));
            line(name, value.trim_end());
        };
        count("new", self.new, "");
        if !self.created {
            let columns: Vec<String> = self
                .changed_columns
                .iter()
                .take(6)
                .map(|c| format!("{} {}", c.column, number(c.rows)))
                .collect();
            let more = self.changed_columns.len().saturating_sub(6);
            let more = if more > 0 { format!(" and {more} more columns") } else { String::new() };
            count("changed", self.changed, &format!("{}{more}", columns.join(", ")));
            count("unchanged", self.unchanged, "");
            let fate = match (self.deleted > 0, self.dry_run) {
                (true, false) => "deleted",
                (true, true) => "would be deleted",
                _ => "in the table but not in the file, kept",
            };
            if self.missing > 0 {
                count("missing", self.missing, fate);
            }
            if self.duplicates_in_table > 0 {
                let fate = if self.deleted > 0 { fate } else { "repeated in the table, kept" };
                count("repeated", self.duplicates_in_table, fate);
            }
        }
        if self.duplicates_in_files > 0 {
            count("duplicates", self.duplicates_in_files, "repeated in the file, skipped");
        }
        for note in &self.notes {
            line("note", note);
        }
        let done = if self.dry_run { "dry run, nothing was written" } else { "done" };
        let _ = writeln!(out, "  {done} in {:.1} s", self.seconds);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_separators() {
        assert_eq!(number(0), "0");
        assert_eq!(number(999), "999");
        assert_eq!(number(1000), "1,000");
        assert_eq!(number(1204149), "1,204,149");
    }

    #[test]
    fn text_shows_what_matters() {
        let report = Report {
            new: 20_000,
            changed: 12,
            unchanged: 3,
            missing: 5,
            matched_by: MatchedBy::Geometry,
            changed_columns: vec![ChangedColumn { column: "name".into(), rows: 12 }],
            seconds: 1.25,
            ..Report::default()
        };
        assert_eq!(
            report.text(),
            "  matched by  geometry\n  new         20,000\n  changed         12  name 12\n  \
             unchanged        3\n  missing          5  in the table but not in the file, kept\n  done in 1.2 s\n"
        );
    }
}

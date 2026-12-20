//! Command-line arguments.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "jumbo",
    version,
    about = "Load geospatial files into PostGIS without duplicates",
    long_about = "Load geospatial files into PostGIS without duplicates.\n\n\
        Give Jumbo a whole file, however much of it is already in the database. New features \
        are inserted, changed features are updated, and the rest are skipped."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Load files into the database: insert new features, update changed ones, skip the rest
    Load(Box<LoadArgs>),
    /// Show the layers, columns and coordinate systems of files (needs no database)
    Inspect(InspectArgs),
}

#[derive(Args)]
pub struct LoadArgs {
    /// Files or folders: GeoPackage, Shapefile, GeoJSON, FlatGeobuf, File Geodatabase, or a zip of these
    #[arg(required = true, value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Show what would change, but write nothing to the database
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub connection: ConnectionArgs,

    #[command(flatten)]
    pub options: LoadOptions,
}

#[derive(Args)]
pub struct InspectArgs {
    /// Files or folders to look at
    #[arg(required = true, value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Text encoding of Shapefile attributes, if the file declares it wrongly or not at all
    #[arg(long, value_name = "NAME")]
    pub encoding: Option<String>,

    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Default)]
#[command(next_help_heading = "Connection")]
pub struct ConnectionArgs {
    /// Database name, or a connection string such as postgres://user@host/dbname
    #[arg(long, short = 'd', value_name = "DB")]
    pub db: Option<String>,

    /// Server name or address [default: PGHOST, then the local socket, then localhost]
    #[arg(long, value_name = "HOST")]
    pub host: Option<String>,

    /// Server port [default: PGPORT, then 5432]
    #[arg(long, short = 'p', value_name = "PORT")]
    pub port: Option<u16>,

    /// User name [default: PGUSER, then your login name]
    #[arg(long, short = 'U', value_name = "USER")]
    pub user: Option<String>,

    /// Encryption of the connection [default: PGSSLMODE, then prefer]
    #[arg(long, value_enum, value_name = "MODE")]
    pub sslmode: Option<SslMode>,

    /// Root certificate (PEM) to check the server against, for verify-ca and verify-full
    #[arg(long, value_name = "FILE")]
    pub sslrootcert: Option<PathBuf>,
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq, Debug)]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

#[derive(Args)]
pub struct LoadOptions {
    /// Target schema
    #[arg(long, short = 's', value_name = "SCHEMA", default_value = "public", help_heading = "Target")]
    pub schema: String,

    /// Load everything into this table [default: one table per layer, named after the file or layer]
    #[arg(long, short = 't', value_name = "TABLE", help_heading = "Target")]
    pub table: Option<String>,

    /// Only load these layers
    #[arg(long, short = 'l', value_name = "LAYER", value_delimiter = ',', help_heading = "Target")]
    pub layer: Vec<String>,

    /// Keep table and column names exactly as given, instead of making them lower-case and free of spaces
    #[arg(long, help_heading = "Target")]
    pub keep_names: bool,

    /// Columns that identify a feature, such as an ID
    ///
    /// Without this, Jumbo uses the table's own primary key or unique constraint if the file
    /// has those columns. If there is none, features with the same geometry are the same feature.
    #[arg(long, short = 'k', value_name = "COLUMN", value_delimiter = ',', help_heading = "Matching")]
    pub key: Vec<String>,

    /// Match by geometry, even if the table has a unique constraint that could be used
    #[arg(long, conflicts_with = "key", help_heading = "Matching")]
    pub match_geometry: bool,

    /// Compare coordinates on a grid of this size, in the units of the table's coordinate system
    ///
    /// Use it when the same features arrive with tiny differences, for example rounded
    /// coordinates. By default, coordinates must be exactly equal.
    #[arg(long, value_name = "SIZE", value_parser = positive, help_heading = "Matching")]
    pub precision: Option<f64>,

    /// Load these columns, but do not treat a difference in them alone as a change
    #[arg(long, value_name = "COLUMN", value_delimiter = ',', help_heading = "Matching")]
    pub ignore_changes: Vec<String>,

    /// Do not load these columns
    #[arg(long, value_name = "COLUMN", value_delimiter = ',', help_heading = "Columns and geometry")]
    pub exclude: Vec<String>,

    /// What to do with columns that the file has and the table does not
    #[arg(long, value_enum, value_name = "ACTION", default_value_t = NewColumns::Add, help_heading = "Columns and geometry")]
    pub new_columns: NewColumns,

    /// Geometry column in the table, if it has more than one
    #[arg(long, value_name = "COLUMN", help_heading = "Columns and geometry")]
    pub geometry_column: Option<String>,

    /// Coordinate system (EPSG code) for new tables [default: that of the file]
    ///
    /// Existing tables keep theirs. Features are reprojected when needed.
    #[arg(long, value_name = "EPSG", value_parser = clap::value_parser!(i32).range(1..), help_heading = "Columns and geometry")]
    pub srid: Option<i32>,

    /// Coordinate system (EPSG code) of the files, if they declare it wrongly or not at all
    #[arg(long, value_name = "EPSG", value_parser = clap::value_parser!(i32).range(1..), help_heading = "Columns and geometry")]
    pub source_srid: Option<i32>,

    /// Repair invalid geometries
    #[arg(long, help_heading = "Columns and geometry")]
    pub make_valid: bool,

    /// Text encoding of Shapefile attributes, if the file declares it wrongly or not at all
    #[arg(long, value_name = "NAME", help_heading = "Columns and geometry")]
    pub encoding: Option<String>,

    /// Delete table rows that are not in the files. Only for files that are complete
    #[arg(long, help_heading = "Deleting")]
    pub delete_missing: bool,

    /// With --delete-missing: stop if more than this share of the rows would be deleted
    #[arg(long, value_name = "PERCENT", default_value = "20", value_parser = percent, help_heading = "Deleting")]
    pub max_delete: f64,

    /// SQL condition for the part of the table that the files cover, such as "region = 'north'"
    ///
    /// Rows outside it are never reported as missing or deleted.
    #[arg(long, value_name = "SQL", help_heading = "Deleting")]
    pub scope: Option<String>,
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq, Debug)]
pub enum NewColumns {
    /// Add them to the table
    Add,
    /// Leave them out
    Ignore,
    /// Stop with an error
    Error,
}

fn positive(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err("must be a number above 0".into()),
    }
}

fn percent(s: &str) -> Result<f64, String> {
    match s.trim_end_matches('%').parse::<f64>() {
        Ok(v) if (0.0..=100.0).contains(&v) => Ok(v),
        _ => Err("must be a percentage from 0 to 100".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn percent_accepts_a_sign() {
        assert_eq!(percent("5%"), Ok(5.0));
        assert_eq!(percent("5"), Ok(5.0));
        assert!(percent("101").is_err());
        assert!(percent("x").is_err());
    }

    #[test]
    fn precision_must_be_positive() {
        assert!(positive("0").is_err());
        assert!(positive("-1").is_err());
        assert_eq!(positive("0.001"), Ok(0.001));
    }
}

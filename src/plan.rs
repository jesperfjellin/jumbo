//! Decides how the columns and geometries of files map to those of a table.

use std::collections::HashSet;

use anyhow::{Result, bail};

use crate::cli::{LoadOptions, NewColumns};
use crate::names::{self, quote, same};
use crate::reader::{Origin, Tally};
use crate::source::{Field, Kind, Layer};
use crate::table::{self, Table};

/// Names in the staging table that cannot clash with names from files, because of the colon.
pub const ROW: &str = "\"jumbo:row\"";
pub const SOURCE: &str = "\"jumbo:source\"";
pub const RAW: &str = "\"jumbo:raw\"";

/// Columns that every Postgres table already has.
const SYSTEM: [&str; 6] = ["tableoid", "xmin", "cmin", "xmax", "cmax", "ctid"];
/// Names of feature IDs that programs make up when they write a file. They can change with every
/// export, so they say nothing about a feature.
const MADE_UP: [&str; 3] = ["fid", "ogc_fid", "objectid"];
/// Name of the geometry column in new tables.
pub const NEW_GEOMETRY: &str = "geom";

/// A column that is loaded.
#[derive(Debug, Clone)]
pub struct Column {
    /// Its name, both in the staging table and in the target table.
    pub name: String,
    pub kind: Kind,
    /// Where the value comes from, for each layer.
    pub origins: Vec<Origin>,
    /// The column in the table, or None if it has to be created.
    pub existing: Option<table::Column>,
    pub key: bool,
    /// Whether a difference counts as a change.
    pub compared: bool,
}

/// The SQL for a column, with `s` for the staged row and `t` for the row in the table.
#[derive(Debug, Clone, PartialEq)]
pub struct Sql {
    /// The type that a new column gets.
    pub ty: String,
    /// The value to write.
    pub value: String,
    /// The staged value and the value in the table, in a form where equal values look the same.
    pub staged: String,
    pub stored: String,
    /// A condition that is true for staged values that would not survive, and what is wrong.
    pub lossy: Option<(String, String)>,
}

#[derive(Debug)]
pub struct Plan {
    pub columns: Vec<Column>,
    /// The names of the key columns, in the order of the constraint or of --key.
    pub key: Vec<String>,
    /// Whether the key was found in the table instead of given by the user.
    pub key_found: bool,
    pub notes: Vec<String>,
}

impl Plan {
    pub fn added(&self) -> Vec<&Column> {
        self.columns.iter().filter(|c| c.existing.is_none()).collect()
    }
}

/// Maps the fields of the layers to columns of the table, and finds the key.
pub fn columns(layers: &[Layer], table: Option<&Table>, options: &LoadOptions) -> Result<Plan> {
    let mut notes = Vec::new();
    let mut columns = merge_fields(layers, table, options)?;

    let names = |columns: &[Column]| columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ");
    let mut key = Vec::new();
    for wanted in &options.key {
        let Some(column) = columns.iter_mut().find(|c| same(&c.name, wanted)) else {
            bail!("the key column \"{wanted}\" is not in the file. Its columns are: {}", names(&columns));
        };
        if table.is_some() && column.existing.is_none() {
            bail!("the key column \"{wanted}\" is in the file, but not in the table");
        }
        column.key = true;
        if !key.contains(&column.name) {
            key.push(column.name.clone());
        }
    }
    for wanted in &options.ignore_changes {
        let Some(column) = columns.iter_mut().find(|c| same(&c.name, wanted)) else {
            bail!(
                "the column \"{wanted}\" in --ignore-changes is not in the file. Its columns are: {}",
                names(&columns)
            );
        };
        column.compared = false;
    }

    if let Some(column) = columns.iter().find(|c| c.key && c.existing.as_ref().is_some_and(|e| e.computed)) {
        bail!("the key column \"{}\" is computed by the database, so it cannot be loaded", column.name);
    }
    // Columns that the database fills in are left to it.
    columns.retain(|column| {
        let Some(existing) = &column.existing else { return true };
        if existing.computed {
            notes.push(format!("column {} is computed by the database and was not loaded", column.name));
            return false;
        }
        if existing.numbered && !column.key {
            notes.push(format!(
                "column {0} is numbered by the database, so the file's values were not used. \
                 If they identify the rows of this table, use --key {0}",
                column.name
            ));
            return false;
        }
        true
    });
    if table.is_some() {
        let added: Vec<&str> =
            columns.iter().filter(|c| c.existing.is_none()).map(|c| c.name.as_str()).collect();
        match options.new_columns {
            NewColumns::Error if !added.is_empty() => bail!(
                "the table lacks these columns of the file: {}. \
                 Use --new-columns add to create them, or --new-columns ignore to leave them out",
                added.join(", ")
            ),
            NewColumns::Ignore if !added.is_empty() => {
                notes.push(format!("columns that the table lacks were left out: {}", added.join(", ")));
                columns.retain(|c| c.existing.is_some());
            }
            _ => {}
        }
    }

    let mut key_found = false;
    if let Some(table) = table
        && options.key.is_empty()
        && !options.match_geometry
        && let Some(found) = find_key(table, &columns)?
    {
        key = found;
        for column in columns.iter_mut() {
            column.key = key.contains(&column.name);
        }
        key_found = true;
    }
    Ok(Plan { columns, key, key_found, notes })
}

/// The columns of all layers together. Columns with the same name become one.
fn merge_fields(layers: &[Layer], table: Option<&Table>, options: &LoadOptions) -> Result<Vec<Column>> {
    for name in &options.exclude {
        let known = |l: &Layer| l.fields.iter().any(|f| same(&f.name, name));
        if !layers.iter().any(known) {
            bail!("the column \"{name}\" in --exclude is not in the file");
        }
    }
    let mut columns: Vec<Column> = Vec::new();
    for (index, layer) in layers.iter().enumerate() {
        let mut taken: HashSet<String> = SYSTEM.iter().map(|s| s.to_string()).collect();
        match table {
            Some(table) => taken.extend(table.geometries.iter().map(|g| g.column.clone())),
            None if layer.geometry.is_some() => {
                taken.insert(NEW_GEOMETRY.into());
            }
            None => {}
        }

        let fid = layer.fid.as_ref().filter(|fid| {
            let made_up = MADE_UP.iter().any(|m| same(m, fid));
            let is_key = options.key.iter().any(|k| same(k, fid));
            let kept = table.and_then(|t| t.column(fid)).is_some_and(|c| !c.numbered && !c.computed);
            let is_field = layer.fields.iter().any(|f| same(&f.name, fid));
            (!made_up || is_key || kept) && !is_field
        });
        let fid = fid.map(|name| (Field { name: name.clone(), kind: Kind::Int8 }, Origin::Fid));
        let fields = layer.fields.iter().cloned().enumerate().map(|(i, f)| (f, Origin::Field(i)));

        for (field, origin) in fid.into_iter().chain(fields) {
            if options.exclude.iter().any(|e| same(e, &field.name)) {
                continue;
            }
            let free = |c: &&table::Column| !taken.contains(&c.name);
            let mut existing = table.and_then(|t| t.column(&field.name)).filter(free).cloned();
            let name = match &existing {
                Some(column) => column.name.clone(),
                None => names::unique(&names::new_name(&field.name, options.keep_names), &taken),
            };
            // An earlier load may have given the column this name, because its own was taken.
            if existing.is_none() {
                existing = table.and_then(|t| t.columns.iter().find(|c| c.name == name)).cloned();
            }
            taken.insert(name.clone());
            let position = columns.iter().position(|c| c.name == name).unwrap_or_else(|| {
                columns.push(Column {
                    name,
                    kind: field.kind,
                    origins: vec![Origin::Absent; layers.len()],
                    existing,
                    key: false,
                    compared: true,
                });
                columns.len() - 1
            });
            let column = &mut columns[position];
            column.kind = column.kind.unify(field.kind);
            column.origins[index] = origin;
        }
    }
    Ok(columns)
}

/// A primary key or unique constraint whose columns are all in the file. Numbers that the
/// database hands out do not count: a file from elsewhere can have the same ones by chance.
fn find_key(table: &Table, columns: &[Column]) -> Result<Option<Vec<String>>> {
    let usable: Vec<&Vec<String>> = table
        .unique
        .iter()
        .filter(|key| key.iter().all(|k| columns.iter().any(|c| c.name == *k && c.existing.is_some())))
        .collect();
    let mut distinct: Vec<&Vec<String>> = Vec::new();
    for key in usable {
        if !distinct.contains(&key) {
            distinct.push(key);
        }
    }
    match distinct.as_slice() {
        [] => Ok(None),
        [key] => Ok(Some(key.to_vec())),
        several => {
            let list: Vec<String> = several.iter().map(|k| k.join(",")).collect();
            bail!(
                "the table has more than one unique constraint that could identify features ({}). \
                 Choose one with --key, or use --match-geometry",
                list.join(" and ")
            )
        }
    }
}

/// How a staged column is written to the table and compared with it.
pub fn column_sql(column: &Column, zoned: bool) -> Sql {
    let staged = format!("s.{}", quote(&column.name));
    let stored = format!("t.{}", quote(&column.name));
    let kind = column.kind;
    let Some(target) = &column.existing else {
        // Timestamps are staged in UTC. Those that had a time zone are put back in one.
        let (ty, value) = if kind == Kind::DateTime && zoned {
            ("timestamp with time zone".to_string(), format!("({staged} AT TIME ZONE 'UTC')"))
        } else {
            (kind.sql().to_string(), staged)
        };
        let stored = format!("NULL::{ty}");
        return Sql { ty, staged: value.clone(), value, stored, lossy: None };
    };

    let ty = target.ty.clone();
    let name = &column.name;
    let integer = matches!(kind, Kind::Bool | Kind::Int2 | Kind::Int4 | Kind::Int8);
    let float = matches!(kind, Kind::Float4 | Kind::Float8);
    let array = matches!(kind, Kind::TextArray | Kind::Int4Array | Kind::Int8Array | Kind::Float8Array);
    // Text formats have no NULL for numbers and dates. They leave the field empty.
    let parsed = format!("NULLIF(btrim({staged}), '')::{ty}");
    let simple = |value: String| Sql {
        ty: ty.clone(),
        staged: value.clone(),
        value,
        stored: stored.clone(),
        lossy: None,
    };

    match target.base.as_str() {
        "text" | "varchar" | "bpchar" | "citext" | "name" => {
            let value = format!("{staged}::text");
            let trim = |v: String| if target.base == "bpchar" { format!("rtrim({v})") } else { v };
            Sql {
                staged: trim(value.clone()),
                stored: trim(format!("{stored}::text")),
                lossy: target.max_length.map(|n| {
                    (
                        format!("char_length(rtrim({value})) > {n}"),
                        format!("column {name} holds at most {n} characters"),
                    )
                }),
                value,
                ty,
            }
        }
        "int2" | "int4" | "int8" if kind == Kind::Text => simple(parsed),
        "int2" | "int4" | "int8" if kind == Kind::Bool => simple(format!("{staged}::int4::{ty}")),
        "int2" | "int4" | "int8" if integer => simple(format!("{staged}::{ty}")),
        "int2" | "int4" | "int8" if float => Sql {
            lossy: Some((
                format!("{staged} <> trunc({staged})"),
                format!("column {name} is {ty} in the table, but the file has decimals"),
            )),
            ..simple(format!("{staged}::{ty}"))
        },
        "numeric" => {
            let value = match kind {
                Kind::Text => parsed,
                Kind::Bool => format!("{staged}::int4::{ty}"),
                _ => format!("{staged}::{ty}"),
            };
            // 1.5 and 1.50 are the same number, but not the same text.
            Sql {
                staged: format!("trim_scale({value})"),
                stored: format!("trim_scale({stored})"),
                ..simple(value)
            }
        }
        "float4" | "float8" if kind == Kind::Bool => simple(format!("{staged}::int4::{ty}")),
        "bool" if integer && kind != Kind::Bool || float => simple(format!("({staged} <> 0)")),
        "date" if kind == Kind::DateTime => Sql {
            lossy: Some((
                format!("{staged} <> {staged}::date"),
                format!("column {name} is a date in the table, but the file has times of day"),
            )),
            ..simple(format!("{staged}::date"))
        },
        "timestamptz" if matches!(kind, Kind::DateTime | Kind::Date) => {
            simple(format!("({staged}::timestamp AT TIME ZONE 'UTC')::{ty}"))
        }
        "json" | "jsonb" => {
            let value = match kind {
                Kind::Json => staged,
                Kind::Text => format!("NULLIF(btrim({staged}), '')::jsonb"),
                _ => format!("to_jsonb({staged})"),
            };
            // Compared as jsonb, because json keeps the spacing of the text.
            Sql {
                value: format!("{value}::{ty}"),
                staged: value,
                stored: format!("{stored}::jsonb"),
                ty,
                lossy: None,
            }
        }
        _ if kind == Kind::Text => simple(parsed),
        _ if array || integer || float || matches!(kind, Kind::Date | Kind::DateTime | Kind::Time) => {
            simple(format!("{staged}::{ty}"))
        }
        _ if target.ty == kind.sql() => simple(staged),
        _ => simple(format!("{staged}::text::{ty}")),
    }
}

/// How geometries get into the table.
#[derive(Debug, Clone, PartialEq)]
pub struct GeometryPlan {
    pub target: table::Geometry,
    /// Expensive conversions, with `$g` for the geometry. Each is applied to the staging table as
    /// a whole, one after another, because the expressions below are evaluated more than once.
    pub passes: Vec<String>,
    /// Cheap conversions after that, also with `$g` for the geometry.
    steps: Vec<String>,
    pub notes: Vec<String>,
}

/// What a geometry type code of ISO WKB means: name, heights, measures.
fn describe_type(code: u32) -> (&'static str, bool, bool) {
    let name = match code % 1000 {
        1 => "POINT",
        2 => "LINESTRING",
        3 => "POLYGON",
        4 => "MULTIPOINT",
        5 => "MULTILINESTRING",
        6 => "MULTIPOLYGON",
        7 => "GEOMETRYCOLLECTION",
        15 => "POLYHEDRALSURFACE",
        16 => "TIN",
        17 => "TRIANGLE",
        _ => "GEOMETRY",
    };
    (name, matches!(code / 1000, 1 | 3), matches!(code / 1000, 2 | 3))
}

/// The geometry column for a new table. Lines and polygons get the multi type, because most files
/// with such data contain both kinds, or will in a later version.
pub fn new_geometry(tally: &Tally, srid: i32) -> table::Geometry {
    let types: Vec<_> = tally.geometry_types.keys().map(|c| describe_type(*c)).collect();
    let mut names: Vec<&str> = types
        .iter()
        .map(|t| match t.0 {
            "LINESTRING" => "MULTILINESTRING",
            "POLYGON" => "MULTIPOLYGON",
            name => name,
        })
        .collect();
    if names.contains(&"MULTIPOINT") {
        names.retain(|n| *n != "POINT");
    }
    names.sort();
    names.dedup();
    table::Geometry {
        column: NEW_GEOMETRY.into(),
        geography: false,
        ty: if let [one] = names[..] { one.into() } else { "GEOMETRY".into() },
        srid,
        dims: Some((types.iter().any(|t| t.1), types.iter().any(|t| t.2))),
        indexed: true,
    }
}

/// Works out the conversions from staged geometries to what the column accepts.
///
/// `transform` is the expression that brings `$g` into the coordinate system of the table, if one
/// is needed.
pub fn geometry(
    target: table::Geometry,
    tally: &Tally,
    transform: Option<String>,
    make_valid: bool,
) -> Result<GeometryPlan> {
    let mut passes: Vec<String> = transform.into_iter().collect();
    let mut steps = Vec::new();
    let mut notes = Vec::new();
    if tally.curves > 0 {
        notes.push(format!("{} curved geometries were converted to line segments", tally.curves));
    }
    if make_valid {
        // Repairing a polygon can leave lines and points behind, which are not part of its area.
        passes.push(
            "CASE WHEN ST_IsValid($g) THEN $g \
             ELSE ST_CollectionExtract(ST_MakeValid($g), ST_Dimension($g) + 1) END"
                .into(),
        );
    }

    let single = target.ty.strip_prefix("MULTI");
    let multi = format!("MULTI{}", target.ty);
    let mut flatten = false;
    for (code, count) in &tally.geometry_types {
        let (name, ..) = describe_type(*code);
        if target.ty == "GEOMETRY" || target.ty == name || single == Some(name) {
            continue;
        }
        if multi == name {
            flatten = true;
            continue;
        }
        bail!(
            "the column {} holds {} geometries, but the file has {count} of type {name}",
            target.column,
            target.ty
        );
    }
    if single.is_some() {
        steps.push("ST_Multi($g)".to_string());
    } else if flatten || (make_valid && matches!(target.ty.as_str(), "POINT" | "LINESTRING" | "POLYGON")) {
        steps.push("CASE WHEN ST_NumGeometries($g) = 1 THEN ST_GeometryN($g, 1) ELSE $g END".into());
    }

    if let Some((z, m)) = target.dims {
        let differs = |code: &u32| {
            let (_, has_z, has_m) = describe_type(*code);
            (has_z, has_m) != (z, m)
        };
        if tally.geometry_types.keys().any(differs) {
            let function = match (z, m) {
                (false, false) => "ST_Force2D",
                (true, false) => "ST_Force3DZ",
                (false, true) => "ST_Force3DM",
                (true, true) => "ST_Force4D",
            };
            steps.push(format!("{function}($g)"));
            let count = |test: &dyn Fn(bool, bool) -> bool| -> u64 {
                let matching = tally.geometry_types.iter().filter(|(code, _)| {
                    let (_, has_z, has_m) = describe_type(**code);
                    test(has_z, has_m)
                });
                matching.map(|(_, n)| n).sum()
            };
            let dropped = count(&|has_z, has_m| (has_z && !z) || (has_m && !m));
            let padded = count(&|has_z, has_m| (z && !has_z) || (m && !has_m));
            if dropped > 0 {
                let column = &target.column;
                notes.push(format!(
                    "{dropped} geometries lost their Z or M values, because the column {column} has no room for them"
                ));
            }
            if padded > 0 {
                notes.push(format!("{padded} geometries without Z or M values got 0 for them"));
            }
        }
    }
    if target.geography {
        // The conversion can move coordinates into range, so the result is what gets compared.
        steps.push("($g)::geography::geometry".into());
    }
    Ok(GeometryPlan { target, passes, steps, notes })
}

impl GeometryPlan {
    /// The expression for the converted geometry of a staged row `s`.
    pub fn staged(&self) -> String {
        self.steps.iter().fold(format!("s.{RAW}"), |inner, step| step.replace("$g", &inner))
    }

    /// The expression for the geometry in a row `t` of the table.
    pub fn stored(&self) -> String {
        let column = format!("t.{}", quote(&self.target.column));
        if self.target.geography { format!("{column}::geometry") } else { column }
    }

    /// The type of the column, for a new table.
    pub fn ty(&self) -> String {
        let (z, m) = self.target.dims.unwrap_or_default();
        let suffix = format!("{}{}", if z { "Z" } else { "" }, if m { "M" } else { "" });
        format!("geometry({}{suffix}, {})", self.target.ty, self.target.srid)
    }
}

/// Two fingerprints of a geometry, as SQL expressions.
pub struct Fingerprint {
    /// The same for geometries that cover the same place: it ignores the direction of lines, the
    /// order of rings and parts, heights, and whether a single part is stored as multi. NULL for
    /// geometries that are missing or empty.
    pub shape: String,
    /// Differs if the geometry should be written again. The direction of a line has a meaning,
    /// but the starting point of a ring does not.
    pub exact: String,
}

/// `raw` is a cheap expression with the same kind of geometry as `geometry`, for the tests.
///
/// The expressions are written without subqueries, because those that would avoid repetition also
/// keep Postgres from using more than one process.
pub fn fingerprint(raw: &str, geometry: &str, precision: Option<f64>) -> Fingerprint {
    let g = match precision {
        None => geometry.to_string(),
        // Small shapes can vanish on a coarse grid. They would all look the same, so they keep
        // their coordinates. Moving by 0 turns the -0 that rounding can give into 0.
        Some(size) => {
            let snapped = format!("ST_SnapToGrid({geometry}, {size:?})");
            format!(
                "CASE WHEN ST_IsEmpty({snapped}) IS NOT FALSE THEN {geometry} \
                 ELSE ST_Translate({snapped}, 0, 0) END"
            )
        }
    };
    let ty = format!("rtrim(GeometryType({raw}), 'M')");
    let shape = format!(
        "CASE WHEN {raw} IS NULL OR ST_IsEmpty({raw}) THEN NULL \
         WHEN {ty} IN ('POINT', 'LINESTRING', 'POLYGON', 'MULTIPOINT', 'MULTILINESTRING', 'MULTIPOLYGON') \
           OR {ty} = 'GEOMETRYCOLLECTION' AND NOT ST_HasArc({raw}) \
         THEN md5(ST_AsBinary(ST_Normalize(ST_Multi(ST_Force2D({g})))))::uuid \
         ELSE md5(ST_AsBinary(ST_Force2D({g})))::uuid END"
    );
    let exact = format!(
        "CASE WHEN {raw} IS NULL THEN NULL \
         WHEN {ty} IN ('POLYGON', 'MULTIPOLYGON') AND ST_Zmflag({geometry}) IN (0, 2) \
         THEN md5(ST_AsBinary(ST_Normalize({g}))) \
         ELSE md5(ST_AsBinary({g})) END"
    );
    Fingerprint { shape, exact }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(kind: Kind, ty: &str, base: &str) -> Column {
        Column {
            name: "a".into(),
            kind,
            origins: vec![],
            existing: Some(table::Column {
                name: "a".into(),
                ty: ty.into(),
                base: base.into(),
                max_length: None,
                computed: false,
                numbered: false,
                always_numbered: false,
            }),
            key: false,
            compared: true,
        }
    }

    fn tally(types: &[(u32, u64)]) -> Tally {
        Tally { geometry_types: types.iter().copied().collect(), ..Tally::default() }
    }

    #[test]
    fn same_types_are_not_converted() {
        let sql = column_sql(&column(Kind::Int4, "integer", "int4"), false);
        assert_eq!(sql.value, "s.\"a\"::integer");
        assert_eq!(sql.stored, "t.\"a\"");
        assert_eq!(sql.lossy, None);
    }

    #[test]
    fn decimals_into_integers_are_lossy() {
        assert!(column_sql(&column(Kind::Float8, "integer", "int4"), false).lossy.is_some());
        assert!(column_sql(&column(Kind::DateTime, "date", "date"), false).lossy.is_some());
        assert!(column_sql(&column(Kind::Int8, "integer", "int4"), false).lossy.is_none());
    }

    #[test]
    fn time_zones_follow_the_values() {
        let mut c = column(Kind::DateTime, "", "");
        c.existing = None;
        assert_eq!(column_sql(&c, true).ty, "timestamp with time zone");
        assert_eq!(column_sql(&c, false).ty, "timestamp without time zone");
    }

    #[test]
    fn new_tables_get_the_type_that_fits_all_features() {
        let ty = |types: &[(u32, u64)]| new_geometry(&tally(types), 25833);
        assert_eq!(ty(&[(1, 9)]).ty, "POINT");
        assert_eq!(ty(&[(1, 9), (4, 1)]).ty, "MULTIPOINT");
        assert_eq!(ty(&[(2, 9)]).ty, "MULTILINESTRING");
        assert_eq!(ty(&[(3, 9), (6, 1)]).ty, "MULTIPOLYGON");
        assert_eq!(ty(&[(1, 9), (2, 1)]).ty, "GEOMETRY");
        assert_eq!(ty(&[]).ty, "GEOMETRY");
        assert_eq!(ty(&[(1, 1), (1001, 1)]).dims, Some((true, false)));
        let plan = geometry(ty(&[(3003, 1)]), &tally(&[(3003, 1)]), None, false).unwrap();
        assert_eq!(plan.ty(), "geometry(MULTIPOLYGONZM, 25833)");
    }

    #[test]
    fn wrong_geometry_types_are_refused() {
        let target = new_geometry(&tally(&[(1, 1)]), 4326);
        let error = geometry(target.clone(), &tally(&[(3, 7)]), None, false).unwrap_err();
        assert!(error.to_string().contains("7 of type POLYGON"), "{error}");
        assert!(geometry(target, &tally(&[(4, 7)]), None, false).is_ok());
    }

    #[test]
    fn lost_heights_are_reported() {
        let target = new_geometry(&tally(&[(1, 1)]), 4326);
        let plan = geometry(target, &tally(&[(1, 5), (1001, 3)]), None, false).unwrap();
        assert!(plan.notes[0].starts_with("3 geometries lost"), "{:?}", plan.notes);
    }
}

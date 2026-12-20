//! Shows what is in files.

use anyhow::Result;
use serde_json::json;

use crate::cli::InspectArgs;
use crate::names::launder;
use crate::report::number;
use crate::source::{self, Field, Kind, Layer};

pub fn run(args: &InspectArgs) -> Result<()> {
    let found = source::discover(&args.paths, args.encoding.as_deref())?;
    for note in found.notes.iter().chain(&source::take_gdal_warnings()) {
        eprintln!("note: {note}");
    }
    if args.json {
        let layers: Vec<_> = found.layers.iter().map(as_json).collect();
        println!("{}", serde_json::to_string_pretty(&layers)?);
    } else {
        let layers: Vec<String> = found.layers.iter().map(as_text).collect();
        print!("{}", layers.join("\n"));
    }
    Ok(())
}

/// The Postgres type. Whether a timestamp gets a time zone is only known after reading the values.
fn type_name(field: &Field) -> &'static str {
    if field.kind == Kind::DateTime { "timestamp" } else { field.kind.sql() }
}

fn as_json(layer: &Layer) -> serde_json::Value {
    json!({
        "path": layer.path,
        "layer": layer.name,
        "table": launder(&layer.table_name),
        "geometry": layer.geometry,
        "crs": layer.crs.as_ref().map(|c| json!({
            "code": c.code.as_ref().map(|(authority, code)| format!("{authority}:{code}")),
            "name": c.name,
        })),
        "features": layer.count,
        "feature_id": layer.fid,
        "encoding": layer.encoding.map(|e| e.to_string()),
        "columns": layer.fields.iter().map(|f| json!({
            "name": f.name,
            "type": type_name(f),
        })).collect::<Vec<_>>(),
    })
}

fn as_text(layer: &Layer) -> String {
    let mut out = format!("{}\n", layer.label());
    let mut line = |name: &str, value: &str| out += &format!("  {name:<11}{value}\n");
    line("table", &launder(&layer.table_name));
    line("geometry", layer.geometry.as_deref().unwrap_or("none"));
    if layer.geometry.is_some() {
        let crs = match &layer.crs {
            Some(crs) if crs.code.is_some() => format!("{crs} {}", crs.name),
            Some(crs) => crs.to_string(),
            None => "not stated".into(),
        };
        line("crs", &crs);
    }
    line("features", &layer.count.map_or_else(|| "not known without reading".into(), number));
    if layer.is_shapefile() {
        let undeclared = "not declared, read as UTF-8".to_string();
        line("encoding", &layer.encoding.map_or(undeclared, |e| e.to_string()));
    }
    if let Some(fid) = &layer.fid {
        line("feature id", fid);
    }
    let width = layer.fields.iter().map(|f| f.name.chars().count()).max().unwrap_or(0);
    for (i, field) in layer.fields.iter().enumerate() {
        let column = format!("{:<width$}  {}", field.name, type_name(field));
        line(if i == 0 { "columns" } else { "" }, &column);
    }
    out
}

//! Decides which layers go into which table, and loads them.

use std::path::PathBuf;

use anyhow::{Result, bail};
use postgres::Client;

use crate::cli::LoadOptions;
use crate::connect::{Connector, explain};
use crate::names::{new_name, same};
use crate::progress::Progress;
use crate::report::{Failure, Report};
use crate::source::{self, Found, Layer};
use crate::sync;

/// The layers that go into one table.
#[derive(Debug)]
pub struct Group {
    pub table: String,
    pub layers: Vec<Layer>,
}

impl Group {
    /// What is loaded and where to, for people.
    pub fn title(&self, options: &LoadOptions) -> String {
        let names: Vec<String> = self.layers.iter().take(3).map(Layer::label).collect();
        let more = self.layers.len().saturating_sub(3);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        format!("{}{more} -> {}.{}", names.join(", "), options.schema, self.table)
    }
}

/// Applies a schema that is given as part of the table name, as in `gis.roads`.
pub fn split_table(options: &mut LoadOptions) {
    if let Some((schema, table)) = options.table.as_ref().and_then(|t| t.split_once('.')) {
        let (schema, table) = (schema.to_string(), table.to_string());
        options.schema = schema;
        options.table = Some(table);
    }
}

/// Finds the layers in the paths and sorts them by table. Also returns notes about layers that were left out.
pub fn plan(paths: &[PathBuf], options: &LoadOptions) -> Result<(Vec<Group>, Vec<String>)> {
    let Found { mut layers, mut notes } = source::discover(paths, options.encoding.as_deref())?;
    if options.layer.is_empty() {
        // Tables without geometry in a database file are mostly styles and code lists.
        let (kept, skipped): (Vec<_>, Vec<_>) =
            layers.into_iter().partition(|l| l.geometry.is_some() || !l.one_of_many);
        layers = kept;
        if !skipped.is_empty() {
            let names: Vec<String> = skipped.iter().map(Layer::label).collect();
            notes.push(format!(
                "skipped layers without geometry: {}. Load them with --layer",
                names.join(", ")
            ));
        }
    } else {
        for wanted in &options.layer {
            if !layers.iter().any(|l| same(&l.name, wanted)) {
                let names: Vec<&str> = layers.iter().map(|l| l.name.as_str()).collect();
                bail!("there is no layer \"{wanted}\". The layers are: {}", names.join(", "));
            }
        }
        layers.retain(|l| options.layer.iter().any(|w| same(&l.name, w)));
    }

    if let Some(table) = &options.table {
        for pair in layers.windows(2) {
            if pair[0].path == pair[1].path && options.layer.is_empty() {
                bail!(
                    "{} has more than one layer, and --table would put them all into one table. \
                     Choose with --layer, or leave out --table",
                    pair[0].path.display()
                );
            }
        }
        if layers.is_empty() {
            return Ok((Vec::new(), notes));
        }
        return Ok((vec![Group { table: table.clone(), layers }], notes));
    }

    let mut groups: Vec<Group> = Vec::new();
    for layer in layers {
        let table = new_name(&layer.table_name, options.keep_names);
        if let Some(other) = groups.iter().find(|g| g.table == table) {
            bail!(
                "{} and {} would both go into the table {table}. Load them one at a time with different \
                 names, or combine them with --table {table}",
                other.layers[0].path.display(),
                layer.path.display()
            );
        }
        groups.push(Group { table, layers: vec![layer] });
    }
    Ok((groups, notes))
}

/// The result for each group, in order.
pub type Outcome = std::result::Result<Report, Failure>;

/// Loads the groups one after another. A failure does not stop the others.
pub fn run(
    connector: &mut Connector,
    groups: &[Group],
    options: &LoadOptions,
    dry_run: bool,
    mut each: impl FnMut(&Group, &Outcome),
) -> Result<bool> {
    let mut client: Client = connector.connect()?;
    let mut all_good = true;
    for group in groups {
        if client.is_closed() {
            client = connector.connect()?;
        }
        let progress = Progress::new(&group.title(options));
        source::take_gdal_warnings();
        let result = sync::load(&mut client, &group.table, &group.layers, options, dry_run, &progress);
        drop(progress);
        let warnings = source::take_gdal_warnings();
        let outcome = match result {
            Ok(mut report) => {
                report.notes.extend(warnings);
                Ok(report)
            }
            Err(error) => {
                all_good = false;
                Err(Failure {
                    sources: group.layers.iter().map(Layer::label).collect(),
                    table: format!("{}.{}", options.schema, group.table),
                    error: explain(&error),
                })
            }
        };
        each(group, &outcome);
    }
    Ok(all_good)
}

//! Brings a table in line with files: stage the features, compare, and write the difference.
//!
//! All of it happens in one transaction. The features are copied into a staging table, and
//! Postgres reduces each staged feature and each row of the table to two hashes: one for identity
//! (the key, or the shape of the geometry) and one for content. Rows with the same pair are
//! unchanged. What is left over is paired by identity: pairs are changes, staged features without
//! a partner are new, and rows without a partner are missing from the files.

use std::io::{self, Write};
use std::sync::mpsc::sync_channel;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use postgres::error::SqlState;
use postgres::{Client, IsolationLevel, Transaction};

use crate::cli::LoadOptions;
use crate::names::{literal, new_name, quote, same};
use crate::plan::{self, Fingerprint, GeometryPlan, Plan, RAW, ROW, SOURCE, Sql};
use crate::progress::Progress;
use crate::reader::{self, COPY_TRAILER, Request, Tally};
use crate::report::{ChangedColumn, MatchedBy, Report, number};
use crate::source::{Crs, Kind, Layer};
use crate::table::{Geometry, Table};

/// Rows of the same identity are paired by similarity up to this many combinations.
const MAX_COMBINATIONS: i64 = 10_000;

/// Loads the layers into one table. Nothing is written if there is an error or in a dry run.
pub fn load(
    client: &mut Client,
    name: &str,
    layers: &[Layer],
    options: &LoadOptions,
    dry_run: bool,
    progress: &Progress,
) -> Result<Report> {
    let start = Instant::now();
    // A dry run takes no lock, so it needs a snapshot that does not move under it.
    let level = if dry_run { IsolationLevel::RepeatableRead } else { IsolationLevel::ReadCommitted };
    let mut tx = client.build_transaction().isolation_level(level).start()?;
    prepare_session(&mut tx, &options.schema)?;

    let table = find_table(&mut tx, name, options)?;
    let report = Report {
        sources: layers.iter().map(Layer::label).collect(),
        schema: options.schema.clone(),
        table: table.as_ref().map_or_else(|| new_name(name, options.keep_names), |t| t.name.clone()),
        dry_run,
        created: table.is_none(),
        ..Report::default()
    };
    let mut sync = Sync::new(tx, table, layers, options, dry_run, report)?;
    sync.stage(progress)?;
    progress.step("comparing");
    sync.tx.batch_execute("SAVEPOINT jumbo_staged")?;
    let compared = match sync.check_staged() {
        Ok(()) if sync.table.is_some() => sync.compare(),
        Ok(()) => sync.compare_new(),
        Err(error) => Err(error),
    };
    compared.map_err(|e| sync.name_column(e))?;
    sync.check_deletions()?;
    sync.suggest_key()?;
    if dry_run {
        sync.tx.rollback()?;
    } else {
        progress.step("writing");
        sync.write()?;
        sync.tx.commit()?;
    }
    sync.report.seconds = start.elapsed().as_secs_f64();
    Ok(sync.report)
}

/// Settings that make results the same on every server, and limits that fit a bulk load.
fn prepare_session(tx: &mut Transaction, schema: &str) -> Result<()> {
    let version: i32 = tx.query_one("SELECT current_setting('server_version_num')::int", &[])?.get(0);
    if version < 140_000 {
        bail!("Jumbo needs PostgreSQL 14 or later, and this server has version {}", version / 10_000);
    }
    let postgis = tx
        .query_opt(
            "SELECT n.nspname::text, e.extversion FROM pg_extension e
             JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'postgis'",
            &[],
        )?
        .context("PostGIS is not installed in this database. Install it with: CREATE EXTENSION postgis")?;
    let (postgis, version): (String, String) = (postgis.get(0), postgis.get(1));
    if version.starts_with("2.") {
        bail!("Jumbo needs PostGIS 3 or later, and this database has version {version}");
    }
    if tx.query_opt("SELECT 1 FROM pg_namespace WHERE nspname = $1", &[&schema])?.is_none() {
        bail!("the schema {schema} does not exist. Create it with: CREATE SCHEMA {}", quote(schema));
    }
    tx.batch_execute(&format!(
        "SET LOCAL client_min_messages = warning;
         SET LOCAL statement_timeout = 0;
         SET LOCAL idle_in_transaction_session_timeout = 0;
         SET LOCAL lock_timeout = '60s';
         SET LOCAL jit = off;
         SET LOCAL extra_float_digits = 1;
         SET LOCAL timezone = 'UTC';
         SET LOCAL datestyle = 'ISO, YMD';
         SET LOCAL intervalstyle = 'iso_8601';
         SET LOCAL bytea_output = 'hex';
         SELECT set_config('work_mem', '128MB', true)
             WHERE pg_size_bytes(current_setting('work_mem')) < pg_size_bytes('128MB');
         SELECT set_config('maintenance_work_mem', '256MB', true)
             WHERE pg_size_bytes(current_setting('maintenance_work_mem')) < pg_size_bytes('256MB');
         SELECT set_config('search_path', {} || ', ' || current_setting('search_path'), true);",
        literal(&format!("{}, {}", quote(&postgis), quote(schema)))
    ))?;
    Ok(())
}

/// Finds the table with exactly this name, or with the name that a new table would get.
fn find_table(tx: &mut Transaction, name: &str, options: &LoadOptions) -> Result<Option<Table>> {
    if let Some(table) = Table::read(tx, &options.schema, name)? {
        return Ok(Some(table));
    }
    Table::read(tx, &options.schema, &new_name(name, options.keep_names))
}

struct Sync<'a> {
    tx: Transaction<'a>,
    /// None if it has to be created.
    table: Option<Table>,
    /// The table in SQL, with its schema.
    target: String,
    stage: String,
    layers: &'a [Layer],
    options: &'a LoadOptions,
    dry_run: bool,
    plan: Plan,
    /// The geometry column in the table, if the files have geometries.
    column: Option<Geometry>,
    tally: Tally,
    geometry: Option<GeometryPlan>,
    /// For each column of the plan, its SQL.
    sql: Vec<Sql>,
    report: Report,
}

impl<'a> Sync<'a> {
    fn new(
        mut tx: Transaction<'a>,
        table: Option<Table>,
        layers: &'a [Layer],
        options: &'a LoadOptions,
        dry_run: bool,
        mut report: Report,
    ) -> Result<Sync<'a>> {
        let spatial = layers.iter().filter(|l| l.geometry.is_some()).count();
        if spatial != 0 && spatial != layers.len() {
            bail!("layers with and without geometry cannot go into the same table");
        }
        if options.scope.is_some() && table.is_none() {
            bail!("--scope describes a part of the table, but the table does not exist");
        }

        let plan = plan::columns(layers, table.as_ref(), options)?;
        let column = match &table {
            Some(table) if spatial > 0 => Some(choose_geometry(&mut tx, table, options)?),
            _ => None,
        };
        let has_key = plan.columns.iter().any(|c| c.key);
        if let Some(table) = &table
            && spatial == 0
            && !table.geometries.is_empty()
            && !has_key
        {
            bail!(
                "the table has geometries and the file does not. Name the columns that identify a row with --key"
            );
        }

        report.key = plan.key.clone();
        report.matched_by = match (has_key, spatial > 0) {
            (true, _) => MatchedBy::Key,
            (false, true) => MatchedBy::Geometry,
            (false, false) => MatchedBy::Row,
        };
        report.added_columns = plan.added().iter().map(|c| c.name.clone()).collect();
        report.notes.extend(plan.notes.iter().cloned());

        // Postgres can read an ordinary table with several processes, but not a temporary one. The
        // table is created and dropped in this transaction, so nobody else ever sees it.
        let row = tx.query_one(
            "SELECT has_schema_privilege(oid, 'CREATE'), pg_backend_pid()
             FROM pg_namespace WHERE nspname = $1",
            &[&options.schema],
        )?;
        let pid: i32 = row.get(1);
        let schema = if row.get(0) { quote(&options.schema) } else { "pg_temp".into() };
        Ok(Sync {
            target: format!("{}.{}", quote(&options.schema), quote(&report.table)),
            stage: format!("{schema}.jumbo_stage_{pid}"),
            tx,
            table,
            layers,
            options,
            dry_run,
            plan,
            column,
            tally: Tally::default(),
            geometry: None,
            sql: Vec::new(),
            report,
        })
    }

    /// Copies the features into the staging table.
    fn stage(&mut self, progress: &Progress) -> Result<()> {
        let spatial = self.layers[0].geometry.is_some();
        let srids = self.source_srids()?;

        let unlogged = if self.stage.starts_with("pg_temp.") { "" } else { "UNLOGGED" };
        let mut columns = format!("{ROW} bigint, {SOURCE} integer");
        for column in &self.plan.columns {
            columns += &format!(", {} {}", quote(&column.name), column.kind.sql());
        }
        if spatial {
            columns += &format!(", {RAW} geometry");
        }
        self.tx.batch_execute(&format!("CREATE {unlogged} TABLE {} ({columns})", self.stage))?;
        if spatial {
            // Compressing geometries that are soon deleted again is wasted time.
            let sql = format!("ALTER TABLE {} ALTER {RAW} SET STORAGE EXTERNAL", self.stage);
            self.tx.batch_execute(&sql)?;
        }

        let total = self.layers.iter().map(|l| l.count).sum::<Option<u64>>();
        progress.read(total);
        let mut tally = Tally::default();
        let mut firsts = Vec::new();
        let result = (|| {
            let copy = format!("COPY {} FROM STDIN (FORMAT binary)", self.stage);
            let mut writer = self.tx.copy_in(&copy)?;
            writer.write_all(&reader::copy_header()).map_err(unwrap_io)?;
            for (index, layer) in self.layers.iter().enumerate() {
                firsts.push(tally.rows);
                let request = Request {
                    layer,
                    columns: self.plan.columns.iter().map(|c| (c.origins[index], c.kind)).collect(),
                    geometry: spatial,
                    srid: srids.get(index).copied().flatten().unwrap_or(0),
                    source: index as i32,
                    first_row: tally.rows as i64,
                };
                tally.merge(&copy_layer(&request, &mut writer, progress)?);
            }
            writer.write_all(&COPY_TRAILER).map_err(unwrap_io)?;
            writer.finish()?;
            Ok(())
        })();
        result.map_err(|e| self.locate(e, &firsts))?;

        self.report.features = tally.rows;
        for (column, bad) in self.plan.columns.iter().zip(&tally.bad_dates) {
            if *bad > 0 {
                let note = format!("{bad} impossible dates in column {} were loaded as NULL", column.name);
                self.report.notes.push(note);
            }
        }
        let zones = |i: usize| tally.zones.get(i).copied().unwrap_or_default();
        self.sql = self
            .plan
            .columns
            .iter()
            .enumerate()
            .map(|(i, column)| plan::column_sql(column, zones(i).0 > 0))
            .collect();
        for (i, column) in self.plan.columns.iter().enumerate() {
            let zoned = self.sql[i].ty.starts_with("timestamp") && self.sql[i].ty.contains("with time zone");
            if zoned && zones(i).1 > 0 {
                let note = format!("column {}: times without a time zone were taken as UTC", column.name);
                self.report.notes.push(note);
            }
        }
        self.tally = tally;
        if spatial {
            self.plan_geometry(&srids)?;
        }
        Ok(())
    }

    /// Says which feature a COPY error is about. Postgres only knows the line.
    fn locate(&self, error: anyhow::Error, firsts: &[u64]) -> anyhow::Error {
        let line = error
            .downcast_ref::<postgres::Error>()
            .and_then(|e| e.as_db_error())
            .and_then(|e| e.where_())
            .and_then(|w| w.split("line ").nth(1))
            .and_then(|w| w.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse::<u64>().ok());
        let Some(line) = line else { return error };
        // Lines count from 1.
        let index = firsts.iter().rposition(|first| *first < line).unwrap_or(0);
        let first = firsts.get(index).copied().unwrap_or(0);
        error.context(format!("{}, feature {}", self.layers[index].label(), line - first))
    }

    /// The SRID of each layer, or None for a coordinate system that PostGIS has no number for.
    fn source_srids(&mut self) -> Result<Vec<Option<i32>>> {
        if self.layers[0].geometry.is_none() {
            return Ok(Vec::new());
        }
        let mut srids = Vec::new();
        for layer in self.layers {
            if let Some(srid) = self.options.source_srid {
                self.require_srid(srid, "--source-srid")?;
                srids.push(Some(srid));
                continue;
            }
            let Some(crs) = &layer.crs else {
                bail!(
                    "{} does not say which coordinate system it uses. State it with --source-srid",
                    layer.label()
                );
            };
            let srid = match &crs.code {
                Some((authority, code)) => self
                    .tx
                    .query_opt(
                        "SELECT srid FROM spatial_ref_sys WHERE auth_name = $1 AND auth_srid = $2 ORDER BY srid LIMIT 1",
                        &[authority, code],
                    )?
                    .map(|r| r.get(0)),
                None => None,
            };
            srids.push(srid);
        }
        Ok(srids)
    }

    fn require_srid(&mut self, srid: i32, option: &str) -> Result<()> {
        if self.tx.query_opt("SELECT 1 FROM spatial_ref_sys WHERE srid = $1", &[&srid])?.is_none() {
            bail!("PostGIS does not know the coordinate system {srid} given with {option}");
        }
        Ok(())
    }

    /// Decides the geometry column and how geometries are converted for it.
    fn plan_geometry(&mut self, srids: &[Option<i32>]) -> Result<()> {
        let target = match &self.column {
            Some(column) => {
                if let Some(wanted) = self.options.srid
                    && wanted != column.srid
                {
                    bail!(
                        "the table uses EPSG:{}, not EPSG:{wanted}. --srid is for new tables, and features \
                         are reprojected to what an existing table uses",
                        column.srid
                    );
                }
                column.clone()
            }
            None => {
                let srid = match (self.options.srid, srids[0]) {
                    (Some(srid), _) => {
                        self.require_srid(srid, "--srid")?;
                        srid
                    }
                    (None, Some(srid)) => srid,
                    (None, None) => {
                        let crs = self.layers[0].crs.as_ref().map(Crs::to_string).unwrap_or_default();
                        bail!(
                            "PostGIS has no number for the coordinate system {crs}. Choose one for the new table with --srid"
                        )
                    }
                };
                plan::new_geometry(&self.tally, srid)
            }
        };

        let srid = target.srid;
        self.report.srid = Some(srid);
        let transform = if srid == 0 {
            let column = &target.column;
            self.report.notes.push(format!(
                "the column {column} has no coordinate system, so coordinates were not checked or reprojected"
            ));
            Some("ST_SetSRID($g, 0)".to_string())
        } else if srids.iter().all(|s| *s == Some(srid)) {
            None
        } else {
            for (layer, source) in self.layers.iter().zip(srids) {
                if *source != Some(srid) {
                    let name = match (self.options.source_srid, &layer.crs) {
                        (Some(srid), _) => format!("EPSG:{srid}"),
                        (None, Some(crs)) => crs.to_string(),
                        (None, None) => continue,
                    };
                    if !self.report.reprojected_from.contains(&name) {
                        self.report.reprojected_from.push(name);
                    }
                }
            }
            // Definitions without a number are passed to PostGIS in full.
            let mut cases = String::new();
            for (index, (layer, source)) in self.layers.iter().zip(srids).enumerate() {
                if source.is_none()
                    && let Some(crs) = &layer.crs
                {
                    let wkt = literal(&crs.wkt);
                    cases += &format!("WHEN {index} THEN ST_Transform($g, {wkt}, {srid}) ");
                }
            }
            let plain = format!("ST_Transform($g, {srid})");
            Some(if cases.is_empty() { plain } else { format!("CASE s.{SOURCE} {cases}ELSE {plain} END") })
        };
        let plan = plan::geometry(target, &self.tally, transform, self.options.make_valid)?;
        self.report.notes.extend(plan.notes.iter().cloned());
        for (number, pass) in plan.passes.iter().enumerate() {
            let columns: Vec<String> = [ROW.to_string(), SOURCE.to_string()]
                .into_iter()
                .chain(self.plan.columns.iter().map(|c| quote(&c.name)))
                .collect();
            let next = format!("{}_{number}", self.stage);
            let kind = if self.stage.starts_with("pg_temp.") { "" } else { "UNLOGGED" };
            // Sorted, because several processes work on it and rows should stay in file order.
            self.tx.batch_execute(&format!(
                "CREATE {kind} TABLE {next} AS SELECT {}, {} AS {RAW} FROM {} s ORDER BY {ROW};
                 DROP TABLE {}",
                columns.join(", "),
                pass.replace("$g", &format!("s.{RAW}")),
                self.stage,
                self.stage
            ))?;
            self.stage = next;
        }
        self.geometry = Some(plan);
        Ok(())
    }

    /// Finds values that cannot be loaded, before any work is done with them.
    fn check_staged(&mut self) -> Result<()> {
        let mut checks: Vec<(String, String)> = Vec::new();
        for (column, sql) in self.plan.columns.iter().zip(&self.sql) {
            if column.key {
                let hint = if self.plan.key_found {
                    ". To match by geometry instead, use --match-geometry"
                } else {
                    ""
                };
                checks.push((
                    format!("({}) IS NULL", sql.value),
                    format!("the key column {} is empty{hint}", column.name),
                ));
            }
            checks.extend(sql.lossy.clone());
        }
        if checks.is_empty() {
            return Ok(());
        }
        let counts: Vec<String> =
            checks.iter().map(|(test, _)| format!("count(*) FILTER (WHERE {test})")).collect();
        let row = self.tx.query_one(&format!("SELECT {} FROM {} s", counts.join(", "), self.stage), &[])?;
        for (i, (_, message)) in checks.iter().enumerate() {
            let count: i64 = row.get(i);
            if count > 0 {
                bail!("{message} (in {} features)", number(count as u64));
            }
        }
        Ok(())
    }

    /// Says which column has the value that could not be converted. Postgres does not tell.
    fn name_column(&mut self, error: anyhow::Error) -> anyhow::Error {
        let code = error.downcast_ref::<postgres::Error>().and_then(|e| e.code()).map(|c| c.code());
        // Class 22 is for bad values, and class 23 for values that break a constraint.
        if !code.is_some_and(|c| c.starts_with("22") || c.starts_with("23")) {
            return error;
        }
        for (column, sql) in self.plan.columns.iter().zip(&self.sql) {
            let test = format!(
                "ROLLBACK TO SAVEPOINT jumbo_staged; SELECT count({}) FROM {} s",
                sql.value, self.stage
            );
            if self.tx.batch_execute(&test).is_err() {
                return error.context(format!("column {} ({})", column.name, sql.ty));
            }
        }
        error
    }

    /// The fingerprint of the staged geometry, or of the one in the table.
    fn fingerprint(&self, stored: bool) -> Option<Fingerprint> {
        let geometry = self.geometry.as_ref()?;
        let (raw, value) = if stored {
            (geometry.stored(), geometry.stored())
        } else {
            (format!("s.{RAW}"), geometry.staged())
        };
        Some(plan::fingerprint(&raw, &value, self.options.precision))
    }

    /// For each thing that is compared, its name and the two expressions that must be equal.
    fn compared(&self) -> Vec<(String, String, String)> {
        let geometry = self.fingerprint(false).zip(self.fingerprint(true));
        let columns = self.plan.columns.iter().zip(&self.sql).filter(|(c, _)| c.compared && !c.key);
        geometry
            .map(|(staged, stored)| ("geometry".to_string(), staged.exact, stored.exact))
            .into_iter()
            .chain(columns.map(|(c, s)| (c.name.clone(), s.staged.clone(), s.stored.clone())))
            .collect()
    }

    /// The expressions for identity and content. Both sides list the same things.
    fn hashes(&self, stored: bool) -> (String, String) {
        let identity = match self.report.matched_by {
            MatchedBy::Key => {
                let key = self.plan.columns.iter().zip(&self.sql).filter(|(c, _)| c.key);
                let key: Vec<&str> = key
                    .map(|(_, s)| if stored { &s.stored } else { &s.staged })
                    .map(String::as_str)
                    .collect();
                format!("md5(ROW({})::text)::uuid", key.join(", "))
            }
            MatchedBy::Geometry => self.fingerprint(stored).map(|f| f.shape).unwrap_or_default(),
            MatchedBy::Row => "NULL::uuid".into(),
        };
        let content: Vec<String> =
            self.compared().into_iter().map(|(_, a, b)| if stored { b } else { a }).collect();
        (identity, format!("md5(ROW({})::text)::uuid", content.join(", ")))
    }

    /// Hashes the staged features. Features without identity, such as those without a geometry,
    /// are only the same if their content is.
    fn hash_staged(&mut self) -> Result<()> {
        let (identity, content) = self.hashes(false);
        self.tx.batch_execute(&format!(
            "CREATE TEMP TABLE jumbo_s ON COMMIT DROP AS
             SELECT rid, coalesce(k, h) AS i, h
             FROM (SELECT s.{ROW} AS rid, {identity} AS k, {content} AS h
                   FROM {} s OFFSET 0) x;
             ANALYZE pg_temp.jumbo_s",
            self.stage
        ))?;
        Ok(())
    }

    /// Finds the features that repeat an earlier feature of the files (`jumbo_x`). All of them, so
    /// that every load counts them in the same way. With a key, also stops if the key of one of the
    /// `candidates` belongs to features with different content.
    fn find_duplicates(&mut self, candidates: &str) -> Result<u64> {
        self.tx.batch_execute(
            "CREATE TEMP TABLE jumbo_x ON COMMIT DROP AS
             SELECT rid FROM (
                 SELECT rid, row_number() OVER (PARTITION BY i, h ORDER BY rid) AS n
                 FROM pg_temp.jumbo_s
                 JOIN (SELECT i, h FROM pg_temp.jumbo_s GROUP BY i, h HAVING count(*) > 1) d USING (i, h)) x
             WHERE n > 1;
             ANALYZE pg_temp.jumbo_x",
        )?;
        self.report.duplicates_in_files = self.count("jumbo_x")?;
        if self.report.matched_by != MatchedBy::Key {
            return Ok(self.report.duplicates_in_files);
        }

        // The same key with different content: there is no telling which one is right.
        let key = self.plan.columns.iter().zip(&self.sql).filter(|(c, _)| c.key);
        let values: Vec<String> = key.map(|(_, s)| format!("({})::text", s.staged)).collect();
        let rows = self.tx.query(
            &format!(
                "SELECT concat_ws(', ', {}), count(*) OVER () FROM (
                     SELECT DISTINCT ON (a.i) a.rid FROM {candidates} a
                     JOIN pg_temp.jumbo_s b ON b.i = a.i AND b.h <> a.h) d
                 JOIN {} s ON s.{ROW} = d.rid ORDER BY d.rid LIMIT 3",
                values.join(", "),
                self.stage
            ),
            &[],
        )?;
        if let Some(first) = rows.first() {
            let examples: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
            let hint = if self.plan.key_found { ", or match by geometry with --match-geometry" } else { "" };
            bail!(
                "the key {} does not identify one feature: {} values belong to different features, such as {}. \
                 Choose other columns with --key{hint}",
                self.report.key.join(", "),
                number(first.get::<_, i64>(1) as u64),
                examples.join("; ")
            );
        }
        Ok(self.report.duplicates_in_files)
    }

    fn count(&mut self, table: &str) -> Result<u64> {
        let row = self.tx.query_one(&format!("SELECT count(*) FROM pg_temp.{table}"), &[])?;
        Ok(row.get::<_, i64>(0) as u64)
    }

    /// For a table that does not exist: everything is new.
    fn compare_new(&mut self) -> Result<()> {
        self.hash_staged()?;
        let duplicates = self.find_duplicates("pg_temp.jumbo_s")?;
        self.report.new = self.report.features - duplicates;
        Ok(())
    }

    /// Compares the staged features with the table.
    fn compare(&mut self) -> Result<()> {
        if !self.dry_run {
            // Others can still read. Nobody can write until this is done, so that a row cannot
            // appear or move between the comparison and the changes.
            let sql = format!("LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE", self.target);
            self.tx.batch_execute(&sql).map_err(|e| {
                if e.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
                    anyhow!("another session has been writing to the table for a minute. Try again later")
                } else {
                    e.into()
                }
            })?;
        }
        self.hash_staged()?;
        let (identity, content) = self.hashes(true);
        self.tx.batch_execute(&format!(
            "CREATE TEMP TABLE jumbo_t ON COMMIT DROP AS
             SELECT row_number() OVER () AS rid, tid, part, coalesce(k, h) AS i, h
             FROM (SELECT t.ctid AS tid, t.tableoid AS part, {identity} AS k, {content} AS h
                   FROM {} t OFFSET 0) x;
             ANALYZE pg_temp.jumbo_t;

             CREATE TEMP TABLE jumbo_l ON COMMIT DROP AS
             SELECT * FROM pg_temp.jumbo_s s WHERE NOT EXISTS (
                 SELECT 1 FROM pg_temp.jumbo_t t WHERE t.i = s.i AND t.h = s.h);
             CREATE TEMP TABLE jumbo_r ON COMMIT DROP AS
             SELECT rid, i, h FROM pg_temp.jumbo_t t WHERE NOT EXISTS (
                 SELECT 1 FROM pg_temp.jumbo_s s WHERE t.i = s.i AND t.h = s.h);
             ANALYZE pg_temp.jumbo_l; ANALYZE pg_temp.jumbo_r",
            self.target
        ))?;

        let different = self.count("jumbo_l")?;
        let duplicates = self.find_duplicates("pg_temp.jumbo_l")?;
        // The repeats of a feature have the same identity and content, so they are all among the
        // different ones or none of them is.
        let sql = "SELECT count(*) FROM pg_temp.jumbo_x JOIN pg_temp.jumbo_l USING (rid)";
        let different_repeats = self.tx.query_one(sql, &[])?.get::<_, i64>(0) as u64;
        self.report.unchanged = self.report.features - different - (duplicates - different_repeats);
        self.pair()?;
        self.report.changed = self.count("jumbo_p")?;
        self.report.new = different - different_repeats - self.report.changed;
        if self.report.changed > 0 {
            self.count_changed_columns()?;
        }
        self.find_missing()
    }

    /// Pairs features with rows of the same identity but other content (`jumbo_p`).
    fn pair(&mut self) -> Result<()> {
        self.tx.batch_execute(
            "CREATE TEMP TABLE jumbo_p (staged bigint, stored bigint) ON COMMIT DROP;
             CREATE TEMP TABLE jumbo_f ON COMMIT DROP AS
             SELECT * FROM pg_temp.jumbo_l WHERE rid NOT IN (SELECT rid FROM pg_temp.jumbo_x);
             CREATE TEMP TABLE jumbo_c ON COMMIT DROP AS
             SELECT i, a.n * b.n AS n
             FROM (SELECT i, count(*) AS n FROM pg_temp.jumbo_f GROUP BY i) a
             JOIN (SELECT i, count(*) AS n FROM pg_temp.jumbo_r GROUP BY i) b USING (i);
             ANALYZE pg_temp.jumbo_c;
             INSERT INTO pg_temp.jumbo_p
             SELECT f.rid, r.rid FROM pg_temp.jumbo_c c
             JOIN pg_temp.jumbo_f f USING (i) JOIN pg_temp.jumbo_r r USING (i) WHERE c.n = 1",
        )?;

        // Several features share an identity, such as two roads along the same line. Those that
        // have the most in common are paired first.
        let mut equal: Vec<String> = self
            .compared()
            .iter()
            .map(|(_, staged, stored)| {
                format!("(({staged})::text IS NOT DISTINCT FROM ({stored})::text)::int")
            })
            .collect();
        equal.push("0".into());
        let rows = self.tx.query(
            &format!(
                "SELECT f.rid, r.rid FROM pg_temp.jumbo_c c
                 JOIN pg_temp.jumbo_f f USING (i) JOIN pg_temp.jumbo_r r USING (i)
                 JOIN {} s ON s.{ROW} = f.rid
                 JOIN pg_temp.jumbo_t m ON m.rid = r.rid
                 JOIN {} t ON t.ctid = m.tid AND t.tableoid = m.part
                 WHERE c.n BETWEEN 2 AND {MAX_COMBINATIONS}
                 ORDER BY {} DESC, f.rid, r.rid",
                self.stage,
                self.target,
                equal.join(" + ")
            ),
            &[],
        )?;
        let mut used = (std::collections::HashSet::new(), std::collections::HashSet::new());
        let (mut staged, mut stored): (Vec<i64>, Vec<i64>) = Default::default();
        for row in rows {
            let (a, b): (i64, i64) = (row.get(0), row.get(1));
            if !used.0.contains(&a) && !used.1.contains(&b) {
                used.0.insert(a);
                used.1.insert(b);
                staged.push(a);
                stored.push(b);
            }
        }
        if !staged.is_empty() {
            self.tx.execute(
                "INSERT INTO pg_temp.jumbo_p SELECT * FROM unnest($1::bigint[], $2::bigint[])",
                &[&staged, &stored],
            )?;
        }

        // Comparing every combination of a very large group would take forever.
        self.tx.batch_execute(&format!(
            "INSERT INTO pg_temp.jumbo_p
             SELECT a.rid, b.rid
             FROM (SELECT i, f.rid, row_number() OVER (PARTITION BY i ORDER BY f.rid) AS n
                   FROM pg_temp.jumbo_c c JOIN pg_temp.jumbo_f f USING (i) WHERE c.n > {MAX_COMBINATIONS}) a
             JOIN (SELECT i, r.rid, row_number() OVER (PARTITION BY i ORDER BY r.rid) AS n
                   FROM pg_temp.jumbo_c c JOIN pg_temp.jumbo_r r USING (i) WHERE c.n > {MAX_COMBINATIONS}) b
             USING (i, n);
             ANALYZE pg_temp.jumbo_p"
        ))?;
        Ok(())
    }

    fn count_changed_columns(&mut self) -> Result<()> {
        let compared = self.compared();
        if compared.is_empty() {
            return Ok(());
        }
        let counts: Vec<String> = compared
            .iter()
            .map(|(_, staged, stored)| {
                format!("count(*) FILTER (WHERE ({staged})::text IS DISTINCT FROM ({stored})::text)")
            })
            .collect();
        let row = self.tx.query_one(
            &format!(
                "SELECT {} FROM pg_temp.jumbo_p p
                 JOIN {} s ON s.{ROW} = p.staged
                 JOIN pg_temp.jumbo_t m ON m.rid = p.stored
                 JOIN {} t ON t.ctid = m.tid AND t.tableoid = m.part",
                counts.join(", "),
                self.stage,
                self.target
            ),
            &[],
        )?;
        let mut changed: Vec<ChangedColumn> = compared
            .into_iter()
            .enumerate()
            .map(|(i, (column, ..))| ChangedColumn { column, rows: row.get::<_, i64>(i) as u64 })
            .filter(|c| c.rows > 0)
            .collect();
        changed.sort_by_key(|c| std::cmp::Reverse(c.rows));
        self.report.changed_columns = changed;
        Ok(())
    }

    /// Finds rows of the table that have no feature (`jumbo_d`): those that are not in the
    /// files, and those that repeat a row that is.
    fn find_missing(&mut self) -> Result<()> {
        let repeated = match self.report.matched_by {
            MatchedBy::Key => "EXISTS (SELECT 1 FROM pg_temp.jumbo_s s WHERE s.i = r.i)",
            _ => "false",
        };
        self.tx.batch_execute(&format!(
            "CREATE TEMP TABLE jumbo_d ON COMMIT DROP AS
             SELECT rid, {repeated} AS repeated FROM pg_temp.jumbo_r r
             WHERE NOT EXISTS (SELECT 1 FROM pg_temp.jumbo_p p WHERE p.stored = r.rid)
             UNION ALL
             SELECT rid, true FROM (
                 SELECT rid, row_number() OVER (PARTITION BY i, h ORDER BY rid) AS n
                 FROM pg_temp.jumbo_t t
                 JOIN (SELECT i, h FROM pg_temp.jumbo_t GROUP BY i, h HAVING count(*) > 1) g USING (i, h)
                 WHERE EXISTS (SELECT 1 FROM pg_temp.jumbo_s s WHERE s.i = t.i AND s.h = t.h)) x
             WHERE n > 1"
        ))?;
        if let Some(scope) = &self.options.scope {
            self.tx
                .execute(
                    &format!(
                        "DELETE FROM pg_temp.jumbo_d d WHERE NOT EXISTS (
                             SELECT 1 FROM pg_temp.jumbo_t m
                             JOIN (SELECT ctid AS tid, tableoid AS part FROM {} WHERE ({scope}\n)) x USING (tid, part)
                             WHERE m.rid = d.rid)",
                        self.target
                    ),
                    &[],
                )
                .context("the condition in --scope does not work")?;
        }
        let row = self.tx.query_one(
            "SELECT count(*) FILTER (WHERE NOT repeated), count(*) FILTER (WHERE repeated) FROM pg_temp.jumbo_d",
            &[],
        )?;
        self.report.missing = row.get::<_, i64>(0) as u64;
        self.report.duplicates_in_table = row.get::<_, i64>(1) as u64;
        Ok(())
    }

    /// Stops if a suspicious number of rows would be deleted, as when a file is cut short.
    fn check_deletions(&mut self) -> Result<()> {
        let delete = self.report.missing + self.report.duplicates_in_table;
        if !self.options.delete_missing || delete == 0 {
            return Ok(());
        }
        let total: i64 = match &self.options.scope {
            Some(scope) => {
                let sql = format!("SELECT count(*) FROM {} WHERE ({scope}\n)", self.target);
                self.tx.query_one(&sql, &[])?.get(0)
            }
            None => self.count("jumbo_t")? as i64,
        };
        let share = 100.0 * delete as f64 / total as f64;
        let limit = self.options.max_delete;
        if share > limit {
            let problem = format!(
                "{} of {} rows ({share:.1}%) are not in the file, which is more than the limit of {limit}%. \
                 If the file is complete, raise the limit with --max-delete",
                number(delete),
                number(total as u64)
            );
            if !self.dry_run {
                bail!("{problem}");
            }
            self.report.notes.push(format!("a real run would stop: {problem}"));
        }
        self.report.deleted = delete;
        Ok(())
    }

    /// Writes the difference to the table.
    fn write(&mut self) -> Result<()> {
        if self.table.is_none() {
            return self.create();
        }
        for (column, sql) in self.plan.columns.iter().zip(&self.sql) {
            if column.existing.is_none() {
                let sql =
                    format!("ALTER TABLE {} ADD COLUMN {} {}", self.target, quote(&column.name), sql.ty);
                self.tx.batch_execute(&sql)?;
            }
        }

        if self.report.deleted > 0 {
            let deleted = self.tx.execute(
                &format!(
                    "DELETE FROM {} t USING pg_temp.jumbo_d d JOIN pg_temp.jumbo_t m USING (rid)
                     WHERE t.ctid = m.tid AND t.tableoid = m.part",
                    self.target
                ),
                &[],
            )?;
            self.check_count("deleted", deleted, self.report.deleted);
        }

        let mut sets: Vec<String> = self
            .plan
            .columns
            .iter()
            .zip(&self.sql)
            .filter(|(c, _)| !c.key)
            .map(|(c, s)| format!("{} = {}", quote(&c.name), s.value))
            .collect();
        sets.extend(self.geometry_value().map(|(column, value)| format!("{column} = {value}")));
        if self.report.changed > 0 {
            let updated = self.tx.execute(
                &format!(
                    "UPDATE {} t SET {} FROM pg_temp.jumbo_p p
                     JOIN {} s ON s.{ROW} = p.staged
                     JOIN pg_temp.jumbo_t m ON m.rid = p.stored
                     WHERE t.ctid = m.tid AND t.tableoid = m.part",
                    self.target,
                    sets.join(", "),
                    self.stage
                ),
                &[],
            )?;
            self.check_count("updated", updated, self.report.changed);
        }

        if self.report.new > 0 {
            self.insert(&format!(
                "s.{ROW} IN (SELECT rid FROM pg_temp.jumbo_f)
                 AND NOT EXISTS (SELECT 1 FROM pg_temp.jumbo_p p WHERE p.staged = s.{ROW})"
            ))?;
        }
        if self.report.new + self.report.changed + self.report.deleted > self.report.unchanged / 10 {
            self.tx.batch_execute(&format!("ANALYZE {}", self.target))?;
        }
        self.advise();
        self.drop_stage()
    }

    /// Creates the table and fills it.
    fn create(&mut self) -> Result<()> {
        let names = self.plan.columns.iter().map(|c| c.name.clone()).collect();
        let id = crate::names::unique("gid", &names);
        let mut columns = format!("{} bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY", quote(&id));
        for (column, sql) in self.plan.columns.iter().zip(&self.sql) {
            columns += &format!(", {} {}", quote(&column.name), sql.ty);
        }
        if let Some(geometry) = &self.geometry {
            columns += &format!(", {} {}", quote(&geometry.target.column), geometry.ty());
        }
        self.tx.batch_execute(&format!("CREATE TABLE {} ({columns})", self.target))?;
        self.insert(&format!("NOT EXISTS (SELECT 1 FROM pg_temp.jumbo_x x WHERE x.rid = s.{ROW})"))?;

        // Building an index at the end is much faster than updating it for every row.
        if let Some(geometry) = &self.geometry {
            let column = quote(&geometry.target.column);
            self.tx.batch_execute(&format!("CREATE INDEX ON {} USING gist ({column})", self.target))?;
        }
        if !self.report.key.is_empty() {
            let key: Vec<String> = self.report.key.iter().map(|k| quote(k)).collect();
            self.tx.batch_execute(&format!("ALTER TABLE {} ADD UNIQUE ({})", self.target, key.join(", ")))?;
        }
        self.tx.batch_execute(&format!("ANALYZE {}", self.target))?;
        self.drop_stage()
    }

    fn geometry_value(&self) -> Option<(String, String)> {
        let geometry = self.geometry.as_ref()?;
        let staged = geometry.staged();
        let value = if geometry.target.geography { format!("({staged})::geography") } else { staged };
        Some((quote(&geometry.target.column), value))
    }

    /// Inserts the staged features that meet the condition.
    fn insert(&mut self, condition: &str) -> Result<()> {
        let mut columns: Vec<String> = self.plan.columns.iter().map(|c| quote(&c.name)).collect();
        let mut values: Vec<String> = self.sql.iter().map(|s| s.value.clone()).collect();
        if let Some((column, value)) = self.geometry_value() {
            columns.push(column);
            values.push(value);
        }
        // An identity column only takes values from outside if told to.
        let numbered = |c: &&plan::Column| c.existing.as_ref().is_some_and(|e| e.numbered);
        let always = self.plan.columns.iter().any(|c| c.existing.as_ref().is_some_and(|e| e.always_numbered));
        let overriding = if always { "OVERRIDING SYSTEM VALUE" } else { "" };
        let inserted = self.tx.execute(
            &format!(
                "INSERT INTO {} ({}) {overriding} SELECT {} FROM {} s WHERE {condition}",
                self.target,
                columns.join(", "),
                values.join(", "),
                self.stage
            ),
            &[],
        )?;
        self.check_count("inserted", inserted, self.report.new);

        // The next number that the database hands out must not be one that came from the file.
        let numbered: Vec<String> =
            self.plan.columns.iter().filter(numbered).map(|c| c.name.clone()).collect();
        for column in numbered {
            let row = self.tx.query_one("SELECT pg_get_serial_sequence($1, $2)", &[&self.target, &column])?;
            let Some(sequence) = row.get::<_, Option<String>>(0) else { continue };
            self.tx.batch_execute(&format!(
                "SELECT setval({}, greatest((SELECT max({}) FROM {}), (SELECT last_value FROM {sequence})))",
                literal(&sequence),
                quote(&column),
                self.target
            ))?;
        }
        Ok(())
    }

    /// Triggers and row security can make Postgres skip rows without an error.
    fn check_count(&mut self, done: &str, rows: u64, expected: u64) {
        if rows != expected {
            self.report.notes.push(format!(
                "only {} of {} rows were {done}. A trigger or a security policy of the table stopped the rest",
                number(rows),
                number(expected)
            ));
        }
    }

    fn drop_stage(&mut self) -> Result<()> {
        self.tx.batch_execute(&format!("DROP TABLE {}", self.stage))?;
        Ok(())
    }

    /// Points out missing indexes on a table that Jumbo did not create.
    fn advise(&mut self) {
        let Some(table) = &self.table else { return };
        if let Some(geometry) = &self.geometry
            && !geometry.target.indexed
        {
            self.report.notes.push(format!(
                "the table has no spatial index. Create one with: CREATE INDEX ON {} USING gist ({})",
                self.target,
                quote(&geometry.target.column)
            ));
        }
        let key = &self.report.key;
        let unique = table.unique.iter().any(|u| u.len() == key.len() && u.iter().all(|c| key.contains(c)));
        if !key.is_empty() && !unique && self.report.duplicates_in_table == 0 {
            let list: Vec<String> = key.iter().map(|k| quote(k)).collect();
            self.report.notes.push(format!(
                "to use this key without --key, make it unique: ALTER TABLE {} ADD UNIQUE ({})",
                self.target,
                list.join(", ")
            ));
        }
    }

    /// When features are matched by geometry, one that moves looks like a new one. If a column
    /// looks like an ID, say so.
    fn suggest_key(&mut self) -> Result<()> {
        let moved = self.report.new > 0 && self.report.missing > 0 && !self.options.delete_missing;
        if self.report.matched_by != MatchedBy::Geometry
            || self.options.match_geometry
            || self.report.features < 2
            || !(self.report.created || moved)
        {
            return Ok(());
        }
        let unstable = ["gid", "fid", "ogc_fid", "objectid"];
        let candidates: Vec<String> = self
            .plan
            .columns
            .iter()
            .filter(|c| c.existing.is_some() || self.report.created)
            .filter(|c| matches!(c.kind, Kind::Int4 | Kind::Int8 | Kind::Text | Kind::Uuid))
            .filter(|c| {
                let name = c.name.to_lowercase();
                name.ends_with("id") && !unstable.iter().any(|u| same(u, &name))
            })
            .map(|c| c.name.clone())
            .take(3)
            .collect();
        for name in candidates {
            let row = self.tx.query_one(
                &format!(
                    "SELECT count(c) = count(*) AND count(DISTINCT c) = count(*)
                     FROM (SELECT {} AS c FROM {} s
                           WHERE NOT EXISTS (SELECT 1 FROM pg_temp.jumbo_x x WHERE x.rid = s.{ROW})) s",
                    quote(&name),
                    self.stage
                ),
                &[],
            )?;
            if row.get::<_, bool>(0) {
                self.report.notes.push(format!(
                    "a feature that moves counts as a new one when matching by geometry. The column {name} is \
                     unique and could identify features instead: --key {name}"
                ));
                break;
            }
        }
        Ok(())
    }
}

/// Reads a layer in a thread of its own and sends its rows to the server.
fn copy_layer(request: &Request, writer: &mut postgres::CopyInWriter, progress: &Progress) -> Result<Tally> {
    std::thread::scope(|scope| {
        let (sender, receiver) = sync_channel::<Vec<u8>>(8);
        let reader = scope.spawn(move || reader::read(request, &sender, |n| progress.advance(n)));
        let mut sent = Ok(());
        for chunk in receiver {
            sent = writer.write_all(&chunk);
            if sent.is_err() {
                break;
            }
        }
        // If sending failed, the receiver is gone by now, and that makes the reader stop.
        let read = reader.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        sent.map_err(unwrap_io)?;
        read
    })
}

/// Gets the database error out of the I/O error that the COPY writer wraps it in.
fn unwrap_io(error: io::Error) -> anyhow::Error {
    if error.get_ref().is_some_and(|e| e.is::<postgres::Error>())
        && let Some(inner) = error.into_inner()
    {
        return match inner.downcast::<postgres::Error>() {
            Ok(error) => (*error).into(),
            Err(error) => anyhow!(error),
        };
    }
    anyhow!("the connection to the server was lost")
}

/// Picks the geometry column, and fills in its SRID from the data if the type does not state it.
fn choose_geometry(tx: &mut Transaction, table: &Table, options: &LoadOptions) -> Result<Geometry> {
    let names: Vec<&str> = table.geometries.iter().map(|g| g.column.as_str()).collect();
    let mut chosen = match (&options.geometry_column, table.geometries.as_slice()) {
        (_, []) => bail!("the table has no geometry column, but the file has geometries"),
        (Some(name), all) => all.iter().find(|g| same(&g.column, name)).with_context(|| {
            format!("the table has no geometry column \"{name}\". It has: {}", names.join(", "))
        })?,
        (None, [one]) => one,
        (None, _) => bail!(
            "the table has several geometry columns ({}). Choose one with --geometry-column",
            names.join(", ")
        ),
    }
    .clone();
    if chosen.srid == 0 {
        let column = quote(&chosen.column);
        let sql = format!("SELECT ST_SRID({column}) FROM {} WHERE {column} IS NOT NULL LIMIT 1", table.sql());
        if let Some(row) = tx.query_opt(&sql, &[])? {
            chosen.srid = row.get(0);
        }
    }
    Ok(chosen)
}

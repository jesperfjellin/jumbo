//! Runs the program against the server of `tests/run.sh`.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use gdal::Dataset;
use postgres::types::FromSqlOwned;
use postgres::{Client, NoTls};
use serde_json::{Value, json};

// Only linked, to get the GDAL that is built with the program.
extern crate gdal_src;

pub const SERVER: &str = "host=127.0.0.1 port=54329 user=jumbo password=jumbo dbname=jumbo";

/// A schema and a folder for one test.
pub struct Test {
    pub db: Client,
    pub schema: String,
    pub folder: PathBuf,
}

/// What the program printed.
pub struct Run {
    pub good: bool,
    pub out: String,
    pub err: String,
}

/// The counts of a report: new, changed, unchanged, missing.
pub fn counts(report: &Value) -> [u64; 4] {
    ["new", "changed", "unchanged", "missing"].map(|name| report[name].as_u64().unwrap())
}

/// The changed columns of a report, in alphabetical order.
pub fn changed(report: &Value) -> Vec<String> {
    let list = report["changed_columns"].as_array().unwrap();
    let mut names: Vec<String> = list.iter().map(|c| c["column"].as_str().unwrap().into()).collect();
    names.sort();
    names
}

pub fn notes(report: &Value) -> String {
    report["notes"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

pub fn point(x: f64, y: f64) -> Value {
    json!({ "type": "Point", "coordinates": [x, y] })
}

pub fn line(points: &[[f64; 2]]) -> Value {
    json!({ "type": "LineString", "coordinates": points })
}

/// GeoJSON with these geometries and properties.
pub fn features(list: &[(Value, Value)]) -> String {
    let list: Vec<Value> = list
        .iter()
        .map(|(geometry, properties)| json!({ "type": "Feature", "geometry": geometry, "properties": properties }))
        .collect();
    json!({ "type": "FeatureCollection", "features": list }).to_string()
}

impl Test {
    pub fn new(name: &str) -> Test {
        let mut db = Client::connect(SERVER, NoTls).expect("the server of tests/run.sh is not running");
        db.batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {name} CASCADE; CREATE SCHEMA {name}; SET search_path = {name}, public; SET timezone = 'UTC'"
        ))
        .unwrap();
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Test { db, schema: name.into(), folder }
    }

    /// Writes a GeoJSON file.
    pub fn write(&self, file: &str, list: &[(Value, Value)]) {
        std::fs::write(self.folder.join(file), features(list)).unwrap();
    }

    /// Converts a file to another format, with the arguments of ogr2ogr.
    pub fn convert(&self, source: &str, target: &str, arguments: &[&str]) {
        gdal::DriverManager::register_all();
        let source = Dataset::open(self.folder.join(source)).unwrap();
        let target = CString::new(self.folder.join(target).to_str().unwrap()).unwrap();
        // Without -unsetFid, an integer property `id` turns into the primary key of the file.
        let keep = arguments.contains(&"-preserve_fid");
        let more: &[&str] = if keep { &[] } else { &["-unsetFid"] };
        let arguments: Vec<CString> =
            arguments.iter().chain(more).map(|a| CString::new(*a).unwrap()).collect();
        let mut pointers: Vec<_> = arguments.iter().map(|a| a.as_ptr().cast_mut()).collect();
        pointers.push(std::ptr::null_mut());
        // SAFETY: the list of arguments ends with a null pointer, and everything that is passed
        // lives until the end of the block.
        unsafe {
            let options =
                gdal_sys::GDALVectorTranslateOptionsNew(pointers.as_mut_ptr(), std::ptr::null_mut());
            let mut handle = source.c_dataset();
            let result = gdal_sys::GDALVectorTranslate(
                target.as_ptr(),
                std::ptr::null_mut(),
                1,
                &mut handle,
                options,
                std::ptr::null_mut(),
            );
            gdal_sys::GDALVectorTranslateOptionsFree(options);
            assert!(!result.is_null(), "cannot convert to {target:?}");
            gdal_sys::GDALClose(result);
        }
    }

    fn command(&self, arguments: &str, more: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_jumbo"));
        command.current_dir(&self.folder).args(arguments.split_whitespace()).args(more);
        command.stdin(Stdio::null());
        for name in ["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE", "PGSSLMODE"] {
            command.env_remove(name);
        }
        command
    }

    pub fn run(&self, arguments: &str, more: &[&str]) -> Run {
        let output = self.command(arguments, more).output().unwrap();
        Run {
            good: output.status.success(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Starts a load into the schema of the test. `more` is for arguments with spaces.
    pub fn start(&self, arguments: &str, more: &[&str]) -> Child {
        let arguments = format!("load --json --schema {} {arguments}", self.schema);
        let mut command = self.command(&arguments, more);
        command.args(["--db", SERVER]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    /// Loads and returns all reports and failures.
    pub fn load_all(&self, arguments: &str, more: &[&str]) -> (Run, Value) {
        let output = self.start(arguments, more).wait_with_output().unwrap();
        let run = Run {
            good: output.status.success(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        };
        let value = serde_json::from_str(&run.out).unwrap_or(Value::Null);
        (run, value)
    }

    /// Loads into one table and returns the report.
    pub fn load_with(&self, arguments: &str, more: &[&str]) -> Value {
        let (run, value) = self.load_all(arguments, more);
        assert!(run.good, "{arguments}: {}", run.err);
        assert_eq!(value["loaded"].as_array().unwrap().len(), 1, "{arguments}: {value}");
        value["loaded"][0].clone()
    }

    pub fn load(&self, arguments: &str) -> Value {
        self.load_with(arguments, &[])
    }

    /// Runs a load that must fail, and returns the error.
    pub fn fails(&self, arguments: &str) -> String {
        let (run, _) = self.load_all(arguments, &[]);
        assert!(!run.good, "{arguments} should have failed: {}", run.out);
        run.err
    }

    pub fn sql(&mut self, sql: &str) {
        self.db.batch_execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    /// The first column of a query.
    pub fn all<T: FromSqlOwned>(&mut self, sql: &str) -> Vec<T> {
        let rows = self.db.query(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        rows.iter().map(|r| r.get(0)).collect()
    }

    pub fn one<T: FromSqlOwned>(&mut self, sql: &str) -> T {
        let mut all = self.all(sql);
        assert_eq!(all.len(), 1, "{sql}");
        all.remove(0)
    }

    pub fn count(&mut self, table: &str) -> i64 {
        self.one(&format!("SELECT count(*) FROM {table}"))
    }
}

//! Tests of the whole program with a real database. Run them with `tests/run.sh`.

mod support;

use serde_json::{Value, json};
use support::{SERVER, Test, changed, counts, line, notes, point};

/// Roads side by side, with an ID, a name and a number of lanes.
fn roads(ids: std::ops::Range<i32>) -> Vec<(Value, Value)> {
    ids.map(|i| {
        let x = 10.0 + f64::from(i) * 0.01;
        let properties = json!({ "id": i, "name": format!("Road {i}"), "lanes": 2 });
        (line(&[[x, 60.0], [x + 0.005, 60.1], [x, 60.2]]), properties)
    })
    .collect()
}

// Matching

#[test]
fn a_second_load_changes_nothing() {
    let mut t = Test::new("second_load");
    t.write("roads.geojson", &roads(0..50));
    let report = t.load("roads.geojson");
    assert_eq!(counts(&report), [50, 0, 0, 0]);
    assert_eq!(report["created"], true);
    let before: Vec<String> = t.all("SELECT xmin::text || ctid::text FROM roads ORDER BY gid");

    let report = t.load("roads.geojson");
    assert_eq!(counts(&report), [0, 0, 50, 0]);
    assert_eq!(report["created"], false);
    let after: Vec<String> = t.all("SELECT xmin::text || ctid::text FROM roads ORDER BY gid");
    assert_eq!(before, after, "no row was written again");
}

#[test]
fn only_the_difference_is_written() {
    let mut t = Test::new("difference");
    t.write("v1.geojson", &roads(0..50));
    let mut v2 = roads(5..60);
    v2[0].1["lanes"] = json!(4);
    v2[1].1["name"] = json!(null);
    t.write("v2.geojson", &v2);

    t.load("v1.geojson --table roads");
    let report = t.load("v2.geojson --table roads");
    assert_eq!(counts(&report), [10, 2, 43, 5]);
    assert_eq!(report["matched_by"], "geometry");
    assert_eq!(changed(&report), ["lanes", "name"]);
    assert_eq!(report["deleted"], 0);
    assert_eq!(t.count("roads"), 60);
    assert_eq!(t.all::<i32>("SELECT lanes FROM roads WHERE id = 5"), [4]);
    assert_eq!(t.all::<i32>("SELECT id FROM roads WHERE name IS NULL"), [6]);
    // Changed rows keep their own number, and new rows follow the order of the file.
    let numbers: Vec<i64> = t.all("SELECT gid - id FROM roads ORDER BY id");
    assert_eq!(numbers, [1; 60]);
}

#[test]
fn a_moved_feature_is_not_stacked_if_there_is_a_key() {
    let mut t = Test::new("moved");
    t.write("v1.geojson", &roads(0..10));
    let mut v2 = roads(0..10);
    v2[3].0 = line(&[[11.0, 60.0], [11.0, 60.5]]);
    t.write("v2.geojson", &v2);

    // The key is stored as a constraint, so that it has to be named only once.
    t.load("v1.geojson --table roads --key ID");
    let report = t.load("v2.geojson --table roads");
    assert_eq!(report["key"], json!(["id"]));
    assert_eq!(counts(&report), [0, 1, 9, 0]);
    assert_eq!(changed(&report), ["geometry"]);
    assert_eq!(t.count("roads"), 10);

    // Without a key it counts as new, and the user is told how to avoid that.
    t.load("v1.geojson --table plain");
    let report = t.load("v2.geojson --table plain");
    assert_eq!(counts(&report), [1, 0, 9, 1]);
    assert!(notes(&report).contains("--key id"), "{report}");
}

#[test]
fn features_that_share_a_geometry_are_kept_apart() {
    let mut t = Test::new("shared");
    let place = line(&[[10.0, 60.0], [10.1, 60.1]]);
    let road = |name: &str, speed: i32, lit: bool| {
        (place.clone(), json!({ "name": name, "speed": speed, "lit": lit }))
    };
    t.write("v1.geojson", &[road("E6", 80, true), road("E18", 70, true), road("Rv4", 60, false)]);
    t.write("v2.geojson", &[road("Rv4", 60, false), road("E18", 90, true), road("E6", 80, true)]);

    t.load("v1.geojson --table roads");
    let report = t.load("v2.geojson --table roads");
    assert_eq!(counts(&report), [0, 1, 2, 0]);
    let rows: Vec<String> = t.all("SELECT concat_ws(' ', gid, name, speed) FROM roads ORDER BY gid");
    assert_eq!(rows, ["1 E6 80", "2 E18 90", "3 Rv4 60"]);

    // Two change at once: each goes to the row that it has the most in common with.
    t.write("v3.geojson", &[road("E18", 50, true), road("E6", 50, true), road("Rv4", 60, false)]);
    let report = t.load("v3.geojson --table roads");
    assert_eq!(counts(&report), [0, 2, 1, 0]);
    let rows: Vec<String> = t.all("SELECT concat_ws(' ', gid, name, speed) FROM roads ORDER BY gid");
    assert_eq!(rows, ["1 E6 50", "2 E18 50", "3 Rv4 60"]);
}

#[test]
fn very_many_features_can_share_a_geometry() {
    let mut t = Test::new("crowded");
    let list = |value: i32| -> Vec<_> {
        (0..150).map(|i| (point(10.0, 60.0), json!({ "name": format!("n{i}"), "value": value }))).collect()
    };
    t.write("v1.geojson", &list(1));
    t.write("v2.geojson", &list(2));
    t.load("v1.geojson --table points");
    assert_eq!(counts(&t.load("v2.geojson --table points")), [0, 150, 0, 0]);
    assert_eq!(t.count("points"), 150);
    assert_eq!(t.one::<i64>("SELECT count(DISTINCT name) FROM points WHERE value = 2"), 150);
}

#[test]
fn the_same_shape_written_differently_is_the_same() {
    let mut t = Test::new("same_shape");
    let polygon = |ring: Value| json!({ "type": "Polygon", "coordinates": [ring] });
    let (a, b, c, d) = ([10, 60], [11, 60], [11, 61], [10, 61]);
    let name = json!({ "name": "x" });
    t.write("v1.geojson", &[(polygon(json!([a, b, c, d, a])), name.clone())]);
    let other = json!({ "type": "MultiPolygon", "coordinates": [[[c, b, a, d, c]]] });
    t.write("v2.geojson", &[(other, name.clone())]);
    t.load("v1.geojson --table areas");
    assert_eq!(counts(&t.load("v2.geojson --table areas")), [0, 0, 1, 0]);

    // The direction of a line can matter, as for a river. It is updated, not added.
    t.write("down.geojson", &[(line(&[[10.0, 60.0], [10.0, 61.0]]), name.clone())]);
    t.write("up.geojson", &[(line(&[[10.0, 61.0], [10.0, 60.0]]), name)]);
    t.load("down.geojson --table rivers");
    let report = t.load("up.geojson --table rivers");
    assert_eq!(counts(&report), [0, 1, 0, 0]);
    assert_eq!(changed(&report), ["geometry"]);
    assert_eq!(t.one::<f64>("SELECT ST_Y(ST_StartPoint(ST_GeometryN(geom, 1))) FROM rivers"), 61.0);
}

#[test]
fn repeated_features_are_loaded_once() {
    let mut t = Test::new("repeated");
    let mut list = roads(0..5);
    list.push(list[2].clone());
    list.push(list[2].clone());
    t.write("roads.geojson", &list);
    let report = t.load("roads.geojson");
    assert_eq!(counts(&report), [5, 0, 0, 0]);
    assert_eq!(report["duplicates_in_files"], 2);
    assert_eq!(t.count("roads"), 5);
    // Later loads count the repeats in the same way, also when they changed.
    let report = t.load("roads.geojson");
    assert_eq!((counts(&report), &report["duplicates_in_files"]), ([0, 0, 5, 0], &json!(2)));
    for road in list.iter_mut().filter(|r| r.1["id"] == 2) {
        road.1["lanes"] = json!(9);
    }
    t.write("roads.geojson", &list);
    let report = t.load("roads.geojson");
    assert_eq!((counts(&report), &report["duplicates_in_files"]), ([0, 1, 4, 0], &json!(2)));
    assert_eq!(t.one::<i64>("SELECT count(*) FROM roads WHERE lanes = 9"), 1);

    // Rows that an earlier tool stacked are reported, and removed only on request.
    t.sql("INSERT INTO roads (id, name, lanes, geom) SELECT id, name, lanes, geom FROM roads WHERE id = 1");
    let report = t.load("roads.geojson");
    assert_eq!((&report["duplicates_in_table"], &report["deleted"]), (&json!(1), &json!(0)));
    let report = t.load("roads.geojson --delete-missing");
    assert_eq!(report["deleted"], 1);
    assert_eq!(t.count("roads"), 5);
    assert_eq!(t.one::<i64>("SELECT min(gid) FROM roads WHERE id = 1"), 2);
}

#[test]
fn features_without_a_geometry_are_matched_by_content() {
    let t = Test::new("no_shape");
    let empty = json!({ "type": "GeometryCollection", "geometries": [] });
    let list = vec![
        (Value::Null, json!({ "name": "a" })),
        (Value::Null, json!({ "name": "b" })),
        (empty, json!({ "name": "c" })),
        (point(10.0, 60.0), json!({ "name": "d" })),
    ];
    t.write("v1.geojson", &list);
    assert_eq!(counts(&t.load("v1.geojson --table things")), [4, 0, 0, 0]);
    assert_eq!(counts(&t.load("v1.geojson --table things")), [0, 0, 4, 0]);
    t.write("v2.geojson", &[(Value::Null, json!({ "name": "e" }))]);
    assert_eq!(counts(&t.load("v2.geojson --table things")), [1, 0, 0, 4]);
}

#[test]
fn precision_absorbs_rounding() {
    let t = Test::new("precision");
    t.write("v1.geojson", &[(point(10.123456789, 60.987654321), json!({ "name": "a" }))]);
    t.write("v2.geojson", &[(point(10.1234568, 60.9876543), json!({ "name": "b" }))]);
    t.load("v1.geojson --table points");
    assert_eq!(counts(&t.load("v2.geojson --table points --dry-run")), [1, 0, 0, 1]);
    let report = t.load("v2.geojson --table points --precision 0.00001");
    assert_eq!(counts(&report), [0, 1, 0, 0]);
    assert_eq!(changed(&report), ["name"]);

    // Shapes that are smaller than the grid must not all become the same.
    let tiny = |x: f64| line(&[[x, 60.0], [x + 1e-9, 60.0]]);
    let list = [(tiny(10.0), json!({ "n": 1 })), (tiny(10.0 + 1e-8), json!({ "n": 2 }))];
    t.write("tiny.geojson", &list);
    assert_eq!(counts(&t.load("tiny.geojson --precision 1")), [2, 0, 0, 0]);
    assert_eq!(counts(&t.load("tiny.geojson --precision 1")), [0, 0, 2, 0]);
}

#[test]
fn keys_must_identify_features() {
    let mut t = Test::new("bad_keys");
    let mut list = roads(0..4);
    list[1].1["id"] = json!(0);
    t.write("double.geojson", &list);
    let error = t.fails("double.geojson --key id");
    assert!(error.contains("does not identify one feature") && error.contains("such as 0"), "{error}");
    list[1].1["id"] = json!(null);
    t.write("empty.geojson", &list);
    let error = t.fails("empty.geojson --key id");
    assert!(error.contains("the key column id is empty (in 1 features)"), "{error}");
    let error = t.fails("empty.geojson --key nope");
    assert!(error.contains("not in the file. Its columns are: id, lanes, name"), "{error}");
    assert_eq!(t.one::<i64>("SELECT count(*) FROM pg_tables WHERE schemaname = 'bad_keys'"), 0);
}

#[test]
fn keys_can_have_several_columns() {
    let t = Test::new("two_columns");
    let item = |a: i32, b: &str, v: i32| {
        (point(f64::from(v), 60.0), json!({ "municipality": a, "code": b, "v": v }))
    };
    t.write("v1.geojson", &[item(1, "a", 1), item(1, "b", 2), item(2, "a", 3)]);
    t.write("v2.geojson", &[item(1, "a", 1), item(1, "b", 9), item(2, "b", 4)]);
    t.load("v1.geojson --table places --key municipality,code");
    let report = t.load("v2.geojson --table places");
    assert_eq!(counts(&report), [1, 1, 1, 1]);
    assert_eq!(report["key"], json!(["municipality", "code"]));
}

#[test]
fn ignored_columns_do_not_count_as_changes() {
    let mut t = Test::new("ignored");
    let item = |name: &str, stamp: i32| (point(10.0, 60.0), json!({ "name": name, "exported": stamp }));
    t.write("v1.geojson", &[item("a", 1)]);
    t.write("v2.geojson", &[item("a", 2)]);
    t.write("v3.geojson", &[item("b", 3)]);
    t.load("v1.geojson --table places");
    let options = "--table places --ignore-changes exported";
    assert_eq!(counts(&t.load(&format!("v2.geojson {options}"))), [0, 0, 1, 0]);
    assert_eq!(t.one::<i32>("SELECT exported FROM places"), 1);
    // A real change brings the ignored column along.
    assert_eq!(changed(&t.load(&format!("v3.geojson {options}"))), ["name"]);
    assert_eq!(t.one::<i32>("SELECT exported FROM places"), 3);
}

// Deleting and safety

#[test]
fn deleting_is_limited() {
    let mut t = Test::new("deleting");
    t.write("v1.geojson", &roads(0..20));
    t.write("some.geojson", &roads(0..18));
    t.write("few.geojson", &roads(0..5));
    t.write("none.geojson", &[]);
    t.load("v1.geojson --table roads");
    assert_eq!(t.load("some.geojson --table roads")["missing"], 2);
    assert_eq!(t.count("roads"), 20);
    for file in ["few", "none"] {
        let error = t.fails(&format!("{file}.geojson --table roads --delete-missing"));
        assert!(error.contains("more than the limit of 20%"), "{error}");
        let report = t.load(&format!("{file}.geojson --table roads --delete-missing --dry-run"));
        assert!(notes(&report).contains("a real run would stop"), "{report}");
    }
    assert_eq!(t.count("roads"), 20);
    assert_eq!(t.load("some.geojson --table roads --delete-missing")["deleted"], 2);
    assert_eq!(t.load("few.geojson --table roads --delete-missing --max-delete 80%")["deleted"], 13);
    assert_eq!(t.all::<i32>("SELECT id FROM roads ORDER BY id"), [0, 1, 2, 3, 4]);
}

#[test]
fn scope_protects_the_rest_of_the_table() {
    let mut t = Test::new("scope");
    let item = |i: i32, region: &str| (point(f64::from(i), 60.0), json!({ "id": i, "region": region }));
    t.write("all.geojson", &[item(1, "north"), item(2, "north"), item(3, "south"), item(4, "south")]);
    t.write("north.geojson", &[item(1, "north")]);
    t.load("all.geojson --table places");
    let scope = ["--scope", "region = 'north' -- comment"];
    let report = t.load_with("north.geojson --table places --delete-missing --max-delete 50", &scope);
    assert_eq!((&report["missing"], &report["deleted"]), (&json!(1), &json!(1)));
    assert_eq!(t.all::<i32>("SELECT id FROM places ORDER BY id"), [1, 3, 4]);
    let (run, _) = t.load_all("north.geojson --table places", &["--scope", "nope = 1"]);
    assert!(run.err.contains("--scope does not work"), "{}", run.err);
}

#[test]
fn a_dry_run_tells_the_truth_and_writes_nothing() {
    let mut t = Test::new("dry");
    t.write("v1.geojson", &roads(0..20));
    let mut v2 = roads(2..25);
    v2[0].1["lanes"] = json!(9);
    v2[1].1["extra"] = json!("new column");
    t.write("v2.geojson", &v2);
    assert_eq!(counts(&t.load("v1.geojson --table roads --dry-run")), [20, 0, 0, 0]);
    assert_eq!(t.one::<i64>("SELECT count(*) FROM pg_tables WHERE schemaname = 'dry'"), 0);
    t.load("v1.geojson --table roads");
    let mut dry = t.load("v2.geojson --table roads --delete-missing --dry-run");
    assert_eq!(t.count("roads"), 20);
    assert_eq!(t.one::<i64>("SELECT count(*) FROM pg_tables WHERE schemaname = 'dry'"), 1);
    let mut real = t.load("v2.geojson --table roads --delete-missing");
    assert_eq!(counts(&real), [5, 2, 16, 2]);
    for report in [&mut dry, &mut real] {
        for name in ["dry_run", "seconds"] {
            report.as_object_mut().unwrap().remove(name);
        }
    }
    assert_eq!(dry, real);
}

#[test]
fn damaged_files_change_nothing() {
    let mut t = Test::new("damaged");
    let list = roads(0..3000);
    t.write("roads.geojson", &list);
    t.load("roads.geojson");
    t.convert("roads.geojson", "a.gpkg", &["-f", "GPKG"]);
    t.convert("roads.geojson", "b.fgb", &["-f", "FlatGeobuf"]);
    t.convert("roads.geojson", "c.shp", &["-f", "ESRI Shapefile"]);
    t.convert("roads.geojson", "d.shp", &["-f", "ESRI Shapefile"]);
    t.convert("roads.geojson", "e.geojsonl", &["-f", "GeoJSONSeq"]);
    std::fs::copy(t.folder.join("roads.geojson"), t.folder.join("f.geojson")).unwrap();
    for file in ["a.gpkg", "b.fgb", "c.shp", "d.dbf", "e.geojsonl", "f.geojson"] {
        let path = t.folder.join(file);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() * 6 / 10]).unwrap();
        let file = file.replace(".dbf", ".shp");
        let error = t.fails(&format!("{file} --table roads --delete-missing --max-delete 100"));
        println!("{file}: {error}");
        assert_eq!(t.count("roads"), 3000, "{file}");
    }
}

#[test]
fn one_bad_file_does_not_stop_the_others() {
    let mut t = Test::new("partial");
    t.write("a.geojson", &roads(0..3));
    t.write("b.geojson", &roads(0..3));
    t.write("c.geojson", &roads(0..3));
    t.sql("CREATE VIEW b AS SELECT 1 AS x");
    let (run, result) = t.load_all(".", &[]);
    assert!(!run.good);
    assert_eq!(result["loaded"].as_array().unwrap().len(), 2);
    assert_eq!(result["failed"][0]["table"], "partial.b");
    assert!(run.err.contains("is a view"), "{}", run.err);
    assert_eq!(t.count("a") + t.count("c"), 6);
}

#[test]
fn loads_at_the_same_time_do_not_stack() {
    let mut t = Test::new("parallel");
    t.write("roads.geojson", &roads(0..2000));
    t.write("one.geojson", &roads(0..1));
    t.load("one.geojson --table roads");
    let children: Vec<_> = (0..4).map(|_| t.start("roads.geojson", &[])).collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    assert_eq!(t.count("roads"), 2000);

    // If the table does not exist yet, one creates it and the others fail cleanly.
    let children: Vec<_> = (0..4).map(|_| t.start("roads.geojson --table fresh", &[])).collect();
    let good = children.into_iter().map(|c| c.wait_with_output().unwrap());
    assert!(good.filter(|o| o.status.success()).count() >= 1);
    assert_eq!(t.count("fresh"), 2000);
}

// Formats

#[test]
fn all_formats_give_the_same_features() {
    let mut t = Test::new("formats");
    let area = |x: f64| {
        let hole = [[x + 0.2, 60.2], [x + 0.4, 60.2], [x + 0.4, 60.4], [x + 0.2, 60.2]];
        json!({ "type": "Polygon", "coordinates": [[[x, 60.0], [x + 0.7, 60.0], [x + 0.7, 60.9], [x, 60.0]], hole] })
    };
    let list: Vec<_> = (0..40)
        .map(|i| {
            let name = if i % 7 == 0 { Value::Null } else { json!(format!("Ærfugløya №{i}")) };
            let day = format!("2024-05-{:02}", i % 28 + 1);
            (
                area(f64::from(i) * 0.37),
                json!({ "id": i, "name": name, "size": f64::from(i) / 3.0, "day": day }),
            )
        })
        .collect();
    t.write("areas.geojson", &list);
    t.convert("areas.geojson", "a.gpkg", &["-f", "GPKG"]);
    t.convert("areas.geojson", "b.shp", &["-f", "ESRI Shapefile", "-lco", "ENCODING=UTF-8"]);
    t.convert("areas.geojson", "c.shp.zip", &["-f", "ESRI Shapefile", "-lco", "ENCODING=UTF-8"]);
    t.convert("areas.geojson", "d.fgb", &["-f", "FlatGeobuf"]);
    t.convert("areas.geojson", "e.geojsonl", &["-f", "GeoJSONSeq", "-lco", "COORDINATE_PRECISION=15"]);
    t.convert("areas.geojson", "f.gdb", &["-f", "OpenFileGDB"]);

    t.load("areas.geojson --key id");
    for file in ["a.gpkg", "b.shp", "c.shp.zip", "d.fgb", "e.geojsonl", "f.gdb"] {
        // A geodatabase stores coordinates on a fine grid of its own. Shapefiles store decimals
        // as text, with 15 digits.
        let report = t.load(&format!("{file} --table areas --precision 0.0000001 --ignore-changes size"));
        assert_eq!(counts(&report), [0, 0, 40, 0], "{file}: {report}");
        // And each can be the first.
        let table = &file[..1];
        assert_eq!(counts(&t.load(&format!("{file} --table {table}"))), [40, 0, 0, 0], "{file}");
        let sql = format!(
            "SELECT count(*) FROM {table} JOIN areas USING (id)
             WHERE {table}.name IS NOT DISTINCT FROM areas.name AND {table}.day = areas.day
               AND abs({table}.size - areas.size) < 1e-9 AND ST_Equals(
                   ST_SnapToGrid({table}.geom, 1e-7), ST_SnapToGrid(areas.geom, 1e-7))"
        );
        assert_eq!(t.one::<i64>(&sql), 40, "{file}");
    }
    let ty = "SELECT DISTINCT type || srid FROM geometry_columns WHERE f_table_schema = 'formats'";
    assert_eq!(t.all::<String>(ty), ["MULTIPOLYGON4326"]);
}

#[test]
fn shapefiles_come_in_many_encodings() {
    let mut t = Test::new("encodings");
    // GDAL writes the bytes of UTF-8. They are replaced in the file by those of other encodings.
    let cases: [(&str, &[u8], &str); 5] = [
        ("CP1252", b"Bod\xf8 \x96 \xc5lesund", "Bodø – Ålesund"),
        ("ISO-8859-1", b"Bod\xf8 - \xc5lesund", "Bodø - Ålesund"),
        ("ANSI 1251", b"\xcc\xee\xf1\xea\xe2\xe0", "Москва"),
        ("932", b"\x93\x8c\x8b\x9e", "東京"),
        ("OEM 850", b"Bod\x9b", "Bodø"),
    ];
    t.write("places.geojson", &[(point(10.0, 60.0), json!({ "name": "x".repeat(40) }))]);
    t.convert("places.geojson", "places.shp", &["-f", "ESRI Shapefile", "-lco", "ENCODING=UTF-8"]);
    let dbf = std::fs::read(t.folder.join("places.dbf")).unwrap();
    let start = dbf.windows(40).position(|w| w == [b'x'; 40]).unwrap();
    for (encoding, bytes, expected) in cases {
        let mut dbf = dbf.clone();
        dbf[start..start + 40].fill(b' ');
        dbf[start..start + bytes.len()].copy_from_slice(bytes);
        std::fs::write(t.folder.join("places.dbf"), dbf).unwrap();

        std::fs::write(t.folder.join("places.cpg"), encoding).unwrap();
        t.sql("DROP TABLE IF EXISTS places");
        t.load("places.shp");
        assert_eq!(t.one::<String>("SELECT name FROM places"), expected, "{encoding}");

        // The file does not say which encoding it uses, or is wrong about it.
        std::fs::remove_file(t.folder.join("places.cpg")).unwrap();
        assert!(t.fails("places.shp").contains("--encoding"));
        std::fs::write(t.folder.join("places.cpg"), "UTF-8").unwrap();
        assert!(t.fails("places.shp").contains("not in UTF-8, which the file says it uses"));
        let (run, report) = t.load_all("places.shp --encoding", &[encoding]);
        assert!(run.good, "{}", run.err);
        assert_eq!(counts(&report["loaded"][0]), [0, 0, 1, 0]);
    }
    assert!(t.fails("places.shp --encoding nonsense").contains("unknown encoding"));
}

#[test]
fn layers_become_tables() {
    let t = Test::new("layers");
    t.write("roads.geojson", &roads(0..3));
    t.write("codes.geojson", &[(Value::Null, json!({ "code": "a", "text": "first" }))]);
    t.convert("roads.geojson", "all.gpkg", &["-f", "GPKG", "-nln", "Main Roads"]);
    t.convert("roads.geojson", "all.gpkg", &["-update", "-nln", "paths"]);
    t.convert("codes.geojson", "all.gpkg", &["-update", "-nln", "codes", "-nlt", "NONE"]);

    let (run, result) = t.load_all("all.gpkg", &[]);
    assert!(run.good && run.err.contains("skipped layers without geometry: all.gpkg / codes"), "{}", run.err);
    let tables: Vec<&str> =
        result["loaded"].as_array().unwrap().iter().map(|r| r["table"].as_str().unwrap()).collect();
    assert_eq!(tables, ["main_roads", "paths"]);

    assert_eq!(counts(&t.load("all.gpkg --layer codes")), [1, 0, 0, 0]);
    assert_eq!(counts(&t.load("all.gpkg --layer codes")), [0, 0, 1, 0]);
    assert!(t.fails("all.gpkg --table x").contains("more than one layer"));
    assert!(t.fails("all.gpkg --layer nope").contains("The layers are: Main Roads, paths, codes"));
    assert_eq!(counts(&t.load("all.gpkg --layer paths --table main_roads")), [0, 0, 3, 0]);
}

#[test]
fn tables_without_geometry_can_have_a_key() {
    let mut t = Test::new("codes");
    let code = |code: &str, text: &str| (Value::Null, json!({ "code": code, "text": text }));
    t.write("v1.geojson", &[code("a", "first"), code("b", "second")]);
    t.write("v2.geojson", &[code("a", "FIRST"), code("b", "second"), code("c", "third")]);
    for version in ["v1", "v2"] {
        t.convert(
            &format!("{version}.geojson"),
            &format!("{version}.gpkg"),
            &["-f", "GPKG", "-nln", "codes", "-nlt", "NONE"],
        );
    }
    let report = t.load("v1.gpkg --key code");
    assert_eq!((counts(&report), &report["srid"]), ([2, 0, 0, 0], &Value::Null));
    assert_eq!(counts(&t.load("v2.gpkg")), [1, 1, 1, 0]);
    assert_eq!(t.one::<i64>("SELECT count(*) FROM geometry_columns WHERE f_table_schema = 'codes'"), 0);
}

#[test]
fn several_files_can_go_into_one_table() {
    let mut t = Test::new("merged");
    std::fs::create_dir(t.folder.join("in")).unwrap();
    t.write("in/north.geojson", &[(point(10.0, 60.0), json!({ "name": "n", "height": 5 }))]);
    t.write("in/south.geojson", &[(point(10.0, 50.0), json!({ "NAME": "s", "height": 5.5, "wet": true }))]);
    let report = t.load("in --table places");
    assert_eq!(counts(&report), [2, 0, 0, 0]);
    let rows: Vec<String> = t.all("SELECT concat_ws(' ', name, height, wet) FROM places ORDER BY gid");
    assert_eq!(rows, ["n 5", "s 5.5 t"]);
    assert_eq!(counts(&t.load("in --table places")), [0, 0, 2, 0]);
    // One of them alone: the rows of the other are missing, and the missing column is left alone.
    assert_eq!(counts(&t.load("in/north.geojson --table places")), [0, 0, 1, 1]);
}

// Coordinate systems and geometries

#[test]
fn features_are_reprojected_to_the_table() {
    let mut t = Test::new("reproject");
    t.write("roads.geojson", &roads(0..30));
    t.convert("roads.geojson", "utm.gpkg", &["-f", "GPKG", "-nln", "roads", "-t_srs", "EPSG:25833"]);
    t.convert("roads.geojson", "utm.shp", &["-f", "ESRI Shapefile", "-t_srs", "EPSG:25833"]);
    let report = t.load("utm.gpkg");
    assert_eq!(report["srid"], 25833);
    assert_eq!(counts(&t.load("utm.shp --table roads")), [0, 0, 30, 0]);

    let report = t.load("roads.geojson --precision 0.001");
    assert_eq!(counts(&report), [0, 0, 30, 0]);
    assert_eq!(report["reprojected_from"], json!(["EPSG:4326"]));
    assert!(t.fails("roads.geojson --srid 3857").contains("the table uses EPSG:25833"));
    assert_eq!(t.load("roads.geojson --table web --srid 3857")["srid"], 3857);
    let far =
        "SELECT max(ST_Distance(ST_Transform(w.geom, 25833), r.geom)) FROM web w JOIN roads r USING (id)";
    assert!(t.one::<f64>(far) < 0.001);
}

#[test]
fn unusual_coordinate_systems() {
    let mut t = Test::new("unusual_crs");
    t.write("roads.geojson", &roads(0..3));
    let custom = "+proj=tmerc +lat_0=58 +lon_0=11.5 +k=1 +x_0=1000 +y_0=2000 +ellps=GRS80 +units=m";
    t.convert("roads.geojson", "custom.gpkg", &["-f", "GPKG", "-nln", "roads", "-t_srs", custom]);
    assert!(t.fails("custom.gpkg").contains("--srid"));
    t.load("custom.gpkg --srid 4326");
    let x: f64 = t.one("SELECT ST_XMin(geom)::float8 FROM roads WHERE id = 0");
    assert!((x - 10.0).abs() < 1e-5, "{x}");
    assert_eq!(counts(&t.load("custom.gpkg")), [0, 0, 3, 0]);

    t.convert("roads.geojson", "bare.shp", &["-f", "ESRI Shapefile"]);
    std::fs::remove_file(t.folder.join("bare.prj")).unwrap();
    assert!(t.fails("bare.shp").contains("--source-srid"));
    assert_eq!(t.load("bare.shp --source-srid 4326")["srid"], 4326);
    assert!(t.fails("bare.shp --source-srid 1").contains("does not know the coordinate system 1"));
}

#[test]
fn heights_are_part_of_a_geometry() {
    let mut t = Test::new("heights");
    let peak = |z: f64| (json!({ "type": "Point", "coordinates": [10.0, 60.0, z] }), json!({ "name": "a" }));
    t.write("v1.geojson", &[peak(1.0)]);
    t.write("v2.geojson", &[peak(2.0)]);
    t.write("flat.geojson", &[(point(10.0, 60.0), json!({ "name": "a" }))]);
    assert_eq!(t.load("v1.geojson --table peaks")["srid"], 4326);
    assert_eq!(changed(&t.load("v2.geojson --table peaks")), ["geometry"]);
    assert_eq!(t.one::<f64>("SELECT ST_Z(geom) FROM peaks"), 2.0);

    t.load("flat.geojson");
    let report = t.load("v1.geojson --table flat");
    assert_eq!(counts(&report), [0, 0, 1, 0]);
    assert!(notes(&report).contains("1 geometries lost their Z or M values"), "{report}");
}

#[test]
fn geometry_types_must_fit() {
    let mut t = Test::new("types");
    t.sql(
        "CREATE TABLE single (id int PRIMARY KEY, geom geometry(LineString, 4326));
           CREATE TABLE anything (id int PRIMARY KEY, geom geometry)",
    );
    let multi = |lines: Value| json!({ "type": "MultiLineString", "coordinates": lines });
    let one = multi(json!([[[10, 60], [11, 60]]]));
    t.write("one.geojson", &[(one, json!({ "id": 1 }))]);
    assert_eq!(counts(&t.load("one.geojson --table single")), [1, 0, 0, 0]);
    assert_eq!(counts(&t.load("one.geojson --table single")), [0, 0, 1, 0]);
    t.write("point.geojson", &[(point(10.0, 60.0), json!({ "id": 2 }))]);
    for mode in ["", "--dry-run"] {
        let error = t.fails(&format!("point.geojson --table single {mode}"));
        assert!(error.contains("holds LINESTRING geometries, but the file has 1 of type POINT"), "{error}");
    }
    // A column without a type or a coordinate system takes what comes.
    let report = t.load("one.geojson point.geojson --table anything");
    assert_eq!(counts(&report), [2, 0, 0, 0]);
    assert!(notes(&report).contains("no coordinate system"), "{report}");
    assert_eq!(counts(&t.load("one.geojson point.geojson --table anything")), [0, 0, 2, 0]);
}

#[test]
fn invalid_polygons_can_be_repaired() {
    let mut t = Test::new("repair");
    let bow_tie = json!({ "type": "Polygon", "coordinates": [[[0, 0], [2, 2], [2, 0], [0, 2], [0, 0]]] });
    t.write("areas.geojson", &[(bow_tie, json!({ "id": 1 }))]);
    t.load("areas.geojson --table raw");
    assert!(!t.one::<bool>("SELECT ST_IsValid(geom) FROM raw"));
    t.load("areas.geojson --make-valid");
    assert!(t.one::<bool>("SELECT ST_IsValid(geom) AND ST_Area(geom) = 2 FROM areas"));
    assert_eq!(counts(&t.load("areas.geojson --make-valid")), [0, 0, 1, 0]);
}

// Existing tables

#[test]
fn existing_types_are_respected() {
    let mut t = Test::new("existing");
    t.sql(
        "CREATE TYPE surface AS ENUM ('gravel', 'asphalt');
         CREATE DOMAIN short AS varchar(6) CHECK (value <> 'no');
         CREATE TABLE things (
             id int PRIMARY KEY, code varchar(6), fixed char(8), dom short, kind surface, amount numeric(10,3),
             free numeric, big bigint, small smallint, f4 real, flag boolean, day date, at timestamptz,
             local timestamp, clock time, tags text[], info jsonb, raw json, uid uuid, num_text text,
             from_text int, created timestamptz DEFAULT now(), geom geometry(Polygon, 4326))",
    );
    let area = json!({ "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1], [0, 0]]] });
    let one = json!({
        "id": 1, "code": "abc", "fixed": "abc", "dom": "yes", "kind": "gravel", "amount": 1.5, "free": 2.50,
        "big": 5_000_000_000_i64, "small": 7, "f4": 0.1, "flag": true, "day": "2024-02-29",
        "at": "2024-02-29T12:00:00+02:00", "local": "2024-02-29T12:00:00", "clock": "12:30:15", "tags": ["a", "b c"],
        "info": { "b": 1, "a": [1, 2] }, "raw": { "b": 1 }, "uid": "6f1d5c8e-0a51-4c3c-9d3e-2f6a1b7c8d9e",
        "num_text": 17, "from_text": "12"
    });
    let two = json!({
        "id": 1, "code": "abd", "fixed": "abd", "dom": "maybe", "kind": "asphalt", "amount": 1.25, "free": 2.75,
        "big": 5_000_000_001_i64, "small": 8, "f4": 0.2, "flag": false, "day": "2024-03-01",
        "at": "2024-02-29T13:00:00+02:00", "local": "2024-02-29T13:00:00", "clock": "12:30:16", "tags": ["a"],
        "info": { "b": 2 }, "raw": { "b": 2 }, "uid": "7f1d5c8e-0a51-4c3c-9d3e-2f6a1b7c8d9e",
        "num_text": 18, "from_text": "13"
    });
    let nothing: serde_json::Map<String, Value> = one
        .as_object()
        .unwrap()
        .keys()
        .map(|k| (k.clone(), if k == "id" { json!(2) } else { Value::Null }))
        .collect();
    t.write("v1.geojson", &[(area.clone(), one), (Value::Null, nothing.into())]);
    t.write("v2.geojson", &[(area, two.clone())]);

    let report = t.load("v1.geojson --table things");
    assert_eq!((counts(&report), &report["key"]), ([2, 0, 0, 0], &json!(["id"])));
    assert_eq!(counts(&t.load("v1.geojson --table things")), [0, 0, 2, 0]);
    assert_eq!(t.one::<i64>("SELECT count(*) FROM things WHERE created IS NULL"), 0, "defaults apply");
    assert_eq!(
        t.one::<String>("SELECT at::timestamptz AT TIME ZONE 'UTC' || '' FROM things WHERE id = 1"),
        "2024-02-29 10:00:00"
    );

    let report = t.load("v2.geojson --table things");
    assert_eq!(counts(&report), [0, 1, 0, 1]);
    let mut expected: Vec<String> = two.as_object().unwrap().keys().filter(|k| *k != "id").cloned().collect();
    expected.sort();
    assert_eq!(changed(&report), expected);
    assert_eq!(counts(&t.load("v2.geojson --table things")), [0, 0, 1, 1]);
}

#[test]
fn values_that_do_not_fit_are_refused() {
    let mut t = Test::new("misfits");
    t.sql("CREATE TABLE things (id int PRIMARY KEY, code varchar(3), n int, day date, num numeric(4,1), geom geometry)");
    let cases = [
        (json!({ "id": 1, "code": "abcd" }), "column code holds at most 3 characters"),
        (json!({ "id": 1, "n": 1.5 }), "column n is integer in the table, but the file has decimals"),
        (json!({ "id": 1, "n": "x1" }), "column n (integer): invalid input syntax for type integer: \"x1\""),
        (json!({ "id": 1, "n": 5_000_000_000_i64 }), "column n (integer): integer out of range"),
        (json!({ "id": 1, "day": "2024-02-29T12:00:00" }), "the file has times of day"),
        (json!({ "id": 1, "num": 12345.6 }), "column num (numeric(4,1)): numeric field overflow"),
    ];
    for (properties, message) in cases {
        t.write("things.geojson", &[(point(1.0, 1.0), properties)]);
        for mode in ["", "--dry-run"] {
            let error = t.fails(&format!("things.geojson {mode}"));
            assert!(error.contains(message), "{error}");
        }
    }
    assert_eq!(t.count("things"), 0);
}

#[test]
fn geography_columns_work() {
    let mut t = Test::new("geography_column");
    t.sql("CREATE TABLE roads (id int, name text, lanes int, shape geography(MultiLineString, 4326))");
    t.write("roads.geojson", &roads(0..10));
    let report = t.load("roads.geojson --key id");
    assert_eq!(counts(&report), [10, 0, 0, 0]);
    assert!(notes(&report).contains("no spatial index"), "{report}");
    assert!(notes(&report).contains("ADD UNIQUE"), "{report}");
    assert_eq!(counts(&t.load("roads.geojson")), [0, 0, 10, 0]);
    t.convert("roads.geojson", "utm.gpkg", &["-f", "GPKG", "-t_srs", "EPSG:25833"]);
    assert_eq!(counts(&t.load("utm.gpkg --table roads --precision 0.000001")), [0, 0, 10, 0]);
}

#[test]
fn partitioned_tables_work() {
    let mut t = Test::new("partitions");
    t.sql(
        "CREATE TABLE places (id int, region text, name text, geom geometry(Point, 4326), PRIMARY KEY (region, id))
             PARTITION BY LIST (region);
         CREATE TABLE places_n PARTITION OF places FOR VALUES IN ('north');
         CREATE TABLE places_s PARTITION OF places FOR VALUES IN ('south')",
    );
    let item = |i: i32, region: &str, name: &str| {
        (point(f64::from(i), 60.0), json!({ "id": i, "region": region, "name": name }))
    };
    t.write(
        "v1.geojson",
        &[item(1, "north", "a"), item(2, "north", "b"), item(1, "south", "c"), item(2, "south", "d")],
    );
    t.write(
        "v2.geojson",
        &[item(1, "north", "A"), item(1, "south", "C"), item(2, "south", "d"), item(3, "south", "e")],
    );
    t.load("v1.geojson --table places");
    let report = t.load("v2.geojson --table places --delete-missing --max-delete 50");
    assert_eq!(counts(&report), [1, 2, 1, 1]);
    let rows: Vec<String> = t.all("SELECT name FROM places ORDER BY region, id");
    assert_eq!(rows, ["A", "C", "d", "e"]);

    // Matched by geometry, a row can move to another partition.
    t.write("v3.geojson", &[item(3, "north", "e")]);
    let report = t.load("v3.geojson --table places --match-geometry");
    assert_eq!(changed(&report), ["region"]);
    assert_eq!(t.count("places_n"), 2);
}

#[test]
fn numbers_from_the_database_stay_with_it() {
    let mut t = Test::new("numbering");
    t.sql(
        "CREATE TABLE a (gid serial PRIMARY KEY, name text, twice text GENERATED ALWAYS AS (name || name) STORED,
                         geom geometry(Point, 4326));
         CREATE TABLE b (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text, geom geometry(Point, 4326))",
    );
    t.write("a.geojson", &[(point(1.0, 1.0), json!({ "gid": 77, "name": "x", "twice": "?" }))]);
    let report = t.load("a.geojson");
    assert_eq!(report["matched_by"], "geometry");
    assert!(notes(&report).contains("--key gid") && notes(&report).contains("twice is computed"), "{report}");
    assert_eq!(t.one::<i32>("SELECT gid FROM a WHERE twice = 'xx'"), 1);
    assert!(t.fails("a.geojson --key twice").contains("computed by the database"));

    t.write("b.geojson", &[(point(1.0, 1.0), json!({ "id": 50, "name": "x" }))]);
    assert_eq!(counts(&t.load("b.geojson --key id")), [1, 0, 0, 0]);
    t.sql("INSERT INTO b (name) VALUES ('y')");
    assert_eq!(t.all::<i64>("SELECT id FROM b ORDER BY id"), [50, 51]);
}

#[test]
fn new_columns_are_added_ignored_or_refused() {
    let mut t = Test::new("new_columns");
    let item = |extra: Value| (point(1.0, 1.0), extra);
    t.write("v1.geojson", &[item(json!({ "name": "a" })), (point(2.0, 1.0), json!({ "name": "b" }))]);
    t.write(
        "v2.geojson",
        &[item(json!({ "name": "a", "Max Speed": 50 })), (point(2.0, 1.0), json!({ "name": "b" }))],
    );
    t.load("v1.geojson --table places");
    assert!(t.fails("v2.geojson --table places --new-columns error").contains("max_speed"));
    let report = t.load("v2.geojson --table places --new-columns ignore");
    assert_eq!(counts(&report), [0, 0, 2, 0]);
    let report = t.load("v2.geojson --table places");
    assert_eq!((counts(&report), &report["added_columns"]), ([0, 1, 1, 0], &json!(["max_speed"])));
    assert_eq!(t.one::<i32>("SELECT max_speed FROM places WHERE name = 'a'"), 50);
    // An old file does not empty the new column.
    assert_eq!(counts(&t.load("v1.geojson --table places")), [0, 0, 2, 0]);
}

#[test]
fn difficult_names() {
    let mut t = Test::new("difficult");
    let properties = json!({ "gid": 5, "Geom": "g", "select": 1, "a\"b; DROP TABLE x": 2, "A B": 3, "a_b": 4, "xmin": 6, "Høyde": 7 });
    t.write("My Roads (2024).geojson", &[(point(1.0, 1.0), properties)]);
    let arguments = ["My Roads (2024).geojson"];
    let columns = "SELECT attname::text FROM pg_attribute WHERE attrelid = '%'::regclass AND attnum > 0 ORDER BY attnum";
    assert_eq!(t.load_with("", &arguments)["table"], "my_roads_2024");
    assert_eq!(counts(&t.load_with("", &arguments)), [0, 0, 1, 0]);
    assert_eq!(
        t.all::<String>(&columns.replace('%', "my_roads_2024")),
        ["gid_1", "a_b", "geom_1", "høyde", "a_b_drop_table_x", "a_b_1", "gid", "select", "xmin_1", "geom"]
    );
    assert_eq!(t.load_with("--keep-names", &arguments)["table"], "My Roads (2024)");
    assert_eq!(counts(&t.load_with("--keep-names", &arguments)), [0, 0, 1, 0]);
    let names: Vec<String> = t.all(&columns.replace('%', "\"My Roads (2024)\""));
    assert!(names.contains(&"a\"b; DROP TABLE x".to_string()), "{names:?}");
}

#[test]
fn triggers_that_drop_rows_are_noticed() {
    let mut t = Test::new("triggers");
    t.sql(
        "CREATE TABLE places (name text, geom geometry(Point, 4326));
         CREATE FUNCTION triggers.refuse() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN IF new.name = 'bad' THEN RETURN NULL; END IF; RETURN new; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON places FOR EACH ROW EXECUTE FUNCTION triggers.refuse()",
    );
    t.write(
        "places.geojson",
        &[(point(1.0, 1.0), json!({ "name": "good" })), (point(2.0, 1.0), json!({ "name": "bad" }))],
    );
    assert!(notes(&t.load("places.geojson")).contains("only 1 of 2 rows were inserted"));
}

#[test]
fn few_rights_are_enough() {
    let mut t = Test::new("rights");
    t.write("v1.geojson", &roads(0..10));
    t.write("v2.geojson", &roads(5..15));
    t.load("v1.geojson --table roads");
    t.sql(
        "DROP ROLE IF EXISTS jumbo_writer; CREATE ROLE jumbo_writer LOGIN PASSWORD 'writer';
         GRANT USAGE ON SCHEMA rights TO jumbo_writer;
         GRANT SELECT, INSERT, UPDATE, DELETE ON roads TO jumbo_writer",
    );
    let server = SERVER.replace("user=jumbo password=jumbo", "user=jumbo_writer password=writer");
    let run = t.run("load v2.geojson --schema rights --table roads --json --db", &[&server]);
    assert!(run.good, "{}", run.err);
    assert_eq!(t.count("roads"), 15);
    let run = t.run("load v2.geojson --schema rights --table other --db", &[&server]);
    assert!(run.err.contains("permission denied for schema rights"), "{}", run.err);
    t.sql("DROP OWNED BY jumbo_writer; DROP ROLE jumbo_writer");
}

#[test]
fn missing_things_are_explained() {
    let t = Test::new("explained");
    t.write("roads.geojson", &roads(0..1));
    std::fs::write(t.folder.join("notes.txt"), "x").unwrap();
    std::fs::write(t.folder.join("other.json"), "{\"a\": 1}").unwrap();
    assert!(t.fails("nothing.gpkg").contains("cannot read nothing.gpkg"));
    assert!(t.fails("notes.txt").contains("not a supported format"));
    assert!(t.fails("other.json").contains("cannot open other.json"));
    assert!(t.fails("roads.geojson --table nowhere.roads").contains("CREATE SCHEMA \"nowhere\""));
    let run = t.run("load roads.geojson --db", &["host=127.0.0.1 port=1 user=x dbname=y"]);
    assert!(!run.good && run.err.contains("cannot connect to y on 127.0.0.1"), "{}", run.err);
    let run = t.run("load roads.geojson --db", &[&SERVER.replace("password=jumbo", "password=wrong")]);
    assert!(run.err.contains("password authentication failed"), "{}", run.err);
    let run = t.run("load roads.geojson --db", &[&SERVER.replace("password=jumbo ", "")]);
    assert!(run.err.contains("the server wants a password"), "{}", run.err);
}

// Values

#[test]
fn time_zones_are_kept() {
    let mut t = Test::new("zones");
    let item = |x: f64, at: &str| (point(x, 1.0), json!({ "at": at }));
    t.write(
        "zoned.geojson",
        &[item(1.0, "2024-07-01T12:00:00+02:00"), item(2.0, "2024-07-01T12:00:00.250Z")],
    );
    t.write("local.geojson", &[item(1.0, "2024-07-01T12:00:00")]);
    let ty = "SELECT format_type(atttypid, -1) FROM pg_attribute WHERE attrelid = '%'::regclass AND attname = 'at'";
    for (table, expected) in [("zoned", "timestamp with time zone"), ("local", "timestamp without time zone")]
    {
        t.load(&format!("{table}.geojson"));
        assert_eq!(t.one::<String>(&ty.replace('%', table)), expected);
        assert_eq!(t.load(&format!("{table}.geojson"))["changed"], 0);
    }
    let values: Vec<String> = t.all("SELECT (at AT TIME ZONE 'UTC')::text FROM zoned ORDER BY gid");
    assert_eq!(values, ["2024-07-01 10:00:00", "2024-07-01 12:00:00.25"]);
    assert!(notes(&t.load("local.geojson --table zoned")).contains("taken as UTC"));
}

#[test]
fn feature_ids_of_files_are_kept_if_they_mean_something() {
    let mut t = Test::new("feature_id");
    // Made up by the program that wrote the file: only loaded if asked for.
    t.write("v1.geojson", &roads(0..3));
    t.convert("v1.geojson", "made_up.gpkg", &["-f", "GPKG", "-nln", "roads"]);
    t.load("made_up.gpkg --table plain");
    assert_eq!(
        t.one::<i64>(
            "SELECT count(*) FROM pg_attribute WHERE attrelid = 'plain'::regclass AND attname = 'fid'"
        ),
        0
    );
    t.load("made_up.gpkg --key fid");
    assert_eq!(t.all::<i64>("SELECT fid FROM roads ORDER BY gid"), [1, 2, 3]);
    assert_eq!(counts(&t.load("made_up.gpkg --table roads")), [0, 0, 3, 0]);

    // The primary key of a GeoPackage with a name of its own.
    t.write("v2.geojson", &roads(5..8));
    t.convert("v2.geojson", "own.gpkg", &["-f", "GPKG", "-nln", "own", "-preserve_fid"]);
    t.load("own.gpkg");
    assert_eq!(t.all::<i64>("SELECT id FROM own ORDER BY gid"), [5, 6, 7]);

    // The id of GeoJSON features, next to their properties.
    let file = |numbers: [i32; 2]| {
        let list = numbers.map(|i| json!({ "type": "Feature", "id": i, "properties": { "name": "x" }, "geometry": point(f64::from(i), 1.0) }));
        json!({ "type": "FeatureCollection", "features": list }).to_string()
    };
    std::fs::write(t.folder.join("numbers.geojson"), file([17, 12])).unwrap();
    t.load("numbers.geojson --key id");
    assert_eq!(t.all::<i64>("SELECT id FROM numbers ORDER BY gid"), [17, 12]);
}

// Connections

#[test]
fn encrypted_connections_are_checked() {
    let t = Test::new("tls");
    t.write("roads.geojson", &roads(0..3));
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-tls");
    let run = |host: &str, mode: &str, authority: &str| {
        let mut more = vec!["--host", host, "--sslmode", mode];
        let file = format!("{folder}/{authority}.crt");
        if !authority.is_empty() {
            more.extend(["--sslrootcert", &file]);
        }
        t.load_all("roads.geojson", &more).0
    };
    for (host, mode, authority) in [
        ("127.0.0.1", "disable", ""),
        ("127.0.0.1", "prefer", ""),
        ("127.0.0.1", "require", ""),
        ("127.0.0.1", "require", "ca"),
        ("127.0.0.1", "verify-ca", "ca"),
        ("localhost", "verify-full", "ca"),
    ] {
        let run = run(host, mode, authority);
        assert!(run.good, "{host} {mode} {authority}: {}", run.err);
    }
    for (host, mode, authority) in [
        ("127.0.0.1", "verify-full", "ca"),
        ("localhost", "verify-full", "other"),
        ("localhost", "verify-full", ""),
        ("127.0.0.1", "verify-ca", "other"),
        ("127.0.0.1", "require", "other"),
    ] {
        let run = run(host, mode, authority);
        assert!(!run.good && run.err.contains("certificate"), "{host} {mode} {authority}: {}", run.err);
    }
}

// Other commands

#[test]
fn a_folder_is_loaded_once_and_summed_up() {
    let mut t = Test::new("folder");
    std::fs::create_dir(t.folder.join("in")).unwrap();
    t.write("in/roads.geojson", &roads(0..3));
    t.write("in/paths.geojson", &roads(0..2));
    let run = t.run("load in --dry-run --schema folder --db", &[SERVER]);
    assert!(run.good && run.out.ends_with("2 of 2 tables checked\n"), "{}{}", run.out, run.err);
    let run = t.run("load in --schema folder --db", &[SERVER]);
    assert!(run.good && run.out.ends_with("2 of 2 tables loaded\n"), "{}{}", run.out, run.err);
    assert_eq!((t.count("roads"), t.count("paths")), (3, 2));
}

#[test]
fn inspect_describes_files() {
    let t = Test::new("inspect");
    t.write("roads.geojson", &roads(0..3));
    let run = t.run("inspect roads.geojson", &[]);
    assert!(run.good && run.out.contains("EPSG:4326") && run.out.contains("lanes  integer"), "{}", run.out);
    let layers: Value = serde_json::from_str(&t.run("inspect roads.geojson --json", &[]).out).unwrap();
    assert_eq!(layers[0]["features"], 3);
    assert_eq!(layers[0]["columns"][2], json!({ "name": "name", "type": "text" }));
}

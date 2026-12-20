# Jumbo

Jumbo loads geospatial files into PostGIS without duplicates.

Give it a whole file. It does not matter how much of the file is already in the database.
Jumbo inserts the new features, updates the features that changed, and skips the rest.

```console
$ jumbo load roads.gpkg -d gis
roads.gpkg -> public.roads
  matched by  geometry
  new            22,000
  changed        10,000  noyaktighet 10,000
  unchanged   1,169,149
  missing         5,000  in the table but not in the file, kept
  done in 11.1 s
```

- **One step.** Jumbo creates the table, the spatial index and the columns. It reads the
  coordinate system from the file, and it reprojects features to the system of an existing table.
- **Safe.** Each table is loaded in one transaction. If an error occurs, the table does not change.
- **Fast.** In the example, the file has 1.2 million roads. The first load of such a file took 12
  seconds, and Jumbo used 43 MB of memory. The server ran on the same computer.
- **One program.** GDAL, PROJ and SQLite are part of the program. You do not install them.

## Install

### Download

1. Get the file for your system from the
   [releases page](https://github.com/jesperfjellin/jumbo/releases). There are programs for
   Linux, macOS (Apple silicon) and Windows.
2. Unpack the file.
3. Move `jumbo` to a folder that is on your `PATH`.

### Build from source

You need Rust 1.95 or later, CMake, a C++ compiler and the `sqlite3` program. These commands install
all of them.

Debian and Ubuntu:

```sh
sudo apt install build-essential cmake curl sqlite3
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

macOS, with [Homebrew](https://brew.sh) (`sqlite3` is already part of macOS):

```sh
xcode-select --install
brew install cmake
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Windows:

```powershell
winget install Microsoft.VisualStudio.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install Kitware.CMake
winget install SQLite.SQLite
winget install Rustlang.Rustup
```

Then open a new terminal and install Jumbo:

```sh
cargo install --locked --git https://github.com/jesperfjellin/jumbo
```

The first build compiles GDAL and takes several minutes.

Jumbo supports PostgreSQL 14 or later with PostGIS 3. The tests run on PostgreSQL 16, 18 and 19.

## Use

Load a file into a table with the name of the file or layer:

```sh
jumbo load roads.gpkg -d gis
```

See what a load changes, but write nothing:

```sh
jumbo load roads.gpkg -d gis --dry-run
```

Load all files in a folder, one table for each layer:

```sh
jumbo load deliveries/ -d gis --schema raw
```

Load several files into one table:

```sh
jumbo load north.shp south.shp -d gis --table roads
```

Look at files without a database:

```sh
jumbo inspect deliveries/
```

`jumbo load --help` gives all options.

## Formats

| Format | Files |
| --- | --- |
| GeoPackage | `.gpkg` |
| Shapefile | `.shp` |
| GeoJSON | `.geojson`, `.json` |
| GeoJSON with one feature on each line | `.geojsonl`, `.geojsons`, `.ndjson` |
| FlatGeobuf | `.fgb` |
| File Geodatabase | `.gdb` |
| A zip file with any of these | `.zip` |

## How Jumbo finds the same feature

Jumbo must know which row of the table belongs to a feature in the file. There are two ways.

**By a key.** A key is a column, or several columns, that identify a feature. Use a key if your data
has one. Then a feature that moves is an update.

```sh
jumbo load roads.gpkg -d gis --key road_id
```

If Jumbo creates the table, it also adds a unique constraint for the key. Later loads find this
constraint, so you give `--key` only one time. Primary keys and unique constraints of your own tables
work in the same way.

**By geometry.** Without a key, features with the same geometry are the same feature. The comparison
ignores these differences:

- the direction of a line
- the start point and the order of rings
- the order of parts
- heights and measures
- a single geometry that is stored as a multi geometry

Four of these differences change the stored geometry: heights, measures, the direction of a line, and
the order of parts in multi lines and multi points. For these, Jumbo updates the row. It does not
add a row.

Several features can share one geometry, for example two road numbers on one road. Jumbo compares
their attributes to keep them apart.

If a feature moves, a load without a key sees a new feature and a missing feature. If Jumbo finds a
column that can be a key, it tells you.

**Small differences in coordinates.** By default, coordinates must be equal. If the same data comes
with rounded coordinates, use `--precision` to compare them on a grid:

```sh
jumbo load roads.shp -d gis --precision 0.001
```

**Columns that always change.** A column such as an export date changes in every file. Use
`--ignore-changes export_date` to load the column but not count it as a change.

## Rows that are not in the file

Jumbo counts these rows and keeps them. If the file is complete, you can delete them:

```sh
jumbo load roads.gpkg -d gis --delete-missing
```

CAUTION: Do not use `--delete-missing` with a file that has only a part of the data. The option
deletes all rows that are not in the file.

These limits protect the table:

- If a load deletes more than 20% of the rows, Jumbo stops before it writes. Change the limit with
  `--max-delete`.
- If Jumbo cannot read a file to its end, it stops. A damaged file does not delete rows.
- If the file covers only a part of the table, describe this part with
  `--scope "region = 'north'"`. Rows outside the scope are not deleted.

## Tables

A table that Jumbo creates has these properties:

- `gid` is the primary key. The database gives the numbers.
- `geom` is the geometry column. It has a spatial index. Lines and polygons are stored as multi
  geometries.
- Names are lower-case, and characters that need quotes in SQL become `_`. To keep the names of the
  file, use `--keep-names`.

A table that already exists keeps its column types and its coordinate system. Jumbo converts the
values of the file. If a value does not fit, for example text that is too long, Jumbo stops and
names the column.

If the file has a column that the table does not have, Jumbo adds it. `--new-columns ignore` and
`--new-columns error` change this. Columns that only the table has do not change.

## Connection

The options and variables are the same as for `psql`: `--host`, `--port`, `--user`, `PGHOST`,
`PGPORT`, `PGUSER`, `PGDATABASE`, `PGPASSWORD` and `PGSSLMODE`. `--db` takes a database name or a
connection string:

```sh
jumbo load roads.gpkg -d postgres://me@example.org/gis --sslmode verify-full
```

Jumbo reads passwords from `PGPASSWORD` or from `~/.pgpass`. If it finds no password and the server
wants one, it asks.

CAUTION: Use `verify-full` for a server on the internet. `prefer` and `require` encrypt the connection,
but they do not make sure that the server is the correct one.

## Scripts

`--json` prints the result as JSON on standard output. Errors and notes go to standard error.

| Exit code | Meaning |
| --- | --- |
| 0 | All tables are loaded. |
| 1 | At least one table failed. The other tables are loaded. |
| 2 | The options are not correct. |

## Good to know

- During a load, other users can read the table, but they cannot write to it.
- A dry run does not test constraints and triggers. A load can fail on them after a dry run succeeds.
- Curves become short line segments.
- Dates that do not exist become NULL. Jumbo tells you how many.
- The encoding of a Shapefile comes from its `.cpg` or `.dbf` file. If this is wrong, use
  `--encoding`, for example `--encoding CP1252`.

## Development

`cargo test` runs the tests that need no database. `tests/run.sh` runs all tests. It starts a
PostgreSQL server for the tests and deletes it at the next run. It needs PostgreSQL, PostGIS and
`openssl`.

```sh
tests/run.sh       # the server that pg_config belongs to
tests/run.sh 16    # a version from the Debian or Ubuntu packages
```

## License

[MIT](LICENSE)

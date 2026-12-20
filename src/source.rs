//! Finding the layers in files and describing them.

use std::collections::BTreeSet;
use std::ffi::{CStr, c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use gdal::errors::{CplErrType, GdalError};
use gdal::spatial_ref::SpatialRef;
use gdal::vector::LayerAccess;
use gdal::{Dataset, DatasetOptions, GdalOpenFlags};
use gdal_sys::{OGRFieldSubType, OGRFieldType, OGRLayerH};

use crate::encoding::Encoding;

const DRIVERS: [&str; 6] = ["GPKG", "ESRI Shapefile", "GeoJSON", "GeoJSONSeq", "FlatGeobuf", "OpenFileGDB"];
const FORMATS: &str = "GeoPackage (.gpkg), Shapefile (.shp), GeoJSON (.geojson, .json, .geojsonl), \
     FlatGeobuf (.fgb), File Geodatabase (.gdb) and .zip files of these";

/// The type of a column in a file. Each has a matching Postgres type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Text,
    Json,
    Uuid,
    Date,
    Time,
    /// Staged as a timestamp in UTC. Whether the column gets a time zone depends on the values.
    DateTime,
    Bytes,
    TextArray,
    Int4Array,
    Int8Array,
    Float8Array,
}

impl Kind {
    pub fn sql(self) -> &'static str {
        match self {
            Kind::Bool => "boolean",
            Kind::Int2 => "smallint",
            Kind::Int4 => "integer",
            Kind::Int8 => "bigint",
            Kind::Float4 => "real",
            Kind::Float8 => "double precision",
            Kind::Text => "text",
            Kind::Json => "jsonb",
            Kind::Uuid => "uuid",
            Kind::Date => "date",
            Kind::Time => "time without time zone",
            Kind::DateTime => "timestamp without time zone",
            Kind::Bytes => "bytea",
            Kind::TextArray => "text[]",
            Kind::Int4Array => "integer[]",
            Kind::Int8Array => "bigint[]",
            Kind::Float8Array => "double precision[]",
        }
    }

    /// The narrowest type that holds the values of both.
    pub fn unify(self, other: Kind) -> Kind {
        use Kind::*;
        let integer = |k| match k {
            Bool => Some(0),
            Int2 => Some(1),
            Int4 => Some(2),
            Int8 => Some(3),
            _ => None,
        };
        let float = |k| matches!(k, Float4 | Float8);
        if self == other {
            return self;
        }
        match (integer(self), integer(other)) {
            (Some(a), Some(b)) => return if a > b { self } else { other },
            (Some(a), None) if float(other) && a > 0 => return Float8,
            (None, Some(b)) if float(self) && b > 0 => return Float8,
            _ => {}
        }
        match (self, other) {
            (Float4, Float8) | (Float8, Float4) => Float8,
            (Date, DateTime) | (DateTime, Date) => DateTime,
            (Int4Array, Int8Array) | (Int8Array, Int4Array) => Int8Array,
            _ => Text,
        }
    }

    fn from_ogr(ty: OGRFieldType::Type, sub: OGRFieldSubType::Type) -> Kind {
        match (ty, sub) {
            (OGRFieldType::OFTInteger, OGRFieldSubType::OFSTBoolean) => Kind::Bool,
            (OGRFieldType::OFTInteger, OGRFieldSubType::OFSTInt16) => Kind::Int2,
            (OGRFieldType::OFTInteger, _) => Kind::Int4,
            (OGRFieldType::OFTInteger64, _) => Kind::Int8,
            (OGRFieldType::OFTReal, OGRFieldSubType::OFSTFloat32) => Kind::Float4,
            (OGRFieldType::OFTReal, _) => Kind::Float8,
            (OGRFieldType::OFTString, OGRFieldSubType::OFSTJSON) => Kind::Json,
            (OGRFieldType::OFTString, OGRFieldSubType::OFSTUUID) => Kind::Uuid,
            (OGRFieldType::OFTDate, _) => Kind::Date,
            (OGRFieldType::OFTTime, _) => Kind::Time,
            (OGRFieldType::OFTDateTime, _) => Kind::DateTime,
            (OGRFieldType::OFTBinary, _) => Kind::Bytes,
            (OGRFieldType::OFTStringList, _) => Kind::TextArray,
            (OGRFieldType::OFTIntegerList, _) => Kind::Int4Array,
            (OGRFieldType::OFTInteger64List, _) => Kind::Int8Array,
            (OGRFieldType::OFTRealList, _) => Kind::Float8Array,
            _ => Kind::Text,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub kind: Kind,
}

/// The coordinate system of a layer.
#[derive(Clone, Debug, PartialEq)]
pub struct Crs {
    /// Authority and code, such as ("EPSG", 25833), if the definition has or matches one.
    pub code: Option<(String, i32)>,
    pub name: String,
    pub wkt: String,
}

impl std::fmt::Display for Crs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.code {
            Some((authority, code)) => write!(f, "{authority}:{code}"),
            None => write!(f, "\"{}\" (no EPSG code)", self.name),
        }
    }
}

/// One layer of one file.
#[derive(Clone, Debug)]
pub struct Layer {
    /// The path the user knows.
    pub path: PathBuf,
    /// The path GDAL opens, which differs for files inside a zip.
    pub open_path: String,
    pub name: String,
    /// The name a table for this layer gets, before it is adapted to Postgres.
    pub table_name: String,
    pub fields: Vec<Field>,
    /// The file's own feature ID, such as `fid` in a GeoPackage. Not part of `fields`.
    pub fid: Option<String>,
    /// The declared geometry type, or None for a table without geometry.
    pub geometry: Option<String>,
    pub crs: Option<Crs>,
    /// The number of features, if the file knows it without being read.
    pub count: Option<u64>,
    /// Whether the file holds more than one layer.
    pub one_of_many: bool,
    /// The encoding of the text. None if the file does not say, as many Shapefiles.
    pub encoding: Option<Encoding>,
}

impl Layer {
    /// How messages name this layer.
    pub fn label(&self) -> String {
        let file = self.path.file_name().unwrap_or(self.path.as_os_str()).to_string_lossy();
        if self.one_of_many { format!("{file} / {}", self.name) } else { file.into_owned() }
    }

    pub fn is_shapefile(&self) -> bool {
        extension(Path::new(&self.open_path)) == "shp"
    }

    pub fn open(&self) -> Result<Dataset> {
        open(&self.open_path).with_context(|| format!("cannot open {}", self.path.display()))
    }
}

/// The result of a search for layers.
#[derive(Default)]
pub struct Found {
    pub layers: Vec<Layer>,
    /// Things that were left out, for the user to know.
    pub notes: Vec<String>,
}

static GDAL_MESSAGES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Prepares GDAL. Its warnings are collected instead of printed.
pub fn init() {
    gdal::config::set_error_handler(|kind, _, message| {
        if kind == CplErrType::Warning {
            let mut messages = GDAL_MESSAGES.lock().unwrap_or_else(|e| e.into_inner());
            // A damaged file can warn about every feature.
            if messages.len() < 20 {
                messages.insert(message.trim().to_string());
            }
        }
    });
    // Without this, GDAL refuses single GeoJSON features above 200 MB.
    let _ = gdal::config::set_config_option("OGR_GEOJSON_MAX_OBJ_SIZE", "0");
}

/// Returns the warnings that GDAL gave since the last call.
pub fn take_gdal_warnings() -> Vec<String> {
    let mut messages = GDAL_MESSAGES.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *messages).into_iter().collect()
}

/// Finds the layers in files and folders.
///
/// `encoding` is the name of the encoding of Shapefiles, if what the files say is wrong.
pub fn discover(paths: &[PathBuf], encoding: Option<&str>) -> Result<Found> {
    let encoding = match encoding {
        Some(name) => Some(Encoding::named(name).with_context(|| format!("unknown encoding \"{name}\""))?),
        None => None,
    };
    let mut found = Found::default();
    for path in paths {
        let meta = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        if meta.is_dir() && extension(path) != "gdb" {
            discover_folder(path, encoding, &mut found)?;
        } else if is_supported(path) {
            discover_file(path, encoding, &mut found)?;
        } else {
            bail!("{} is not a supported format. Supported: {FORMATS}", path.display());
        }
    }
    Ok(found)
}

/// The files in a folder that Jumbo can load, sorted by name. Subfolders are not searched.
fn files_in_folder(folder: &Path) -> Result<Vec<PathBuf>> {
    let context = || format!("cannot read the folder {}", folder.display());
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).with_context(context)? {
        let path = entry.with_context(context)?.path();
        if is_supported(&path) && path.is_dir() == (extension(&path) == "gdb") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn discover_folder(folder: &Path, encoding: Option<Encoding>, found: &mut Found) -> Result<()> {
    let files = files_in_folder(folder)?;
    if files.is_empty() {
        bail!("no supported files in {}. Supported: {FORMATS}", folder.display());
    }
    for file in files {
        // Many .json files are not GeoJSON. In a folder, they are not a reason to stop.
        match discover_file(&file, encoding, found) {
            Err(_) if extension(&file) == "json" => {
                found.notes.push(format!("skipped {}: not GeoJSON", file.display()));
            }
            result => result?,
        }
    }
    Ok(())
}

fn discover_file(path: &Path, encoding: Option<Encoding>, found: &mut Found) -> Result<()> {
    let full = std::path::absolute(path)?;
    let full = full.to_str().with_context(|| format!("{} is not valid text", path.display()))?;
    if extension(path) != "zip" {
        return describe(path, full, encoding, found);
    }

    let archive = format!("/vsizip/{full}");
    let entries = gdal::vsi::read_dir(&archive, true)
        .map_err(|_| anyhow!("{} is not a readable zip file", path.display()))?;
    let mut members = BTreeSet::new();
    for entry in &entries {
        // A geodatabase is a folder. Its files are not layers of their own.
        let gdb = entry.ancestors().filter(|a| extension(a) == "gdb").last();
        let member = gdb.unwrap_or(entry);
        if is_supported(member) && extension(member) != "zip" {
            members.insert(member.to_string_lossy().trim_end_matches('/').to_string());
        }
    }
    if members.is_empty() {
        bail!("{} contains no supported files. Supported: {FORMATS}", path.display());
    }
    for member in members {
        describe(&path.join(&member), &format!("{archive}/{member}"), encoding, found)?;
    }
    Ok(())
}

fn extension(path: &Path) -> String {
    path.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

fn is_supported(path: &Path) -> bool {
    let hidden = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
    let known = ["gpkg", "shp", "geojson", "json", "geojsonl", "geojsons", "ndjson", "fgb", "gdb", "zip"];
    !hidden && known.contains(&extension(path).as_str())
}

fn open(path: &str) -> Result<Dataset> {
    // An empty encoding tells GDAL to leave the text as it is.
    let options: &[&str] = if extension(Path::new(path)) == "shp" { &["ENCODING="] } else { &[] };
    Dataset::open_ex(
        path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_VECTOR | GdalOpenFlags::GDAL_OF_VERBOSE_ERROR,
            allowed_drivers: Some(&DRIVERS),
            open_options: Some(options),
            sibling_files: None,
        },
    )
    .map_err(|e| match e {
        GdalError::NullPointer { msg, .. } if !msg.is_empty() => anyhow!(msg),
        GdalError::CplError { msg, .. } if !msg.is_empty() => anyhow!(msg),
        e => anyhow!(e),
    })
}

/// GDAL's last error message, if its last call failed.
pub fn last_gdal_error() -> Option<String> {
    // SAFETY: both functions only read GDAL's state for this thread. The text is copied at once.
    unsafe {
        if gdal_sys::CPLGetLastErrorType() < gdal_sys::CPLErr::CE_Failure {
            return None;
        }
        let message = text(gdal_sys::CPLGetLastErrorMsg()).unwrap_or_default();
        Some(message.trim().to_string()).filter(|m| !m.is_empty())
    }
}

/// Copies a C string from GDAL. Returns None for a null pointer or an empty string.
///
/// # Safety
/// `pointer` must be null or point to a C string.
unsafe fn text(pointer: *const c_char) -> Option<String> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a C string.
    let text = unsafe { CStr::from_ptr(pointer) }.to_string_lossy().into_owned();
    Some(text).filter(|t| !t.is_empty())
}

fn describe(path: &Path, open_path: &str, encoding: Option<Encoding>, found: &mut Found) -> Result<()> {
    let dataset = open(open_path).with_context(|| format!("cannot open {}", path.display()))?;
    let driver = dataset.driver().short_name();
    let count = dataset.layer_count();
    if count == 0 {
        found.notes.push(format!("skipped {}: it has no layers", path.display()));
    }
    for index in 0..count {
        let layer = dataset.layer(index)?;
        let name = layer.name();
        // Only these formats name their layers. For the others, the file name says what it is.
        let named = matches!(driver.as_str(), "GPKG" | "OpenFileGDB");
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();

        // SAFETY: the layer and its definition live as long as `dataset`, and GDAL's getters
        // used here do not take ownership of anything.
        let (fields, fid, features, encoding) = unsafe {
            let handle = layer.c_layer();
            let encoding =
                encoding.filter(|_| driver == "ESRI Shapefile").or_else(|| declared_encoding(handle));
            let defn = gdal_sys::OGR_L_GetLayerDefn(handle);
            let fields = (0..gdal_sys::OGR_FD_GetFieldCount(defn))
                .map(|i| {
                    let field = gdal_sys::OGR_FD_GetFieldDefn(defn, i);
                    Field {
                        name: decoded(gdal_sys::OGR_Fld_GetNameRef(field), encoding),
                        kind: Kind::from_ogr(
                            gdal_sys::OGR_Fld_GetType(field),
                            gdal_sys::OGR_Fld_GetSubType(field),
                        ),
                    }
                })
                .collect::<Vec<_>>();
            let mut fid = text(gdal_sys::OGR_L_GetFIDColumn(handle));
            let is_geojson = matches!(driver.as_str(), "GeoJSON" | "GeoJSONSeq");
            if is_geojson && fid.is_none() && !fields.iter().any(|f| f.name == "id") && has_numbers(handle) {
                fid = Some("id".into());
            }
            (fields, fid, gdal_sys::OGR_L_GetFeatureCount(handle, 0), encoding)
        };

        found.layers.push(Layer {
            path: path.to_path_buf(),
            open_path: open_path.to_string(),
            table_name: if named { name.clone() } else { stem },
            name,
            fields,
            fid,
            geometry: geometry_type(&layer),
            crs: layer.spatial_ref().and_then(|s| describe_crs(s, &driver)),
            count: u64::try_from(features).ok(),
            one_of_many: count > 1,
            encoding,
        });
    }
    Ok(())
}

/// The encoding that a Shapefile declares in its `.cpg` file or in the header of its `.dbf` file.
///
/// # Safety
/// The layer must be valid.
unsafe fn declared_encoding(layer: OGRLayerH) -> Option<Encoding> {
    [c"ENCODING_FROM_CPG", c"ENCODING_FROM_LDID"].into_iter().find_map(|item| {
        // SAFETY: the caller guarantees the layer. GDAL keeps the text as long as the layer.
        let name = unsafe {
            text(gdal_sys::GDALGetMetadataItem(layer.cast(), item.as_ptr(), c"SHAPEFILE".as_ptr()))
        };
        Encoding::named(&name?)
    })
}

/// Copies a name from GDAL that can be in another encoding.
///
/// # Safety
/// `pointer` must be null or point to a C string.
unsafe fn decoded(pointer: *const c_char, encoding: Option<Encoding>) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: the caller guarantees a C string.
    let bytes = unsafe { CStr::from_ptr(pointer) }.to_bytes();
    let name = encoding.unwrap_or(Encoding::Utf8).decode(bytes);
    name.unwrap_or_else(|| String::from_utf8_lossy(bytes)).into_owned()
}

/// Whether the features of a GeoJSON file have numbers as their `id`. GDAL does not tell, but if
/// they have none, it counts from 0.
///
/// # Safety
/// The layer must be valid.
unsafe fn has_numbers(layer: OGRLayerH) -> bool {
    (0..2).any(|expected| {
        // SAFETY: the caller guarantees the layer, and the feature is destroyed here.
        unsafe {
            let feature = gdal_sys::OGR_L_GetNextFeature(layer);
            if feature.is_null() {
                return false;
            }
            let number = gdal_sys::OGR_F_GetFID(feature);
            gdal_sys::OGR_F_Destroy(feature);
            number != expected
        }
    })
}

fn geometry_type(layer: &impl LayerAccess) -> Option<String> {
    let ty = layer.defn().geom_fields().next()?.field_type();
    // SAFETY: the function returns a pointer to static text for any number.
    let name = unsafe { text(gdal_sys::OGRGeometryTypeToName(ty)) };
    let none = ty == gdal_sys::OGRwkbGeometryType::wkbNone;
    if none { None } else { Some(name.unwrap_or_else(|| "Unknown (any)".into())) }
}

fn describe_crs(srs: SpatialRef, driver: &str) -> Option<Crs> {
    let name = srs.name().unwrap_or_default();
    let wkt = srs.to_wkt().unwrap_or_default();
    // GeoPackage has entries that mean "no coordinate system", and a FlatGeobuf file can have an
    // empty one.
    if name.starts_with("Undefined ") || wkt.is_empty() {
        return None;
    }
    let code = match (srs.auth_name(), srs.auth_code()) {
        (Some(authority), Ok(code)) => Some((authority, code)),
        // WGS 84 with longitude first, which is how PostGIS stores 4326.
        _ if name.contains("CRS84") || wkt.contains("\"CRS84\"") => Some(("EPSG".into(), 4326)),
        _ => find_code(&srs),
    };
    // GDAL reports GeoJSON with heights as the three-dimensional WGS 84. The standard says
    // WGS 84 for both, and tables for it use 4326.
    let code = code.map(|(authority, code)| match (driver, code) {
        ("GeoJSON" | "GeoJSONSeq", 4979) => (authority, 4326),
        _ => (authority, code),
    });
    Some(Crs { code, name, wkt })
}

/// Looks up the code of a definition that does not state one, as in Shapefiles.
fn find_code(srs: &SpatialRef) -> Option<(String, i32)> {
    let mut entries: c_int = 0;
    let mut confidence: *mut c_int = std::ptr::null_mut();
    // SAFETY: GDAL fills in the number of matches and two arrays of that length, which are read
    // within it and then freed with the functions meant for them.
    unsafe {
        let matches =
            gdal_sys::OSRFindMatches(srs.to_c_hsrs(), std::ptr::null_mut(), &mut entries, &mut confidence);
        let mut best = None;
        if !matches.is_null() && entries > 0 && !confidence.is_null() && *confidence >= 90 {
            let found = *matches;
            let authority = text(gdal_sys::OSRGetAuthorityName(found, std::ptr::null()));
            let code = text(gdal_sys::OSRGetAuthorityCode(found, std::ptr::null()));
            best = authority.zip(code.and_then(|c| c.parse().ok()));
        }
        if !matches.is_null() {
            gdal_sys::OSRFreeSRSArray(matches);
        }
        if !confidence.is_null() {
            gdal_sys::VSIFree(confidence.cast());
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unify_never_loses_values() {
        use Kind::*;
        assert_eq!(Int4.unify(Int8), Int8);
        assert_eq!(Int8.unify(Int2), Int8);
        assert_eq!(Int4.unify(Float4), Float8);
        assert_eq!(Date.unify(DateTime), DateTime);
        assert_eq!(Text.unify(Int4), Text);
        assert_eq!(Json.unify(Uuid), Text);
        assert_eq!(Bool.unify(Float8), Text);
        assert_eq!(Bool.unify(Bool), Bool);
    }

    #[test]
    fn an_empty_coordinate_system_is_none() {
        assert_eq!(describe_crs(SpatialRef::new().unwrap(), "FlatGeobuf"), None);
        let known = describe_crs(SpatialRef::from_epsg(25833).unwrap(), "FlatGeobuf").unwrap();
        assert_eq!(known.to_string(), "EPSG:25833");
    }

    #[test]
    fn only_known_files_are_supported() {
        assert!(is_supported(Path::new("a/Roads.SHP")));
        assert!(is_supported(Path::new("a/db.gdb")));
        assert!(!is_supported(Path::new("a/roads.dbf")));
        assert!(!is_supported(Path::new("a/.roads.gpkg")));
        assert!(!is_supported(Path::new("roads")));
    }
}

//! Reads features and turns them into the binary format of the Postgres COPY command.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{CStr, c_int};
use std::sync::mpsc::SyncSender;

use anyhow::{Context, Result, anyhow, bail};
use gdal::vector::LayerAccess;
use gdal_sys::{OGRFeatureH, OGRGeometryH};

use crate::encoding::Encoding;
use crate::source::{Kind, Layer, last_gdal_error};

/// Rows are sent in pieces of about this size.
const CHUNK: usize = 1 << 20;

/// Where the value of a staged column comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    /// A field, by its position in the layer.
    Field(usize),
    /// The feature ID that the file keeps outside its fields.
    Fid,
    /// This layer does not have the column.
    Absent,
}

/// What to read from a layer.
pub struct Request<'a> {
    pub layer: &'a Layer,
    /// For each staged column, its origin in this layer and the type it is staged as.
    pub columns: Vec<(Origin, Kind)>,
    pub geometry: bool,
    /// Written into each geometry. 0 if the coordinate system has no code.
    pub srid: i32,
    /// The number of this layer among those loaded together.
    pub source: i32,
    /// The number of the first row.
    pub first_row: i64,
}

/// What was seen in the features.
#[derive(Default, Debug, Clone)]
pub struct Tally {
    pub rows: u64,
    /// Number of features per ISO geometry type code, such as 2 for LineString.
    pub geometry_types: BTreeMap<u32, u64>,
    pub curves: u64,
    /// For each staged column: values with a time zone, and values without.
    pub zones: Vec<(u64, u64)>,
    /// For each staged column: dates that do not exist, loaded as NULL.
    pub bad_dates: Vec<u64>,
}

impl Tally {
    pub fn merge(&mut self, other: &Tally) {
        self.rows += other.rows;
        self.curves += other.curves;
        for (ty, count) in &other.geometry_types {
            *self.geometry_types.entry(*ty).or_default() += count;
        }
        self.zones.resize(self.zones.len().max(other.zones.len()), (0, 0));
        for (a, b) in self.zones.iter_mut().zip(&other.zones) {
            *a = (a.0 + b.0, a.1 + b.1);
        }
        self.bad_dates.resize(self.bad_dates.len().max(other.bad_dates.len()), 0);
        for (a, b) in self.bad_dates.iter_mut().zip(&other.bad_dates) {
            *a += b;
        }
    }
}

/// The start of a binary COPY stream.
pub fn copy_header() -> Vec<u8> {
    let mut header = b"PGCOPY\n\xff\r\n\0".to_vec();
    header.extend_from_slice(&[0; 8]);
    header
}

/// The end of a binary COPY stream.
pub const COPY_TRAILER: [u8; 2] = (-1i16).to_be_bytes();

/// Reads all features of a layer and sends them as rows: number, source, columns, geometry.
///
/// Returns early without an error if the receiver is gone, because then the receiver has failed
/// and its error is the one that matters.
pub fn read(request: &Request, rows: &SyncSender<Vec<u8>>, mut progress: impl FnMut(u64)) -> Result<Tally> {
    let dataset = request.layer.open()?;
    let layer = dataset.layer_by_name(&request.layer.name)?;
    // SAFETY: the handle is used only while `dataset` is open, in this function.
    let handle = unsafe { layer.c_layer() };
    let label = request.layer.label();

    let mut tally = Tally {
        zones: vec![(0, 0); request.columns.len()],
        bad_dates: vec![0; request.columns.len()],
        ..Tally::default()
    };
    let fields = 2 + request.columns.len() + usize::from(request.geometry);
    let fields = i16::try_from(fields).map_err(|_| anyhow!("{label} has too many columns"))?;
    let mut out = Vec::with_capacity(CHUNK + CHUNK / 4);
    let mut reported = 0;

    loop {
        // SAFETY: the layer handle is valid, and the feature is owned by the guard below.
        let feature = unsafe {
            gdal_sys::CPLErrorReset();
            FeatureGuard(gdal_sys::OGR_L_GetNextFeature(handle))
        };
        // GDAL ends the loop the same way at the end of a file and at damaged data. Without this
        // check, the rest of a damaged file would look as if it had been deleted.
        if let Some(message) = last_gdal_error() {
            bail!("{label} cannot be read after feature {}: {message}", tally.rows);
        }
        if feature.0.is_null() {
            break;
        }

        let number = request.first_row + tally.rows as i64;
        out.extend_from_slice(&fields.to_be_bytes());
        put(&mut out, &number.to_be_bytes());
        put(&mut out, &request.source.to_be_bytes());
        for (i, (origin, kind)) in request.columns.iter().enumerate() {
            let value = Value { feature: feature.0, origin: *origin, kind: *kind };
            // SAFETY: the feature is valid until the end of this turn of the loop.
            unsafe { value.write(request.layer, &mut out, i, &mut tally) }.with_context(|| {
                let name = match origin {
                    Origin::Field(f) => &request.layer.fields[*f].name,
                    _ => "the feature ID",
                };
                format!("{label}, feature {}, column \"{name}\"", tally.rows + 1)
            })?;
        }
        if request.geometry {
            // SAFETY: as above. The geometry belongs to the feature.
            unsafe {
                let geometry = gdal_sys::OGR_F_GetGeometryRef(feature.0);
                write_geometry(geometry, request.srid, &mut out, &mut tally)
            }
            .with_context(|| format!("{label}, feature {}", tally.rows + 1))?;
        }
        tally.rows += 1;

        if out.len() >= CHUNK {
            progress(tally.rows - reported);
            reported = tally.rows;
            let full = std::mem::replace(&mut out, Vec::with_capacity(CHUNK + CHUNK / 4));
            if rows.send(full).is_err() {
                return Ok(tally);
            }
        }
    }
    progress(tally.rows - reported);
    if !out.is_empty() {
        let _ = rows.send(out);
    }
    Ok(tally)
}

struct FeatureGuard(OGRFeatureH);

impl Drop for FeatureGuard {
    fn drop(&mut self) {
        // SAFETY: the guard owns the feature, and destroying a null feature does nothing.
        unsafe { gdal_sys::OGR_F_Destroy(self.0) }
    }
}

/// Writes one value with its length in front.
fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn put_null(out: &mut Vec<u8>) {
    out.extend_from_slice(&(-1i32).to_be_bytes());
}

struct Value {
    feature: OGRFeatureH,
    origin: Origin,
    kind: Kind,
}

/// A date and time as GDAL gives it.
struct Moment {
    year: c_int,
    month: c_int,
    day: c_int,
    hour: c_int,
    minute: c_int,
    second: f32,
    zone: c_int,
}

impl Moment {
    /// Days since 2000-01-01, or None if there is no such date.
    fn days(&self) -> Option<i32> {
        days_since_2000(self.year, self.month, self.day)
    }

    /// Microseconds since midnight. GDAL keeps milliseconds.
    fn time(&self) -> i64 {
        let millis = (f64::from(self.second) * 1000.0).round() as i64;
        (i64::from(self.hour) * 3600 + i64::from(self.minute) * 60) * 1_000_000 + millis * 1000
    }

    /// The offset from UTC in minutes, if the value has one.
    fn offset(&self) -> Option<i64> {
        (self.zone > 1).then(|| i64::from(self.zone - 100) * 15)
    }

    /// Microseconds since 2000-01-01 in UTC. A value without a zone is taken as it is.
    fn timestamp(&self) -> Option<i64> {
        let days = i64::from(self.days()?);
        Some(days * 86_400_000_000 + self.time() - self.offset().unwrap_or(0) * 60_000_000)
    }
}

fn days_since_2000(year: i32, month: i32, day: i32) -> Option<i32> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let length = match month {
        2 => 28 + i32::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    // Postgres cannot store years below this.
    if day < 1 || day > length || year < -4712 {
        return None;
    }
    // Counts from 1 March, so that a leap day is the last day of its year.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 730_425)
}

impl Value {
    /// Writes the value in the format of its staged type.
    ///
    /// # Safety
    /// The feature must be valid, and a field origin must exist in it.
    unsafe fn write(&self, layer: &Layer, out: &mut Vec<u8>, column: usize, tally: &mut Tally) -> Result<()> {
        // SAFETY for this whole function: the caller guarantees the feature and the field index.
        // Pointers that GDAL returns stay valid until the feature is used again, and the values
        // are copied into `out` before that.
        let field = match self.origin {
            Origin::Absent => {
                put_null(out);
                return Ok(());
            }
            Origin::Fid => {
                let fid = unsafe { gdal_sys::OGR_F_GetFID(self.feature) };
                match self.kind {
                    Kind::Text => put(out, fid.to_string().as_bytes()),
                    Kind::Float8 => put(out, &(fid as f64).to_be_bytes()),
                    _ => put(out, &fid.to_be_bytes()),
                }
                return Ok(());
            }
            Origin::Field(field) => field,
        };
        let index = field as c_int;
        if unsafe { gdal_sys::OGR_F_IsFieldSetAndNotNull(self.feature, index) } == 0 {
            put_null(out);
            return Ok(());
        }

        match self.kind {
            Kind::Bool => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsInteger(self.feature, index) };
                put(out, &[u8::from(value != 0)]);
            }
            Kind::Int2 => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsInteger(self.feature, index) };
                let value = i16::try_from(value).map_err(|_| anyhow!("{value} is too large"))?;
                put(out, &value.to_be_bytes());
            }
            Kind::Int4 => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsInteger(self.feature, index) };
                put(out, &value.to_be_bytes());
            }
            Kind::Int8 => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsInteger64(self.feature, index) };
                put(out, &value.to_be_bytes());
            }
            Kind::Float4 => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsDouble(self.feature, index) };
                put(out, &(value as f32).to_be_bytes());
            }
            Kind::Float8 => {
                let value = unsafe { gdal_sys::OGR_F_GetFieldAsDouble(self.feature, index) };
                put(out, &value.to_be_bytes());
            }
            Kind::Text => match layer.fields[field].kind {
                // GDAL writes dates with slashes.
                Kind::Date | Kind::DateTime | Kind::Time => {
                    let text = iso_text(&unsafe { self.moment(index) }, layer.fields[field].kind);
                    put(out, text.as_bytes());
                }
                _ => put(out, unsafe { self.text(layer, index) }?.as_bytes()),
            },
            Kind::Json => {
                let text = unsafe { self.text(layer, index) }?;
                out.extend_from_slice(&(text.len() as i32 + 1).to_be_bytes());
                // The version of the binary format of jsonb.
                out.push(1);
                out.extend_from_slice(text.as_bytes());
            }
            Kind::Uuid => {
                let text = unsafe { self.text(layer, index) }?;
                let uuid = parse_uuid(&text).ok_or_else(|| anyhow!("\"{text}\" is not a UUID"))?;
                put(out, &uuid);
            }
            Kind::Date => match unsafe { self.moment(index) }.days() {
                Some(days) => put(out, &days.to_be_bytes()),
                None => {
                    tally.bad_dates[column] += 1;
                    put_null(out);
                }
            },
            Kind::Time => put(out, &unsafe { self.moment(index) }.time().to_be_bytes()),
            Kind::DateTime => {
                let moment = unsafe { self.moment(index) };
                match moment.timestamp() {
                    Some(micros) => {
                        // A date alone says nothing about time zones.
                        if layer.fields[field].kind == Kind::DateTime {
                            let zones = &mut tally.zones[column];
                            match moment.offset() {
                                Some(_) => zones.0 += 1,
                                None => zones.1 += 1,
                            }
                        }
                        put(out, &micros.to_be_bytes());
                    }
                    None => {
                        tally.bad_dates[column] += 1;
                        put_null(out);
                    }
                }
            }
            Kind::Bytes => {
                let mut length: c_int = 0;
                let bytes = unsafe { gdal_sys::OGR_F_GetFieldAsBinary(self.feature, index, &mut length) };
                put(out, unsafe { slice(bytes, length) });
            }
            Kind::TextArray => {
                let list = unsafe { gdal_sys::OGR_F_GetFieldAsStringList(self.feature, index) };
                let count = unsafe { gdal_sys::CSLCount(list.cast()) };
                let mut items = Vec::with_capacity(count as usize);
                for i in 0..count as usize {
                    let item = unsafe { CStr::from_ptr(*list.add(i)) };
                    items.push(decode(layer, item)?.as_bytes().to_vec());
                }
                put_array(out, 25, &items);
            }
            Kind::Int4Array | Kind::Int8Array => {
                let mut length: c_int = 0;
                // The staged type can be wider than the type in this file.
                let values: Vec<i64> = if layer.fields[field].kind == Kind::Int4Array {
                    let list =
                        unsafe { gdal_sys::OGR_F_GetFieldAsIntegerList(self.feature, index, &mut length) };
                    unsafe { slice(list, length) }.iter().map(|v| i64::from(*v)).collect()
                } else {
                    let list =
                        unsafe { gdal_sys::OGR_F_GetFieldAsInteger64List(self.feature, index, &mut length) };
                    unsafe { slice(list, length) }.to_vec()
                };
                if self.kind == Kind::Int4Array {
                    let items: Vec<_> = values.iter().map(|v| (*v as i32).to_be_bytes()).collect();
                    put_array(out, 23, &items);
                } else {
                    let items: Vec<_> = values.iter().map(|v| v.to_be_bytes()).collect();
                    put_array(out, 20, &items);
                }
            }
            Kind::Float8Array => {
                let mut length: c_int = 0;
                let list = unsafe { gdal_sys::OGR_F_GetFieldAsDoubleList(self.feature, index, &mut length) };
                let items: Vec<_> = unsafe { slice(list, length) }.iter().map(|v| v.to_be_bytes()).collect();
                put_array(out, 701, &items);
            }
        }
        Ok(())
    }

    /// # Safety
    /// As for [`Value::write`]. The text must be used before the feature is used again.
    unsafe fn text(&self, layer: &Layer, index: c_int) -> Result<Cow<'_, str>> {
        // SAFETY: GDAL returns a C string for a field that is set.
        decode(layer, unsafe { CStr::from_ptr(gdal_sys::OGR_F_GetFieldAsString(self.feature, index)) })
    }

    /// # Safety
    /// As for [`Value::write`].
    unsafe fn moment(&self, index: c_int) -> Moment {
        let mut m = Moment { year: 0, month: 0, day: 0, hour: 0, minute: 0, second: 0.0, zone: 0 };
        // SAFETY: all pointers are to fields of `m`.
        unsafe {
            gdal_sys::OGR_F_GetFieldAsDateTimeEx(
                self.feature,
                index,
                &mut m.year,
                &mut m.month,
                &mut m.day,
                &mut m.hour,
                &mut m.minute,
                &mut m.second,
                &mut m.zone,
            );
        }
        m
    }
}

fn iso_text(m: &Moment, kind: Kind) -> String {
    let date = format!("{:04}-{:02}-{:02}", m.year, m.month, m.day);
    let millis = (f64::from(m.second) * 1000.0).round() as i64;
    let mut time = format!("{:02}:{:02}:{:02}", m.hour, m.minute, millis / 1000);
    if millis % 1000 != 0 {
        time.push_str(&format!(".{:03}", millis % 1000));
    }
    match kind {
        Kind::Date => date,
        Kind::Time => time,
        _ => {
            let zone = match m.offset() {
                None => String::new(),
                Some(0) => "Z".into(),
                Some(o) => {
                    let sign = if o < 0 { '-' } else { '+' };
                    format!("{sign}{:02}:{:02}", o.abs() / 60, o.abs() % 60)
                }
            };
            format!("{date}T{time}{zone}")
        }
    }
}

/// A slice of GDAL's memory, which may be a null pointer if it is empty.
///
/// # Safety
/// A pointer that is not null must point to `length` values.
unsafe fn slice<'a, T>(pointer: *const T, length: c_int) -> &'a [T] {
    if pointer.is_null() || length <= 0 {
        return &[];
    }
    // SAFETY: the caller guarantees the length.
    unsafe { std::slice::from_raw_parts(pointer, length as usize) }
}

fn decode<'a>(layer: &Layer, text: &'a CStr) -> Result<Cow<'a, str>> {
    let encoding = layer.encoding.unwrap_or(Encoding::Utf8);
    encoding.decode(text.to_bytes()).ok_or_else(|| {
        let text = text.to_string_lossy();
        match (layer.is_shapefile(), layer.encoding) {
            (false, _) => anyhow!("the text \"{text}\" is not valid UTF-8"),
            (true, Some(encoding)) => anyhow!(
                "the text \"{text}\" is not in {encoding}, which the file says it uses. \
                 Name the right encoding with --encoding, such as --encoding CP1252"
            ),
            (true, None) => anyhow!(
                "the text \"{text}\" is not in UTF-8, and the file does not say which encoding it uses. \
                 Name it with --encoding, such as --encoding CP1252"
            ),
        }
    })
}

fn put_array(out: &mut Vec<u8>, element_type: u32, items: &[impl AsRef<[u8]>]) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&i32::from(!items.is_empty()).to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&element_type.to_be_bytes());
    if !items.is_empty() {
        out.extend_from_slice(&(items.len() as i32).to_be_bytes());
        out.extend_from_slice(&1i32.to_be_bytes());
    }
    for item in items {
        put(out, item.as_ref());
    }
    let length = (out.len() - start - 4) as i32;
    out[start..start + 4].copy_from_slice(&length.to_be_bytes());
}

fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|b| !matches!(b, b'-' | b'{' | b'}'))
        .map(|b| (b as char).to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    if digits.len() != 32 {
        return None;
    }
    Some(std::array::from_fn(|i| digits[2 * i] << 4 | digits[2 * i + 1]))
}

/// Marks in PostGIS's extended WKB that the coordinate system follows the type.
const EWKB_SRID: u32 = 0x2000_0000;

/// # Safety
/// `geometry` must be null or a valid geometry.
unsafe fn write_geometry(
    geometry: OGRGeometryH,
    srid: i32,
    out: &mut Vec<u8>,
    tally: &mut Tally,
) -> Result<()> {
    if geometry.is_null() {
        put_null(out);
        return Ok(());
    }
    // SAFETY: the caller guarantees the geometry. A converted geometry is destroyed here.
    unsafe {
        // Few programs can work with arcs, so they become short line segments.
        if gdal_sys::OGR_G_HasCurveGeometry(geometry, 1) != 0 {
            let linear = gdal_sys::OGR_G_GetLinearGeometry(geometry, 0.0, std::ptr::null_mut());
            if linear.is_null() {
                bail!("a curved geometry cannot be converted to line segments");
            }
            tally.curves += 1;
            let result = write_wkb(linear, srid, out, tally);
            gdal_sys::OGR_G_DestroyGeometry(linear);
            return result;
        }
        write_wkb(geometry, srid, out, tally)
    }
}

/// # Safety
/// `geometry` must be valid.
unsafe fn write_wkb(geometry: OGRGeometryH, srid: i32, out: &mut Vec<u8>, tally: &mut Tally) -> Result<()> {
    // SAFETY: the caller guarantees the geometry.
    let size = unsafe { gdal_sys::OGR_G_WkbSize(geometry) } as usize;
    let total = i32::try_from(size + 4).map_err(|_| anyhow!("the geometry is too large"))?;
    out.extend_from_slice(&total.to_be_bytes());
    // The coordinate system goes between the type and the rest, so GDAL's output is written four
    // bytes further on and its first five bytes are then moved to the front.
    let start = out.len();
    out.resize(start + size + 4, 0);
    // SAFETY: the buffer has room for `size` bytes after the first four.
    let error = unsafe {
        gdal_sys::OGR_G_ExportToIsoWkb(
            geometry,
            gdal_sys::OGRwkbByteOrder::wkbNDR,
            out.as_mut_ptr().add(start + 4),
        )
    };
    if error != gdal_sys::OGRErr::OGRERR_NONE {
        bail!("the geometry cannot be read");
    }
    let ty = u32::from_le_bytes(out[start + 5..start + 9].try_into().expect("four bytes"));
    *tally.geometry_types.entry(ty).or_default() += 1;
    out[start] = 1;
    out[start + 1..start + 5].copy_from_slice(&(ty | EWKB_SRID).to_le_bytes());
    out[start + 5..start + 9].copy_from_slice(&srid.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_match_the_calendar() {
        assert_eq!(days_since_2000(2000, 1, 1), Some(0));
        assert_eq!(days_since_2000(2000, 2, 29), Some(59));
        assert_eq!(days_since_2000(2000, 3, 1), Some(60));
        assert_eq!(days_since_2000(1999, 12, 31), Some(-1));
        assert_eq!(days_since_2000(1970, 1, 1), Some(-10957));
        assert_eq!(days_since_2000(2026, 12, 20), Some(9850));
        assert_eq!(days_since_2000(2023, 2, 29), None);
        assert_eq!(days_since_2000(2020, 0, 0), None);
    }

    #[test]
    fn timestamps_are_in_utc() {
        let noon = |zone| Moment { year: 2000, month: 1, day: 1, hour: 12, minute: 0, second: 0.5, zone };
        assert_eq!(noon(0).timestamp(), Some(43_200_500_000));
        assert_eq!(noon(100).timestamp(), Some(43_200_500_000));
        // UTC+1
        assert_eq!(noon(104).timestamp(), Some(39_600_500_000));
        assert_eq!(iso_text(&noon(104), Kind::DateTime), "2000-01-01T12:00:00.500+01:00");
        assert_eq!(iso_text(&noon(0), Kind::DateTime), "2000-01-01T12:00:00.500");
    }

    #[test]
    fn uuids_with_and_without_braces() {
        let plain = parse_uuid("6f1d5c8e-0a51-4c3c-9d3e-2f6a1b7c8d9e").unwrap();
        assert_eq!(parse_uuid("{6F1D5C8E-0A51-4C3C-9D3E-2F6A1B7C8D9E}"), Some(plain));
        assert_eq!(plain[0], 0x6f);
        assert_eq!(plain[15], 0x9e);
        assert_eq!(parse_uuid("6f1d5c8e"), None);
        assert_eq!(parse_uuid("not a uuid"), None);
    }
}

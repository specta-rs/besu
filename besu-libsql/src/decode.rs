use besu_core::{BitString, Cidr, Decode, Error, Geometry, Inet, Range, SqlInterval, Vector};
use libsql::Value as LibsqlValue;
// `fix` and `from_utc_datetime` are trait methods on `chrono`'s offsets.
use chrono::{Offset as _, TimeZone as _};

use crate::{Libsql, LibsqlError, LibsqlRow};

/// Take the next column, advancing the offset, or report the column that was missing.
fn column<'a>(
    row: &'a LibsqlRow,
    offset: &mut usize,
) -> Result<(usize, &'a LibsqlValue), LibsqlError> {
    let index = *offset;
    *offset += 1;
    row.value(index).map(|value| (index, value)).ok_or_else(|| {
        LibsqlError::Core(Error::decode(
            index,
            "the row has no column at this position",
        ))
    })
}

/// The `i64` SQLite reports for a value.
///
/// SQLite coerces: a real is truncated, text is read as a decimal prefix (with saturation),
/// and `NULL` is zero. That is exactly what `sqlite3_value_int64` does, so a value stored by
/// any Besu SQLite driver decodes the same here.
fn as_i64(value: &LibsqlValue) -> i64 {
    match value {
        LibsqlValue::Null => 0,
        LibsqlValue::Integer(value) => *value,
        LibsqlValue::Real(value) => *value as i64,
        LibsqlValue::Text(text) => int_prefix(text.as_bytes()),
        LibsqlValue::Blob(bytes) => int_prefix(bytes),
    }
}

fn int_prefix(bytes: &[u8]) -> i64 {
    let mut index = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    let negative = match bytes.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };

    let mut value: i128 = 0;
    let mut digits = 0;
    while let Some(digit) = bytes.get(index).filter(|byte| byte.is_ascii_digit()) {
        // Stop growing once the value is already too large for an `i64`; the final clamp
        // saturates it the way SQLite does. This keeps a million-digit input from overflowing
        // the accumulator.
        if value <= i64::MAX as i128 {
            value = value * 10 + i128::from(digit - b'0');
        }
        digits += 1;
        index += 1;
    }

    if digits == 0 {
        return 0;
    }
    let value = if negative { -value } else { value };
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// The `f64` SQLite reports for a value.
fn as_f64(value: &LibsqlValue) -> f64 {
    match value {
        LibsqlValue::Null => 0.0,
        LibsqlValue::Integer(value) => *value as f64,
        LibsqlValue::Real(value) => *value,
        LibsqlValue::Text(text) => float_prefix(text),
        LibsqlValue::Blob(bytes) => std::str::from_utf8(bytes)
            .ok()
            .map(float_prefix)
            .unwrap_or(0.0),
    }
}

fn float_prefix(text: &str) -> f64 {
    let bytes = text.as_bytes();
    let mut start = 0;
    while bytes.get(start).is_some_and(u8::is_ascii_whitespace) {
        start += 1;
    }
    let mut index = start;
    if matches!(bytes.get(index), Some(b'+') | Some(b'-')) {
        index += 1;
    }
    let mut digits = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
        digits += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0.0;
    }
    let mantissa_end = index;
    if matches!(bytes.get(index), Some(b'e') | Some(b'E')) {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+') | Some(b'-')) {
            exponent += 1;
        }
        let exponent_start = exponent;
        while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            exponent += 1;
        }
        index = if exponent > exponent_start {
            exponent
        } else {
            mantissa_end
        };
    }
    text[start..index].parse().unwrap_or(0.0)
}

/// The text SQLite reports for a value, which is what `Decode<String>` reads.
fn as_text(value: &LibsqlValue, index: usize) -> Result<String, LibsqlError> {
    match value {
        LibsqlValue::Null => Ok(String::new()),
        LibsqlValue::Integer(value) => Ok(value.to_string()),
        LibsqlValue::Real(value) => Ok(real_text(*value)),
        LibsqlValue::Text(text) => Ok(text.clone()),
        LibsqlValue::Blob(bytes) => String::from_utf8(bytes.clone()).map_err(|_| {
            LibsqlError::Core(Error::decode(index, "the libSQL blob is not valid UTF-8"))
        }),
    }
}

/// Format a real the way SQLite's text conversion does for the common cases.
fn real_text(value: f64) -> String {
    if value.is_finite() && value == value.trunc() && value.abs() < 1e15 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

/// The bytes SQLite reports for a value, which is what `Decode<Vec<u8>>` reads.
fn as_bytes(value: &LibsqlValue) -> Vec<u8> {
    match value {
        LibsqlValue::Null => Vec::new(),
        LibsqlValue::Integer(value) => value.to_string().into_bytes(),
        LibsqlValue::Real(value) => real_text(*value).into_bytes(),
        LibsqlValue::Text(text) => text.as_bytes().to_vec(),
        LibsqlValue::Blob(bytes) => bytes.clone(),
    }
}

macro_rules! impl_decode_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Decode<Libsql> for $ty {
                fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
                    let (index, value) = column(row, offset)?;
                    <$ty>::try_from(as_i64(value)).map_err(|_| {
                        LibsqlError::Core(Error::decode(
                            index,
                            concat!("a SQLite integer is out of range for ", stringify!($ty)),
                        ))
                    })
                }
            }
        )*
    };
}

impl_decode_int!(i8, i16, i32, u8, u16, u32);

impl Decode<Libsql> for i64 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (_, value) = column(row, offset)?;
        Ok(as_i64(value))
    }
}

impl Decode<Libsql> for bool {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (_, value) = column(row, offset)?;
        Ok(as_i64(value) != 0)
    }
}

impl Decode<Libsql> for f64 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (_, value) = column(row, offset)?;
        Ok(as_f64(value))
    }
}

impl Decode<Libsql> for f32 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (_, value) = column(row, offset)?;
        Ok(as_f64(value) as f32)
    }
}

impl Decode<Libsql> for String {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        as_text(value, index)
    }
}

impl Decode<Libsql> for Vec<u8> {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (_, value) = column(row, offset)?;
        Ok(as_bytes(value))
    }
}

impl Decode<Libsql> for uuid::Uuid {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        Self::from_slice(&as_bytes(value))
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for u64 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        u64::try_from(as_i64(value)).map_err(|_| {
            LibsqlError::Core(Error::decode(
                index,
                "a negative SQLite integer cannot be decoded as u64",
            ))
        })
    }
}

/// Decode a 128-bit integer stored in a `TEXT` column as its decimal digits.
///
/// An integer storage class is accepted too, so a hand-written `SELECT` that happens to
/// produce one still decodes.
fn decode_128<T>(row: &LibsqlRow, offset: &mut usize, what: &str) -> Result<T, LibsqlError>
where
    T: TryFrom<i64> + core::str::FromStr,
{
    let (index, value) = column(row, offset)?;
    if let Ok(text) = as_text(value, index) {
        return text.trim().parse().map_err(|_| {
            LibsqlError::Core(Error::decode(
                index,
                format!("the value is not a valid {what}"),
            ))
        });
    }

    T::try_from(as_i64(value)).map_err(|_| {
        LibsqlError::Core(Error::decode(
            index,
            format!("a SQLite integer is out of range for {what}"),
        ))
    })
}

impl Decode<Libsql> for u128 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        decode_128(row, offset, "u128")
    }
}

impl Decode<Libsql> for i128 {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        decode_128(row, offset, "i128")
    }
}

impl Decode<Libsql> for serde_json::Value {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        serde_json::from_str(&text)
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for SqlInterval {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        text.trim()
            .parse()
            .map_err(|err: besu_core::ParseValueError| {
                LibsqlError::Core(Error::decode(index, err.to_string()))
            })
    }
}

impl Decode<Libsql> for Inet {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        Self::new(text.trim())
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for Cidr {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        Self::new(text.trim())
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for BitString {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        Self::new(text.trim())
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl<T> Decode<Libsql> for Range<T>
where
    T: core::str::FromStr,
{
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        Range::parse_with(text.trim(), str::parse::<T>)
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for Geometry {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        Self::from_ewkb(as_bytes(value))
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for Vector {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        text.trim()
            .parse()
            .map_err(|err: besu_core::ParseValueError| {
                LibsqlError::Core(Error::decode(index, err.to_string()))
            })
    }
}

impl Decode<Libsql> for chrono::NaiveDate {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;
        Self::parse_from_str(&text, "%F")
            .map_err(|err| LibsqlError::Core(Error::decode(index, err.to_string())))
    }
}

impl Decode<Libsql> for chrono::NaiveTime {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        let text = as_text(value, index)?;

        // The same spellings the SQLite drivers accept, most likely first.
        const FORMATS: &[&str] = &["%T.f", "%T%.f", "%R", "%RZ", "%T%.fZ", "%R%:z", "%T%.f%:z"];
        for format in FORMATS {
            if let Ok(time) = Self::parse_from_str(&text, format) {
                return Ok(time);
            }
        }

        Err(LibsqlError::Core(Error::decode(
            index,
            format!("invalid time: {text}"),
        )))
    }
}

impl Decode<Libsql> for chrono::NaiveDateTime {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        decode_datetime(value, index).map(|datetime| datetime.naive_local())
    }
}

impl Decode<Libsql> for chrono::DateTime<chrono::Utc> {
    fn decode(row: &LibsqlRow, offset: &mut usize) -> Result<Self, LibsqlError> {
        let (index, value) = column(row, offset)?;
        decode_datetime(value, index)
            .map(|datetime| chrono::Utc.from_utc_datetime(&datetime.naive_utc()))
    }
}

/// Read a timestamp from whichever storage class the column produced.
///
/// The SQLite drivers accept text in a list of date/time spellings, an integer Unix timestamp
/// and a real Julian day; this accepts the same three so a file written by another driver
/// reads back identically.
fn decode_datetime(
    value: &LibsqlValue,
    index: usize,
) -> Result<chrono::DateTime<chrono::FixedOffset>, LibsqlError> {
    let parsed = match value {
        LibsqlValue::Text(_) => {
            let text = as_text(value, index)?;
            parse_datetime(&text)
        }
        LibsqlValue::Integer(timestamp) => chrono::DateTime::from_timestamp(*timestamp, 0)
            .map(|datetime| chrono::Utc.fix().from_utc_datetime(&datetime.naive_utc())),
        LibsqlValue::Real(julian) => decode_julian(*julian),
        LibsqlValue::Null => None,
        LibsqlValue::Blob(_) => {
            let text = as_text(value, index)?;
            parse_datetime(&text)
        }
    };

    parsed.ok_or_else(|| {
        LibsqlError::Core(Error::decode(
            index,
            format!(
                "invalid datetime: {}",
                as_text(value, index).unwrap_or_default()
            ),
        ))
    })
}

fn parse_datetime(text: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    if let Ok(datetime) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(datetime);
    }

    const FORMATS: &[&str] = &[
        "%F %T%.f",
        "%F %R",
        "%F %RZ",
        "%F %R%:z",
        "%F %T%.fZ",
        "%F %T%.f%:z",
        "%FT%R",
        "%FT%RZ",
        "%FT%R%:z",
        "%FT%T%.f",
        "%FT%T%.fZ",
        "%FT%T%.f%:z",
    ];
    for format in FORMATS {
        if let Ok(datetime) = chrono::DateTime::parse_from_str(text, format) {
            return Some(datetime);
        }
        if let Ok(datetime) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return Some(chrono::Utc.fix().from_utc_datetime(&datetime));
        }
    }

    None
}

fn decode_julian(value: f64) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let epoch_in_julian_days = 2_440_587.5;
    let seconds_in_day = 86_400.0;
    let timestamp = (value - epoch_in_julian_days) * seconds_in_day;
    if !timestamp.is_finite() {
        return None;
    }

    // Chrono expects the fractional nanoseconds to be measured from the whole second below.
    let seconds = timestamp.floor();
    let nanos = ((timestamp - seconds) * 1e9) as u32;
    let seconds = seconds as i64;
    chrono::DateTime::from_timestamp(seconds, nanos)
        .map(|datetime| chrono::Utc.fix().from_utc_datetime(&datetime.naive_utc()))
}

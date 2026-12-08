use std::fmt;

use besu_core::{Error, Sql, Value};
use libsql::{Value as LibsqlValue, params::Params};

use crate::{LibsqlError, SQLite};

/// Format a value into a `String` that already has room for the whole result.
///
/// chrono's `Display` for a `DelayedFormat` renders into a fresh `String` and then copies that
/// into the formatter, which costs a date three allocations. `write_to` writes into a buffer of
/// the right size instead, so it costs one. The format strings are the ones the SQLite driver
/// uses, so a file written by one reads back through the other.
fn text(capacity: usize, write: impl FnOnce(&mut String) -> fmt::Result) -> String {
    let mut out = String::with_capacity(capacity);
    // Writing into a `String` cannot fail; ignoring the `fmt::Result` rather than `expect`-ing
    // keeps this crate free of panic paths, which is a workspace-wide rule.
    let _ = write(&mut out);
    out
}

/// Encode a statement's parameters into owned libSQL values.
///
/// Each [`Value`] is encoded exactly once. The mapping mirrors `besu-sqlite`: libSQL has no
/// integer wider than `i64`, no decimal, interval, address, bit-string, range, spatial or
/// vector type, so every one of those is its exact text (or, for a spatial value, its EWKB
/// bytes).
pub(crate) fn arguments(sql: &Sql<SQLite>) -> Result<Params, LibsqlError> {
    let mut params = Vec::with_capacity(sql.args().len());
    for value in sql.args() {
        params.push(match value {
            Value::Null => LibsqlValue::Null,
            Value::Bool(v) => LibsqlValue::Integer(i64::from(*v)),
            Value::Int(v) => LibsqlValue::Integer(*v),
            // The dialect already rejects a `u64` above `i64::MAX`; this keeps the same
            // saturation the SQLite driver applies if a hand-built `Sql` gets past it.
            Value::UInt(v) => LibsqlValue::Integer(i64::try_from(*v).unwrap_or(i64::MAX)),
            // A 128-bit column is declared `TEXT`, because SQLite has no integer that wide.
            Value::UInt128(v) => LibsqlValue::Text(v.to_string()),
            Value::Int128(v) => LibsqlValue::Text(v.to_string()),
            Value::Float(v) => LibsqlValue::Real(*v),
            Value::Text(v) | Value::EnumLabel(v) | Value::Decimal(v) => {
                LibsqlValue::Text(v.clone())
            }
            Value::Bytes(v) => LibsqlValue::Blob(v.clone()),
            Value::Uuid(v) => LibsqlValue::Blob(v.as_bytes().to_vec()),
            Value::Date(v) => LibsqlValue::Text(text(16, |out| v.format("%F").write_to(out))),
            Value::Time(v) => LibsqlValue::Text(text(16, |out| v.format("%T%.f").write_to(out))),
            Value::Timestamp(v) => {
                LibsqlValue::Text(text(32, |out| v.format("%F %T%.f").write_to(out)))
            }
            Value::TimestampTz(v) => {
                LibsqlValue::Text(v.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false))
            }
            // Binding `NULL` or an empty string would turn a programming mistake into a
            // missing value, so bytes that are not UTF-8 fail before the statement runs.
            Value::Json(v) => LibsqlValue::Text(
                std::str::from_utf8(v)
                    .map_err(|_| {
                        LibsqlError::Core(Error::encode(
                            value.display(),
                            "the JSON value is not valid UTF-8",
                        ))
                    })?
                    .to_owned(),
            ),
            Value::Interval(v) => LibsqlValue::Text(v.to_string()),
            Value::Inet(v) => LibsqlValue::Text(v.as_str().to_owned()),
            Value::Cidr(v) => LibsqlValue::Text(v.as_str().to_owned()),
            Value::Bit(v) => LibsqlValue::Text(v.as_str().to_owned()),
            Value::Range { range, .. } => LibsqlValue::Text(Value::range_text(range)),
            Value::Geometry(v) => LibsqlValue::Blob(v.ewkb().to_vec()),
            Value::Vector(v) => LibsqlValue::Text(v.to_string()),
            Value::Array { .. } => {
                return Err(LibsqlError::Core(Error::encode(
                    value.display(),
                    "`libsql` has no array type; store the elements as JSON instead",
                )));
            }
            // `Value` is `#[non_exhaustive]`: a future variant fails loudly rather than
            // silently becoming `NULL`.
            _ => {
                return Err(LibsqlError::Core(Error::encode(
                    value.display(),
                    "this driver does not know how to bind this value",
                )));
            }
        });
    }
    Ok(Params::Positional(params))
}

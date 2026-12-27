//! Result values from either engine, normalized so equal answers compare equal: every number is a
//! double, except integers too large for one, and lists compare as multisets because aggregation order is
//! unspecified.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Num(#[serde(with = "crate::ast::float_text")] f64),
    /// An integer a double cannot hold exactly; smaller ones are `Num`. Built with `Val::int`.
    Big(i128),
    Str(String),
    List(Vec<Val>),
    Map(Vec<(String, Val)>),
    Other(String),
}

impl Val {
    /// A canonical text for sorting and comparison. Numbers agree to seven significant digits, because Neo4j's
    /// JSON rounds doubles.
    pub fn key(&self) -> String {
        match self {
            Val::Null => "null".to_string(),
            Val::Bool(value) => value.to_string(),
            Val::Num(value) => {
                if value.is_nan() {
                    "nan".to_string()
                } else if value.is_infinite() {
                    if *value > 0.0 { "inf" } else { "-inf" }.to_string()
                } else if value.fract() == 0.0 && value.abs() < 1e15 {
                    format!("{}", *value as i64)
                } else {
                    format!("{:.6e}", value)
                }
            }
            Val::Big(value) => value.to_string(),
            Val::Str(value) => format!("{value:?}"),
            Val::List(items) => {
                let mut keys: Vec<String> = items.iter().map(Val::key).collect();
                keys.sort();
                format!("[{}]", keys.join(","))
            }
            Val::Map(fields) => {
                let mut keys: Vec<String> = fields.iter().map(|(name, value)| format!("{name}:{}", value.key())).collect();
                keys.sort();
                format!("{{{}}}", keys.join(","))
            }
            Val::Other(text) => format!("<{text}>"),
        }
    }

    /// An integer: a double where that is exact.
    pub fn int(value: i128) -> Val {
        if value.unsigned_abs() < 1_000_000_000_000_000 { Val::Num(value as f64) } else { Val::Big(value) }
    }

    /// The value if it is a whole number whose sums are exact.
    pub fn as_int(&self) -> Option<i128> {
        match self {
            Val::Num(value) if value.fract() == 0.0 && value.abs() < 1e15 => Some(*value as i128),
            Val::Big(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Num(value) => Some(*value),
            Val::Big(value) => Some(*value as f64),
            _ => None,
        }
    }

    /// Whether two values are equal but for rounding in the last of seven digits, which keys alone can split:
    /// 1.2345675 and the double just below it have different keys.
    fn close(&self, other: &Val) -> bool {
        match (self, other) {
            // Two exact integers differ by any amount or not at all.
            (Val::Big(a), Val::Big(b)) => a == b,
            (Val::Num(a), Val::Num(b)) if a.fract() == 0.0 && b.fract() == 0.0 => a == b,
            (Val::Num(_) | Val::Big(_), Val::Num(_) | Val::Big(_)) => {
                let (a, b) = (self.as_f64().unwrap(), other.as_f64().unwrap());
                a == b || (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1e-9)
            }
            (Val::List(a), Val::List(b)) => {
                a.len() == b.len() && {
                    let sorted = |items: &[Val]| {
                        let mut items = items.to_vec();
                        items.sort_by(Val::order);
                        items
                    };
                    sorted(a).iter().zip(&sorted(b)).all(|(a, b)| a.close(b))
                }
            }
            (Val::Map(a), Val::Map(b)) => {
                a.len() == b.len() && a.iter().all(|(name, value)| b.iter().any(|(other, against)| other == name && value.close(against)))
            }
            _ => self.key() == other.key(),
        }
    }

    /// A total order in which close numbers are neighbours, as their texts are not.
    pub fn order(&self, other: &Val) -> std::cmp::Ordering {
        match (self.as_f64(), other.as_f64()) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            // By characters, as engines order text; a key has quotes and escapes that sort elsewhere.
            _ => match (self, other) {
                (Val::Str(a), Val::Str(b)) => a.cmp(b),
                _ => self.key().cmp(&other.key()),
            },
        }
    }

    /// A node as engines agree on it: its labels and the properties it has, without engine-internal ids.
    pub fn node(labels: Vec<String>, properties: Vec<(String, Val)>) -> Val {
        let mut labels: Vec<Val> = labels.into_iter().map(|label| Val::Str(label.to_lowercase())).collect();
        labels.sort_by_key(Val::key);
        let properties = properties.into_iter().filter(|(_, value)| *value != Val::Null).collect();
        Val::Map(vec![("labels".to_string(), Val::List(labels)), ("properties".to_string(), Val::Map(properties))])
    }

    pub fn relationship(label: &str, properties: Vec<(String, Val)>) -> Val {
        let properties = properties.into_iter().filter(|(_, value)| *value != Val::Null).collect();
        Val::Map(vec![("type".to_string(), Val::Str(label.to_lowercase())), ("properties".to_string(), Val::Map(properties))])
    }

    /// A path by its relationships: engines disagree on whether a path value lists its end nodes.
    pub fn path(relationships: Vec<Val>) -> Val {
        Val::Map(vec![("path".to_string(), Val::List(relationships))])
    }

    fn json_element(fields: &serde_json::Map<String, serde_json::Value>) -> Option<Val> {
        fields.get("elementId")?;
        let properties = fields
            .get("properties")
            .and_then(|properties| properties.as_object())
            .map(|properties| properties.iter().map(|(name, value)| (name.clone(), Val::from_json(value))).collect())
            .unwrap_or_default();
        if let Some(labels) = fields.get("labels").and_then(|labels| labels.as_array()) {
            return Some(Val::node(labels.iter().filter_map(|label| label.as_str().map(String::from)).collect(), properties));
        }
        let label = fields.get("type").and_then(|label| label.as_str())?;
        Some(Val::relationship(label, properties))
    }

    pub fn from_json(value: &serde_json::Value) -> Val {
        // Neo4j writes nodes and relationships as objects with an elementId, and a path as a list of them.
        if let serde_json::Value::Object(fields) = value
            && let Some(element) = Val::json_element(fields)
        {
            return element;
        }
        if let serde_json::Value::Array(items) = value
            && !items.is_empty()
            && items.iter().all(|item| item.get("elementId").is_some())
        {
            let relationships = items.iter().filter(|item| item.get("type").is_some()).map(Val::from_json).collect();
            return Val::path(relationships);
        }
        match value {
            serde_json::Value::Null => Val::Null,
            serde_json::Value::Bool(value) => Val::Bool(*value),
            serde_json::Value::Number(number) => match number.as_i64() {
                Some(value) => Val::int(value as i128),
                None => Val::Num(number.as_f64().unwrap_or(f64::NAN)),
            },
            // Neo4j writes temporal values as ISO 8601 text,
            // and the doubles JSON has no numbers for by their names.
            serde_json::Value::String(text) if matches!(text.as_str(), "NaN" | "Infinity" | "-Infinity") => Val::Num(text.parse().unwrap_or(f64::NAN)),
            serde_json::Value::String(text) => Val::Str(canonical_temporal(text).unwrap_or_else(|| text.clone())),
            serde_json::Value::Array(items) => Val::List(items.iter().map(Val::from_json).collect()),
            serde_json::Value::Object(fields) => Val::Map(fields.iter().map(|(name, value)| (name.clone(), Val::from_json(value))).collect()),
        }
    }

    #[cfg(feature = "duckgql")]
    pub fn from_duckdb(value: duckdb::types::Value) -> Val {
        use duckdb::types::Value as D;
        match value {
            D::Null => Val::Null,
            D::Boolean(value) => Val::Bool(value),
            D::TinyInt(value) => Val::Num(value as f64),
            D::SmallInt(value) => Val::Num(value as f64),
            D::Int(value) => Val::Num(value as f64),
            D::BigInt(value) => Val::int(value as i128),
            D::HugeInt(value) => Val::int(value),
            D::UTinyInt(value) => Val::Num(value as f64),
            D::USmallInt(value) => Val::Num(value as f64),
            D::UInt(value) => Val::Num(value as f64),
            D::UBigInt(value) => Val::int(value as i128),
            D::Float(value) => Val::Num(value as f64),
            D::Double(value) => Val::Num(value),
            D::Decimal(value) => Val::Num(value.to_string().parse().unwrap_or(f64::NAN)),
            D::Text(text) => Val::Str(text),
            D::Date32(days) => {
                let epoch = time::Date::from_calendar_date(1970, time::Month::January, 1).unwrap();
                Val::Str(date_text(epoch + time::Duration::days(days as i64)))
            }
            D::Timestamp(unit, value) => {
                let nanos = match unit {
                    duckdb::types::TimeUnit::Second => value as i128 * 1_000_000_000,
                    duckdb::types::TimeUnit::Millisecond => value as i128 * 1_000_000,
                    duckdb::types::TimeUnit::Microsecond => value as i128 * 1_000,
                    duckdb::types::TimeUnit::Nanosecond => value as i128,
                };
                match time::OffsetDateTime::from_unix_timestamp_nanos(nanos) {
                    Ok(value) => Val::Str(datetime_text(value)),
                    Err(_) => Val::Other(format!("timestamp {value}")),
                }
            }
            D::List(items) | D::Array(items) => Val::List(items.into_iter().map(Val::from_duckdb).collect()),
            D::Struct(fields) => {
                let fields: Vec<(String, Val)> = fields.iter().map(|(name, value)| (name.clone(), Val::from_duckdb(value.clone()))).collect();
                // DuckGQL returns a node or an edge as a struct with its id, labels, and properties.
                let get = |key: &str| fields.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone());
                let properties =
                    || fields.iter().filter(|(name, _)| !name.starts_with("__gql") && name != "vertex_id" && name != "edge_id").cloned().collect::<Vec<_>>();
                if get("vertex_id").is_some() {
                    let labels = match get("__gql_labels") {
                        Some(Val::Str(labels)) => labels.split(';').filter(|label| !label.is_empty()).map(String::from).collect(),
                        Some(Val::List(labels)) => {
                            labels.iter().filter_map(|label| if let Val::Str(label) = label { Some(label.clone()) } else { None }).collect()
                        }
                        _ => Vec::new(),
                    };
                    Val::node(labels, properties())
                } else if get("edge_id").is_some() {
                    let label = match get("__gql_type") {
                        Some(Val::Str(label)) => label,
                        _ => String::new(),
                    };
                    Val::relationship(&label, properties())
                } else {
                    Val::Map(fields)
                }
            }
            other => Val::Other(format!("{other:?}")),
        }
    }
}

pub type Row = Vec<Val>;

/// A date as engines agree on it: `YYYY-MM-DD`.
pub fn date_text(date: time::Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month() as u8, date.day())
}

/// A datetime as engines agree on it: in UTC when it is zoned, as `YYYY-MM-DDTHH:MM:SS`, with a fraction only
/// when it is not zero.
pub fn datetime_text(value: time::OffsetDateTime) -> String {
    let value = value.to_offset(time::UtcOffset::UTC);
    let mut text = format!("{}T{:02}:{:02}:{:02}", date_text(value.date()), value.hour(), value.minute(), value.second());
    let nanos = value.nanosecond();
    if nanos != 0 {
        let fraction = format!("{nanos:09}");
        text.push('.');
        text.push_str(fraction.trim_end_matches('0'));
    }
    text
}

/// Reads an ISO 8601 date or datetime, with an optional offset, into the shared form; None for other text.
pub fn canonical_temporal(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' || !text[..4].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i32 = text[..4].parse().ok()?;
    let month: u8 = text[5..7].parse().ok()?;
    let day: u8 = text[8..10].parse().ok()?;
    let date = time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()?;
    if text.len() == 10 {
        return Some(date_text(date));
    }
    let rest = &text[10..];
    let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
    // The clock, then an optional fraction, then an optional zone.
    let zone_at = rest.find(['Z', '+']).or_else(|| rest.rfind('-')).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(zone_at);
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let parts: Vec<&str> = clock.split(':').collect();
    let hour: u8 = parts.first()?.trim().parse().ok()?;
    let minute: u8 = parts.get(1).map(|part| part.parse().ok()).unwrap_or(Some(0))?;
    let second: u8 = parts.get(2).map(|part| part.parse().ok()).unwrap_or(Some(0))?;
    let nanos: u32 = if fraction.is_empty() { 0 } else { format!("{:0<9}", &fraction[..fraction.len().min(9)]).parse().ok()? };
    let wall = time::PrimitiveDateTime::new(date, time::Time::from_hms_nano(hour, minute, second, nanos).ok()?);
    let offset = match zone.trim() {
        "" | "Z" => time::UtcOffset::UTC,
        zone => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let digits: Vec<i8> = zone[1..].split(':').filter_map(|part| part.parse().ok()).collect();
            let (hours, minutes) = (digits.first().copied().unwrap_or(0), digits.get(1).copied().unwrap_or(0));
            time::UtcOffset::from_hms(sign * hours, sign * minutes, 0).ok()?
        }
    };
    Some(datetime_text(wall.assume_offset(offset)))
}

/// Rows as a sorted list of keys, so two results compare as multisets.
pub fn multiset(rows: &[Row]) -> Vec<String> {
    let mut keys: Vec<String> = rows.iter().map(|row| row.iter().map(Val::key).collect::<Vec<_>>().join(" | ")).collect();
    keys.sort();
    keys
}

fn close_rows(left: &Row, right: &Row) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| a.close(b))
}

/// Whether two results are the same answer: row for row when `ordered`, else as multisets.
pub fn same_rows(left: &[Row], right: &[Row], ordered: bool) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if ordered {
        return sequence(left) == sequence(right) || left.iter().zip(right).all(|(a, b)| close_rows(a, b));
    }
    if multiset(left) == multiset(right) {
        return true;
    }
    let sorted = |rows: &[Row]| {
        let mut rows = rows.to_vec();
        rows.sort_by(|a, b| a.iter().zip(b).map(|(x, y)| x.order(y)).find(|order| order.is_ne()).unwrap_or(std::cmp::Ordering::Equal));
        rows
    };
    sorted(left).iter().zip(&sorted(right)).all(|(a, b)| close_rows(a, b))
}

/// Whether every row of `part` is in `whole` at least as often.
pub fn contained(part: &[Row], whole: &[Row]) -> bool {
    let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for key in multiset(whole) {
        *counts.entry(key).or_default() += 1;
    }
    multiset(part).into_iter().all(|key| {
        let left = counts.entry(key).or_default();
        *left -= 1;
        *left >= 0
    })
}

pub fn sequence(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|row| row.iter().map(Val::key).collect::<Vec<_>>().join(" | ")).collect()
}

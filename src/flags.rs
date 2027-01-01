//! Flag model: names, types, value checks, and the text formats shared with
//! the original FastFlag Manager.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Full names of the flags known when this version was made.
pub const BUNDLED_NAMES: &str = include_str!("../data/flags.txt");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Type {
    Bool,
    Int,
    Float,
    #[default]
    String,
}

impl Type {
    pub fn name(self) -> &'static str {
        match self {
            Type::Bool => "bool",
            Type::Int => "int",
            Type::Float => "float",
            Type::String => "string",
        }
    }
}

pub const PREFIXES: [(&str, Type); 15] = [
    ("DFString", Type::String),
    ("SFString", Type::String),
    ("FString", Type::String),
    ("DFFloat", Type::Float),
    ("SFFloat", Type::Float),
    ("FFloat", Type::Float),
    ("DFFlag", Type::Bool),
    ("SFFlag", Type::Bool),
    ("GFFlag", Type::Bool),
    ("FFlag", Type::Bool),
    ("DFInt", Type::Int),
    ("SFInt", Type::Int),
    ("FInt", Type::Int),
    ("DFLog", Type::Int),
    ("FLog", Type::Int),
];

/// Splits "DFIntFoo" into ("DFInt", Int, "Foo").
pub fn split_name(name: &str) -> Option<(&'static str, Type, &str)> {
    PREFIXES
        .iter()
        .find_map(|(p, t)| name.strip_prefix(p).map(|rest| (*p, *t, rest)))
}

/// The name without its prefix, as the client registers it.
pub fn bare(name: &str) -> &str {
    split_name(name).map_or(name, |(_, _, rest)| rest)
}

pub fn infer_type(name: &str, value: &str) -> Type {
    if let Some((_, t, _)) = split_name(name) {
        return t;
    }
    let v = value.trim();
    if ["true", "false", "yes", "no"].contains(&v.to_ascii_lowercase().as_str()) {
        Type::Bool
    } else if v.parse::<i64>().is_ok() {
        Type::Int
    } else if v.contains('.') && v.parse::<f64>().is_ok() {
        Type::Float
    } else {
        Type::String
    }
}

pub fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Checks a value against the type its flag needs.
pub fn validate(name: &str, kind: Type, value: &str) -> Result<(), String> {
    let v = value.trim();
    match kind {
        Type::Bool if !["true", "false"].contains(&v.to_ascii_lowercase().as_str()) => {
            Err(format!("{name} needs true or false, got \"{value}\""))
        }
        Type::Int if v.parse::<i32>().is_err() => {
            Err(format!("{name} needs a whole number, got \"{value}\""))
        }
        Type::Float if v.parse::<f64>().is_err() => {
            Err(format!("{name} needs a number, got \"{value}\""))
        }
        _ => Ok(()),
    }
}

/// Whether two values mean the same for a type ("True" == "true").
pub fn same_value(kind: Type, a: &str, b: &str) -> bool {
    let num = |s: &str| s.trim().parse::<f64>().ok();
    match kind {
        Type::Bool => parse_bool(a).is_some() && parse_bool(a) == parse_bool(b),
        Type::Int | Type::Float => match (num(a), num(b)) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-4,
            _ => a == b,
        },
        Type::String => a == b,
    }
}

/// Outcome of the last apply, shown per flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    /// Written to memory and read back.
    Live,
    /// Only in the runtime's flag file; takes effect at the next launch.
    FileOnly,
    /// The running client has no such native flag.
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Flag {
    pub name: String,
    pub value: String,
    #[serde(rename = "type")]
    pub kind: Type,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_value: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unapply_bind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycle_states: Vec<String>,
    #[serde(skip)]
    pub status: Status,
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

impl Flag {
    pub fn new(name: &str, value: &str) -> Flag {
        let name = heal_name(name);
        Flag {
            kind: infer_type(&name, value),
            name,
            value: value.to_string(),
            enabled: true,
            ..Default::default()
        }
    }

    /// Lenient reader for our own files and for everything upstream writes.
    pub fn from_json(v: &Value) -> Option<Flag> {
        let name = v.get("name")?.as_str()?.trim();
        if name.is_empty() {
            return None;
        }
        let str_of = |k: &str| v.get(k).and_then(text).unwrap_or_default();
        let mut flag = Flag::new(name, &v.get("value").and_then(text)?);
        if split_name(&flag.name).is_none()
            && let Some(kind) = v
                .get("type")
                .and_then(|t| serde_json::from_value(t.clone()).ok())
        {
            flag.kind = kind;
        }
        flag.enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        flag.original_value = v.get("original_value").and_then(text);
        flag.bind = str_of("bind");
        flag.unapply_bind = str_of("unapply_bind");
        if let Some(states) = v.get("cycle_states").and_then(Value::as_array) {
            flag.cycle_states = states.iter().filter_map(text).collect();
        }
        Some(flag)
    }

    /// The parts a user edits; captured originals and status belong to one
    /// machine and one session.
    pub fn portable(&self) -> Flag {
        Flag {
            original_value: None,
            status: Status::Idle,
            ..self.clone()
        }
    }

    /// The next value a press of the flag's bind selects.
    pub fn next_value(&self) -> String {
        if self.cycle_states.is_empty() {
            return (parse_bool(&self.value) != Some(true)).to_string();
        }
        let next = self
            .cycle_states
            .iter()
            .position(|s| *s == self.value)
            .map_or(0, |i| (i + 1) % self.cycle_states.len());
        self.cycle_states[next].clone()
    }
}

/// Some shared lists prefix every key with "DFlag", which is no real prefix.
fn heal_name(name: &str) -> String {
    let name = name.trim();
    match name.strip_prefix("DFlag") {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => name.to_string(),
    }
}

/// Reads flags out of a JSON array, first occurrence of a name wins.
pub fn flags_from_json(items: &[Value]) -> Vec<Flag> {
    dedupe(items.iter().filter_map(Flag::from_json).collect())
}

/// Gives flags that were read field by field what `flags_from_json` ensures.
pub fn tidy(mut flags: Vec<Flag>) -> Vec<Flag> {
    for f in &mut flags {
        if f.name.starts_with("DFlag") || f.name.trim() != f.name {
            f.name = heal_name(&f.name);
        }
        f.kind = split_name(&f.name).map_or(f.kind, |(_, kind, _)| kind);
    }
    flags.retain(|f| !f.name.is_empty());
    dedupe(flags)
}

fn dedupe(mut flags: Vec<Flag>) -> Vec<Flag> {
    let mut seen = std::collections::HashSet::with_capacity(flags.len());
    let first: Vec<bool> = flags.iter().map(|f| seen.insert(bare(&f.name))).collect();
    let mut first = first.into_iter();
    flags.retain(|_| first.next() == Some(true));
    flags
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    JsonWithBinds,
    JsonFlagsOnly,
    Base64,
    Text,
}

impl Format {
    pub const ALL: [(Format, &str, &str); 4] = [
        (Format::JsonWithBinds, "JSON with binds", "json"),
        (Format::JsonFlagsOnly, "JSON, flags only", "json"),
        (Format::Base64, "Base64", "txt"),
        (Format::Text, "Text, KEY=VALUE", "txt"),
    ];
}

pub fn export(name: &str, flags: &[Flag], format: Format) -> String {
    let flags: Vec<Flag> = flags.iter().map(Flag::portable).collect();
    let body = json!({ "name": name, "flags": flags });
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default();
    match format {
        Format::JsonWithBinds => pretty(&body),
        Format::JsonFlagsOnly => {
            let map: Map<String, Value> = flags
                .into_iter()
                .map(|f| (f.name, Value::String(f.value)))
                .collect();
            pretty(&Value::Object(map))
        }
        Format::Base64 => b64_encode(&miniz_oxide::deflate::compress_to_vec_zlib(
            body.to_string().as_bytes(),
            6,
        )),
        Format::Text => {
            let mut out = format!("# Preset: {name}\n# One KEY=VALUE per line.\n");
            for f in &flags {
                out += &format!("{}={}\n", f.name, f.value);
            }
            out
        }
    }
}

/// Largest payload an import may unpack to.
const MAX_IMPORT: usize = 32 << 20;

/// Reads any supported format. Returns one entry per preset in the payload.
pub fn import(payload: &str, fallback_name: &str) -> Result<Vec<(String, Vec<Flag>)>, String> {
    let payload = payload.trim_start_matches('\u{feff}').trim();
    if payload.is_empty() {
        return Err("nothing to import".into());
    }
    if payload.starts_with(['{', '[']) {
        let v = serde_json::from_str(payload).map_err(|e| format!("not valid JSON: {e}"))?;
        return from_value(&v, fallback_name);
    }
    if let Some(v) = b64_decode(payload)
        .and_then(|raw| {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&raw, MAX_IMPORT).ok()
        })
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    {
        return from_value(&v, fallback_name);
    }
    let mut flags = Vec::new();
    for (i, line) in payload.lines().map(str::trim).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => flags.push(Flag::new(k, v.trim())),
            _ => return Err(format!("line {}: expected KEY=VALUE", i + 1)),
        }
    }
    finish(fallback_name, flags)
}

fn from_value(v: &Value, fallback_name: &str) -> Result<Vec<(String, Vec<Flag>)>, String> {
    let is_preset = |v: &Value| v.get("flags").is_some_and(Value::is_array);
    match v {
        Value::Array(items) if !items.is_empty() && items.iter().all(is_preset) => {
            let mut out = Vec::new();
            for item in items {
                out.extend(from_value(item, fallback_name)?);
            }
            Ok(out)
        }
        Value::Array(items) => finish(fallback_name, flags_from_json(items)),
        Value::Object(map) if is_preset(v) => finish(
            map.get("name")
                .and_then(Value::as_str)
                .unwrap_or(fallback_name),
            flags_from_json(map["flags"].as_array().map_or(&[], Vec::as_slice)),
        ),
        Value::Object(map) => finish(
            fallback_name,
            map.iter()
                .filter(|(_, v)| !v.is_object() && !v.is_array())
                .filter_map(|(k, v)| Some(Flag::new(k, &text(v)?)))
                .collect(),
        ),
        _ => Err("this JSON holds no flags".into()),
    }
}

fn finish(name: &str, flags: Vec<Flag>) -> Result<Vec<(String, Vec<Flag>)>, String> {
    let flags = dedupe(flags);
    if flags.is_empty() {
        return Err("no flags found".into());
    }
    Ok(vec![(name.to_string(), flags)])
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                B64[(n >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut n, mut bits) = (0u32, 0);
    for b in text
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
    {
        n = n << 6 | B64.iter().position(|c| *c == b)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_types() {
        assert_eq!(split_name("DFIntFoo"), Some(("DFInt", Type::Int, "Foo")));
        assert_eq!(bare("DFStringFoo"), "Foo");
        assert_eq!(bare("Foo"), "Foo");
        assert_eq!(infer_type("FLogNetwork", "7"), Type::Int);
        assert_eq!(infer_type("Foo", "True"), Type::Bool);
        assert_eq!(infer_type("Foo", "1"), Type::Int);
        // A bogus prefix goes, a real one stays.
        assert_eq!(Flag::new("DFlagFoo", "1").name, "Foo");
        assert_eq!(Flag::new("DFFlagFoo", "true").name, "DFFlagFoo");
        assert!(validate("FFlagA", Type::Bool, "1").is_err());
        assert!(validate("FFlagA", Type::Bool, "True").is_ok());
        assert!(validate("FIntA", Type::Int, "99999999999").is_err());
        assert!(same_value(Type::Bool, "True", "true"));
        assert!(!same_value(Type::Bool, "x", "y"));
    }

    #[test]
    fn every_format_round_trips() {
        let mut a = Flag::new("FFlagA", "true");
        a.bind = "F6".into();
        a.cycle_states = vec!["true".into(), "false".into()];
        a.original_value = Some("false".into());
        let flags = vec![a.clone(), Flag::new("DFStringB", "x=y, ü")];
        for (format, ..) in Format::ALL {
            let got = import(&export("My set", &flags, format), "fallback").unwrap();
            assert_eq!(got.len(), 1);
            let (name, got) = &got[0];
            assert_eq!(got.len(), 2, "{format:?}");
            assert_eq!(got[1].value, "x=y, ü");
            if matches!(format, Format::JsonWithBinds | Format::Base64) {
                assert_eq!(name, "My set");
                assert_eq!(got[0], a.portable());
            }
        }
    }

    #[test]
    fn imports_foreign_shapes() {
        // Bloxstrap map with native JSON values.
        let got = import(r#"{"FFlagA": true, "DFIntB": 5, "FFlagA2": null}"#, "f").unwrap();
        assert_eq!(got[0].1.len(), 2);
        assert_eq!(got[0].1[1].value, "5");
        // A presets file: a list of whole presets.
        let bundle = r#"[{"name":"P1","flags":[{"name":"FFlagA","value":"true"}]},
                         {"name":"P2","flags":[{"name":"FFlagA","value":"false","bind":null}]}]"#;
        let got = import(bundle, "f").unwrap();
        assert_eq!((got[0].0.as_str(), got[1].0.as_str()), ("P1", "P2"));
        for bad in ["", "{", "{}", "[]", "garbage", "=1"] {
            assert!(import(bad, "f").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cycling() {
        let mut f = Flag::new("FFlagA", "true");
        assert_eq!(f.next_value(), "false");
        f = Flag::new("DFIntA", "2");
        f.cycle_states = vec!["1".into(), "2".into(), "3".into()];
        assert_eq!(f.next_value(), "3");
        f.value = "9".into();
        assert_eq!(f.next_value(), "1");
    }
}

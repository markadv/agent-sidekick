use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as FmtWrite;
use std::fs::OpenOptions;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

pub const FIELDS: [&str; 14] = [
    "ts",
    "host",
    "kind",
    "site",
    "role",
    "adapter",
    "model",
    "outcome",
    "tokens",
    "cost",
    "latency_s",
    "ref",
    "row_key",
    "detail",
];
const KINDS: [&str; 6] = [
    "classify",
    "agent_run",
    "verdict",
    "force",
    "route_answer",
    "route_decision",
];
const KEY_LENGTH: usize = 16;
const SEPARATOR: &str = "\x1f";

pub type EventFields = Map<String, Value>;
pub type SidekickEvent = Map<String, Value>;

pub fn events_path() -> String {
    let configured = std::env::var("AGENT_SIDEKICK_EVENTS_LOG").ok();
    events_path_from_env(configured.as_deref())
}

pub fn events_path_from_env(configured: Option<&str>) -> String {
    if let Some(path) = configured.filter(|path| !path.is_empty()) {
        return path.to_string();
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local/state/agent-sidekick/events.jsonl")
        .to_string_lossy()
        .into_owned()
}

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(string) => string.clone(),
        Value::Array(items) => items
            .iter()
            .map(js_string)
            .collect::<Vec<String>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

pub fn row_key(ts: &str, site: &Value, reference: &Value) -> String {
    let input = [ts.to_string(), js_string(site), js_string(reference)].join(SEPARATOR);
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        write!(&mut hex, "{:02x}", byte).unwrap();
    }
    hex[..KEY_LENGTH].to_string()
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(string) => !string.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub fn build_event(kind: &str, fields: &EventFields) -> Result<SidekickEvent, String> {
    let host = std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .split('.')
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default();
    build_event_with_host(kind, fields, &host)
}

pub fn build_event_with_host(
    kind: &str,
    fields: &EventFields,
    host: &str,
) -> Result<SidekickEvent, String> {
    if !KINDS.contains(&kind) {
        return Err(format!(
            "event kind must be one of {}, got {}",
            KINDS.join(", "),
            kind
        ));
    }
    let unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|name| !FIELDS.contains(name))
        .collect();
    if !unknown.is_empty() {
        return Err(format!("unknown event fields: {}", unknown.join(", ")));
    }

    let iso_now = || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let seconds_since_epoch = now.as_secs() as i64;
        let milliseconds = now.subsec_millis();
        let days = seconds_since_epoch.div_euclid(86_400);
        let seconds_of_day = seconds_since_epoch.rem_euclid(86_400);
        let hour = seconds_of_day / 3_600;
        let minute = (seconds_of_day % 3_600) / 60;
        let second = seconds_of_day % 60;
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let day_of_era = z.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let year_zero = year_of_era + era * 400;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_prime = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
        let month = month_prime + if month_prime < 10 { 3 } else { -9 };
        let year = year_zero + if month <= 2 { 1 } else { 0 };
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            year, month, day, hour, minute, second, milliseconds
        )
    };

    let mut event = SidekickEvent::new();
    for name in FIELDS {
        event.insert(
            name.to_string(),
            fields.get(name).cloned().unwrap_or(Value::Null),
        );
    }
    let ts = fields
        .get("ts")
        .filter(|value| js_truthy(value))
        .cloned()
        .unwrap_or_else(|| Value::String(iso_now()));
    event.insert("ts".to_string(), ts);
    let host_value = fields
        .get("host")
        .filter(|value| js_truthy(value))
        .cloned()
        .unwrap_or_else(|| Value::String(host.to_string()));
    event.insert("host".to_string(), host_value);
    event.insert("kind".to_string(), Value::String(kind.to_string()));

    let ts_for_key = event.get("ts").map(js_string).unwrap_or_default();
    let key = row_key(
        &ts_for_key,
        event.get("site").unwrap(),
        event.get("ref").unwrap(),
    );
    event.insert("row_key".to_string(), Value::String(key));
    Ok(event)
}

pub fn append_event(event: &SidekickEvent, path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(event)
        .map_err(std::io::Error::other)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
pub fn read_events(path: impl AsRef<Path>) -> std::io::Result<Vec<Value>> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(std::fs::read_to_string(path)?
        .split('\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        append_event, build_event, build_event_with_host, events_path_from_env, read_events,
        row_key, EventFields, FIELDS,
    };
    use serde_json::Value;

    #[test]
    fn row_keys_match_the_shared_fixture() {
        let fixture = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/row-keys.json"
        ))
        .unwrap();
        let rows: Vec<Value> = serde_json::from_str(&fixture).unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let ts = row.get("ts").and_then(Value::as_str).unwrap();
            let site = row.get("site").unwrap();
            let reference = row.get("ref").unwrap();
            let key = row.get("key").and_then(Value::as_str).unwrap();
            assert_eq!(row_key(ts, site, reference).as_str(), key);
        }
    }

    #[test]
    fn build_event_has_every_field_in_order() {
        let mut fields = EventFields::new();
        fields.insert("site".to_string(), Value::String("spec-gate".to_string()));
        fields.insert("ref".to_string(), Value::String("session-1".to_string()));
        let event = build_event("force", &fields).unwrap();
        let keys: Vec<&str> = event.keys().map(String::as_str).collect();
        assert_eq!(keys, FIELDS.to_vec());
        let ts = event.get("ts").and_then(Value::as_str).unwrap();
        let pattern = fancy_regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$").unwrap();
        assert!(pattern.is_match(ts).unwrap());
        let expected_key = row_key(ts, event.get("site").unwrap(), event.get("ref").unwrap());
        assert_eq!(
            event.get("row_key").and_then(Value::as_str).unwrap(),
            expected_key.as_str()
        );
        assert!(event.get("role").unwrap().is_null());
    }

    #[test]
    fn an_empty_ts_or_host_is_filled() {
        let mut fields = EventFields::new();
        fields.insert("ts".to_string(), Value::String(String::new()));
        fields.insert("host".to_string(), Value::String(String::new()));
        let event = build_event_with_host("force", &fields, "host-from-system").unwrap();
        let ts = event.get("ts").and_then(Value::as_str).unwrap();
        let pattern = fancy_regex::Regex::new(r"^\d{4}-\d\d-\d\dT").unwrap();
        assert!(pattern.is_match(ts).unwrap());
        assert_eq!(
            event.get("host").and_then(Value::as_str).unwrap(),
            "host-from-system"
        );
    }

    #[test]
    fn build_event_refuses_an_unknown_kind_or_field() {
        assert!(build_event("chat", &EventFields::new()).is_err());
        let mut fields = EventFields::new();
        fields.insert("state".to_string(), Value::String("x".to_string()));
        assert!(build_event("force", &fields).is_err());
    }

    #[test]
    fn append_event_and_read_events_round_trip_torn_line_skipped() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("events-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("logs").join("events.jsonl");
        let mut first = EventFields::new();
        first.insert("site".to_string(), Value::String("a".to_string()));
        append_event(&build_event("force", &first).unwrap(), &file).unwrap();
        let mut second = EventFields::new();
        second.insert("site".to_string(), Value::String("b".to_string()));
        append_event(&build_event("force", &second).unwrap(), &file).unwrap();
        let mut contents = std::fs::read_to_string(&file).unwrap();
        contents.push_str("{\"kind\": \n");
        std::fs::write(&file, contents).unwrap();
        let events = read_events(&file).unwrap();
        let sites: Vec<&str> = events
            .iter()
            .map(|event| event.get("site").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(sites, vec!["a", "b"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn events_path_is_the_env_var_when_set_else_the_state_default() {
        assert_eq!(
            events_path_from_env(Some("/e/events.jsonl")),
            "/e/events.jsonl"
        );
        assert!(events_path_from_env(None).ends_with(".local/state/agent-sidekick/events.jsonl"));
    }
}

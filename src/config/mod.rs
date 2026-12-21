pub mod adapters;
pub mod roles;

use crate::util::error_message;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::path::{Path, PathBuf};

const DEFAULT_STATE_DIR: &str = "~/.local/state/agent-sidekick";
const DEFAULT_TIMEOUT_MS: f64 = 240_000.0;
// serve exits after this long with no connection and no turn in flight.
const DEFAULT_IDLE_EXIT_MS: f64 = 900_000.0;
/// Read when AGENT_SIDEKICK_CONFIG is unset; a missing file means every default.
pub const DEFAULT_CONFIG_PATH: &str = "~/.config/agent-sidekick.json";
const SOCKET_PATH_LIMIT: usize = 100;

#[derive(Debug)]
pub struct SidekickConfig {
    pub rules_file: Option<PathBuf>,
    pub brief_file: Option<PathBuf>,
    pub default_timeout_ms: f64,
    pub idle_exit_ms: u64,
    pub extra_deny: Vec<fancy_regex::Regex>,
    pub audit_path: PathBuf,
    pub lanes_path: PathBuf,
    pub reports_dir: PathBuf,
    pub adapters_path: Option<PathBuf>,
    pub roles_path: Option<PathBuf>,
    pub events_path: Option<PathBuf>,
    pub socket_path: PathBuf,
    pub verdict_ledger: bool,
}

pub fn load_config(
    config_path: &Path,
    env: &HashMap<String, String>,
) -> Result<SidekickConfig, String> {
    let resolved_path = expand_home(&config_path.to_string_lossy());
    let file = if resolved_path.exists() {
        parse_config_file(&resolved_path)?
    } else {
        Map::new()
    };

    let state_dir = env_or_file_path(
        env,
        "AGENT_SIDEKICK_STATE_DIR",
        &file,
        "state_dir",
        &resolved_path,
    )?
    .unwrap_or_else(|| expand_home(DEFAULT_STATE_DIR));
    let rules_file = env_or_file_path(
        env,
        "AGENT_SIDEKICK_RULES_FILE",
        &file,
        "rules_file",
        &resolved_path,
    )?;
    let brief_file = env_or_file_path(
        env,
        "AGENT_SIDEKICK_BRIEF_FILE",
        &file,
        "brief_file",
        &resolved_path,
    )?;
    let default_timeout_ms =
        read_number(&file, "default_timeout_ms", &resolved_path)?.unwrap_or(DEFAULT_TIMEOUT_MS);
    let idle_exit_ms =
        read_number(&file, "idle_exit_ms", &resolved_path)?.unwrap_or(DEFAULT_IDLE_EXIT_MS) as u64;
    let extra_deny = read_extra_deny(&file, &resolved_path)?;
    let audit_path = read_path(&file, "audit_log", &resolved_path)?
        .unwrap_or_else(|| state_dir.join("agent-sidekick-audit.jsonl"));
    let lanes_path = read_path(&file, "lanes_file", &resolved_path)?
        .unwrap_or_else(|| state_dir.join("agent-sidekick-lanes.json"));
    let reports_dir = read_path(&file, "reports_dir", &resolved_path)?
        .unwrap_or_else(|| state_dir.join("agent-sidekick-reports"));
    let adapters_path = env_or_file_path(
        env,
        "AGENT_SIDEKICK_ADAPTERS_FILE",
        &file,
        "adapters_file",
        &resolved_path,
    )?;
    let roles_path = env_or_file_path(
        env,
        "AGENT_SIDEKICK_ROLES_FILE",
        &file,
        "roles_file",
        &resolved_path,
    )?;
    let events_path = env_or_file_path(
        env,
        "AGENT_SIDEKICK_EVENTS_LOG",
        &file,
        "events_log",
        &resolved_path,
    )?;
    let socket_path = match env_or_file_path(
        env,
        "AGENT_SIDEKICK_SOCKET",
        &file,
        "socket_path",
        &resolved_path,
    )? {
        Some(path) => path,
        None => default_socket_path(&state_dir, env)?,
    };
    let verdict_ledger = read_bool(&file, "verdict_ledger", &resolved_path)?.unwrap_or(false);

    Ok(SidekickConfig {
        rules_file,
        brief_file,
        default_timeout_ms,
        idle_exit_ms,
        extra_deny,
        audit_path,
        lanes_path,
        reports_dir,
        adapters_path,
        roles_path,
        events_path,
        socket_path,
        verdict_ledger,
    })
}

fn parse_config_file(resolved_path: &Path) -> Result<Map<String, Value>, String> {
    let text = std::fs::read_to_string(resolved_path).map_err(|error| {
        format!(
            "failed to load config at {}: {}",
            resolved_path.display(),
            error_message(error)
        )
    })?;
    let parsed: Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "failed to load config at {}: {}",
            resolved_path.display(),
            error_message(error)
        )
    })?;
    match parsed {
        Value::Object(file) => Ok(file),
        _ => Err(format!(
            "failed to load config at {}: expected a JSON object",
            resolved_path.display()
        )),
    }
}

fn read_string(
    file: &Map<String, Value>,
    key: &str,
    resolved_path: &Path,
) -> Result<Option<String>, String> {
    let Some(value) = file.get(key) else {
        return Ok(None);
    };
    match value.as_str() {
        Some(text) => Ok(Some(text.to_string())),
        None => Err(format!(
            "config at {}: \"{}\" must be a string",
            resolved_path.display(),
            key
        )),
    }
}

fn read_path(
    file: &Map<String, Value>,
    key: &str,
    resolved_path: &Path,
) -> Result<Option<PathBuf>, String> {
    Ok(read_string(file, key, resolved_path)?.map(|value| expand_home(&value)))
}

fn read_number(
    file: &Map<String, Value>,
    key: &str,
    resolved_path: &Path,
) -> Result<Option<f64>, String> {
    let Some(value) = file.get(key) else {
        return Ok(None);
    };
    match value.as_f64().filter(|number| number.is_finite()) {
        Some(number) => Ok(Some(number)),
        None => Err(format!(
            "config at {}: \"{}\" must be a finite number",
            resolved_path.display(),
            key
        )),
    }
}

fn read_bool(
    file: &Map<String, Value>,
    key: &str,
    resolved_path: &Path,
) -> Result<Option<bool>, String> {
    let Some(value) = file.get(key) else {
        return Ok(None);
    };
    match value.as_bool() {
        Some(boolean) => Ok(Some(boolean)),
        None => Err(format!(
            "config at {}: \"{}\" must be true or false",
            resolved_path.display(),
            key
        )),
    }
}

fn read_extra_deny(
    file: &Map<String, Value>,
    resolved_path: &Path,
) -> Result<Vec<fancy_regex::Regex>, String> {
    let Some(value) = file.get("extra_deny") else {
        return Ok(Vec::new());
    };
    let Some(entries) = value.as_array() else {
        return Err(format!(
            "config at {}: \"extra_deny\" must be an array of regex strings",
            resolved_path.display()
        ));
    };
    entries
        .iter()
        .map(|entry| compile_deny_pattern(entry, resolved_path))
        .collect()
}

fn compile_deny_pattern(entry: &Value, resolved_path: &Path) -> Result<fancy_regex::Regex, String> {
    let Some(pattern) = entry.as_str() else {
        return Err(format!(
            "config at {}: \"extra_deny\" entries must be strings",
            resolved_path.display()
        ));
    };
    fancy_regex::Regex::new(pattern).map_err(|error| {
        format!(
            "config at {}: invalid extra_deny pattern \"{}\": {}",
            resolved_path.display(),
            pattern,
            error_message(error)
        )
    })
}

fn env_or_file_path(
    env: &HashMap<String, String>,
    env_name: &str,
    file: &Map<String, Value>,
    key: &str,
    resolved_path: &Path,
) -> Result<Option<PathBuf>, String> {
    if let Some(path) = env_path(env, env_name) {
        return Ok(Some(path));
    }
    read_path(file, key, resolved_path)
}

fn env_path(env: &HashMap<String, String>, name: &str) -> Option<PathBuf> {
    let value = env.get(name)?;
    if value.is_empty() {
        return None;
    }
    Some(expand_home(value))
}

fn expand_home(target: &str) -> PathBuf {
    if target == "~" {
        return std::env::home_dir().unwrap_or_default();
    }
    if let Some(rest) = target.strip_prefix("~/") {
        return std::env::home_dir().unwrap_or_default().join(rest);
    }
    PathBuf::from(target)
}

fn default_socket_path(state_dir: &Path, env: &HashMap<String, String>) -> Result<PathBuf, String> {
    let direct_path = state_dir.join("sidekick.sock");
    if path_byte_len(&direct_path) <= SOCKET_PATH_LIMIT {
        return Ok(direct_path);
    }

    let digest = Sha256::digest(state_dir.to_string_lossy().as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        write!(&mut hex, "{:02x}", byte).unwrap();
    }
    // A user-only directory, never a bare socket in a shared base: serve creates it 0700 and
    // refuses to bind when it exists with another owner or a wider mode.
    let dir_name = format!("agent-sidekick-{}", &hex[..12]);
    let filename = Path::new(&dir_name).join("sidekick.sock");

    if let Some(base) = env.get("TMPDIR").filter(|value| !value.is_empty()) {
        let candidate = PathBuf::from(base).join(&filename);
        if path_byte_len(&candidate) <= SOCKET_PATH_LIMIT {
            return Ok(candidate);
        }
    }

    let candidate = PathBuf::from("/tmp").join(&filename);
    if path_byte_len(&candidate) <= SOCKET_PATH_LIMIT {
        return Ok(candidate);
    }
    Err(format!(
        "socket path over the 100-byte limit: {}",
        candidate.display()
    ))
}

fn path_byte_len(path: &Path) -> usize {
    path.as_os_str().len()
}

#[cfg(test)]
mod tests {
    use super::load_config;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    fn temp_dir(test_name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "sidekick-config-{}-{}",
            test_name,
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_config(path: &Path, value: Value) {
        std::fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
    }

    fn env(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|entry| (entry.0.to_string(), entry.1.to_string()))
            .collect()
    }

    fn home() -> PathBuf {
        std::env::home_dir().unwrap()
    }

    #[test]
    fn absent_config_file_yields_all_defaults() {
        let missing = temp_dir("absent-config-file-yields-all-defaults").join("missing.json");
        let config = load_config(&missing, &HashMap::new()).unwrap();
        let state_dir = home().join(".local/state/agent-sidekick");

        assert_eq!(config.default_timeout_ms, 240_000.0);
        assert_eq!(config.idle_exit_ms, 900_000);
        assert_eq!(config.adapters_path, None);
        assert!(config.extra_deny.is_empty());
        assert_eq!(
            config.audit_path,
            state_dir.join("agent-sidekick-audit.jsonl")
        );
        assert_eq!(
            config.lanes_path,
            state_dir.join("agent-sidekick-lanes.json")
        );
    }

    #[test]
    fn present_file_overrides_each_field() {
        let file = temp_dir("present-file-overrides-each-field").join("config.json");
        write_config(
            &file,
            json!({
                "default_timeout_ms": 60_000,
                "extra_deny": ["\\bcurl\\b", "\\bnpm publish\\b"],
                "audit_log": "~/custom/audit.jsonl",
                "lanes_file": "~/custom/lanes.json"
            }),
        );

        let config = load_config(&file, &HashMap::new()).unwrap();

        assert_eq!(config.default_timeout_ms, 60_000.0);
        assert_eq!(config.extra_deny.len(), 2);
        assert!(config.extra_deny[0].is_match("curl example.com").unwrap());
        assert!(config.extra_deny[1].is_match("npm publish").unwrap());
        assert_eq!(config.audit_path, home().join("custom/audit.jsonl"));
        assert_eq!(config.lanes_path, home().join("custom/lanes.json"));
    }

    #[test]
    fn file_carries_the_server_settings() {
        let file = temp_dir("file-carries-the-server-settings").join("config.json");
        write_config(
            &file,
            json!({
                "port": 9100,
                "state_dir": "/tmp/s",
                "rules_file": "/r.md",
                "brief_file": "/b.md",
                "token_file": "/t"
            }),
        );

        let config = load_config(&file, &HashMap::new()).unwrap();

        assert_eq!(
            config.lanes_path,
            PathBuf::from("/tmp/s/agent-sidekick-lanes.json")
        );
        assert_eq!(config.rules_file, Some(PathBuf::from("/r.md")));
        assert_eq!(config.brief_file, Some(PathBuf::from("/b.md")));
    }

    #[test]
    fn adapters_file_overrides_the_adapters_path() {
        let file = temp_dir("adapters-file-overrides-the-adapters-path").join("config.json");
        write_config(&file, json!({ "adapters_file": "/x/a.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().adapters_path,
            Some(PathBuf::from("/x/a.json"))
        );
    }

    #[test]
    fn an_invalid_extra_deny_regex_throws_naming_the_pattern() {
        let file =
            temp_dir("an-invalid-extra-deny-regex-throws-naming-the-pattern").join("config.json");
        write_config(&file, json!({ "extra_deny": ["([invalid"] }));

        let error = load_config(&file, &HashMap::new()).unwrap_err();

        assert!(error.contains("([invalid"));
    }

    #[test]
    fn malformed_json_throws_with_the_file_path_in_the_message() {
        let file =
            temp_dir("malformed-json-throws-with-the-file-path-in-the-message").join("config.json");
        std::fs::write(&file, "{not json").unwrap();

        let error = load_config(&file, &HashMap::new()).unwrap_err();

        assert!(error.contains(&file.display().to_string()));
    }

    #[test]
    fn events_log_maps_to_events_path() {
        let file = temp_dir("events-log-maps-to-events-path").join("config.json");
        write_config(&file, json!({ "events_log": "/x/events.jsonl" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().events_path,
            Some(PathBuf::from("/x/events.jsonl"))
        );
    }

    #[test]
    fn no_events_log_leaves_events_path_to_the_events_module_default() {
        let missing = temp_dir("no-events-log-leaves-events-path-to-the-events-module-default")
            .join("missing.json");

        assert_eq!(
            load_config(&missing, &HashMap::new()).unwrap().events_path,
            None
        );
    }

    #[test]
    fn roles_file_defaults_to_embedded_and_can_be_overridden() {
        let directory = temp_dir("roles-file-defaults-to-embedded-and-can-be-overridden");
        let missing = directory.join("missing.json");
        assert_eq!(
            load_config(&missing, &HashMap::new()).unwrap().roles_path,
            None
        );

        let file = directory.join("config.json");
        write_config(&file, json!({ "roles_file": "/x/roles.json" }));
        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().roles_path,
            Some(PathBuf::from("/x/roles.json"))
        );
    }

    #[test]
    fn agent_sidekick_adapters_file_beats_adapters_file() {
        let file = temp_dir("agent-sidekick-adapters-file-beats-adapters-file").join("config.json");
        write_config(&file, json!({ "adapters_file": "/f/x.json" }));

        assert_eq!(
            load_config(
                &file,
                &env(&[("AGENT_SIDEKICK_ADAPTERS_FILE", "/e/x.json")])
            )
            .unwrap()
            .adapters_path,
            Some(PathBuf::from("/e/x.json"))
        );
    }

    #[test]
    fn adapters_file_is_used_when_agent_sidekick_adapters_file_is_unset_or_empty() {
        let file =
            temp_dir("adapters-file-is-used-when-agent-sidekick-adapters-file-is-unset-or-empty")
                .join("config.json");
        write_config(&file, json!({ "adapters_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().adapters_path,
            Some(PathBuf::from("/f/x.json"))
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_ADAPTERS_FILE", "")]))
                .unwrap()
                .adapters_path,
            Some(PathBuf::from("/f/x.json"))
        );
    }

    #[test]
    fn agent_sidekick_roles_file_beats_roles_file() {
        let file = temp_dir("agent-sidekick-roles-file-beats-roles-file").join("config.json");
        write_config(&file, json!({ "roles_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_ROLES_FILE", "/e/x.json")]))
                .unwrap()
                .roles_path,
            Some(PathBuf::from("/e/x.json"))
        );
    }

    #[test]
    fn roles_file_is_used_when_agent_sidekick_roles_file_is_unset_or_empty() {
        let file = temp_dir("roles-file-is-used-when-agent-sidekick-roles-file-is-unset-or-empty")
            .join("config.json");
        write_config(&file, json!({ "roles_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().roles_path,
            Some(PathBuf::from("/f/x.json"))
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_ROLES_FILE", "")]))
                .unwrap()
                .roles_path,
            Some(PathBuf::from("/f/x.json"))
        );
    }

    #[test]
    fn agent_sidekick_events_log_beats_events_log() {
        let file = temp_dir("agent-sidekick-events-log-beats-events-log").join("config.json");
        write_config(&file, json!({ "events_log": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_EVENTS_LOG", "/e/x.json")]))
                .unwrap()
                .events_path,
            Some(PathBuf::from("/e/x.json"))
        );
    }

    #[test]
    fn events_log_is_used_when_agent_sidekick_events_log_is_unset_or_empty() {
        let file = temp_dir("events-log-is-used-when-agent-sidekick-events-log-is-unset-or-empty")
            .join("config.json");
        write_config(&file, json!({ "events_log": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().events_path,
            Some(PathBuf::from("/f/x.json"))
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_EVENTS_LOG", "")]))
                .unwrap()
                .events_path,
            Some(PathBuf::from("/f/x.json"))
        );
    }

    #[test]
    fn agent_sidekick_rules_file_beats_rules_file() {
        let file = temp_dir("agent-sidekick-rules-file-beats-rules-file").join("config.json");
        write_config(&file, json!({ "rules_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_RULES_FILE", "/e/x.json")]))
                .unwrap()
                .rules_file,
            Some(PathBuf::from("/e/x.json"))
        );
    }

    #[test]
    fn rules_file_is_used_when_agent_sidekick_rules_file_is_unset_or_empty() {
        let file = temp_dir("rules-file-is-used-when-agent-sidekick-rules-file-is-unset-or-empty")
            .join("config.json");
        write_config(&file, json!({ "rules_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().rules_file,
            Some(PathBuf::from("/f/x.json"))
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_RULES_FILE", "")]))
                .unwrap()
                .rules_file,
            Some(PathBuf::from("/f/x.json"))
        );
    }

    #[test]
    fn agent_sidekick_brief_file_beats_brief_file() {
        let file = temp_dir("agent-sidekick-brief-file-beats-brief-file").join("config.json");
        write_config(&file, json!({ "brief_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_BRIEF_FILE", "/e/x.json")]))
                .unwrap()
                .brief_file,
            Some(PathBuf::from("/e/x.json"))
        );
    }

    #[test]
    fn brief_file_is_used_when_agent_sidekick_brief_file_is_unset_or_empty() {
        let file = temp_dir("brief-file-is-used-when-agent-sidekick-brief-file-is-unset-or-empty")
            .join("config.json");
        write_config(&file, json!({ "brief_file": "/f/x.json" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().brief_file,
            Some(PathBuf::from("/f/x.json"))
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_BRIEF_FILE", "")]))
                .unwrap()
                .brief_file,
            Some(PathBuf::from("/f/x.json"))
        );
    }

    #[test]
    fn agent_sidekick_state_dir_moves_the_state_paths() {
        let missing =
            temp_dir("agent-sidekick-state-dir-moves-the-state-paths").join("missing.json");
        let config = load_config(&missing, &env(&[("AGENT_SIDEKICK_STATE_DIR", "/s")])).unwrap();

        assert_eq!(
            config.audit_path,
            PathBuf::from("/s/agent-sidekick-audit.jsonl")
        );
        assert_eq!(
            config.lanes_path,
            PathBuf::from("/s/agent-sidekick-lanes.json")
        );
        assert_eq!(
            config.reports_dir,
            PathBuf::from("/s/agent-sidekick-reports")
        );
    }

    #[test]
    fn agent_sidekick_state_dir_beats_state_dir() {
        let file = temp_dir("agent-sidekick-state-dir-beats-state-dir").join("config.json");
        write_config(&file, json!({ "state_dir": "/f" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().lanes_path,
            PathBuf::from("/f/agent-sidekick-lanes.json")
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_STATE_DIR", "/e")]))
                .unwrap()
                .lanes_path,
            PathBuf::from("/e/agent-sidekick-lanes.json")
        );
    }

    #[test]
    fn empty_or_absent_agent_sidekick_state_dir_keeps_the_agent_sidekick_state_paths() {
        let missing = temp_dir(
            "empty-or-absent-agent-sidekick-state-dir-keeps-the-agent-sidekick-state-paths",
        )
        .join("missing.json");
        let state_dir = home().join(".local/state/agent-sidekick");

        for environment in [env(&[("AGENT_SIDEKICK_STATE_DIR", "")]), HashMap::new()] {
            let config = load_config(&missing, &environment).unwrap();

            assert_eq!(
                config.audit_path,
                state_dir.join("agent-sidekick-audit.jsonl")
            );
            assert_eq!(
                config.lanes_path,
                state_dir.join("agent-sidekick-lanes.json")
            );
            assert_eq!(config.reports_dir, state_dir.join("agent-sidekick-reports"));
        }
    }

    #[test]
    fn socket_path_defaults_under_state_dir() {
        let file = temp_dir("socket-path-defaults-under-state-dir").join("config.json");
        write_config(&file, json!({ "state_dir": "/s" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().socket_path,
            PathBuf::from("/s/sidekick.sock")
        );
    }

    #[test]
    fn socket_path_falls_back_to_tmpdir_when_long() {
        let file = temp_dir("socket-path-falls-back-to-tmpdir-when-long").join("config.json");
        let state_dir = format!("/{}", "s".repeat(120));
        write_config(&file, json!({ "state_dir": state_dir }));
        let mut environment = env(&[("TMPDIR", "/tmpdir")]);

        assert_eq!(
            load_config(&file, &environment).unwrap().socket_path,
            PathBuf::from("/tmpdir/agent-sidekick-a4e1578e6d1f/sidekick.sock")
        );

        environment.insert("TMPDIR".to_string(), format!("/{}", "t".repeat(120)));
        assert_eq!(
            load_config(&file, &environment).unwrap().socket_path,
            PathBuf::from("/tmp/agent-sidekick-a4e1578e6d1f/sidekick.sock")
        );
    }

    #[test]
    fn agent_sidekick_socket_beats_socket_path() {
        let file = temp_dir("agent-sidekick-socket-beats-socket-path").join("config.json");
        write_config(&file, json!({ "socket_path": "/f/sock" }));

        assert_eq!(
            load_config(&file, &HashMap::new()).unwrap().socket_path,
            PathBuf::from("/f/sock")
        );
        assert_eq!(
            load_config(&file, &env(&[("AGENT_SIDEKICK_SOCKET", "/e/sock")]))
                .unwrap()
                .socket_path,
            PathBuf::from("/e/sock")
        );
    }

    #[test]
    fn verdict_ledger_is_off_without_the_key_and_on_with_true() {
        let dir = tempfile::tempdir().unwrap();
        let off = dir.path().join("off.json");
        std::fs::write(&off, "{}").unwrap();
        assert!(!load_config(&off, &env(&[])).unwrap().verdict_ledger);
        let on = dir.path().join("on.json");
        std::fs::write(&on, r#"{"verdict_ledger": true}"#).unwrap();
        assert!(load_config(&on, &env(&[])).unwrap().verdict_ledger);
    }

    #[test]
    fn verdict_ledger_rejects_a_non_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.json");
        std::fs::write(&file, r#"{"verdict_ledger": "yes"}"#).unwrap();
        let error = load_config(&file, &env(&[])).unwrap_err();
        assert!(error.contains("\"verdict_ledger\" must be true or false"), "{error}");
    }
}

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use fancy_regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SHIPPED_ADAPTERS: &str = include_str!("../../config/agent-adapters.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    #[serde(rename = "acp")]
    Acp,
    #[serde(rename = "cli-resume")]
    CliResume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    Claude,
    Codex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeOptions {
    pub tools: Vec<String>,
    pub user_settings: bool,
}

impl Default for ClaudeOptions {
    fn default() -> Self {
        Self {
            tools: ["Bash", "Read", "Edit", "Write", "Glob", "Grep"]
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            user_settings: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Adapter {
    pub name: String,
    pub transport: Transport,
    pub dialect: Option<Dialect>,
    pub claude: ClaudeOptions,
    pub command: String,
    pub args: Vec<String>,
    /// None when the agent's command has no model option; a send that names a model is then refused.
    pub model_flag: Option<String>,
    pub default_model: Option<String>,
    pub account: Option<String>,
    /// The agent never asks for permission, so its lane is held behind the policy hook.
    pub hook_gate: bool,
    /// Variables set for the agent's process, such as the ones that make it ask for permission.
    pub env: BTreeMap<String, String>,
    /// When set, a lane may run only a model this matches, so a paid model can never be asked for.
    pub allowed_models: Option<Regex>,
    pub usage_limit_patterns: Vec<Regex>,
    /// When set, a lane idle this long has its process stopped; the session stays saved and the next send reloads it.
    pub idle_stop_ms: Option<u64>,
}

pub fn parse_adapters(text: &str, source: &str) -> Result<Vec<Adapter>, String> {
    let parsed: Value =
        serde_json::from_str(text).map_err(|error| format!("adapters at {source}: {error}"))?;
    let entries = match parsed {
        Value::Array(entries) if !entries.is_empty() => entries,
        _ => {
            return Err(format!(
                "adapters at {source}: expected a non-empty JSON array"
            ))
        }
    };

    let mut adapters = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        adapters.push(to_adapter(entry, index, source)?);
    }

    let mut seen = HashSet::new();
    for adapter in &adapters {
        if !seen.insert(adapter.name.as_str()) {
            return Err(format!(
                "adapters at {source}: duplicate adapter name \"{}\"",
                adapter.name
            ));
        }
    }
    Ok(adapters)
}

pub fn load_adapters(path: Option<&Path>) -> Result<Vec<Adapter>, String> {
    match path {
        Some(path) => {
            let source = path.display().to_string();
            let text = fs::read_to_string(path)
                .map_err(|error| format!("adapters at {source}: {error}"))?;
            parse_adapters(&text, &source)
        }
        None => parse_adapters(SHIPPED_ADAPTERS, "shipped adapters"),
    }
}

/// No name gives the default adapter, which is the first entry.
pub fn find_adapter<'a>(adapters: &'a [Adapter], name: Option<&str>) -> Option<&'a Adapter> {
    match name {
        None => adapters.first(),
        Some(name) => adapters.iter().find(|adapter| adapter.name == name),
    }
}

pub fn model_allowed(adapter: &Adapter, model: Option<&str>) -> bool {
    match (&adapter.allowed_models, model) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(pattern), Some(model)) => pattern.is_match(model).unwrap_or(false),
    }
}

pub fn adapter_args(adapter: &Adapter, model: Option<&str>) -> Vec<String> {
    let mut args = adapter.args.clone();
    if let (Some(flag), Some(model)) = (&adapter.model_flag, model) {
        args.push(flag.clone());
        args.push(model.to_owned());
    }
    args
}

fn to_adapter(entry: &Value, index: usize, source: &str) -> Result<Adapter, String> {
    let where_ = format!("adapters at {source}: entry {index}");
    let record = entry
        .as_object()
        .ok_or_else(|| format!("{where_} must be an object"))?;

    let transport_value = require_string(record, "transport", &where_)?;
    let transport = serde_json::from_value::<Transport>(Value::String(transport_value.to_owned()))
        .map_err(|_| format!("{where_} \"transport\" must be one of acp, cli-resume"))?;

    let dialect = if transport == Transport::CliResume {
        let value = record
            .get("dialect")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{where_} \"dialect\" must be one of claude, codex"))?;
        let dialect = serde_json::from_value::<Dialect>(Value::String(value.to_owned()))
            .map_err(|_| format!("{where_} \"dialect\" must be one of claude, codex"))?;
        Some(dialect)
    } else {
        if record.contains_key("dialect") {
            return Err(format!(
                "{where_} \"dialect\" is only for transport cli-resume"
            ));
        }
        None
    };

    let claude = claude_options(record, dialect, &where_)?;

    let default_model = if record.contains_key("default_model") {
        Some(require_string(record, "default_model", &where_)?.to_owned())
    } else {
        None
    };

    let account = if record.contains_key("account") {
        Some(require_string(record, "account", &where_)?.to_owned())
    } else {
        None
    };

    let hook_gate = match record.get("hook_gate") {
        None => false,
        Some(Value::Bool(_)) if transport != Transport::Acp => {
            return Err(format!("{where_} \"hook_gate\" is only for transport acp"));
        }
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(format!("{where_} \"hook_gate\" must be true or false")),
    };

    let env = match record.get("env") {
        None => BTreeMap::new(),
        Some(_) if transport != Transport::Acp => {
            return Err(format!("{where_} \"env\" is only for transport acp"));
        }
        Some(value) => {
            let variables: BTreeMap<String, String> = serde_json::from_value(value.clone())
                .map_err(|_| format!("{where_} \"env\" must be an object of strings"))?;
            for name in [
                "HOME",
                "USERPROFILE",
                "CLAUDE_CONFIG_DIR",
                "PI_CODING_AGENT_DIR",
                "XDG_CONFIG_HOME",
                "OPENCODE_CONFIG",
                "OPENCODE_CONFIG_DIR",
                "KIRO_HOME",
            ] {
                if variables.contains_key(name) {
                    return Err(format!(
                        "{where_} \"env\" must not set {name}; set it for agent-sidekick itself, so the policy protects that folder"
                    ));
                }
            }
            variables
        }
    };

    let allowed_models = if record.contains_key("allowed_models") {
        let pattern = require_string(record, "allowed_models", &where_)?;
        let regex = Regex::new(pattern).map_err(|_| {
            format!("{where_} has an invalid \"allowed_models\" pattern \"{pattern}\"")
        })?;
        Some(regex)
    } else {
        None
    };
    if let Some(pattern) = &allowed_models {
        let matches = match default_model.as_deref() {
            Some(model) => pattern.is_match(model).unwrap_or(false),
            None => false,
        };
        if !matches {
            return Err(format!(
                "{where_} \"default_model\" must match \"allowed_models\""
            ));
        }
    }

    let idle_stop_ms = match record.get("idle_stop_ms") {
        None => None,
        Some(value) => {
            let milliseconds = value.as_f64().and_then(|number| {
                if number.fract() == 0.0 && number > 0.0 && number <= u64::MAX as f64 {
                    Some(number as u64)
                } else {
                    None
                }
            });
            match milliseconds {
                Some(milliseconds) => Some(milliseconds),
                None => {
                    return Err(format!(
                        "{where_} \"idle_stop_ms\" must be a positive integer"
                    ))
                }
            }
        }
    };

    let name = require_string(record, "name", &where_)?.to_owned();
    let command = require_string(record, "command", &where_)?.to_owned();
    let args = require_strings(record, "args", &where_)?
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect();
    let model_flag = if transport == Transport::Acp && !record.contains_key("model_flag") {
        None
    } else {
        Some(require_string(record, "model_flag", &where_)?.to_owned())
    };
    if default_model.is_some() && model_flag.is_none() {
        return Err(format!(
            "{where_} \"default_model\" needs a \"model_flag\""
        ));
    }

    let mut usage_limit_patterns = Vec::new();
    for pattern in require_strings(record, "usage_limit_patterns", &where_)? {
        let mut builder = RegexBuilder::new(pattern);
        builder.case_insensitive(true);
        usage_limit_patterns.push(builder.build().map_err(|_| {
            format!("{where_} has an invalid usage_limit_patterns entry \"{pattern}\"")
        })?);
    }

    Ok(Adapter {
        name,
        transport,
        dialect,
        claude,
        command,
        args,
        model_flag,
        default_model,
        account,
        hook_gate,
        env,
        allowed_models,
        usage_limit_patterns,
        idle_stop_ms,
    })
}

fn claude_options(
    record: &Map<String, Value>,
    dialect: Option<Dialect>,
    where_: &str,
) -> Result<ClaudeOptions, String> {
    if dialect != Some(Dialect::Claude) {
        if let Some(key) = ["tools", "user_settings"]
            .into_iter()
            .find(|key| record.contains_key(*key))
        {
            return Err(format!("{where_} \"{key}\" is only for dialect claude"));
        }
        return Ok(ClaudeOptions::default());
    }
    let defaults = ClaudeOptions::default();
    let tools = match record.get("tools") {
        None => defaults.tools,
        Some(value) => claude_tools(value).ok_or_else(|| {
            format!("{where_} \"tools\" must be a non-empty array of non-empty strings")
        })?,
    };
    let user_settings = match record.get("user_settings") {
        None => defaults.user_settings,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("{where_} \"user_settings\" must be a boolean"))?,
    };
    Ok(ClaudeOptions {
        tools,
        user_settings,
    })
}

fn claude_tools(value: &Value) -> Option<Vec<String>> {
    let values = value.as_array().filter(|values| !values.is_empty())?;
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|tool| !tool.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn require_string<'a>(
    record: &'a Map<String, Value>,
    key: &str,
    where_: &str,
) -> Result<&'a str, String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{where_} \"{key}\" must be a string"))
}

fn require_strings<'a>(
    record: &'a Map<String, Value>,
    key: &str,
    where_: &str,
) -> Result<Vec<&'a str>, String> {
    let values = match record.get(key) {
        Some(Value::Array(values)) if values.iter().all(Value::is_string) => values,
        _ => return Err(format!("{where_} \"{key}\" must be an array of strings")),
    };
    Ok(values.iter().filter_map(Value::as_str).collect())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{json, Value};

    use super::{
        adapter_args, find_adapter, load_adapters, Adapter, ClaudeOptions, Dialect, Transport,
    };

    static NEXT_TEMP_DIR: AtomicUsize = AtomicUsize::new(0);

    fn write_adapters(content: &Value) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "agent-adapters-{}-{}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("adapters.json");
        fs::write(&file, serde_json::to_string(content).unwrap()).unwrap();
        file
    }

    fn devin_entry() -> Value {
        json!({
            "name": "devin",
            "transport": "acp",
            "command": "devin",
            "args": ["acp"],
            "model_flag": "--model",
            "default_model": "swe-2-high",
            "usage_limit_patterns": ["rate limit"]
        })
    }

    fn with_field(mut entry: Value, key: &str, value: Value) -> Value {
        entry.as_object_mut().unwrap().insert(key.to_owned(), value);
        entry
    }

    fn without_field(mut entry: Value, key: &str) -> Value {
        entry.as_object_mut().unwrap().remove(key);
        entry
    }

    fn cli_resume_entry(dialect: &str) -> Value {
        let entry = with_field(devin_entry(), "transport", json!("cli-resume"));
        with_field(entry, "dialect", json!(dialect))
    }

    fn adapter(name: &str, command: &str, args: &[&str], model_flag: &str) -> Adapter {
        Adapter {
            name: name.to_owned(),
            transport: Transport::Acp,
            dialect: None,
            claude: ClaudeOptions::default(),
            command: command.to_owned(),
            args: args.iter().map(|argument| (*argument).to_owned()).collect(),
            model_flag: Some(model_flag.to_owned()),
            default_model: None,
            account: None,
            hook_gate: false,
            env: Default::default(),
            allowed_models: None,
            usage_limit_patterns: Vec::new(),
            idle_stop_ms: None,
        }
    }

    fn load_error(file: &Path) -> String {
        load_adapters(Some(file)).unwrap_err()
    }

    fn pattern_sources(patterns: &[fancy_regex::Regex]) -> Vec<&str> {
        patterns.iter().map(fancy_regex::Regex::as_str).collect()
    }

    #[test]
    fn the_repo_adapter_file_has_codex_first_and_claude_second_then_the_proven_acp_agents() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/agent-adapters.json");
        let adapters = load_adapters(Some(Path::new(path))).unwrap();

        assert_eq!(adapters.len(), 6);

        let codex = &adapters[0];
        assert_eq!(codex.name, "codex");
        assert_eq!(codex.transport, Transport::CliResume);
        assert_eq!(codex.dialect, Some(Dialect::Codex));
        assert_eq!(codex.command, "codex");
        assert!(codex.args.is_empty());
        assert_eq!(codex.model_flag.as_deref(), Some("-m"));
        assert_eq!(codex.default_model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(
            pattern_sources(&codex.usage_limit_patterns),
            vec!["usage limit", "rate limit", "quota", "credits depleted"]
        );

        let claude = &adapters[1];
        assert_eq!(claude.name, "claude");
        assert_eq!(claude.transport, Transport::CliResume);
        assert_eq!(claude.dialect, Some(Dialect::Claude));
        assert_eq!(claude.command, "claude");
        assert!(claude.args.is_empty());
        assert_eq!(claude.model_flag.as_deref(), Some("--model"));
        assert_eq!(
            pattern_sources(&claude.usage_limit_patterns),
            vec!["usage limit", "rate limit", "quota"]
        );

        let acp: Vec<_> = adapters[2..].iter().map(|agent| (agent.name.as_str(), agent.transport)).collect();
        assert_eq!(acp, vec![("devin", Transport::Acp), ("opencode", Transport::Acp), ("pi", Transport::Acp), ("kiro", Transport::Acp)]);
    }

    #[test]
    fn the_shipped_agents_that_would_not_ask_are_made_to() {
        let adapters = load_adapters(None).unwrap();
        let named = |name: &str| adapters.iter().find(|agent| agent.name == name).unwrap();
        let permission: Value = serde_json::from_str(&named("opencode").env["OPENCODE_PERMISSION"]).unwrap();
        assert_eq!(permission, json!({ "bash": "ask", "edit": "ask" }));
        assert!(named("pi").hook_gate);
        assert_eq!(named("kiro").args, ["acp", "--agent-engine", "v3", "--workspace-trust", "untrusted"]);
    }

    #[test]
    fn env_is_an_object_of_strings_for_acp_only() {
        let load = |entry: Value| load_adapters(Some(&write_adapters(&json!([entry]))));
        let set = load(with_field(devin_entry(), "env", json!({ "A": "b" }))).unwrap();
        assert_eq!(set[0].env["A"], "b");
        assert!(load(with_field(devin_entry(), "env", json!({ "A": 1 }))).unwrap_err().contains("object of strings"));
        let cli = with_field(with_field(devin_entry(), "transport", json!("cli-resume")), "dialect", json!("codex"));
        assert!(load(with_field(cli, "env", json!({}))).unwrap_err().contains("only for transport acp"));
    }

    #[test]
    fn shipped_adapters_parse() {
        let adapters = load_adapters(None).unwrap();
        assert_eq!(adapters.len(), 6);
        assert_eq!(adapters[0].name, "codex");
    }

    #[test]
    fn snake_case_keys_map_to_camel_case_and_patterns_compile() {
        let file = write_adapters(&json!([devin_entry()]));
        let adapters = load_adapters(Some(&file)).unwrap();
        let adapter = &adapters[0];

        assert_eq!(adapter.model_flag.as_deref(), Some("--model"));
        assert_eq!(adapter.default_model.as_deref(), Some("swe-2-high"));
        assert!(adapter.usage_limit_patterns[0]
            .is_match("hit the rate limit")
            .unwrap());
    }

    #[test]
    fn default_model_is_optional() {
        let entry = without_field(devin_entry(), "default_model");
        let file = write_adapters(&json!([entry]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert_eq!(adapters[0].default_model, None);
    }

    #[test]
    fn an_acp_entry_without_model_flag_passes_the_args_alone_with_a_model() {
        let entry = without_field(without_field(devin_entry(), "default_model"), "model_flag");
        let file = write_adapters(&json!([entry]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert_eq!(
            adapter_args(&adapters[0], Some("swe-2-max")),
            vec!["acp".to_owned()]
        );
    }

    #[test]
    fn default_model_without_model_flag_is_rejected() {
        let entry = without_field(devin_entry(), "model_flag");
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"default_model\" needs a \"model_flag\"",
                file.display()
            )
        );
    }

    #[test]
    fn env_cannot_set_pi_coding_agent_dir() {
        let entry = with_field(devin_entry(), "env", json!({ "PI_CODING_AGENT_DIR": "/moved/pi" }));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"env\" must not set PI_CODING_AGENT_DIR; set it for agent-sidekick itself, so the policy protects that folder",
                file.display()
            )
        );
    }

    #[test]
    fn idle_stop_ms_maps_to_idle_stop_ms_and_must_be_a_positive_integer() {
        let entry = with_field(devin_entry(), "idle_stop_ms", json!(600000));
        let file = write_adapters(&json!([entry]));
        assert_eq!(
            load_adapters(Some(&file)).unwrap()[0].idle_stop_ms,
            Some(600000)
        );

        for bad in [json!(0), json!(-1), json!(1.5), json!("600000")] {
            let entry = with_field(devin_entry(), "idle_stop_ms", bad);
            let file = write_adapters(&json!([entry]));
            assert!(load_error(&file).contains("idle_stop_ms"));
        }
    }

    #[test]
    fn hook_gate_true_is_read_on_an_acp_adapter() {
        let entry = with_field(devin_entry(), "hook_gate", json!(true));
        let file = write_adapters(&json!([entry]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert!(adapters[0].hook_gate);
    }

    #[test]
    fn hook_gate_on_cli_resume_is_rejected() {
        let entry = with_field(cli_resume_entry("claude"), "hook_gate", json!(true));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"hook_gate\" is only for transport acp",
                file.display()
            )
        );
    }

    #[test]
    fn a_string_hook_gate_is_rejected() {
        let entry = with_field(devin_entry(), "hook_gate", json!("true"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"hook_gate\" must be true or false",
                file.display()
            )
        );
    }

    #[test]
    fn cli_resume_with_a_dialect_is_valid() {
        let mut entry = with_field(devin_entry(), "transport", json!("cli-resume"));
        entry = with_field(entry, "dialect", json!("codex"));
        let file = write_adapters(&json!([entry]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert_eq!(adapters[0].transport, Transport::CliResume);
        assert_eq!(adapters[0].dialect, Some(Dialect::Codex));
    }

    #[test]
    fn claude_options_default_when_the_keys_are_absent() {
        let file = write_adapters(&json!([cli_resume_entry("claude")]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert_eq!(
            adapters[0]
                .claude
                .tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["Bash", "Read", "Edit", "Write", "Glob", "Grep"]
        );
        assert!(adapters[0].claude.user_settings);
    }

    #[test]
    fn explicit_claude_options_are_parsed() {
        let entry = with_field(
            with_field(
                cli_resume_entry("claude"),
                "tools",
                json!(["Bash", "WebFetch"]),
            ),
            "user_settings",
            json!(false),
        );
        let file = write_adapters(&json!([entry]));
        let adapters = load_adapters(Some(&file)).unwrap();

        assert_eq!(
            adapters[0]
                .claude
                .tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["Bash", "WebFetch"]
        );
        assert!(!adapters[0].claude.user_settings);
    }

    #[test]
    fn claude_options_on_a_codex_entry_are_rejected() {
        for (key, value) in [("tools", json!(["Bash"])), ("user_settings", json!(false))] {
            let entry = with_field(cli_resume_entry("codex"), key, value);
            let file = write_adapters(&json!([entry]));

            assert_eq!(
                load_error(&file),
                format!(
                    "adapters at {}: entry 0 \"{key}\" is only for dialect claude",
                    file.display()
                )
            );
        }
    }

    #[test]
    fn tools_must_be_a_non_empty_array_of_non_empty_strings() {
        for bad in [json!([]), json!([""]), json!(["Bash", 3]), json!("Bash")] {
            let entry = with_field(cli_resume_entry("claude"), "tools", bad);
            let file = write_adapters(&json!([entry]));

            assert_eq!(
                load_error(&file),
                format!(
                    "adapters at {}: entry 0 \"tools\" must be a non-empty array of non-empty strings",
                    file.display()
                )
            );
        }
    }

    #[test]
    fn user_settings_must_be_a_boolean() {
        let entry = with_field(cli_resume_entry("claude"), "user_settings", json!("false"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"user_settings\" must be a boolean",
                file.display()
            )
        );
    }

    #[test]
    fn cli_resume_without_a_dialect_is_rejected_with_the_entry_index() {
        let other = with_field(
            with_field(devin_entry(), "name", json!("other")),
            "transport",
            json!("cli-resume"),
        );
        let file = write_adapters(&json!([devin_entry(), other]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 1 \"dialect\" must be one of claude, codex",
                file.display()
            )
        );
    }

    #[test]
    fn an_unknown_dialect_is_rejected_with_the_entry_index() {
        let mut entry = with_field(devin_entry(), "transport", json!("cli-resume"));
        entry = with_field(entry, "dialect", json!("gemini"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"dialect\" must be one of claude, codex",
                file.display()
            )
        );
    }

    #[test]
    fn a_dialect_on_an_acp_adapter_is_rejected_with_the_entry_index() {
        let entry = with_field(devin_entry(), "dialect", json!("claude"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"dialect\" is only for transport cli-resume",
                file.display()
            )
        );
    }

    #[test]
    fn an_unknown_transport_is_rejected() {
        let entry = with_field(devin_entry(), "transport", json!("bogus"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"transport\" must be one of acp, cli-resume",
                file.display()
            )
        );
    }

    #[test]
    fn a_duplicate_name_is_rejected() {
        let file = write_adapters(&json!([devin_entry(), devin_entry()]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: duplicate adapter name \"devin\"",
                file.display()
            )
        );
    }

    #[test]
    fn an_empty_list_is_rejected() {
        let file = write_adapters(&json!([]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: expected a non-empty JSON array",
                file.display()
            )
        );
    }

    #[test]
    fn a_missing_command_is_rejected() {
        let entry = without_field(devin_entry(), "command");
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"command\" must be a string",
                file.display()
            )
        );
    }

    #[test]
    fn an_account_is_read() {
        let file = write_adapters(&json!([with_field(devin_entry(), "account", json!("pro"))]));
        let adapters = load_adapters(Some(&file)).unwrap();
        assert_eq!(adapters[0].account.as_deref(), Some("pro"));
    }

    #[test]
    fn no_account_reads_none() {
        let file = write_adapters(&json!([devin_entry()]));
        assert_eq!(load_adapters(Some(&file)).unwrap()[0].account, None);
    }

    #[test]
    fn an_account_that_is_not_a_string_is_rejected() {
        let file = write_adapters(&json!([with_field(devin_entry(), "account", json!(7))]));
        assert_eq!(load_error(&file), format!("adapters at {}: entry 0 \"account\" must be a string", file.display()));
    }

    #[test]
    fn args_must_be_strings() {
        let entry = with_field(devin_entry(), "args", json!(["acp", 3]));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"args\" must be an array of strings",
                file.display()
            )
        );
    }

    #[test]
    fn an_invalid_pattern_is_rejected() {
        let entry = with_field(devin_entry(), "usage_limit_patterns", json!(["("]));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 has an invalid usage_limit_patterns entry \"(\"",
                file.display()
            )
        );
    }

    #[test]
    fn a_default_model_outside_allowed_models_is_rejected() {
        let entry = with_field(devin_entry(), "allowed_models", json!("^swe-2-1(-max)?$"));
        let file = write_adapters(&json!([entry]));

        assert_eq!(
            load_error(&file),
            format!(
                "adapters at {}: entry 0 \"default_model\" must match \"allowed_models\"",
                file.display()
            )
        );
    }

    #[test]
    fn no_name_gives_the_first_adapter() {
        let adapters = vec![
            adapter("devin", "devin", &["acp"], "--model"),
            adapter("other", "other", &[], "-m"),
        ];

        assert_eq!(find_adapter(&adapters, None).unwrap().name, "devin");
    }

    #[test]
    fn a_name_picks_that_adapter() {
        let adapters = vec![
            adapter("devin", "devin", &["acp"], "--model"),
            adapter("other", "other", &[], "-m"),
        ];

        assert_eq!(
            find_adapter(&adapters, Some("other")).unwrap().name,
            "other"
        );
    }

    #[test]
    fn an_unknown_name_gives_undefined() {
        let adapters = vec![
            adapter("devin", "devin", &["acp"], "--model"),
            adapter("other", "other", &[], "-m"),
        ];

        assert!(find_adapter(&adapters, Some("nope")).is_none());
    }

    #[test]
    fn a_model_is_appended_after_the_args_through_model_flag() {
        let adapter = adapter("devin", "devin", &["acp"], "--model");

        assert_eq!(
            adapter_args(&adapter, Some("swe-2-max")),
            vec![
                "acp".to_owned(),
                "--model".to_owned(),
                "swe-2-max".to_owned()
            ]
        );
    }

    #[test]
    fn no_model_gives_the_args_alone() {
        let adapter = adapter("devin", "devin", &["acp"], "--model");

        assert_eq!(adapter_args(&adapter, None), vec!["acp".to_owned()]);
    }
}

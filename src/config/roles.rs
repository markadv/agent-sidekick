use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::adapters::Adapter;

pub const SHIPPED_ROLES: &str = include_str!("../../config/agent-roles.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Executor,
    Reviewer,
    Labeller,
    Verifier,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Executor => "executor",
            Role::Reviewer => "reviewer",
            Role::Labeller => "labeller",
            Role::Verifier => "verifier",
        }
    }
}

pub const ROLES: [Role; 4] = [
    Role::Executor,
    Role::Reviewer,
    Role::Labeller,
    Role::Verifier,
];

pub type Roles = HashMap<Role, Vec<String>>;

pub fn parse_roles(text: &str, source: &str, adapters: &[Adapter]) -> Result<Roles, String> {
    let where_ = format!("roles at {source}");
    let parsed: Value = serde_json::from_str(text).map_err(|error| format!("{where_}: {error}"))?;
    let record = parsed
        .as_object()
        .ok_or_else(|| format!("{where_}: expected a JSON object"))?;

    let known: Vec<&str> = adapters
        .iter()
        .map(|adapter| adapter.name.as_str())
        .collect();
    let mut roles = HashMap::new();
    for role in ROLES {
        let role_name = role.as_str();
        let list = record.get(role_name);
        let valid = matches!(
            list,
            Some(Value::Array(names))
                if !names.is_empty() && names.iter().all(Value::is_string)
        );
        if !valid {
            return Err(format!(
                "{where_}: \"{role_name}\" must be a non-empty array of adapter names"
            ));
        }
        let names = list
            .and_then(Value::as_array)
            .expect("role array shape was validated");
        let mut seen = HashSet::new();
        let mut role_adapters = Vec::with_capacity(names.len());
        for name in names.iter().filter_map(Value::as_str) {
            if !known.contains(&name) {
                return Err(format!(
                    "{where_}: \"{role_name}\" names unknown adapter \"{name}\" (known: {})",
                    known.join(", ")
                ));
            }
            if !seen.insert(name) {
                return Err(format!(
                    "{where_}: \"{role_name}\" lists adapter \"{name}\" twice"
                ));
            }
            role_adapters.push(name.to_owned());
        }
        roles.insert(role, role_adapters);
    }
    Ok(roles)
}

pub fn load_roles(path: Option<&Path>, adapters: &[Adapter]) -> Result<Roles, String> {
    match path {
        Some(path) => {
            let source = path.display().to_string();
            let text =
                fs::read_to_string(path).map_err(|error| format!("roles at {source}: {error}"))?;
            parse_roles(&text, &source, adapters)
        }
        None => parse_roles(SHIPPED_ROLES, "shipped roles", adapters),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{json, Value};

    use super::{load_roles, Roles, ROLES};
    use crate::config::adapters::{load_adapters, Adapter, ClaudeOptions, Dialect, Transport};

    static NEXT_TEMP_DIR: AtomicUsize = AtomicUsize::new(0);

    fn write_roles(content: &Value) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "agent-roles-{}-{}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("roles.json");
        fs::write(&file, serde_json::to_string(content).unwrap()).unwrap();
        file
    }

    fn adapter(
        name: &str,
        transport: Transport,
        dialect: Option<Dialect>,
        command: &str,
        args: &[&str],
        model_flag: &str,
    ) -> Adapter {
        Adapter {
            name: name.to_owned(),
            transport,
            dialect,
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

    fn adapters() -> Vec<Adapter> {
        vec![
            adapter("devin", Transport::Acp, None, "devin", &["acp"], "--model"),
            adapter(
                "claude",
                Transport::CliResume,
                None,
                "claude",
                &[],
                "--model",
            ),
            adapter(
                "codex",
                Transport::CliResume,
                Some(Dialect::Codex),
                "codex",
                &[],
                "-m",
            ),
        ]
    }

    fn good_roles_json() -> Value {
        json!({
            "executor": ["devin", "claude"],
            "reviewer": ["devin", "claude"],
            "labeller": ["devin", "claude"],
            "verifier": ["devin", "claude"]
        })
    }

    fn good_roles() -> Roles {
        ROLES
            .iter()
            .map(|role| (*role, vec!["devin".to_owned(), "claude".to_owned()]))
            .collect()
    }

    fn load_error(file: &Path, adapters: &[Adapter]) -> String {
        load_roles(Some(file), adapters).unwrap_err()
    }

    #[test]
    fn the_repo_roles_file_loads_against_the_repo_adapters_with_codex_then_claude_in_every_role() {
        let live = concat!(env!("CARGO_MANIFEST_DIR"), "/config/agent-roles.json");
        let repo_adapters = load_adapters(Some(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/config/agent-adapters.json"
        ))))
        .unwrap();

        let roles = load_roles(Some(Path::new(live)), &repo_adapters).unwrap();

        let expected: Roles = ROLES
            .iter()
            .map(|role| (*role, vec!["codex".to_owned(), "claude".to_owned()]))
            .collect();
        assert_eq!(roles, expected);
    }

    #[test]
    fn keys_other_than_the_three_roles_are_ignored() {
        let mut content = good_roles_json();
        content
            .as_object_mut()
            .unwrap()
            .insert("routes".to_owned(), json!({ "mechanical": "devin" }));
        let file = write_roles(&content);

        assert_eq!(load_roles(Some(&file), &adapters()).unwrap(), good_roles());
    }

    #[test]
    fn a_missing_role_is_rejected() {
        let mut content = good_roles_json();
        content.as_object_mut().unwrap().remove("labeller");
        let file = write_roles(&content);
        let adapters = adapters();

        assert_eq!(
            load_error(&file, &adapters),
            format!(
                "roles at {}: \"labeller\" must be a non-empty array of adapter names",
                file.display()
            )
        );
    }

    #[test]
    fn an_empty_role_is_rejected() {
        let mut content = good_roles_json();
        content
            .as_object_mut()
            .unwrap()
            .insert("reviewer".to_owned(), json!([]));
        let file = write_roles(&content);
        let adapters = adapters();

        assert_eq!(
            load_error(&file, &adapters),
            format!(
                "roles at {}: \"reviewer\" must be a non-empty array of adapter names",
                file.display()
            )
        );
    }

    #[test]
    fn an_unknown_adapter_is_rejected() {
        let mut content = good_roles_json();
        content
            .as_object_mut()
            .unwrap()
            .insert("executor".to_owned(), json!(["devin", "gemini"]));
        let file = write_roles(&content);
        let adapters = adapters();

        assert_eq!(
            load_error(&file, &adapters),
            format!(
                "roles at {}: \"executor\" names unknown adapter \"gemini\" (known: devin, claude, codex)",
                file.display()
            )
        );
    }

    #[test]
    fn an_adapter_listed_twice_is_rejected() {
        let mut content = good_roles_json();
        content
            .as_object_mut()
            .unwrap()
            .insert("executor".to_owned(), json!(["devin", "devin"]));
        let file = write_roles(&content);
        let adapters = adapters();

        assert_eq!(
            load_error(&file, &adapters),
            format!(
                "roles at {}: \"executor\" lists adapter \"devin\" twice",
                file.display()
            )
        );
    }
}

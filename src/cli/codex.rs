use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::cli::codex_stream::CodexTurnParser;
use crate::cli::dialect::{block_entry, CliDialect, DialectTurn, SessionOrigin, TurnArgsInput};
use crate::config::adapters::Dialect;
use crate::policy::gate::{lock_record, GateRecord};
use crate::policy::canonical_path_key;
use crate::util::is_record;

const HOOK_TIMEOUT_SECONDS: u8 = 15;
const GATED_KINDS: [&str; 2] = ["execute", "edit"];

// "other" is every unknown tool item. A count would let one tool's approval cover another tool's item, so only
// an approval whose tool_use_id is the item's id covers it. Codex gives a web_search item that id (probe 2026-10-12).
const GUARDED_KINDS: [&str; 3] = ["execute", "edit", "other"];

pub struct CodexDialect;

impl CliDialect for CodexDialect {
    fn name(&self) -> Dialect {
        Dialect::Codex
    }

    fn session_origin(&self) -> SessionOrigin {
        SessionOrigin::Harness
    }

    // `-s workspace-write` refused a shell write and an apply_patch into ~/.claude (probe 2026-10-21, codex 0.163.0).
    fn write_sandboxed(&self) -> bool {
        true
    }

    fn turn_args(&self, input: &TurnArgsInput) -> Vec<String> {
        // No MCP servers, as --strict-mcp-config does for claude; an unknown tool item still closes the lane.
        let hook = vec![
            "--dangerously-bypass-hook-trust".to_owned(),
            "-c".to_owned(),
            codex_hook_config(input.hook_command),
            "-c".to_owned(),
            "mcp_servers={}".to_owned(),
        ];
        let model = input
            .model
            .map(|model| vec![input.model_flag.to_owned(), model.to_owned()])
            .unwrap_or_default();
        let mut args = input.adapter_args.to_vec();
        if input.resume {
            args.extend(
                ["exec", "resume", input.session_id, "--json"].map(|arg| arg.to_owned()),
            );
            args.extend(hook);
            args.extend(
                ["-c", "sandbox_mode=\"workspace-write\""].map(|arg| arg.to_owned()),
            );
            args.extend(model);
            args.push("-".to_owned());
            return args;
        }
        args.extend(
            ["exec", "--json", "-C", input.cwd, "-s", "workspace-write"]
                .map(|arg| arg.to_owned()),
        );
        args.extend(hook);
        args.extend(model);
        args.push("-".to_owned());
        args
    }

    fn open_turn(
        &self,
        record: Arc<Mutex<GateRecord>>,
        emit: Box<dyn FnMut(Value) + Send>,
        cwd: &str,
    ) -> Box<dyn DialectTurn> {
        let parser = CodexTurnParser::new(emit);
        let (baseline, patch_baseline, denied_from) = {
            let gate = lock_record(&record);
            let baseline: HashMap<String, usize> = GATED_KINDS
                .iter()
                .map(|kind| {
                    (
                        (*kind).to_owned(),
                        gate.approved_kinds.get(*kind).copied().unwrap_or(0),
                    )
                })
                .collect();
            (
                baseline,
                gate.approved_patch_paths.len(),
                gate.denials.len(),
            )
        };
        Box::new(CodexTurn {
            parser,
            record,
            cwd: cwd.to_owned(),
            baseline,
            patch_baseline,
            denied_from,
            completed: HashMap::new(),
        })
    }

    fn session_exists(&self, session_id: &str) -> bool {
        rollout_file_at(&sessions_root(), session_id).is_some()
    }

    fn budget(&self, session_id: &str) -> Map<String, Value> {
        read_budget_at(&sessions_root(), session_id)
    }
}

struct CodexTurn {
    parser: CodexTurnParser,
    record: Arc<Mutex<GateRecord>>,
    cwd: String,
    baseline: HashMap<String, usize>,
    patch_baseline: usize,
    denied_from: usize,
    completed: HashMap<String, usize>,
}

impl DialectTurn for CodexTurn {
    fn feed(&mut self, event: &Value) -> Result<(), String> {
        self.parser.feed(event)
    }

    fn result(&self) -> Option<crate::cli::TurnEnd> {
        self.parser.result().cloned()
    }

    fn seen_session_id(&self) -> Option<String> {
        self.parser.thread_id().map(str::to_owned)
    }

    fn rate_limited(&self) -> bool {
        false
    }

    fn mcp_violation(&self) -> Option<String> {
        None
    }

    fn ungated(&mut self, update: &Value) -> Option<String> {
        let patch_paths = {
            let record = lock_record(&self.record);
            record
                .approved_patch_paths
                .get(self.patch_baseline..)
                .unwrap_or(&[])
                .to_vec()
        };
        if let Some(stray) = stray_edit_path(update, &self.cwd, &patch_paths) {
            return Some(stray);
        }
        let call = guarded_call(update)?;
        if call.kind == "other" {
            let approved = lock_record(&self.record).approved.contains(&call.id);
            if approved {
                return None;
            }
            return Some(format!("{} (other: not approved by id)", call.id));
        }
        let done = self.completed.get(&call.kind).copied().unwrap_or(0) + 1;
        self.completed.insert(call.kind.clone(), done);
        let current = lock_record(&self.record)
            .approved_kinds
            .get(&call.kind)
            .copied()
            .unwrap_or(0);
        let baseline = self.baseline.get(&call.kind).copied().unwrap_or(0);
        let approved = current - baseline;
        if done <= approved {
            return None;
        }
        Some(format!(
            "{} ({}: {} completed, {} approved)",
            call.id, call.kind, done, approved
        ))
    }

    fn report_denials(&self, on_blocked: &mut dyn FnMut(String)) {
        let denials = {
            let record = lock_record(&self.record);
            record
                .denials
                .get(self.denied_from..)
                .unwrap_or(&[])
                .to_vec()
        };
        for denial in denials {
            on_blocked(block_entry(
                &denial.tool_name,
                &denial.tool_input,
                Some(&denial.reason),
                denial.severity,
                denial.cwd.as_deref(),
            ));
        }
        for warning in self.parser.warnings() {
            eprintln!("agent-sidekick: codex warning: {warning}");
        }
    }
}

/// The per-run PreToolUse hook as a TOML `-c` value; the command is a TOML basic string.
fn codex_hook_config(hook_command: &str) -> String {
    let command = Value::String(hook_command.to_owned());
    format!(
        "hooks.PreToolUse=[{{matcher=\"*\",hooks=[{{type=\"command\",command={command},timeout={HOOK_TIMEOUT_SECONDS}}}]}}]"
    )
}

// The count check leaves one spare edit credit per apply_patch — two hook
// approvals, one file_change item — so every path a file_change names must also
// trace to a patch this turn approved. An update that cannot name its paths
// closes the lane the same way: the write it reports is unverifiable.
fn stray_edit_path(update: &Value, cwd: &str, approved_patch_paths: &[String]) -> Option<String> {
    if !is_record(update) || update.get("kind").and_then(Value::as_str) != Some("edit") {
        return None;
    }
    let session_update = update.get("sessionUpdate").and_then(Value::as_str);
    if session_update != Some("tool_call") && session_update != Some("tool_call_update") {
        return None;
    }
    let id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("(no toolCallId)");
    // realPath reconciles the spellings (/var vs /private/var, /tmp vs /private/tmp): the hook's cwd is the physical getcwd while the lane keeps the logical one.
    let approved: HashSet<String> = approved_patch_paths
        .iter()
        .map(|target| canonical_path_key(cwd, target))
        .collect();
    let raw_paths = match update.get("rawInput") {
        Some(raw_input) if is_record(raw_input) => raw_input.get("paths"),
        _ => None,
    };
    let paths = match raw_paths {
        Some(Value::Array(paths)) => paths,
        _ => {
            return Some(format!(
                "{id} (edit: carried no change paths to check against this turn's approved patches)"
            ))
        }
    };
    for target in paths {
        let Some(target_text) = target.as_str() else {
            return Some(format!(
                "{id} (edit: a file_change carried no path to check against this turn's approved patches)"
            ));
        };
        if crate::policy::is_drive_relative(target_text)
            || !approved.contains(&canonical_path_key(cwd, target_text))
        {
            return Some(format!(
                "{id} (edit: {target_text} is outside this turn's approved apply_patch paths)"
            ));
        }
    }
    None
}

// A failed command still ran, so every terminal update of a guarded kind is counted.
fn guarded_call(update: &Value) -> Option<GuardedCall> {
    if !is_record(update) || update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call_update") {
        return None;
    }
    let kind = update.get("kind").and_then(Value::as_str)?;
    if !GUARDED_KINDS.contains(&kind) {
        return None;
    }
    let id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("(no toolCallId)")
        .to_owned();
    Some(GuardedCall {
        id,
        kind: kind.to_owned(),
    })
}

struct GuardedCall {
    id: String,
    kind: String,
}

fn sessions_root() -> PathBuf {
    if let Some(root) = std::env::var_os("AGENT_SIDEKICK_CODEX_SESSIONS") {
        return PathBuf::from(root);
    }
    std::env::home_dir()
        .unwrap_or_default()
        .join(".codex")
        .join("sessions")
}

/// Codex writes one rollout per thread at <sessions>/YYYY/MM/DD/rollout-<stamp>-<thread_id>.jsonl.
fn rollout_file_at(root: &Path, thread_id: &str) -> Option<PathBuf> {
    let suffix = format!("-{thread_id}.jsonl");
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("rollout-") && name.ends_with(&suffix) {
            return Some(path);
        }
        let is_dir = entry
            .file_type()
            .map(|file_type| file_type.is_dir())
            .unwrap_or(false);
        if is_dir {
            if let Some(found) = rollout_file_at(&path, thread_id) {
                return Some(found);
            }
        }
    }
    None
}

fn read_budget_at(root: &Path, thread_id: &str) -> Map<String, Value> {
    let Some(file) = rollout_file_at(root, thread_id) else {
        return Map::new();
    };
    let Ok(text) = fs::read_to_string(file) else {
        return Map::new();
    };
    let Some(primary) = last_primary_limit(&text) else {
        return Map::new();
    };
    let mut budget = Map::new();
    budget.insert(
        "limit_used_percent".to_owned(),
        primary.get("used_percent").cloned().unwrap_or(Value::Null),
    );
    budget.insert(
        "limit_resets_at".to_owned(),
        primary.get("resets_at").cloned().unwrap_or(Value::Null),
    );
    budget
}

fn last_primary_limit(text: &str) -> Option<Value> {
    text.lines().rev().find_map(primary_limit)
}

fn primary_limit(line: &str) -> Option<Value> {
    let row = serde_json::from_str::<Value>(line).ok()?;
    if !is_record(&row) {
        return None;
    }
    let payload = row.get("payload")?;
    if !is_record(payload) || payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let limits = payload.get("rate_limits")?;
    if !is_record(limits) {
        return None;
    }
    let primary = limits.get("primary")?;
    if !is_record(primary) {
        return None;
    }
    Some(primary.clone())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::{read_budget_at, CodexDialect};
    use crate::cli::dialect::{CliDialect, DialectTurn, TurnArgsInput};
    use crate::config::adapters::ClaudeOptions;
    use crate::policy::gate::{lock_record, GateRecord};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn record() -> Arc<Mutex<GateRecord>> {
        Arc::new(Mutex::new(GateRecord::default()))
    }

    fn open_turn(record: &Arc<Mutex<GateRecord>>) -> Box<dyn DialectTurn> {
        CodexDialect.open_turn(Arc::clone(record), Box::new(|_: Value| {}), "/w")
    }

    fn approve_patch(record: &Arc<Mutex<GateRecord>>, paths: &[&str]) {
        let mut gate = lock_record(record);
        for path in paths {
            gate.approved_patch_paths.push((*path).to_owned());
        }
        *gate.approved_kinds.entry("edit".to_owned()).or_insert(0) += 1;
    }

    fn edit_update(id: &str, paths: &[&str]) -> Value {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "kind": "edit",
            "rawInput": { "paths": paths },
        })
    }

    fn execute_update(id: &str) -> Value {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "kind": "execute",
        })
    }

    fn other_update(id: &str) -> Value {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "kind": "other",
        })
    }

    fn rollout_file(root: &Path, thread_id: &str) -> PathBuf {
        root.join("2026")
            .join("10")
            .join("03")
            .join(format!("rollout-2026-10-03T00-00-00-{thread_id}.jsonl"))
    }

    fn write_rollout(root: &Path, thread_id: &str, rows: &[Value]) {
        let file = rollout_file(root, thread_id);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = rows
            .iter()
            .map(|row| serde_json::to_string(row).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(file, format!("{text}\n")).unwrap();
    }

    #[test]
    fn turn_args_for_a_new_turn_with_a_model_are_exact() {
        let adapter_args = strings(&["--adapter"]);
        let input = TurnArgsInput {
            adapter_args: &adapter_args,
            session_id: "thread-1",
            resume: false,
            cwd: "/w",
            model_flag: "-m",
            model: Some("gpt-6"),
            hook_command: "hook --run",
            claude: &ClaudeOptions::default(),
        };

        assert_eq!(
            CodexDialect.turn_args(&input),
            strings(&[
                "--adapter",
                "exec",
                "--json",
                "-C",
                "/w",
                "-s",
                "workspace-write",
                "--dangerously-bypass-hook-trust",
                "-c",
                "hooks.PreToolUse=[{matcher=\"*\",hooks=[{type=\"command\",command=\"hook --run\",timeout=15}]}]",
                "-c",
                "mcp_servers={}",
                "-m",
                "gpt-6",
                "-",
            ])
        );
    }

    #[test]
    fn turn_args_for_a_resume_without_a_model_are_exact() {
        let adapter_args = strings(&["--adapter"]);
        let input = TurnArgsInput {
            adapter_args: &adapter_args,
            session_id: "thread-1",
            resume: true,
            cwd: "/w",
            model_flag: "-m",
            model: None,
            hook_command: "hook --run",
            claude: &ClaudeOptions::default(),
        };

        assert_eq!(
            CodexDialect.turn_args(&input),
            strings(&[
                "--adapter",
                "exec",
                "resume",
                "thread-1",
                "--json",
                "--dangerously-bypass-hook-trust",
                "-c",
                "hooks.PreToolUse=[{matcher=\"*\",hooks=[{type=\"command\",command=\"hook --run\",timeout=15}]}]",
                "-c",
                "mcp_servers={}",
                "-c",
                "sandbox_mode=\"workspace-write\"",
                "-",
            ])
        );
    }

    #[test]
    fn budget_uses_the_last_token_count_rows_primary_values() {
        let root = tempfile::tempdir().unwrap();
        let thread_id = "thread-1";
        write_rollout(
            root.path(),
            thread_id,
            &[
                json!({
                    "payload": {
                        "type": "token_count",
                        "rate_limits": { "primary": { "used_percent": 1.0, "resets_at": 100 } },
                    },
                }),
                json!({
                    "payload": {
                        "type": "token_count",
                        "rate_limits": { "primary": { "used_percent": 2.5, "resets_at": 200 } },
                    },
                }),
            ],
        );

        let budget = read_budget_at(root.path(), thread_id);

        assert_eq!(
            budget.get("limit_used_percent").and_then(Value::as_f64),
            Some(2.5)
        );
        assert_eq!(
            budget.get("limit_resets_at").and_then(Value::as_u64),
            Some(200)
        );
    }

    #[test]
    fn budget_with_no_rollout_is_empty() {
        let root = tempfile::tempdir().unwrap();

        assert!(read_budget_at(root.path(), "missing-thread").is_empty());
    }

    #[test]
    fn budget_with_a_directory_named_like_a_rollout_is_empty() {
        let root = tempfile::tempdir().unwrap();
        let thread_id = "thread-1";
        fs::create_dir_all(rollout_file(root.path(), thread_id)).unwrap();

        assert!(read_budget_at(root.path(), thread_id).is_empty());
    }

    #[test]
    fn an_approved_patch_path_keeps_the_lane() {
        let record = record();
        let mut turn = open_turn(&record);
        approve_patch(&record, &["/w/a.rs"]);

        assert_eq!(
            turn.ungated(&edit_update("item_1", &["/w/a.rs"])),
            None
        );
    }

    #[test]
    fn a_file_change_on_an_unapproved_path_names_that_path() {
        let record = record();
        let mut turn = open_turn(&record);
        approve_patch(&record, &["/w/a.rs"]);

        assert_eq!(
            turn.ungated(&edit_update("item_1", &["/w/b.rs"])),
            Some(
                "item_1 (edit: /w/b.rs is outside this turn's approved apply_patch paths)"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_path_approved_before_open_turn_does_not_cover_this_turn() {
        let record = record();
        approve_patch(&record, &["/w/a.rs"]);
        let mut turn = open_turn(&record);

        assert_eq!(
            turn.ungated(&edit_update("item_1", &["/w/a.rs"])),
            Some(
                "item_1 (edit: /w/a.rs is outside this turn's approved apply_patch paths)"
                    .to_owned()
            )
        );
    }

    #[test]
    fn relative_and_absolute_spellings_of_an_approved_path_both_pass() {
        let record = record();
        let mut turn = open_turn(&record);
        approve_patch(&record, &["/w/a.rs"]);

        assert_eq!(
            turn.ungated(&edit_update("item_1", &["a.rs", "/w/a.rs"])),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_relative_file_change_closes_the_lane_even_when_it_could_fold_into_an_approved_path() {
        let record = record();
        let mut turn = open_turn(&record);
        approve_patch(&record, &["repo\\a.txt"]);

        assert_eq!(
            turn.ungated(&edit_update("item_1", &["C:..\\repo\\a.txt"])),
            Some(
                "item_1 (edit: C:..\\repo\\a.txt is outside this turn's approved apply_patch paths)"
                    .to_owned()
            )
        );
    }

    #[test]
    fn completed_execute_calls_consume_only_approvals_since_open() {
        let record = record();
        let mut turn = open_turn(&record);
        lock_record(&record)
            .approved_kinds
            .insert("execute".to_owned(), 1);

        assert_eq!(turn.ungated(&execute_update("exec-1")), None);
        assert_eq!(
            turn.ungated(&execute_update("exec-2")),
            Some("exec-2 (execute: 2 completed, 1 approved)".to_owned())
        );
    }

    #[test]
    fn an_other_update_passes_only_when_its_exact_id_is_approved() {
        let record = record();
        let mut turn = open_turn(&record);
        lock_record(&record).approved.insert("web-1".to_owned());

        assert_eq!(turn.ungated(&other_update("web-1")), None);
        assert_eq!(
            turn.ungated(&other_update("web-2")),
            Some("web-2 (other: not approved by id)".to_owned())
        );
    }
}

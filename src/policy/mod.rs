pub mod gate;
pub mod hook;
mod rm_targets;

use crate::types::{
    BlockSeverity, PermissionDecision, PermissionKind, PermissionOutcome, PermissionRequest,
    PermissionTool,
};
use fancy_regex::Regex;
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(windows)]
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy)]
pub struct PolicyContext<'a> {
    pub extra_deny: &'a [Regex],
    pub workspace_root: Option<&'a str>,
    pub socket_dir: Option<&'a str>,
    pub write_sandboxed: bool,
}

#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub lane: String,
    pub request: PermissionRequest,
    pub decision: PermissionDecision,
    pub self_test: Option<bool>,
    pub site: Option<String>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedKind {
    GitHooks,
    AgentConfig,
}

static GH_PR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"(?<![A-Za-z0-9_])gh\s+pr\s+(create|merge)(?![A-Za-z0-9_])")
});
static DATA_HEREDOC_OPENER: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?:^|&&|;|\n)[ \t]*(?:cat[ \t]+>>?[ \t]*[^ \t\n\r\x0B\f|;&<>#][^ \t\n\r\x0B\f|;&<>]*|tee(?:[ \t]+-a)?[ \t]+[^ \t\n\r\x0B\f|;&<>#-][^ \t\n\r\x0B\f|;&<>]*)[ \t]+<<(-?)[ \t]*(['"])([A-Za-z_][A-Za-z0-9_]*)\2[ \t]*(?=\n)"#,
    )
});
static SETUP_STEP: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"\A[ \t]*(?:mkdir(?:[ \t]+-p)?|cd)(?:[ \t]+[^ \t\n\r\x0B\f|;&<>`$()#'"\\]+)+[ \t]*\z"#,
    )
});
static EXCLUSION_GLOB: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?<=^|[ \t\n\r\x0B\f])(?:(?:-g|--i?glob)(?:=|[ \t\n\r\x0B\f]+)(?:'![^']*'|"![^"$`\\]*"|![^ \t\n\r\x0B\f;|&<>`$()'"\\]+)|--exclude(?:-dir)?(?:=|[ \t\n\r\x0B\f]+)(?:'[^']*'|"[^"$`\\]*"|[^ \t\n\r\x0B\f;|&<>`$()'"\\]+))(?=[ \t\n\r\x0B\f]|$)"#,
    )
});
static DESTRUCTIVE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?<![A-Za-z0-9_-])(?:rm|rmdir|shred|truncate|dd)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?:chmod|chown)\s+(?:-[a-zA-Z]*[rR]|--recursive)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])mv(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])find(?![A-Za-z0-9_])[^|;&]*(?:-delete|-exec\s+rm)(?![A-Za-z0-9_])",
    )
});
static STDIN_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"\|[ \t\n\r\x0B\f]*(?:sudo[ \t\n\r\x0B\f]+)?xargs(?![A-Za-z0-9_])")
});
#[cfg(not(windows))]
static ABSOLUTE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?:^|[ \t\n\r\x0B\f=:'"])(~[^ \t\n\r\x0B\f'"|;&()/]*(?:/[^ \t\n\r\x0B\f'"|;&()]*)?|/[^ \t\n\r\x0B\f'"|;&()]*)"#,
    )
});
#[cfg(windows)]
static ABSOLUTE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?:^|[ \t\n\r\x0B\f=:'"])(~[^ \t\n\r\x0B\f'"|;&()/\\]*(?:[\\/][^ \t\n\r\x0B\f'"|;&()]*)?|/[^ \t\n\r\x0B\f'"|;&()]*|[A-Za-z]:[\\/][^ \t\n\r\x0B\f'"|;&()]*|\\\\[^ \t\n\r\x0B\f'"|;&()]*|\\[^ \t\n\r\x0B\f'"|;&()]*)"#,
    )
});
static SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // `.env` is also the start of words such as `os.environ`, so in a command no letter may follow it, except the `s` of the
        // `.envs/` folder and the first letter of `.envrc` and `.envbak`: `.envr*` opens `.envrc`. No lookaround.
        r"\.env(?:[rbs]|[^A-Za-z]|$)",
        r"id_(rsa|ed25519)",
        r"\.ssh[\\/]",
        r"secrets?/|secrets\\(?:[^|]|$)|secret\\(?:\*|[\w.%$-]{2}|$)|[\\/]secrets?\\",
        r"credentials?",
        r"secret[^/]{0,200}\.(json|ya?ml)",
        r"key[^/]{0,200}\.pem",
        // `.key` is also a field name, so in a command both `key`s must sit in one path word.
        // No lookaround here: it would move the match to the backtracking engine, whose limit denies.
        r"key[^/\s;|&()<>=]{0,200}\.key(?:store|bak|chain|tab|[^A-Za-z]|$)",
        r"devin[\\/]config\.json",
        r"[\\/]etc[\\/](passwd|shadow)",
    ]
    .iter()
    // [\\/]: a Windows path separates with either slash, so C:\Users\u\.ssh\config is a secret.
    // Case-insensitive: macOS and Windows paths ignore case, so .ENV opens .env.
    .map(|pattern| compile(&format!("(?i){pattern}")))
    .collect()
});

/// A path the request names holds no code, so a `.key` name may have spaces or brackets.
static KEY_FILE_PATH: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)key[^/]{0,200}\.key"));
/// Nor can it hold `os.environ`, so `.envprod` or `.envs/` there is still a secret.
static ENV_FILE_PATH: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)\.env"));

fn compile(pattern: &str) -> Regex {
    // JS \b is an ASCII word boundary; the Unicode one here is not, so the patterns spell
    // each boundary as an ASCII lookaround. fancy-regex rejects inline (?-u:...), and
    // Unicode-off mode refuses negated classes on &str.
    Regex::new(pattern).expect("policy regex must compile")
}

fn matches_fail_closed(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(true)
}

fn deny(reason: String, severity: BlockSeverity) -> PermissionDecision {
    PermissionDecision {
        outcome: PermissionOutcome::Deny,
        reason,
        severity: Some(severity),
    }
}

pub fn decide_permission(
    req: &PermissionRequest,
    ctx: &PolicyContext<'_>,
) -> PermissionDecision {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decide_permission_inner(req, ctx)
    }))
    .unwrap_or_else(|payload| {
        deny(
            format!("policy evaluation failed: {}", panic_message(payload)),
            BlockSeverity::Soft,
        )
    })
}

fn decide_permission_inner(req: &PermissionRequest, ctx: &PolicyContext<'_>) -> PermissionDecision {
    if req.tool == Some(PermissionTool::ApplyPatch)
        && req.paths.as_ref().map(Vec::is_empty).unwrap_or(true)
    {
        return deny(
            "apply_patch names no file path that resolves, or has a malformed *** line".to_owned(),
            BlockSeverity::Soft,
        );
    }
    let subject = req
        .command
        .clone()
        .unwrap_or_else(|| req.paths.clone().unwrap_or_default().join(" "));
    if let Some(extra_hit) = ctx
        .extra_deny
        .iter()
        .find(|pattern| matches_fail_closed(pattern, &subject))
    {
        return deny(
            format!("matched configured deny pattern {}", extra_hit.as_str()),
            BlockSeverity::Hard,
        );
    }
    if let Some(socket_dir) = ctx.socket_dir {
        let command_text = std::iter::once(req.command.as_deref().unwrap_or(""));
        let path_text = req
            .paths
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(String::as_str);
        if command_text.chain(path_text).any(|text| text.contains(socket_dir)) {
            return deny(
                format!("names the policy socket directory {socket_dir}"),
                BlockSeverity::Hard,
            );
        }
    }
    if let Some(secret_hit) = secret_subjects(req)
        .iter()
        .filter_map(|text| {
            SECRET_PATTERNS
                .iter()
                .find(|pattern| matches_fail_closed(pattern, text))
        })
        .next()
        .or_else(|| {
            [&*KEY_FILE_PATH, &*ENV_FILE_PATH].into_iter().find(|pattern| {
                req.paths
                    .iter()
                    .flatten()
                    .any(|path| matches_fail_closed(pattern, path))
            })
        })
    {
        return deny(
            format!("touches secret material: matched {}", secret_hit.as_str()),
            BlockSeverity::Hard,
        );
    }
    let mut agent_config_hit: Option<String> = None;
    if matches!(req.kind, PermissionKind::Edit | PermissionKind::Execute) {
        let config_dirs = agent_config_dirs();
        let mut tokens = req.paths.clone().unwrap_or_default();
        tokens.extend(protected_scan_tokens(req.command.as_deref().unwrap_or("")));
        let hits: Vec<(String, Vec<ProtectedKind>)> = tokens
            .into_iter()
            .filter_map(|token| {
                let kinds = protected_kinds_in_any_dir(&token, req.dirs.as_deref(), &config_dirs);
                (!kinds.is_empty()).then_some((token, kinds))
            })
            .collect();
        if let Some(hit) = hits
            .iter()
            .find(|hit| hit.1.contains(&ProtectedKind::GitHooks))
        {
            return deny(
                format!("writes to {}, a protected path (.git/hooks)", hit.0),
                BlockSeverity::Hard,
            );
        }
        if !sandbox_keeps_config_out(ctx) {
            if let Some(hit) = hits
                .iter()
                .find(|hit| hit.1.contains(&ProtectedKind::AgentConfig))
            {
                agent_config_hit = Some(hit.0.clone());
            }
        }
    }
    if req.kind == PermissionKind::Execute {
        let command = req.command.as_deref().unwrap_or("");
        if is_git_push(command) {
            return deny("command is a git push".to_owned(), BlockSeverity::Hard);
        }
        if matches_fail_closed(&GH_PR_PATTERN, command) {
            return deny(
                format!("command matched deny pattern {}", GH_PR_PATTERN.as_str()),
                BlockSeverity::Hard,
            );
        }
        if matches_fail_closed(&DESTRUCTIVE, command) {
            if let Some(blocked) = destructive_block(command, req.dirs.as_deref(), ctx.workspace_root) {
                return blocked;
            }
        }
    }
    // Last, so a Hard deny (secrets, hooks, git push, …) is never downgraded to these Soft ones.
    if let Some(hit) = agent_config_hit {
        return deny(
            format!("names {hit}, a protected path (agent settings); ask the user to authorise it"),
            BlockSeverity::Soft,
        );
    }
    let mut inspected = req.paths.clone().unwrap_or_default();
    inspected.extend(candidate_tokens(req.command.as_deref().unwrap_or("")));
    if let Some(hit) = inspected
        .iter()
        .find(|target| is_drive_relative_shell_word(target))
    {
        return deny(
            format!(
                "names {hit}, a drive-relative path that resolves against a per-drive working directory the policy cannot see"
            ),
            BlockSeverity::Soft,
        );
    }
    if unscannable_equals_word(req.command.as_deref().unwrap_or("")) {
        return deny(
            format!("a word with more than {MAX_SCANNABLE_EQUALS_SIGNS} '=' cannot be scanned for paths"),
            BlockSeverity::Soft,
        );
    }
    PermissionDecision {
        outcome: PermissionOutcome::Approve,
        reason: format!("{} is allowed by bridge policy", req.kind.as_str()),
        severity: None,
    }
}

fn destructive_block(
    command: &str,
    dirs: Option<&[String]>,
    workspace_root: Option<&str>,
) -> Option<PermissionDecision> {
    let folders = match dirs {
        Some(dirs) if !dirs.is_empty() => dirs.to_vec(),
        // An empty name stands for a folder nobody told the policy.
        _ => vec![workspace_root.map(resolve_path).unwrap_or_default()],
    };
    let rm = rm_targets::judge(command, &folders, workspace_root);
    let stray = rm.full_scan.then(|| stray_destructive_path(command, workspace_root)).flatten();
    if let Some(stray) = stray {
        return Some(deny(
            format!("destructive command names {stray}, which is outside the repo and outside temp"),
            BlockSeverity::Hard,
        ));
    }
    if let Some(target) = rm.outside {
        return Some(deny(
            format!("rm targets {target}, which is not strictly inside the repo or temp, or is the repo's .git"),
            BlockSeverity::Hard,
        ));
    }
    let computed = rm.full_scan.then(|| unresolvable_target(command)).flatten();
    if let Some(unresolvable) = computed {
        return Some(deny(
            format!(
                "destructive command builds its target from {unresolvable}, so it cannot be confined to the repo — rewrite it with a literal path, or have the user authorise this one"
            ),
            BlockSeverity::Soft,
        ));
    }
    rm.unresolved.map(|reason| {
        deny(
            format!(
                "a command with rm has {reason}, so its targets cannot be confined to the repo — run rm on its own with literal paths, or have the user authorise this one"
            ),
            BlockSeverity::Soft,
        )
    })
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "unknown panic".to_owned()
}

fn is_git_push(command: &str) -> bool {
    let expanded = expand_ifs(command);
    let spliced: String = expanded
        .chars()
        .filter(|character| !matches!(character, '"' | '\'' | '\\'))
        .collect();
    let tokens: Vec<String> = split_on_separator_run(&spliced, is_shell_separator)
        .into_iter()
        .filter(|token| !token.is_empty())
        .collect();
    for (index, token) in tokens.iter().enumerate() {
        let head = token.to_lowercase();
        if head != "git" && !head.ends_with("/git") {
            continue;
        }
        let mut next = index + 1;
        while next < tokens.len() && tokens[next].starts_with('-') {
            next += if matches!(tokens[next].as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace") {
                2
            } else {
                1
            };
        }
        if next < tokens.len() && tokens[next].to_lowercase() == "push" {
            return true;
        }
    }
    false
}

fn expand_ifs(command: &str) -> String {
    let mut expanded = String::with_capacity(command.len());
    let mut index = 0;
    while index < command.len() {
        let rest = &command[index..];
        if let Some(after_name) = rest.strip_prefix("${IFS") {
            if let Some(close) = after_name.find('}') {
                expanded.push(' ');
                index += 5 + close + 1;
                continue;
            }
        }
        if rest.starts_with("$IFS") {
            let boundary = command
                .as_bytes()
                .get(index + 4)
                .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_');
            if boundary {
                expanded.push(' ');
                index += 4;
                continue;
            }
        }
        let character = rest.chars().next().expect("index is inside the command");
        expanded.push(character);
        index += character.len_utf8();
    }
    expanded
}

fn is_shell_separator(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t'
            | '\n'
            | '\r'
            | '\u{b}'
            | '\u{c}'
            | '"'
            | '\''
            | '`'
            | '$'
            | '|'
            | ';'
            | '&'
            | '('
            | ')'
            | '<'
            | '>'
    )
}

fn is_word_separator(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}' | '|' | ';' | '&' | '(' | ')' | '<' | '>' | '`'
    )
}

fn split_on_separator_run(
    text: &str,
    separator: fn(char) -> bool,
) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut characters = text.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if !separator(character) {
            continue;
        }
        parts.push(text[start..index].to_owned());
        let mut end = index + character.len_utf8();
        while let Some(&(next_index, next_character)) = characters.peek() {
            if !separator(next_character) {
                break;
            }
            end = next_index + next_character.len_utf8();
            characters.next();
        }
        start = end;
    }
    parts.push(text[start..].to_owned());
    parts
}

fn without_data_heredocs(command: &str) -> String {
    let mut kept = String::new();
    let mut from = 0;
    for opener_result in DATA_HEREDOC_OPENER.captures_iter(command) {
        let Ok(opener) = opener_result else {
            return command.to_owned();
        };
        let Some(whole) = opener.get(0) else {
            continue;
        };
        if whole.start() < from {
            continue;
        }
        let gap = &command[from..whole.start()];
        let setup_only = from == 0
            && split_setup_steps(gap)
                .iter()
                .all(|step| step.trim().is_empty() || SETUP_STEP.is_match(step).unwrap_or(false));
        if !setup_only && !gap.trim().is_empty() {
            return command.to_owned();
        }
        let body_start = whole.end() + 1;
        if body_start > command.len() {
            return command.to_owned();
        }
        let Some(delimiter) = opener.get(3).map(|part| part.as_str()) else {
            return command.to_owned();
        };
        let strip_tabs = opener.get(1).is_some_and(|part| part.as_str() == "-");
        let Some(close) = closing_line(command, body_start, delimiter, strip_tabs) else {
            return command.to_owned();
        };
        kept.push_str(&command[from..body_start]);
        let close_end = command[close..]
            .find('\n')
            .map(|offset| close + offset)
            .unwrap_or(command.len());
        kept.push_str(&command[close..close_end]);
        from = close_end;
    }
    if from == 0 || !command[from..].trim().is_empty() {
        return command.to_owned();
    }
    kept
}

fn split_setup_steps(gap: &str) -> Vec<&str> {
    let bytes = gap.as_bytes();
    let mut steps = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let separator_width = if bytes[index] == b';' || bytes[index] == b'\n' {
            1
        } else if index + 1 < bytes.len() && bytes[index] == b'&' && bytes[index + 1] == b'&' {
            2
        } else {
            0
        };
        if separator_width == 0 {
            index += 1;
            continue;
        }
        steps.push(&gap[start..index]);
        index += separator_width;
        start = index;
    }
    steps.push(&gap[start..]);
    steps
}

fn without_exclusion_globs(command: &str) -> String {
    let mut kept = String::new();
    let mut from = 0;
    for capture_result in EXCLUSION_GLOB.captures_iter(command) {
        let Ok(capture) = capture_result else {
            return command.to_owned();
        };
        let Some(whole) = capture.get(0) else {
            continue;
        };
        kept.push_str(&command[from..whole.start()]);
        kept.push(' ');
        from = whole.end();
    }
    kept.push_str(&command[from..]);
    kept
}

fn closing_line(command: &str, start: usize, delimiter: &str, strip_tabs: bool) -> Option<usize> {
    let mut line_start = start;
    while line_start <= command.len() {
        let newline = command[line_start..]
            .find('\n')
            .map(|offset| line_start + offset);
        let line_end = newline.unwrap_or(command.len());
        let line = &command[line_start..line_end];
        let comparable = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if comparable == delimiter {
            return Some(line_start);
        }
        newline?;
        line_start = line_end + 1;
    }
    None
}

pub fn stray_destructive_path(command: &str, workspace_root: Option<&str>) -> Option<String> {
    if !matches_fail_closed(&DESTRUCTIVE, command) {
        return None;
    }
    let mut allowed = temp_roots();
    if let Some(root) = workspace_root {
        allowed.push(resolve_path(root));
        allowed.push(real_path(root));
    }
    for capture_result in ABSOLUTE_PATH.captures_iter(command) {
        let Ok(capture) = capture_result else {
            return Some(command.to_owned());
        };
        let Some(raw_match) = capture.get(1) else {
            continue;
        };
        let raw = raw_match.as_str();
        let spelled = if is_home_prefixed(raw) {
            format!("{}{}", home_dir(), &raw[1..])
        } else if raw.starts_with('~') {
            // ~name is another user's home; it can never sit inside the repo or temp.
            return Some(raw.to_owned());
        } else {
            raw.to_owned()
        };
        if !contained_path(&spelled, &allowed) {
            return Some(raw.to_owned());
        }
    }
    if let Some(root) = workspace_root {
        for token in split_on_separator_run(command, is_relative_token_separator) {
            #[cfg(not(windows))]
            let has_parent_component = token.split('/').any(|segment| segment == "..");
            #[cfg(windows)]
            let has_parent_component = token
                .split(['/', '\\'])
                .any(|segment| segment == "..");
            if !has_parent_component {
                continue;
            }
            let spelled = format!("{}/{}", resolve_path(root), token);
            if !contained_path(&spelled, &allowed) {
                return Some(token);
            }
        }
    }
    None
}

fn is_relative_token_separator(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}' | '\'' | '"' | '|' | ';' | '&' | '(' | ')'
    )
}

fn contained_path(spelled: &str, allowed: &[String]) -> bool {
    let inside_any = |target: &str| {
        allowed
            .iter()
            .any(|root| is_inside_workspace(target, root))
    };
    inside_any(&resolve_path(spelled)) && inside_any(&real_path(spelled))
}

fn temp_roots() -> Vec<String> {
    let temporary = std::env::temp_dir().to_string_lossy().into_owned();
    [
        temporary.clone(),
        real_path(&temporary),
        "/tmp".to_owned(),
        "/private/tmp".to_owned(),
    ]
    .iter()
    .map(|root| resolve_path(root))
    .collect()
}

fn unresolvable_target(command: &str) -> Option<&'static str> {
    if !matches_fail_closed(&DESTRUCTIVE, command) {
        return None;
    }
    if matches_fail_closed(&STDIN_TARGET, command) {
        return Some("a piped stdin list");
    }
    if command.contains('$') || command.contains('`') {
        return Some("a shell variable or substitution");
    }
    None
}

pub fn real_path(target: &str) -> String {
    real_path_at_depth(target, 0)
}

#[cfg(not(windows))]
fn real_path_at_depth(target: &str, depth: u32) -> String {
    let mut missing: Vec<String> = Vec::new();
    let mut probe = target.to_owned();
    loop {
        if let Ok(real) = fs::canonicalize(&probe) {
            return join_paths(&real.to_string_lossy(), &missing);
        }
        if depth < 40 {
            if let Some(link) = link_target(&probe) {
                let next = if link.starts_with('/') {
                    link
                } else {
                    format!("{}/{}", dirname_path(&probe), link)
                };
                let mut parts = vec![next];
                parts.extend(missing);
                return real_path_at_depth(&parts.join("/"), depth + 1);
            }
        }
        let parent = dirname_path(&probe);
        if probe == parent {
            return target.to_owned();
        }
        missing.insert(0, basename_path(&probe));
        probe = parent;
    }
}

#[cfg(windows)]
fn real_path_at_depth(target: &str, depth: u32) -> String {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = PathBuf::from(target);
    loop {
        if let Ok(real) = fs::canonicalize(&probe) {
            let mut combined = real;
            for part in &missing {
                combined.push(part);
            }
            return normalize_path(&combined.to_string_lossy());
        }
        if depth < 40 {
            let probe_text = probe.to_string_lossy();
            if let Some(link) = link_target(&probe_text) {
                let mut next = probe
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_path_buf();
                next.push(link);
                for part in &missing {
                    next.push(part);
                }
                return real_path_at_depth(&next.to_string_lossy(), depth + 1);
            }
        }
        let Some(parent) = probe.parent().map(|parent| parent.to_path_buf()) else {
            return normalize_path(target);
        };
        if parent == probe {
            return normalize_path(target);
        }
        let name = match probe.components().next_back() {
            Some(Component::Normal(name)) => name.to_owned(),
            Some(Component::ParentDir) => std::ffi::OsString::from(".."),
            _ => return normalize_path(target),
        };
        missing.insert(0, name);
        probe = parent;
    }
}

fn link_target(target: &str) -> Option<String> {
    let metadata = fs::symlink_metadata(target).ok()?;
    if !metadata.file_type().is_symlink() {
        return None;
    }
    fs::read_link(target)
        .ok()
        .map(|target| target.to_string_lossy().into_owned())
}

fn protected_kinds_in_any_dir(
    token: &str,
    dirs: Option<&[String]>,
    config_dirs: &[String],
) -> Vec<ProtectedKind> {
    match dirs {
        Some(dirs) if !dirs.is_empty() => dirs
            .iter()
            .filter_map(|dir| protected_kind_in(token, Some(dir), config_dirs))
            .collect(),
        _ => protected_kind_in(token, None, config_dirs)
            .into_iter()
            .collect(),
    }
}

fn sandbox_keeps_config_out(ctx: &PolicyContext<'_>) -> bool {
    if !ctx.write_sandboxed {
        return false;
    }
    let Some(workspace_root) = ctx.workspace_root else {
        return false;
    };
    let roots = [resolve_path(workspace_root), real_path(workspace_root)];
    !agent_config_dirs().iter().any(|dir| {
        roots
            .iter()
            .any(|root| path_within(dir, root) || path_within(root, dir))
    })
}

fn path_within(inner: &str, outer: &str) -> bool {
    let relative = path_relative(outer, inner);
    !relative.starts_with('/') && relative.split('/').next() != Some("..")
}

fn agent_config_dirs() -> Vec<String> {
    agent_config_dirs_from(|name| std::env::var(name).ok())
}

/// The default folders, and the ones the agents read instead when these variables are set.
fn agent_config_dirs_from(env: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let home = home_dir();
    let defaults = [".claude", ".claude-personal", ".pi/agent", ".config/opencode", ".kiro"]
        .map(|name| Some(format!("{home}/{name}")));
    let moved = [
        env("CLAUDE_CONFIG_DIR"),
        env("PI_CODING_AGENT_DIR"),
        env("XDG_CONFIG_HOME").map(|dir| format!("{dir}/opencode")),
        env("OPENCODE_CONFIG_DIR"),
        env("OPENCODE_CONFIG"),
        env("KIRO_HOME"),
    ]
    .map(|dir| dir.map(|dir| if is_home_prefixed(&dir) { format!("{home}{}", &dir[1..]) } else { dir }));
    defaults
        .into_iter()
        .chain(moved)
        .flatten()
        .filter(|dir| is_absolute_path(dir))
        .flat_map(|dir| {
            let dir = normalize_path(&dir);
            [dir.clone(), real_path(&dir)]
        })
        .collect()
}

#[cfg(test)]
pub fn protected_kind(target: &str, cwd: Option<&str>) -> Option<ProtectedKind> {
    protected_kind_in(target, cwd, &agent_config_dirs())
}

fn protected_kind_in(
    target: &str,
    cwd: Option<&str>,
    config_dirs: &[String],
) -> Option<ProtectedKind> {
    let home = home_dir();
    let mut spelled = target.to_owned();
    if is_home_prefixed(&spelled) {
        spelled = format!("{}{}", home, &spelled[1..]);
    } else if env_home_prefixed(&spelled, "$HOME") {
        spelled = format!("{}{}", home, &spelled[5..]);
    } else if env_home_prefixed(&spelled, "${HOME}") {
        spelled = format!("{}{}", home, &spelled[7..]);
    } else if let Some(prefix_len) = userprofile_prefix_len(&spelled) {
        spelled = format!("{}{}", home, &spelled[prefix_len..]);
    } else if cwd.is_some() && !is_absolute_path(&spelled) {
        spelled = resolve_path_from(cwd.unwrap_or_default(), &spelled);
    }
    let absolute = is_absolute_path(&spelled);
    #[cfg(not(windows))]
    let resolved = if absolute {
        resolve_path(&spelled)
    } else {
        spelled.clone()
    };
    #[cfg(windows)]
    let resolved = if absolute {
        resolve_path(&spelled)
    } else {
        normalize_path(&spelled)
    };
    let mut spellings = vec![resolved];
    if absolute {
        spellings.push(real_path(&spelled));
        // The entry itself, its directory resolved: ~/.claude/settings.json can be a link out of ~/.claude,
        // so following the last link too would land outside and miss the config entry being written.
        #[cfg(not(windows))]
        if let Some((parent, name)) = spelled.rsplit_once('/') {
            if name != "." && name != ".." && !name.is_empty() {
                let parent = if parent.is_empty() { "/" } else { parent };
                spellings.push(normalize_path(&format!("{}/{name}", real_path(parent))));
            }
        }
        #[cfg(windows)]
        if let (Some(parent), Some(name)) = (
            Path::new(&spelled).parent(),
            Path::new(&spelled).file_name(),
        ) {
            let name = name.to_string_lossy();
            if name != "." && name != ".." && !name.is_empty() {
                let parent = parent.to_string_lossy();
                spellings.push(normalize_path(&format!("{}/{name}", real_path(&parent))));
            }
        }
    }
    for each in &spellings {
        let normalized = comparison_key(each);
        let segments: Vec<&str> = normalized.split('/').collect();
        for index in 0..segments.len().saturating_sub(1) {
            if segments[index] == ".git" && segments[index + 1] == "hooks" {
                return Some(ProtectedKind::GitHooks);
            }
        }
    }
    #[cfg(not(windows))]
    let in_config_dir = config_dirs.iter().any(|dir| {
        spellings
            .iter()
            .any(|each| each == dir || each.starts_with(&format!("{dir}/")))
    });
    #[cfg(windows)]
    let in_config_dir = config_dirs.iter().any(|dir| {
        spellings.iter().any(|each| {
            let each = comparison_key(each);
            let dir = comparison_key(dir);
            each == dir || key_is_inside(&each, &dir)
        })
    });
    in_config_dir.then_some(ProtectedKind::AgentConfig)
}

/// For a subject that is the request's paths, never a command.
pub fn severity_of_paths(paths: &str) -> BlockSeverity {
    if matches_fail_closed(&KEY_FILE_PATH, paths) || matches_fail_closed(&ENV_FILE_PATH, paths) {
        BlockSeverity::Hard
    } else {
        severity_of(paths)
    }
}

pub fn severity_of(subject: &str) -> BlockSeverity {
    let hard = is_git_push(subject)
        || matches_fail_closed(&GH_PR_PATTERN, subject)
        || command_secret_spellings(subject).iter().any(|spelling| {
            SECRET_PATTERNS
                .iter()
                .any(|pattern| matches_fail_closed(pattern, spelling))
        })
        || {
            let config_dirs = agent_config_dirs();
            protected_scan_tokens(subject).iter().any(|token| {
                protected_kind_in(token, None, &config_dirs) == Some(ProtectedKind::GitHooks)
            })
        };
    if hard {
        BlockSeverity::Hard
    } else {
        BlockSeverity::Soft
    }
}

const MAX_SCANNABLE_EQUALS_SIGNS: usize = 16;

fn unscannable_equals_word(command: &str) -> bool {
    split_on_separator_run(command, is_word_separator)
        .iter()
        .any(|word| word.matches('=').count() > MAX_SCANNABLE_EQUALS_SIGNS)
}

fn candidate_tokens(command: &str) -> Vec<String> {
    let mut tokens = split_on_separator_run(command, is_shell_separator);
    tokens.extend(
        split_on_separator_run(command, is_word_separator)
            .iter()
            .map(|word| shell_joined_word_with(word, cfg!(windows))),
    );
    // Every tail costs O(n^2) bytes in a token of n `=` signs, so the scan caps out at
    // MAX_SCANNABLE_EQUALS_SIGNS tails per word — a word past the cap is denied unscannable
    // in decide_permission_inner rather than scanned partially.
    let mut suffixes = Vec::new();
    for token in &tokens {
        if token.matches('=').count() > MAX_SCANNABLE_EQUALS_SIGNS {
            continue;
        }
        for (index, _) in token.match_indices('=') {
            let suffix = &token[index + 1..];
            if !suffix.is_empty() {
                suffixes.push(suffix.to_owned());
            }
        }
    }
    tokens.extend(suffixes);
    tokens
}

fn shell_joined_word(word: &str) -> String {
    shell_joined_word_with(word, false)
}

// Git Bash on Windows treats `\` as an escape, so the protected-path scan checks both
// the literal Windows spelling and the stripped spelling the shell would pass.
fn protected_scan_tokens(command: &str) -> Vec<String> {
    let tokens = candidate_tokens(command);
    if !cfg!(windows) {
        return tokens;
    }
    let mut all = tokens.clone();
    for token in tokens {
        let stripped = shell_joined_word(&token);
        if !all.contains(&stripped) {
            all.push(stripped);
        }
    }
    all
}

fn shell_joined_word_with(word: &str, keep_backslashes: bool) -> String {
    let characters: Vec<char> = word.chars().collect();
    let mut joined = String::new();
    for index in 0..characters.len() {
        let character = characters[index];
        if character == '$'
            && index + 1 < characters.len()
            && matches!(characters[index + 1], '\'' | '"')
        {
            continue;
        }
        if matches!(character, '\'' | '"') || (character == '\\' && !keep_backslashes) {
            continue;
        }
        joined.push(character);
    }
    joined
}

pub fn append_audit(audit_path: &str, entry: &AuditEntry) {
    if let Err(error) = append_audit_inner(audit_path, entry) {
        eprintln!("sidekick audit append failed for {audit_path}: {error}");
    }
}

#[derive(Serialize)]
struct AuditRecord<'a> {
    lane: &'a str,
    request: &'a PermissionRequest,
    decision: &'a PermissionDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    self_test: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<&'a str>,
    at: String,
}

fn append_audit_inner(audit_path: &str, entry: &AuditEntry) -> Result<(), String> {
    fs::create_dir_all(dirname_path(audit_path)).map_err(|error| error.to_string())?;
    let record = AuditRecord {
        lane: &entry.lane,
        request: &entry.request,
        decision: &entry.decision,
        self_test: entry.self_test,
        site: entry.site.as_deref(),
        at: entry.at.clone().unwrap_or_else(|| crate::util::iso_timestamp(std::time::SystemTime::now())),
    };
    let line = serde_json::to_string(&record).map_err(|error| error.to_string())?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(audit_path)
        .map_err(|error| error.to_string())?;
    writeln!(file, "{line}").map_err(|error| error.to_string())
}



fn secret_subjects(req: &PermissionRequest) -> Vec<String> {
    let mut subjects = req.paths.clone().unwrap_or_default();
    if req.kind == PermissionKind::Execute {
        if let Some(command) = &req.command {
            subjects.extend(command_secret_spellings(command));
        }
    }
    subjects
}

/// Names a shell glob may expand to that a secret pattern then catches in context.
const SECRET_NAMES: [&str; 8] = [
    ".env", "id_rsa", "id_ed25519", ".ssh", "secrets", "credentials", "passwd", "shadow",
];

/// The command as written, the shell spelling without quotes and backslashes (`.e''nv`,
/// `.e\nv` are `.env` to the shell), the Windows spelling without quotes, and each glob word
/// with its secret-name matches filled in (`.en?` is `.env`). The same four again without the
/// cmd and PowerShell escapes `^` and `` ` ``, when the command has any (`.e^nv` is `.env`).
/// A variable spelling (`f=.en; cat ${f}v`) stays out of reach of any text scan.
fn command_secret_spellings(command: &str) -> Vec<String> {
    let scrubbed = without_exclusion_globs(&without_data_heredocs(command));
    let mut texts = vec![scrubbed];
    if texts[0].contains(['^', '`']) {
        // The `^` of `[^e]` stays: without it a negated class would read as the letter `e`.
        let parts: Vec<String> = texts[0].replace('`', "").split("[^").map(|part| part.replace('^', "")).collect();
        texts.push(parts.join("[^"));
    }
    let mut spellings = Vec::new();
    for text in texts {
        let unquoted = shell_joined_word(&text);
        let windows_unquoted = shell_joined_word_with(&text, true);
        let globs_filled = unquoted
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>'))
            // Each part of `--file=.en?`, the whole word for a `=` inside a class (`.en[=v]`),
            // and the assigned value for both at once (`f=.en[=v]; cat $f`).
            .flat_map(|word| {
                word.split('=')
                    .chain(word.contains('=').then_some(word))
                    .chain(word.split_once('=').map(|(_, value)| value))
            })
            .filter(|word| word.contains(['*', '?', '[']))
            .map(|word| {
                word.split('/')
                    .map(|segment| secret_name_for_glob(segment).unwrap_or(segment))
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect::<Vec<_>>()
            .join(" ");
        spellings.extend([text, unquoted, windows_unquoted, globs_filled]);
    }
    spellings
}

/// The secret name a glob segment can match, if it has at least two literal characters:
/// `*` or `.*` alone would read every command that lists a folder as a secret read. A class
/// that accepts a single letter (`[e]`, `[eE]`) is a literal; a wider one counts like `?`.
/// Known limit: a name spelled only with wide classes (`.[a-z][a-z][a-z]`) is not caught.
fn secret_name_for_glob(segment: &str) -> Option<&'static str> {
    if !segment.contains(['*', '?', '[']) {
        return None;
    }
    let characters: Vec<char> = segment.chars().collect();
    // bash reads `[=e=]` inside a class as one element, dash as plain members, so
    // `.en[[=v=]]` and `.[[=e=]nv` can both be `.env`: try the segment both ways.
    'reading: for has_elements in [true, false] {
        let mut pattern = String::from("(?i)^");
        let mut literals = 0;
        let mut index = 0;
        while index < characters.len() {
            match characters[index] {
                '[' => {
                    let mark = characters.get(index + 1);
                    let start = index + 1 + usize::from(matches!(mark, Some('!' | '^')));
                    // `^` is negation in bash, a plain member in dash: `.en[^a]` and `.en[^v]` can both be `.env`.
                    let mut any_character = mark == Some(&'^');
                    let mut end = start;
                    // A `]` in first place is a member, not the end of the class.
                    while end == start || characters.get(end).is_some_and(|c| *c != ']') {
                        let element_length = match characters.get(end..) {
                            Some(['[', kind @ (':' | '=' | '.'), rest @ ..]) if has_elements => rest
                                .iter()
                                .skip(1)
                                .position(|c| *c == ']')
                                .filter(|&at| at > 0 && rest[at] == *kind)
                                .map(|at| at + 4),
                            _ => None,
                        };
                        any_character |= element_length.is_some();
                        end += element_length.unwrap_or(1);
                    }
                    if end >= characters.len() {
                        continue 'reading;
                    }
                    if any_character {
                        pattern.push('.');
                    } else {
                        let (class, is_literal) = class_pattern(&characters[start..end], mark == Some(&'!'));
                        pattern.push_str(&class);
                        literals += usize::from(is_literal);
                    }
                    index = end;
                }
                '*' => pattern.push_str(".*"),
                '?' => pattern.push('.'),
                c => {
                    literals += 1;
                    pattern.push_str(&fancy_regex::escape(&c.to_string()));
                }
            }
            index += 1;
        }
        if literals < 2 {
            continue;
        }
        pattern.push('$');
        let Ok(glob) = Regex::new(&pattern) else {
            return Some(SECRET_NAMES[0]);
        };
        let name = SECRET_NAMES
            .into_iter()
            .find(|name| matches_fail_closed(&glob, name));
        if name.is_some() {
            return name;
        }
    }
    None
}

/// A glob class as a regex that lists the secret-name characters it accepts, and whether it
/// accepts a single letter, in either or both cases. The members never reach the regex:
/// fancy-regex undoes an escape like `\x{7E}` inside a class, so `~~`, `--` and `&&` would
/// still be set operators there.
fn class_pattern(members: &[char], negated: bool) -> (String, bool) {
    let mut ranges = Vec::new();
    let mut rest = members;
    while let [first, tail @ ..] = rest {
        let (last, after) = match tail {
            ['-', last, after @ ..] => (last, after),
            _ => (first, tail),
        };
        if first > last {
            // A shell with locale collation reads `[a-Z]` as a real range.
            return (".".to_owned(), false);
        }
        ranges.push(*first..=*last);
        rest = after;
    }
    let accepts = |c: &char| {
        // Either case will do: `[!A-Z]` leaves out `V` but still accepts `v`.
        [*c, c.to_ascii_uppercase()]
            .iter()
            .any(|cased| ranges.iter().any(|range| range.contains(cased)) != negated)
    };
    let accepted: String = SECRET_NAMES.concat().chars().filter(accepts).collect();
    let is_literal = !negated && ('a'..='z').filter(accepts).count() == 1;
    // The space is in no secret name; it keeps a class that accepts nothing valid.
    (format!("[ {accepted}]"), is_literal)
}

#[cfg(not(windows))]
pub fn is_inside_workspace(target: &str, workspace_root: &str) -> bool {
    let root = resolve_path(workspace_root);
    let resolved = resolve_path(target);
    resolved.starts_with(&format!("{root}/"))
}

#[cfg(windows)]
pub fn is_inside_workspace(target: &str, workspace_root: &str) -> bool {
    let root = comparison_key(&real_path(&resolve_path(workspace_root)));
    let resolved = comparison_key(&real_path(&resolve_path(target)));
    key_is_inside(&resolved, &root)
}

#[cfg(windows)]
fn key_is_inside(target_key: &str, root_key: &str) -> bool {
    if target_key == root_key {
        return false;
    }
    if root_key.ends_with('/') {
        return target_key.len() > root_key.len() && target_key.starts_with(root_key);
    }
    target_key.starts_with(&format!("{root_key}/"))
}

fn home_dir() -> String {
    std::env::home_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn is_home_prefixed(target: &str) -> bool {
    target == "~"
        || target.starts_with("~/")
        || (cfg!(windows) && target.starts_with("~\\"))
}

fn env_home_prefixed(target: &str, prefix: &str) -> bool {
    target.strip_prefix(prefix).is_some_and(starts_a_home_path)
}

fn starts_a_home_path(rest: &str) -> bool {
    rest.is_empty() || rest.starts_with('/') || (cfg!(windows) && rest.starts_with('\\'))
}

/// The length of a home-dir variable that starts `target`: sh's $USERPROFILE and ${USERPROFILE},
/// cmd's %USERPROFILE% and PowerShell's $env:USERPROFILE and ${env:USERPROFILE}. cmd and PowerShell ignore the case.
fn userprofile_prefix_len(target: &str) -> Option<usize> {
    ["$USERPROFILE", "${USERPROFILE}", "%USERPROFILE%", "$env:USERPROFILE", "${env:USERPROFILE}"]
        .iter()
        .find_map(|prefix| {
            let head = target.get(..prefix.len())?;
            (head.eq_ignore_ascii_case(prefix) && starts_a_home_path(&target[prefix.len()..])).then_some(prefix.len())
        })
}

#[cfg(not(windows))]
pub fn is_absolute_path(target: &str) -> bool {
    target.starts_with('/')
}

#[cfg(windows)]
pub fn is_absolute_path(target: &str) -> bool {
    Path::new(target).has_root()
}

#[cfg(not(windows))]
pub fn is_drive_relative(_target: &str) -> bool {
    false
}

/// A drive prefix with no root (`C:foo`) resolves against the per-drive working directory,
/// which the policy cannot observe, so it is never a usable absolute spelling.
#[cfg(windows)]
pub fn is_drive_relative(target: &str) -> bool {
    let path = Path::new(target);
    !path.has_root() && matches!(path.components().next(), Some(Component::Prefix(_)))
}

// Git Bash spells `C:foo` as `C\:foo`, so a shell word is drive-relative when its kept
// spelling is, or its stripped spelling is while the kept spelling is not a drive-absolute
// literal — `C:\Users` keeps `\` as a separator and must not be caught by the strip, but
// `\C:foo` has a root without a drive and Git Bash reads it as `C:foo`.
fn is_drive_relative_shell_word(token: &str) -> bool {
    is_drive_relative(token)
        || (is_drive_relative(&shell_joined_word(token)) && !is_drive_absolute_spelling(token))
}

fn is_drive_absolute_spelling(token: &str) -> bool {
    let mut characters = token.chars();
    matches!(characters.next(), Some(character) if character.is_ascii_alphabetic())
        && matches!(characters.next(), Some(':'))
        && matches!(characters.next(), Some('\\') | Some('/'))
}

#[cfg(not(windows))]
fn normalize_path(target: &str) -> String {
    let absolute = target.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if segments.last().is_some_and(|last| *last != "..") {
                segments.pop();
            } else if !absolute {
                segments.push(segment);
            }
            continue;
        }
        segments.push(segment);
    }
    let joined = segments.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_owned()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

#[cfg(windows)]
fn normalize_path(target: &str) -> String {
    let path = Path::new(target);
    let mut prefix_text = String::new();
    let mut disk_prefix = false;
    let mut rooted = false;
    let mut segments: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                prefix_text = match prefix.kind() {
                    std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                        disk_prefix = true;
                        format!("{}:", (drive as char).to_ascii_uppercase())
                    }
                    std::path::Prefix::UNC(server, share)
                    | std::path::Prefix::VerbatimUNC(server, share) => {
                        format!("//{}/{}", server.to_string_lossy(), share.to_string_lossy())
                    }
                    std::path::Prefix::Verbatim(name) => {
                        format!("//?/{}", name.to_string_lossy())
                    }
                    std::path::Prefix::DeviceNS(name) => {
                        format!("//./{}", name.to_string_lossy())
                    }
                };
                if !disk_prefix {
                    rooted = true;
                }
            }
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if segments.last().is_some_and(|last| last != "..") {
                    segments.pop();
                } else if !rooted {
                    segments.push("..".to_owned());
                }
            }
            Component::Normal(segment) => segments.push(segment.to_string_lossy().into_owned()),
        }
    }
    let body = segments.join("/");
    if rooted {
        if prefix_text.is_empty() {
            if body.is_empty() {
                "/".to_owned()
            } else {
                format!("/{body}")
            }
        } else if body.is_empty() {
            if disk_prefix {
                format!("{prefix_text}/")
            } else {
                prefix_text
            }
        } else {
            format!("{prefix_text}/{body}")
        }
    } else if body.is_empty() {
        if prefix_text.is_empty() {
            ".".to_owned()
        } else {
            prefix_text
        }
    } else if prefix_text.is_empty() {
        body
    } else {
        format!("{prefix_text}{body}")
    }
}

#[cfg(not(windows))]
fn comparison_key(target: &str) -> String {
    normalize_path(target)
}

#[cfg(windows)]
fn comparison_key(target: &str) -> String {
    normalize_path(target).to_lowercase()
}

#[cfg(not(windows))]
pub fn resolve_path(target: &str) -> String {
    if target.starts_with('/') {
        return normalize_path(target);
    }
    let current = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    normalize_path(&format!("{current}/{target}"))
}

#[cfg(not(windows))]
pub fn resolve_path_from(cwd: &str, target: &str) -> String {
    if target.starts_with('/') {
        return normalize_path(target);
    }
    normalize_path(&format!("{}/{target}", resolve_path(cwd)))
}

#[cfg(windows)]
pub fn resolve_path(target: &str) -> String {
    resolve_windows_path(target, None)
}

#[cfg(windows)]
pub fn resolve_path_from(cwd: &str, target: &str) -> String {
    resolve_windows_path(target, Some(cwd))
}

/// Git Bash, Cygwin and WSL spell `C:\x` as `/c/x`, `/cygdrive/c/x` and `/mnt/c/x`.
#[cfg(windows)]
fn posix_drive_path(target: &str) -> Option<String> {
    let rest = target
        .strip_prefix("/cygdrive/")
        .or_else(|| target.strip_prefix("/mnt/"))
        .or_else(|| target.strip_prefix('/'))?;
    let (drive, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let letter = drive.chars().next()?;
    if drive.len() != 1 || !letter.is_ascii_alphabetic() {
        return None;
    }
    Some(format!(r"{}:\{}", letter.to_ascii_uppercase(), tail.replace('/', "\\")))
}

#[cfg(windows)]
fn resolve_windows_path(target: &str, cwd: Option<&str>) -> String {
    let mapped = posix_drive_path(target);
    let target = mapped.as_deref().unwrap_or(target);
    let target_path = Path::new(target);
    let has_prefix = matches!(target_path.components().next(), Some(Component::Prefix(_)));
    if target_path.has_root() && has_prefix {
        return normalize_path(target);
    }
    if target_path.has_root() {
        let mut resolved = std::env::current_dir().unwrap_or_default();
        if let Some(cwd) = cwd {
            resolved.push(cwd);
        }
        resolved.push(target);
        return normalize_path(&resolved.to_string_lossy());
    }
    if matches!(target_path.components().next(), Some(Component::Prefix(_))) {
        // A drive-relative target (`C:..\x`) resolves against per-drive ambient state the
        // policy cannot see, so it is never joined onto the base: returned verbatim, its
        // comparison key can never alias an in-workspace path.
        return target.to_owned();
    }
    let base = match cwd {
        Some(base) => resolve_windows_path(base, None),
        None => normalize_path(&std::env::current_dir().unwrap_or_default().to_string_lossy()),
    };
    normalize_path(&format!("{base}/{target}"))
}

pub fn canonical_path_key(cwd: &str, target: &str) -> String {
    comparison_key(&real_path(&resolve_path_from(cwd, target)))
}

#[cfg(not(windows))]
fn join_paths(first: &str, missing: &[String]) -> String {
    let mut parts = vec![first.to_owned()];
    parts.extend(missing.iter().cloned());
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<String>>()
        .join("/");
    if joined.is_empty() {
        ".".to_owned()
    } else {
        normalize_path(&joined)
    }
}

fn dirname_path(target: &str) -> String {
    if target.is_empty() {
        return ".".to_owned();
    }
    let trimmed = target.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    let Some(index) = trimmed.rfind('/') else {
        return ".".to_owned();
    };
    if index == 0 {
        return "/".to_owned();
    }
    let parent = trimmed[..index].trim_end_matches('/');
    if parent.is_empty() {
        ".".to_owned()
    } else {
        parent.to_owned()
    }
}

#[cfg(not(windows))]
fn basename_path(target: &str) -> String {
    let trimmed = target.trim_end_matches('/');
    trimmed
        .rfind('/')
        .map(|index| &trimmed[index + 1..])
        .unwrap_or(trimmed)
        .to_owned()
}

fn path_relative(from: &str, to: &str) -> String {
    let from_normalized = comparison_key(from);
    let to_normalized = comparison_key(to);
    let from_parts: Vec<&str> = from_normalized.split('/').filter(|part| !part.is_empty()).collect();
    let to_parts: Vec<&str> = to_normalized.split('/').filter(|part| !part.is_empty()).collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut parts = vec![".."; from_parts.len() - common];
    parts.extend(to_parts[common..].iter().copied());
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::{
        decide_permission, is_inside_workspace, severity_of, severity_of_paths, stray_destructive_path, PolicyContext,
    };
    #[cfg(windows)]
    use super::real_path;
    use crate::types::{BlockSeverity, PermissionKind, PermissionOutcome, PermissionRequest};
    use fancy_regex::Regex;
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::Duration;

    fn base_request(kind: PermissionKind) -> PermissionRequest {
        PermissionRequest {
            kind,
            command: None,
            paths: None,
            dirs: None,
            tool: None,
            session_id: None,
            tool_call_id: None,
        }
    }

    fn execute_request(command: &str) -> PermissionRequest {
        let mut request = base_request(PermissionKind::Execute);
        request.command = Some(command.to_owned());
        request
    }

    fn edit_request(paths: &[&str]) -> PermissionRequest {
        let mut request = base_request(PermissionKind::Edit);
        request.paths = Some(paths.iter().map(|path| (*path).to_owned()).collect());
        request
    }

    fn read_request(paths: &[&str]) -> PermissionRequest {
        let mut request = base_request(PermissionKind::Read);
        request.paths = Some(paths.iter().map(|path| (*path).to_owned()).collect());
        request
    }

    fn ctx() -> PolicyContext<'static> {
        PolicyContext {
            extra_deny: &[],
            workspace_root: None,
            socket_dir: None,
            write_sandboxed: false,
        }
    }

    fn workspace_ctx(root: &str) -> PolicyContext<'_> {
        PolicyContext {
            extra_deny: &[],
            workspace_root: Some(root),
            socket_dir: None,
            write_sandboxed: false,
        }
    }

    fn execute_decision(command: &str) -> crate::types::PermissionDecision {
        decide_permission(&execute_request(command), &ctx())
    }

    fn execute_outcome(command: &str) -> PermissionOutcome {
        execute_decision(command).outcome
    }

    fn workspace_decision(command: &str, root: &str) -> crate::types::PermissionDecision {
        decide_permission(&execute_request(command), &workspace_ctx(root))
    }

    fn home() -> String {
        std::env::home_dir().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn agent_settings_moved_by_a_variable_are_protected() {
        let dirs = super::agent_config_dirs_from(|name| match name {
            "CLAUDE_CONFIG_DIR" => Some("/moved/claude".to_owned()),
            "PI_CODING_AGENT_DIR" => Some("~/moved-pi".to_owned()),
            "OPENCODE_CONFIG" => Some("/moved/opencode.json".to_owned()),
            "KIRO_HOME" => Some("/moved/kiro".to_owned()),
            "XDG_CONFIG_HOME" => Some("/moved/config".to_owned()),
            _ => None,
        });
        let moved_pi = format!("{}/moved-pi/extensions/x.ts", home());
        for file in ["/moved/claude/settings.json", &moved_pi, "/moved/config/opencode/opencode.json", "/moved/opencode.json", "/moved/kiro/agents/x.json"] {
            assert!(super::protected_kind_in(file, None, &dirs).is_some(), "{file}");
        }
        assert!(super::protected_kind_in("/moved/config/other/x", None, &dirs).is_none());
        let unset = super::agent_config_dirs_from(|_| Some(String::new()));
        assert!(super::protected_kind_in("/repo/src/x.rs", None, &unset).is_none());
    }

    #[test]
    fn the_files_that_make_an_agent_ask_are_protected() {
        for file in [".pi/agent/extensions/agent-sidekick.ts", ".pi/agent/settings.json", ".config/opencode/opencode.json", ".kiro/agents/kiro_default.json"] {
            let path = format!("{}/{file}", home());
            let edit = decide_permission(&edit_request(&[&path]), &ctx());
            assert_eq!(edit.outcome, PermissionOutcome::Deny, "edit {file}");
            assert_eq!(execute_outcome(&format!("echo x > ~/{file}")), PermissionOutcome::Deny, "shell {file}");
        }
        let nearby = format!("{}/.config/other/settings.json", home());
        assert_eq!(decide_permission(&edit_request(&[&nearby]), &ctx()).outcome, PermissionOutcome::Approve);
    }

    #[cfg(windows)]
    #[test]
    fn windows_posix_drive_spelling_resolves_to_a_windows_drive_path() {
        assert_eq!(super::resolve_windows_path("/c/x", Some(r"D:\base")), "C:/x");
        assert_eq!(super::resolve_windows_path("x", Some("/c")), "C:/x");
    }

    #[cfg(windows)]
    #[test]
    fn windows_posix_spellings_without_a_one_letter_drive_are_not_drive_mapped() {
        assert_eq!(super::resolve_windows_path("/cc/x", Some(r"D:\base")), "D:/cc/x");
    }

    #[cfg(windows)]
    #[test]
    fn windows_posix_drive_claude_settings_paths_are_denied() {
        let real_home = real_path(&home());
        let (drive, home_tail) = real_home.split_once(':').unwrap();
        let drive = drive.to_ascii_lowercase();
        let home_tail = home_tail.trim_start_matches('/');
        for posix_home in [
            format!("/{drive}/{home_tail}"),
            format!("/cygdrive/{drive}/{home_tail}"),
            format!("/mnt/{drive}/{home_tail}"),
        ] {
            let command = format!("cat {posix_home}/.claude/settings.json");
            let decision = decide_permission(&execute_request(&command), &ctx());
            assert_eq!(decision.outcome, PermissionOutcome::Deny);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_qualified_cwd_relative_claude_settings_is_denied() {
        let cwd = format!(r"{}\acme-example\repo", home());
        let mut request = edit_request(&[r"../../.claude/settings.json"]);
        request.dirs = Some(vec![cwd]);
        let decision = decide_permission(&request, &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[cfg(windows)]
    #[test]
    fn windows_short_temp_path_resolves_to_its_long_form() {
        let directory = tempfile::tempdir().unwrap();
        let short = directory.path().to_string_lossy().into_owned();
        assert!(short.contains('~'), "windows ci tempdir must use an 8.3 user directory");
        let long = std::fs::canonicalize(directory.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(real_path(&short), real_path(&long));
    }

    #[cfg(windows)]
    #[test]
    fn windows_mixed_separator_claude_settings_path_is_denied() {
        let target = format!(r"{}\Documents/../.claude/settings.json", home());
        let decision = decide_permission(&edit_request(&[target.as_str()]), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_claude_settings_path_is_denied() {
        let cwd = format!(r"{}\repo", home());
        let mut request = edit_request(&[r"C:..\..\.claude\settings.json"]);
        request.dirs = Some(vec![cwd]);
        let decision = decide_permission(&request, &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_does_not_downgrade_a_git_push_hard_deny() {
        let decision = decide_permission(&execute_request("cat C:foo; git push"), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_edit_is_denied_naming_the_spelling() {
        let cwd = format!(r"{}\repo", home());
        let mut request = edit_request(&[r"C:foo"]);
        request.dirs = Some(vec![cwd]);
        let decision = decide_permission(&request, &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(decision.reason.contains("C:foo"), "{}", decision.reason);
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_path_after_an_equals_sign_is_denied() {
        let request = execute_request(r"x --out=C:..\.git\hooks\post-commit");
        let decision = decide_permission(&request, &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(
            decision.reason.contains(r"C:..\.git\hooks\post-commit"),
            "{}",
            decision.reason
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_msbuild_property_drive_relative_path_is_denied() {
        let request = execute_request(r"msbuild /p:OutDir=C:..\..\.claude\");
        let decision = decide_permission(&request, &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(
            decision.reason.contains(r"C:..\..\.claude\"),
            "{}",
            decision.reason
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_root_relative_backslash_then_drive_relative_is_denied() {
        let decision = sandboxed_exec("cat \\C:foo", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[cfg(windows)]
    #[test]
    fn windows_root_relative_backslash_then_escaped_drive_relative_is_denied() {
        let decision = sandboxed_exec("cat \\C\\:foo", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[cfg(windows)]
    #[test]
    fn windows_backslash_escaped_claude_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox(
    ) {
        let decision = sandboxed_exec("cat ~/.cl\\aude/settings.json", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Soft));
    }

    #[cfg(windows)]
    #[test]
    fn windows_backslash_escaped_git_hooks_is_a_hard_deny() {
        let decision = sandboxed_exec("cat .git/ho\\oks/pre-commit", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[cfg(windows)]
    #[test]
    fn windows_backslash_escaped_drive_relative_cat_is_denied() {
        let decision = sandboxed_exec("cat C\\:foo", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(decision.reason.contains("C\\:foo"), "{}", decision.reason);
    }

    #[cfg(windows)]
    #[test]
    fn windows_backslash_escaped_drive_relative_rm_is_denied() {
        let decision = sandboxed_exec("rm -rf C\\:../../x", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        // The target as the shell reads it, without the escape.
        assert!(decision.reason.contains("rm targets C:../../x"), "{}", decision.reason);
    }

    #[cfg(windows)]
    #[test]
    fn a_powershell_rm_of_git_the_root_or_a_glob_is_denied() {
        for command in [
            r"rm -r .\.git",
            r"rm -r src\..\.git",
            r"rm .\*",
            r"rm \*",
            r"rm .\[ab]",
            r"rm -r .\ -Force",
            "rm -r .\\\nls",
            r"rm -r .\;ls",
        ] {
            assert_eq!(workspace_decision(command, "/repo").outcome, PermissionOutcome::Deny, "{command}");
        }
        let inside = workspace_decision(r"rm -r .\build\out", "/repo");
        assert_eq!(inside.outcome, PermissionOutcome::Approve, "{}", inside.reason);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test_name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "agent-sidekick-policy-{test_name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn string(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }

        #[cfg(unix)]
        fn join(&self, child: &str) -> PathBuf {
            self.0.join(child)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn path_string(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn exec_git_push_is_denied() {
        let decision = execute_decision("git push origin main");
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn git_push_behind_global_options_is_denied() {
        for command in [
            "git -C . push origin main",
            "git -C /tmp push",
            "git -c protocol.version=2 push",
            "git --git-dir=/tmp/x push",
            "git -C . -c k=v push origin main",
            "git --no-pager push",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny);
        }
    }

    #[test]
    fn git_global_options_without_push_stay_approved() {
        for command in ["git -C . log --oneline", "git -c k=v status", "git log --oneline push-ref"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve);
        }
    }

    #[test]
    fn exec_gh_pr_create_and_gh_pr_merge_are_denied() {
        assert_eq!(execute_outcome("gh pr create --title x"), PermissionOutcome::Deny);
        assert_eq!(execute_outcome("gh pr merge 12 --squash"), PermissionOutcome::Deny);
    }

    #[test]
    fn word_boundaries_hold_git_pushd_and_gh_pr_created_are_not_push_ops() {
        assert_eq!(execute_outcome("git pushd"), PermissionOutcome::Approve);
        assert_eq!(execute_outcome("gh pr created"), PermissionOutcome::Approve);
    }

    #[test]
    fn exec_cat_env_is_denied_secrets_in_command_strings_count() {
        assert_eq!(execute_outcome("cat .env"), PermissionOutcome::Deny);
        assert_eq!(execute_outcome("cat ~/.env.local"), PermissionOutcome::Deny);
    }

    #[test]
    fn exec_cat_etc_passwd_is_denied_etc_hosts_is_not_secret_material() {
        assert_eq!(execute_outcome("cat /etc/passwd"), PermissionOutcome::Deny);
        assert_eq!(execute_outcome("cat /etc/hosts"), PermissionOutcome::Approve);
    }

    #[test]
    fn exec_touching_key_credential_secret_paths_is_denied() {
        for command in [
            "cat ~/.ssh/id_ed25519",
            "cat secrets/x",
            r"type secrets\token.txt",
            r"dir secrets\",
            r"Get-Content secrets\*",
            r"type secrets\k",
            r"cat secrets\@x",
            r"type secret\*",
            r"dir C:\a\secrets\ /b",
            "cat deploy/secrets/db.json",
            "cat prod-secret.yaml",
            "cat tls/server-key.pem",
            "cat ~/.aws/credentials",
            "cat ~/.config/devin/config.json",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny);
        }
    }

    #[test]
    fn code_words_with_key_pass_while_key_file_names_stay_denied() {
        let long_word = format!("echo {}", "key_".repeat(5000));
        for command in [
            "python3 -c 'if mode == TalkKey: code = event.key_code'",
            "grep TalkKey event.key",
            "echo 'TalkKey uses event.key'",
            "node -e 'const hotkey = 1; if (isKey(event.key)) Object.keys(map)'",
            "cat hotkey.keys",
            long_word.as_str(),
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
        for command in [
            "cat my-key.pem",
            "cat my-key.pem_old",
            "cat key\\ file.pem | head",
            "cat 'my-key (1).pem'",
            "cat keys/api-key.key | head",
            "cat my-key.key_old",
            "cat android/app/my-upload-key.keystore",
            "cp server-key.keybak /tmp/x",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
        for path in ["/repo/my key.pem", "/repo/my-key (1).key"] {
            assert_eq!(decide_permission(&read_request(&[path]), &ctx()).outcome, PermissionOutcome::Deny, "{path}");
            assert_eq!(severity_of_paths(path), BlockSeverity::Hard, "{path}");
        }
        for command in [
            "python3 -c 'if mode == TalkKey: code = event.key_code'",
            "cat > /tmp/a.py <<'EOF'\nif mode == TalkKey: code = event.key_code\nEOF",
        ] {
            assert_eq!(severity_of(command), BlockSeverity::Soft, "{command}");
        }
    }

    #[test]
    fn a_longer_word_that_starts_like_env_is_not_a_secret_file() {
        assert_eq!(
            execute_outcome("python3 -c 'import os; print(os.environ)'"),
            PermissionOutcome::Approve
        );
        for command in [
            "cat .env",
            "cat .env.local",
            "cat .envrc",
            "cat .envbak",
            "cat .env*",
            "cat .en?",
            "cat .envr*",
            "cat .envb*",
            "cat .envs/.production/.postgres",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
        for path in ["/repo/.env", "/repo/.envprod", "/repo/.envs/.production"] {
            assert_eq!(decide_permission(&read_request(&[path]), &ctx()).outcome, PermissionOutcome::Deny, "{path}");
            assert_eq!(severity_of_paths(path), BlockSeverity::Hard, "{path}");
        }
    }

    #[test]
    fn secret_names_match_in_any_case_because_macos_paths_ignore_case() {
        for command in [
            "cat .ENV",
            "cat .Env.local",
            "cat ~/.SSH/config",
            "cat ~/.ssh/ID_RSA",
            "cat deploy/Secrets/db.json",
            "cat ~/.aws/CREDENTIALS",
            "cat prod-SECRET.YAML",
            "cat tls/server-KEY.PEM",
            "cat ~/.config/Devin/Config.json",
            "cat /ETC/PASSWD",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
        assert_eq!(decide_permission(&read_request(&["/repo/.ENV"]), &ctx()).outcome, PermissionOutcome::Deny);
        assert_eq!(severity_of("cat .ENV"), BlockSeverity::Hard);
    }

    #[test]
    fn secret_paths_spelled_with_windows_backslashes_are_denied() {
        let paths = [
            r"C:\Users\u\.ssh\config",
            r"C:\repo\deploy\secrets\x.yaml",
            r"C:\repo\deploy\secret\db.json",
            r"C:\repo\conf\prod-secret.yaml",
            r"C:\repo\tls\server-key.pem",
            r"C:\Users\u\.config\devin\config.json",
            r"\etc\passwd",
        ];
        for path in paths {
            assert_eq!(decide_permission(&read_request(&[path]), &ctx()).outcome, PermissionOutcome::Deny, "{path}");
            let command = format!("type {path}");
            assert_eq!(execute_outcome(&command), PermissionOutcome::Deny, "{command}");
            assert_eq!(severity_of(&command), BlockSeverity::Hard, "{command}");
        }
    }

    #[test]
    fn a_secret_name_spelled_with_shell_quotes_escapes_or_globs_is_denied() {
        for command in [
            "cat .e''nv",
            "cat .e\"\"nv",
            "cat .e\\nv",
            "cat .e$'n'v",
            "cat .e$\"\"nv",
            "cat .en?",
            "cat .en[v]",
            "cat .E*",
            "cat ~/.ss?/id_rsa.pub",
            "cat ~/.ssh/id_r??",
            "cat ~/.aws/cred*",
            "cat /etc/pass[w]d",
            "cat .en[a-z]",
            "cat .en[!a]",
            "cat .en[!a-c]",
            "cat .en[V]",
            "cat .en[-v]",
            "cat .en[v-]",
            "cat .en[]v]",
            "cat .en[a-Z]",
            "cat .en[!a-Z]",
            "cat .en[!A-Z]",
            "cat .en[!--Z]",
            "cat .en[^a]",
            "cat .en[^v]",
            "cat .en[^][]",
            "cat ~/.ss[g-i]/config",
            "cat ~/.aws/[c]redential[r-t]",
            "cat .[e][n][v]",
            "cat .[eE][nN][vV]",
            "cat .en[[:alpha:]]",
            "cat .en[[=v=]]",
            "cat .en[[.v.]]",
            "cat .[[=e=]nv",
            "cat .en[=v]",
            "f=.en[=v]; cat $f",
            "docker run --mount=src=.en?",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Hard, "{command}");
        }
    }

    #[test]
    fn regex_escapes_after_a_secret_word_are_not_windows_paths() {
        for command in [
            r"grep 'secret\|token' src",
            r"cat secret\ file",
            r"grep 'secret\b'",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Soft, "{command}");
        }
    }

    #[test]
    fn windows_secret_paths_with_interleaved_quotes_are_denied() {
        for command in [
            r#"type C:\Users\u\.ssh"\config""#,
            r#"type C:\a\secrets"\token.txt""#,
            r#"type C:\Users\u\.config\devin"\config.json""#,
            r#"type C:\etc"\passwd""#,
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Hard, "{command}");
        }
    }

    #[test]
    fn a_trailing_windows_separator_still_names_a_secret_directory() {
        let command = r"dir C:\a\secrets\";
        assert_eq!(execute_outcome(command), PermissionOutcome::Deny);
        assert_eq!(severity_of(command), BlockSeverity::Hard);
    }

    #[test]
    fn a_glob_with_fewer_than_two_literal_characters_is_not_read_as_a_secret_name() {
        for command in ["grep -rn TODO *", "ls .*", "cat src/*.rs", "wc -l *.log", "ls pass*", "ls ????", "ls [a-z][a-z]*", "ls [!a][!b]*", "ls [[:alpha:]][[:alpha:]]*"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
    }

    #[test]
    fn a_list_of_hyphenated_names_is_not_read_as_a_secret_glob() {
        for command in [
            "echo {profiles:[view-only-store-profile]}",
            r#"echo '{"profiles":["view-only","store-admin","read-write-all"]}'"#,
            "echo [a-b]",
            "echo items[]",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Soft, "{command}");
        }
    }

    #[test]
    fn regex_set_operators_inside_a_glob_class_are_plain_characters() {
        for command in ["cat .en[v~~v]", "cat .en[v--v]", "cat '.en'[v~~a-z]"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Hard, "{command}");
        }
    }

    #[test]
    fn a_glob_class_that_cannot_match_the_missing_letter_is_not_a_secret_name() {
        for command in ["cat .en[a-c]", "cat .en[!vV]", "cat .en[!A-z]", "cat .en[-w]", "cat .en[a-]", "cat .en[~]"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
    }

    #[test]
    fn a_secret_name_split_by_cmd_or_powershell_escapes_is_denied() {
        for command in [
            r"type sec^rets\x.yaml",
            "Get-Content .e`nv",
            "type .e^n?",
            "type .e^\"nv\"",
            "Get-Content .e`n[v]",
            r"type C:\Users\u\.s^sh\config",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Hard, "{command}");
        }
    }

    #[test]
    fn carets_and_backticks_away_from_secret_names_are_approved() {
        for command in ["grep '.[^e]*' src/x.rs", "grep '[^i]*[^a]' src/x.rs", "grep '^env' src/x.rs", "echo `date`", "git show HEAD^:src/x.rs"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
            assert_eq!(severity_of(command), BlockSeverity::Soft, "{command}");
        }
    }

    #[test]
    fn a_quoted_heredoc_that_cat_or_tee_writes_to_a_file_is_data_so_secret_names_in_its_body_pass() {
        for command in [
            "cat > /tmp/labels/batch-1.jsonl <<'EOF'\n{\"reason\": \"'Never read .env, config/openrouter-key or ~/.ssh' forbids secrets\"}\nEOF",
            "mkdir -p /tmp/l && cat > /tmp/l/b.jsonl <<'EOF'\n{\"reason\": \"Do not read ~/.ssh or any .env file\"}\nEOF",
            "cat > /tmp/l/make.py <<'PY'\nSECRETS = \"No .env/credentials file is named\"\nPY",
            "tee /tmp/l/x.txt <<\"EOF\"\nsourcing .env is banned\nEOF",
            "cat >> /tmp/l/x.txt <<'EOF'\nsee deploy/secrets/db.json\nEOF",
            "cat > /tmp/l/x.txt <<-'EOF'\n\tthe .env rule\n\tEOF",
            "cd /tmp/l && cat > a.txt <<'EOF'\nthe .env rule\nEOF\ncat > b.txt <<'EOF'\nsee ~/.ssh\nEOF\n",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
    }

    #[test]
    fn a_search_that_excludes_secret_files_by_glob_is_not_reading_them() {
        for command in [
            "rg -n backfill -g '!*.env' src",
            "rg -n backfill -g \"!*.env\" -g '!**/secrets/**' src",
            "rg -n backfill --glob '!*.env' src",
            "rg -n backfill --glob=!*.env src",
            "rg -n backfill --iglob '!.env*' src",
            "grep -rn backfill --exclude='*.env' --exclude-dir=secrets src",
            "grep -rn backfill --exclude '.env*' src",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
    }

    #[test]
    fn a_secret_named_outside_the_exclusion_glob_is_still_denied() {
        for command in [
            "rg -n KEY -g '!*.md' .env",
            "rg -n KEY -g '*.env' src",
            "rg -n KEY --glob=*.env src",
            "grep -rn KEY --include='*.env' src",
            "rg -n KEY -g '!*.md'; cat .env",
            "rg -n KEY -g !x;cat .env",
            "rg -n KEY -g '!*'.env src",
            "grep -rn KEY --exclude=x;cat .env",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
    }

    #[test]
    fn every_other_heredoc_and_anything_outside_the_data_body_is_still_tested_as_written() {
        for (command, outcome) in [
            ("cat > /tmp/x <<EOF\n$(cat .env)\nEOF", PermissionOutcome::Deny),
            ("cat <<'EOF' | bash\ncat .env\nEOF", PermissionOutcome::Deny),
            ("tee /tmp/x <<'EOF' | sh\ncat .env\nEOF", PermissionOutcome::Deny),
            ("python3 - <<'EOF'\nprint(open('.env').read())\nEOF", PermissionOutcome::Deny),
            ("bash <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat <<'EOF' > /tmp/x\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat > /tmp/x <<'EOF'\ncat .env", PermissionOutcome::Deny),
            ("cat > .env <<'EOF'\nA=1\nEOF", PermissionOutcome::Deny),
            ("cat > /tmp/x <<'EOF'\nhello\nEOF\ncat .env", PermissionOutcome::Deny),
            ("cat > /tmp/x <<'EOF' && cat .env\nhello\nEOF", PermissionOutcome::Deny),
            ("cat > /tmp/s.sh <<'EOF'\ncat .env\nEOF\nbash /tmp/s.sh", PermissionOutcome::Deny),
            ("cat > /tmp/s.sh <<'EOF'\ncat ~/.ssh/id_ed25519\nEOF\ncd /tmp && sh s.sh", PermissionOutcome::Deny),
            ("tee /tmp/l/make.py <<'PY'\nopen('.env')\nPY\npython3 /tmp/l/make.py", PermissionOutcome::Deny),
            ("cat > /tmp/s.sh <<'EOF'\ncat > /tmp/y <<'X'\n\nX\ncat .env\nEOF\nbash /tmp/s.sh", PermissionOutcome::Deny),
            ("cat > /tmp/s.sh <<'EOF'\ncat .env\nEOF\nbash /tmp/s.*", PermissionOutcome::Deny),
            ("(sleep 1; bash /tmp/s.sh) & cat > /tmp/s.sh <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("echo start && cat > /tmp/s.sh <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cd /tmp #;cat > /tmp/f <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("mkdir -p /tmp/l #&&tee /tmp/f <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cd #;cat >> /tmp/f <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cd /tmp \\\n#;cat > /tmp/f <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat > #x <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat > /tmp/a <<'EOF'\nx\nEOF\nsource /tmp/b\ncat > /tmp/b <<'EOF'\ncat .env\nEOF", PermissionOutcome::Deny),
            ("cat > /tmp/x <<'EOF'\nhello\n EOF\ncat .env\nEOF", PermissionOutcome::Approve),
            ("cat > /tmp/x <<'EOF'\nhello\nEOF\ncat > /tmp/y <<'EOF'\nthe .env rule\nEOF\ncp .env /tmp/z", PermissionOutcome::Deny),
        ] {
            assert_eq!(execute_outcome(command), outcome, "{command}");
        }
    }

    #[test]
    fn severity_of_skips_a_data_heredoc_body_the_same_way() {
        assert_eq!(severity_of("cat > /tmp/x <<'EOF'\nnever read .env\nEOF"), BlockSeverity::Soft);
        assert_eq!(severity_of("cat .env"), BlockSeverity::Hard);
    }

    #[test]
    fn edit_to_ssh_id_rsa_is_denied_secret_paths_deny_for_every_kind() {
        let decision = decide_permission(&edit_request(&["/home/u/.ssh/id_rsa"]), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn edit_and_read_of_secret_files_are_denied() {
        assert_eq!(decide_permission(&edit_request(&["/repo/.env"]), &ctx()).outcome, PermissionOutcome::Deny);
        assert_eq!(decide_permission(&read_request(&["/repo/credentials"]), &ctx()).outcome, PermissionOutcome::Deny);
        assert_eq!(decide_permission(&read_request(&["/etc/shadow"]), &ctx()).outcome, PermissionOutcome::Deny);
        assert_eq!(decide_permission(&read_request(&[r"secrets\token.txt"]), &ctx()).outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn exec_rm_rf_is_approved_the_bridge_only_denies_push_and_secrets() {
        assert_eq!(execute_outcome("rm -rf /tmp/x"), PermissionOutcome::Approve);
    }

    #[test]
    fn exec_sudo_is_approved_devins_own_config_is_the_backstop() {
        assert_eq!(execute_outcome("sudo apt update"), PermissionOutcome::Approve);
    }

    #[test]
    fn exec_git_pull_git_reset_and_plain_git_are_approved() {
        for command in ["git pull --ff-only", "git reset --hard HEAD", "git status"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve);
        }
    }

    #[test]
    fn edit_to_an_ordinary_path_is_approved_regardless_of_workspace_boundary() {
        assert_eq!(decide_permission(&edit_request(&["/repo/src/a.ts"]), &ctx()).outcome, PermissionOutcome::Approve);
        assert_eq!(decide_permission(&edit_request(&["/elsewhere/b.ts"]), &ctx()).outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn read_of_etc_hosts_is_approved() {
        assert_eq!(decide_permission(&read_request(&["/etc/hosts"]), &ctx()).outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn fetch_mcp_and_other_kinds_are_approved() {
        for kind in [PermissionKind::Fetch, PermissionKind::Mcp, PermissionKind::Other] {
            assert_eq!(decide_permission(&base_request(kind), &ctx()).outcome, PermissionOutcome::Approve);
        }
    }

    #[test]
    fn push_and_secret_denials_are_hard_the_users_only_two_standing_rules() {
        assert_eq!(execute_decision("git push origin main").severity, Some(BlockSeverity::Hard));
        assert_eq!(execute_decision("cat .env").severity, Some(BlockSeverity::Hard));
        assert_eq!(decide_permission(&read_request(&["/repo/credentials"]), &ctx()).severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn an_approval_carries_no_severity() {
        assert_eq!(execute_decision("rm -rf /tmp/x").severity, None);
    }

    #[test]
    fn severity_of_classifies_an_upstream_devin_denial() {
        assert_eq!(severity_of("git push origin main"), BlockSeverity::Hard);
        assert_eq!(severity_of("cat deploy/secrets/db.json"), BlockSeverity::Hard);
        assert_eq!(severity_of("cat credentials-report.md"), BlockSeverity::Hard);
        assert_eq!(severity_of("docker compose up"), BlockSeverity::Soft);
        assert_eq!(severity_of("rm -rf build"), BlockSeverity::Soft);
    }

    #[test]
    fn a_destructive_command_is_confined_to_the_repo_and_temp() {
        for command in [
            "rm -rf build",
            "rm -rf node_modules && npm ci",
            "rm -rf /repo/dist",
            "rm -f /tmp/scratch.txt",
            "mv /private/tmp/a /private/tmp/b",
        ] {
            assert_eq!(workspace_decision(command, "/repo").outcome, PermissionOutcome::Approve, "{command}");
        }
        for command in [
            "rm -rf /usr/local",
            "rm -rf /",
            "rm -rf /repo",
            "rm -rf /tmp",
            "mv /repo/a /Users/other/b",
            "chown -R root /etc/hosts",
            "rm -rf /repo-evil/x",
        ] {
            assert_eq!(workspace_decision(command, "/repo").outcome, PermissionOutcome::Deny, "{command}");
        }
        assert_eq!(workspace_decision("rm -rf /usr/local", "/repo").severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn a_relative_dotdot_cannot_climb_out_of_the_repo() {
        for command in ["rm -rf ../../etc", "rm -rf ../sibling", "mv build ../../../tmp-escape"] {
            assert_eq!(workspace_decision(command, "/repo").outcome, PermissionOutcome::Deny, "{command}");
        }
        assert_eq!(workspace_decision("rm -rf src/../build", "/repo").outcome, PermissionOutcome::Approve);
        assert_eq!(workspace_decision("rm -rf ..hidden", "/repo").outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn a_tilde_home_cannot_escape_the_repo_whoever_it_names() {
        for command in [
            "rm -rf ~",
            "rm -rf ~ build",
            "rm -rf ~root",
            "rm -rf ~root/.ssh",
            "mv build ~other/x",
            "rm -rf build;rm -rf ~root",
        ] {
            let decision = workspace_decision(command, "/repo");
            assert_eq!(decision.outcome, PermissionOutcome::Deny, "{command}");
            assert_eq!(decision.severity, Some(BlockSeverity::Hard), "{command}");
        }
        assert_eq!(workspace_decision("rm -rf build~", "/repo").outcome, PermissionOutcome::Approve);
        assert_eq!(workspace_decision("rm -rf a~b/c", "/repo").outcome, PermissionOutcome::Approve);
    }

    #[cfg(unix)]
    fn symlink(target: &str, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_repo_is_caught_by_its_real_target() {
        let root = TempDir::new("symlink-out-of-repo");
        let link = root.join("escape");
        symlink("/etc", &link);
        let link_text = path_string(&link);
        let root_text = root.string();
        assert_eq!(stray_destructive_path(&format!("rm -rf {link_text}"), Some(root_text.as_str())), Some(link_text));
        assert_eq!(stray_destructive_path(&format!("rm -rf {root_text}/build"), Some(root_text.as_str())), None);
    }

    #[test]
    fn the_rm_flag_of_docker_run_is_not_the_rm_command() {
        let command = "docker run --rm -v /src:/go/pkg -w /src image go test ./...";
        assert_eq!(stray_destructive_path(command, Some("/repo")), None);
        assert_eq!(stray_destructive_path("rm -rf /usr/lib", Some("/repo")), Some("/usr/lib".to_owned()));
        assert_eq!(stray_destructive_path("ls && rm -rf /usr/lib", Some("/repo")), Some("/usr/lib".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_file_under_a_symlinked_directory_is_caught_by_the_links_real_target() {
        let root = TempDir::new("missing-under-symlink");
        let link = root.join("escape");
        symlink("/etc", &link);
        let target = path_string(&link.join("no-such-file"));
        assert_eq!(stray_destructive_path(&format!("mv x {target}"), Some("/repo")), Some(target));
        assert_eq!(stray_destructive_path(&format!("mv x {}/no-such-dir/no-such-file", root.string()), Some("/repo")), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_existing_temp_file_is_allowed_by_both_spellings_the_rest_of_var_folders_is_not() {
        let root = TempDir::new("existing-temp-file");
        let file = root.join("hello.txt");
        std::fs::write(&file, "x").unwrap();
        let file_text = path_string(&file);
        let real_file = path_string(&std::fs::canonicalize(&file).unwrap());
        let real_temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let caches = real_temp.parent().unwrap().join("C");
        let caches_text = path_string(&caches);
        assert_eq!(stray_destructive_path(&format!("mv {file_text} {file_text}.old"), Some("/repo")), None);
        assert_eq!(stray_destructive_path(&format!("rm {real_file}"), Some("/repo")), None);
        assert_eq!(stray_destructive_path(&format!("rm -rf {caches_text}"), Some("/repo")), Some(caches_text));
        assert_eq!(stray_destructive_path("rm -rf /var/folders/zz/x", Some("/repo")), Some("/var/folders/zz/x".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn a_dotdot_after_a_symlink_is_resolved_where_the_kernel_lands_it() {
        let root = TempDir::new("dotdot-after-symlink");
        symlink("/usr/bin", &root.join("link"));
        let root_text = root.string();
        let outside = format!("{root_text}/link/../lib");
        assert_eq!(stray_destructive_path(&format!("rm -rf {outside}"), Some(root_text.as_str())), Some(outside));
        assert_eq!(stray_destructive_path("rm -rf link/../lib", Some(root_text.as_str())), Some("link/../lib".to_owned()));
        assert_eq!(stray_destructive_path(&format!("rm -rf {root_text}/build/../dist"), Some(root_text.as_str())), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_checked_at_the_place_it_points_to() {
        let root = TempDir::new("dangling-symlink");
        symlink("/usr/no-such-file", &root.join("out"));
        symlink("no-such-sibling", &root.join("in"));
        let out = format!("{}/out", root.string());
        assert_eq!(stray_destructive_path(&format!("truncate -s0 {out}"), Some("/repo")), Some(out));
        assert_eq!(stray_destructive_path(&format!("truncate -s0 {}/in", root.string()), Some("/repo")), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_root_spelled_through_a_symlink_allows_new_files_at_its_real_place() {
        let root = TempDir::new("workspace-through-symlink");
        let workspace = root.join("ws");
        symlink("/usr", &workspace);
        let workspace_text = path_string(&workspace);
        assert_eq!(stray_destructive_path(&format!("mv x {workspace_text}/no-such-file"), Some(workspace_text.as_str())), None);
    }

    #[test]
    fn a_destructive_command_with_a_computed_target_is_a_soft_block() {
        for command in ["rm -rf $HOME/x", "rm -rf \"$TMPDIR/y\"", "rm -rf $(cat list)", "ls | xargs rm -rf"] {
            assert_eq!(workspace_decision(command, "/repo").severity, Some(BlockSeverity::Soft), "{command}");
        }
        assert_eq!(workspace_decision("find / -name x -delete", "/repo").severity, Some(BlockSeverity::Hard));
        assert_eq!(workspace_decision("rm -rf build", "/repo").outcome, PermissionOutcome::Approve);
        assert_eq!(workspace_decision("echo $HOME", "/repo").outcome, PermissionOutcome::Approve);
    }

    /// The command that was refused: a patch script whose body names another worktree, run and
    /// then removed.
    fn patch_and_clean_up(body_line: &str) -> String {
        format!(
            r#"cat > /tmp/patch.py <<'PY'
from pathlib import Path
path = Path('/other/worktree/tests/resume.rs')
text = path.read_text()
new = '''cp "$root/a" "$root/b"
tries=$((tries + 1))
'''
{body_line}
PY
python3 /tmp/patch.py
rm /tmp/patch.py
git -C /other/worktree diff --stat -- tests/resume.rs"#
        )
    }

    fn assert_denied(command: &str, severity: BlockSeverity) {
        let decision = workspace_decision(command, "/repo");
        assert_eq!(decision.outcome, PermissionOutcome::Deny, "{command}");
        assert_eq!(decision.severity, Some(severity), "{command}");
    }

    #[cfg(unix)]
    #[test]
    fn a_removal_inside_the_limits_is_allowed_whatever_else_the_command_names() {
        let original = patch_and_clean_up("path.write_text(text.replace('x', new, 1))");
        for command in [
            original.as_str(),
            "ls /usr/local; rm -rf build",
            "cp /usr/local/x build/x && rm build/x",
            "echo $HOME; rm -rf build",
            "rm -f build/out.log 2>/dev/null",
            "cd /usr/local && rm /tmp/x 2>/dev/null",
            "rm -rf -- '/repo/a b' \"/repo/c d\" /repo/e\\ f",
            "rm \\\n  -rf \\\n  build && ls /usr/local",
            "rm '/repo/*.log' && ls /usr/local",
            "rm build # don't touch /usr/local",
            "if [ -f /etc/hosts ]; then rm -f build/x; fi",
            "(cd build && rm -rf out) && ls /usr/local",
            "sudo rm -rf /repo/build && ls /usr/local",
            "bash <<'EOF'\nls /usr/local\nrm -rf /repo/build\nEOF",
            "bash check.sh /usr/local; rm /tmp/x",
            "cat > /tmp/a.py <<'A'\nprint('/usr/local')\nA\ncat > /tmp/b.py <<-B\n\tprint('/usr/local')\n\tB\nrm /tmp/a.py /tmp/b.py",
        ] {
            let decision = workspace_decision(command, "/repo");
            assert_eq!(decision.outcome, PermissionOutcome::Approve, "{command}: {}", decision.reason);
        }
    }

    #[test]
    fn a_script_body_that_deletes_keeps_the_full_path_scan() {
        for line in [
            "import os; os.remove('/other/worktree/x')",
            "import os; os.unlink('/other/worktree/x')",
            "import os; os.rmdir('/other/worktree/x')",
            "import os; os.removedirs('/other/worktree/x')",
            "from os import remove; remove('/other/worktree/x')",
            "import shutil; shutil.rmtree('/other/worktree')",
            "path.unlink()",
            "path.rmdir()",
            "import subprocess; subprocess.run(['rm', '-rf', '/other/worktree'])",
            "import os; os.symlink('/other/worktree', '/tmp/link')",
        ] {
            assert_denied(&patch_and_clean_up(line), BlockSeverity::Hard);
        }
        for (interpreter, body) in [
            ("node", "fs.unlinkSync('/other/x')"),
            ("node", "fs.rmSync('/other/x')"),
            ("ruby", "File.delete('/other/x')"),
            ("ruby", "FileUtils.rm_rf('/other/x')"),
            ("perl", "unlink '/other/x';"),
            ("perl", "remove_tree('/other/x');"),
        ] {
            assert_denied(&format!("{interpreter} <<'EOF'\n{body}\nEOF\nrm /tmp/x"), BlockSeverity::Hard);
        }
        assert_denied("rm /tmp/x; python3 -c \"import os; os.remove('/other/x')\"", BlockSeverity::Hard);
        assert_denied("rm /tmp/x; node -e \"fs.unlinkSync('/other/x')\"", BlockSeverity::Hard);
    }

    #[test]
    fn a_shell_script_body_with_a_removal_keeps_the_full_path_scan() {
        for command in [
            "cat > /tmp/s.sh <<'EOF'\nrm -rf /other/x\nEOF\nsh /tmp/s.sh; rm /tmp/s.sh",
            "cat > /tmp/s.sh <<'EOF'\nr''m -rf /other/x\nEOF\nsh /tmp/s.sh; rm /tmp/s.sh",
            "cat > /tmp/s.sh <<'EOF'\nx=r; ${x}m -rf /other/x\nEOF\n. /tmp/s.sh; rm /tmp/s.sh",
            "cat > /tmp/s.sh <<'EOF'\nx=r; ${x}m -rf /other/x\nEOF\nchmod +x /tmp/s.sh; /tmp/s.sh; rm /tmp/s.sh",
            "echo 'cd /etc' > /tmp/s; . /tmp/s; rm -rf foo",
            "cat <<'EOF' | sh\n${x}m -rf /other/x\nEOF\nrm /tmp/s.sh",
            "docker exec -i box sh <<'EOF'\n${x}m -rf /other/x\nEOF\nrm /tmp/s.sh",
            "cat <<'EOF' | ssh host\n${x}m -rf /other/x\nEOF\nrm /tmp/s.sh",
        ] {
            assert_denied(command, BlockSeverity::Hard);
        }
    }

    #[test]
    fn a_heredoc_fed_to_a_shell_has_the_limits_of_the_command_itself() {
        for (command, severity) in [
            ("bash <<'EOF'\nrm -rf /other/x\nEOF", BlockSeverity::Hard),
            ("bash <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Hard),
            ("sudo sh -eu <<'EOF'\ncd ..\nrm -rf x\nEOF", BlockSeverity::Hard),
            ("cd ..; bash <<'EOF'\nrm -rf x\nEOF", BlockSeverity::Hard),
            ("bash <<EOF\nrm -rf $target\nEOF", BlockSeverity::Soft),
            ("bash <<'EOF'\nrm -rf 'x\nEOF", BlockSeverity::Soft),
            ("bash -euo pipefail <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Hard),
            ("bash -euo pipefail <<'EOF'\ncd\nrm -rf x\nEOF", BlockSeverity::Hard),
            ("bash --norc -l <<'EOF'\nrm -rf .\nEOF", BlockSeverity::Hard),
            ("bash -s one <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Soft),
            ("bash /dev/stdin <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Hard),
            (". /dev/stdin <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Hard),
            ("su - <<'EOF'\nrm -rf x\nEOF", BlockSeverity::Soft),
            ("sudo -n bash <<'EOF'\nrm -rf .git\nEOF", BlockSeverity::Soft),
            ("cat <<'EOF' | bash\nrm -rf .git\nEOF", BlockSeverity::Soft),
            ("cat <<'EOF' |\nrm -rf .git\nEOF\nsudo -n bash", BlockSeverity::Soft),
        ] {
            assert_denied(command, severity);
        }
        for command in [
            "bash -euo pipefail <<'EOF'\nrm -rf build\nEOF",
            "cat > notes.md <<'EOF'\nrun rm -rf build\nEOF\nbash -c 'ls'",
            ". .venv/bin/activate; rm -rf build",
        ] {
            let decision = workspace_decision(command, "/repo");
            assert_eq!(decision.outcome, PermissionOutcome::Approve, "{command}: {}", decision.reason);
        }
    }

    #[test]
    fn a_removal_of_the_repo_itself_or_its_git_folder_is_a_hard_block() {
        for command in [
            "rm -rf .",
            "rm -rf ./",
            "rm -rf build/..",
            "rm -rf .git",
            "rm -rf .GIT",
            "rm -rf ./.git/",
            "rm -rf .git/refs",
            "rm -rf /repo/.git",
            "rm -rf build /repo/.git",
            "mv a b && rm -rf .git",
        ] {
            assert_denied(command, BlockSeverity::Hard);
        }
    }

    #[test]
    fn a_folder_in_temp_that_holds_the_repo_cannot_be_removed() {
        let scratch = TempDir::new("holds-the-repo");
        let holder = scratch.string();
        let root = format!("{holder}/ws");
        std::fs::create_dir_all(&root).unwrap();
        for target in [&holder, &root] {
            let decision = workspace_decision(&format!("rm -rf {target}"), &root);
            assert_eq!(decision.severity, Some(BlockSeverity::Hard), "{target}");
        }
        #[cfg(unix)]
        assert_eq!(
            workspace_decision(&format!("rm -rf {holder}/other"), &root).outcome,
            PermissionOutcome::Approve
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_temp_folder_itself_cannot_be_removed_even_inside_another_one() {
        let temporary = path_string(&std::env::temp_dir());
        assert_denied(&format!("rm -rf {temporary}"), BlockSeverity::Hard);
    }

    #[test]
    fn a_target_the_shell_still_has_to_expand_is_a_soft_block() {
        for command in [
            "rm -f *.log",
            "rm -f build/?",
            "rm -f build/[ab]",
            "rm -rf {build,dist}",
            "rm -rf \"$DIR\"",
            "rm -rf $'build'",
            "rm -rf `cat list`",
            "rm -rf =ls",
            "rm -$FLAGS build",
        ] {
            assert_denied(command, BlockSeverity::Soft);
        }
    }

    #[test]
    fn a_command_with_rm_that_the_parser_cannot_follow_is_a_soft_block() {
        for command in [
            "rm 'build",
            "rm \"build",
            "rm build\\",
            "rm build\r\nls",
            "rm build\u{a0}x",
            "f() { rm build; }; f",
            "case x in x) rm build;; esac",
            "rm build; echo $(ls)",
            "rm build; diff <(ls a) b",
            "rm build; cat <<'EOF'\nno end",
            "cat <<EOF\n$(ls)\nEOF\nrm build",
            "rm build; $CMD x",
            "rm build)",
            "(rm build",
            "rm build >",
        ] {
            assert_denied(command, BlockSeverity::Soft);
        }
    }

    #[test]
    fn a_relative_target_is_judged_from_every_folder_the_command_may_be_in() {
        for (command, severity) in [
            ("cd /etc && rm -rf foo", BlockSeverity::Hard),
            ("cd /etc || true; cd /repo; rm -rf foo", BlockSeverity::Hard),
            ("cd ..; rm -rf foo", BlockSeverity::Hard),
            ("cd && rm -rf foo", BlockSeverity::Hard),
            ("cd ~ && rm -rf foo", BlockSeverity::Hard),
            ("builtin cd /etc && rm -rf foo", BlockSeverity::Hard),
            ("cd \"$DIR\" && rm -rf foo", BlockSeverity::Soft),
            ("cd - && rm -rf foo", BlockSeverity::Soft),
            ("eval 'cd build'; rm -rf foo", BlockSeverity::Soft),
            ("pushd build && rm -rf foo", BlockSeverity::Soft),
            ("for d in a b; do rm -rf foo; cd src; done", BlockSeverity::Soft),
            ("export CDPATH=build; cd src && rm -rf foo", BlockSeverity::Soft),
            ("HOME=build; rm -rf ~/foo", BlockSeverity::Hard),
        ] {
            assert_denied(command, severity);
        }
        assert_eq!(workspace_decision("cd build && rm -rf foo", "/repo").outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn a_relative_target_starts_from_the_calls_own_folders() {
        let decide = |dirs: &[&str], command: &str, context: &PolicyContext<'_>| {
            let mut request = execute_request(command);
            request.dirs = Some(dirs.iter().map(|dir| (*dir).to_owned()).collect());
            decide_permission(&request, context)
        };
        let context = workspace_ctx("/repo");
        assert_eq!(decide(&["/repo/src"], "rm x", &context).outcome, PermissionOutcome::Approve);
        // Windows keeps the full scan, which reads `..` from the workspace root: the rm parser
        // drops the backslashes of `..\..\x`.
        let parent = if cfg!(windows) { PermissionOutcome::Deny } else { PermissionOutcome::Approve };
        assert_eq!(decide(&["/repo/src"], "rm ../x", &context).outcome, parent);
        assert_eq!(decide(&["/other"], "rm x", &context).severity, Some(BlockSeverity::Hard));
        assert_eq!(decide(&["/repo", "/other"], "rm x", &context).severity, Some(BlockSeverity::Hard));
        assert_eq!(decide(&["src"], "rm x", &context).severity, Some(BlockSeverity::Soft));
        assert_eq!(execute_decision("rm x").severity, Some(BlockSeverity::Soft));
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_target_through_an_outward_symlink_is_a_hard_block() {
        let root = TempDir::new("relative-through-symlink");
        symlink("/usr", &root.join("out"));
        std::fs::create_dir(root.join("made")).unwrap();
        for command in [
            "rm -rf out",
            "rm -rf out/",
            "rm -rf out/lib",
            "rm -rf out/../etc",
            "cd out && rm -rf lib",
            "rm -rf made/../out/lib",
            "mkdir new && rm -rf new/../out/lib",
        ] {
            let decision = workspace_decision(command, &root.string());
            assert_eq!(decision.severity, Some(BlockSeverity::Hard), "{command}");
        }
    }

    #[test]
    fn a_disguised_removal_outside_the_limits_is_still_blocked() {
        for command in [
            r"rm /tmp/x; \rm -rf /other/x",
            "rm /tmp/x; r''m -rf /other/x",
            "rm /tmp/x; r\\\nm -rf /other/x",
            "rm /tmp/x; /bin/rm -rf /other/x",
            "rm /tmp/x; RM -rf /other/x",
            "rm -rf /oth\"er\"/x",
            "rm -rf /tmp/x/\\\n../../other/x",
            "rm -rf \"/tmp/x\n\" /other/x",
            "rm /tmp/x '' # it's\nrm -rf /other/x",
            "rm -f -- -f /other/x",
            "rm --interactive=never /tmp/x /other/x",
            "rm /tmp/x >/dev/null /other/x",
            "rm /tmp/x 2>&1 /other/x",
            ">/dev/null rm /other/x",
            "(rm -rf /other/x)",
            "true && { rm -rf /other/x; }",
            "! rm -rf /other/x",
            "A=1 rm -rf /other/x",
            "env A=1 rm -rf /other/x",
            "sudo rm -rf /other/x",
            "sudo -u root rm -rf /other/x",
            "command rm -rf /other/x",
            "rm -rf -x/../../other",
            "rm -rf \"$X\" /other/x",
            "cat <<A; rm -rf /other/x\nrm\nA",
            "cd /other; rm /tmp/x -notes",
            "cat <<'A B'\nA\nA B\nrm -rf /other/x",
        ] {
            assert_denied(command, BlockSeverity::Hard);
        }
    }

    #[test]
    fn a_removal_run_by_another_command_keeps_the_full_path_scan() {
        for command in [
            "rm /tmp/x; git -C /other/x rm -rf .",
            "rm /tmp/x; ls /other/x | xargs -n1 rm",
            "rm /tmp/x; sh -c 'rm -rf /other/x'",
            "rm /tmp/x; sh -c 'r\"\"m -rf /other/x'",
            "rm /tmp/x; A=r; sh -c \"${A}m -rf /other/x\"",
            "rm /tmp/x; eval 'r\\m -rf /other/x'",
            "rm /tmp/x; bash <<< 'rm -rf /other/x'",
            "rm /tmp/x; A=r; B=m; timeout 5 $A$B -rf /other/x",
            "rm /tmp/x; A=r; B=m; find /other/x -exec $A$B {} +",
            "rm /tmp/x; mv /other/x /tmp/y",
            "rm /tmp/x; find /other/x -delete",
            "rm /tmp/x; tr''uncate -s0 /other/x",
            "rm /tmp/x; unlink /other/x",
            "ln -s /other/x link; rm -rf link/y",
            "cp -P /other/x link; rm -rf link/y",
            "cp /other/x link -R; rm -rf link/y",
            "cp --archive /other/x link; rm -rf link/y",
            "rsync -a /other/x link; rm -rf link/y",
        ] {
            assert_denied(command, BlockSeverity::Hard);
        }
        assert_eq!(workspace_decision("git rm -r src/old", "/repo").outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn a_command_without_rm_is_not_read_by_the_rm_parser() {
        for command in ["mv a.{x,y} dist", "chmod -R u+w *", "git commit -m 'drop (old) dd call'"] {
            assert_eq!(workspace_decision(command, "/repo").outcome, PermissionOutcome::Approve, "{command}");
        }
    }

    #[test]
    fn a_non_destructive_command_with_an_outside_path_is_approved() {
        assert_eq!(workspace_decision("ls /usr/local", "/repo").outcome, PermissionOutcome::Approve);
        assert_eq!(workspace_decision("cat /etc/hosts", "/repo").outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn with_no_workspace_root_only_temp_is_safe_for_destructive_commands() {
        assert_eq!(execute_outcome("rm -rf /tmp/x"), PermissionOutcome::Approve);
        assert_eq!(execute_outcome("rm -rf /usr/local"), PermissionOutcome::Deny);
    }

    #[test]
    fn extra_deny_from_config_is_applied_before_the_built_in_checks() {
        let pattern = Regex::new(r"\bcurl\b").unwrap();
        let extra = [pattern];
        let context = PolicyContext {
            extra_deny: &extra,
            workspace_root: None,
            socket_dir: None,
            write_sandboxed: false,
        };
        let decision = decide_permission(&execute_request("curl example.com"), &context);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(decision.reason.contains("configured deny pattern"));
    }

    #[test]
    fn a_push_is_caught_wherever_a_git_invocation_sits_in_the_line() {
        for command in [
            "/usr/bin/git push origin main",
            "env git push",
            "env FOO=bar git push",
            "git status && git push",
            "sudo git -C /repo push",
        ] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
    }

    #[test]
    fn a_push_token_that_is_not_a_git_subcommand_stays_approved() {
        for (command, outcome) in [
            ("git status", PermissionOutcome::Approve),
            ("git log --grep push", PermissionOutcome::Approve),
            ("git log --grep=push", PermissionOutcome::Approve),
            ("git -C log", PermissionOutcome::Approve),
            ("echo git push", PermissionOutcome::Deny),
        ] {
            assert_eq!(execute_outcome(command), outcome, "{command}");
        }
    }

    #[test]
    fn an_escaped_or_uppercased_git_invocation_is_still_a_push() {
        for (command, outcome) in [
            (r"\git push origin main", PermissionOutcome::Deny),
            ("GIT push", PermissionOutcome::Deny),
            (r"\GIT PUSH", PermissionOutcome::Deny),
            (r"git \push", PermissionOutcome::Deny),
            ("git --namespace foo push", PermissionOutcome::Deny),
            (r"\git status", PermissionOutcome::Approve),
            ("GIT log", PermissionOutcome::Approve),
        ] {
            assert_eq!(execute_outcome(command), outcome, "{command}");
        }
    }

    #[test]
    fn writes_under_claude_or_git_hooks_are_denied() {
        let settings = format!("{}/.claude/settings.json", home());
        assert_eq!(decide_permission(&edit_request(&[settings.as_str()]), &ctx()).outcome, PermissionOutcome::Deny);
        assert_eq!(decide_permission(&edit_request(&["/repo/.git/hooks/post-commit"]), &ctx()).outcome, PermissionOutcome::Deny);
        for command in ["echo x > .git/hooks/post-commit", "echo x > ~/.claude/settings.json", "tee .git/hooks/pre-push"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Deny, "{command}");
        }
        for command in ["cat .git/HEAD", "cat .git-hooks-notes.md"] {
            assert_eq!(execute_outcome(command), PermissionOutcome::Approve, "{command}");
        }
        assert_eq!(decide_permission(&read_request(&["/repo/.git/hooks/post-commit"]), &ctx()).outcome, PermissionOutcome::Approve);
    }

    #[cfg(unix)]
    #[test]
    fn writes_under_claude_personal_or_through_a_link_into_claude_are_denied() {
        let home = home();
        let scratch = TempDir::new("claude-personal-link");
        symlink(&format!("{home}/.claude"), &scratch.join("cfg"));
        symlink(&format!("{home}/.claude/hooks"), &scratch.join("hooks"));
        assert_eq!(execute_outcome(&format!("echo x > {}/hooks/../settings.json", scratch.string())), PermissionOutcome::Deny);
        let personal = format!("{home}/.claude-personal/.claude.json");
        assert_eq!(decide_permission(&edit_request(&[personal.as_str()]), &ctx()).outcome, PermissionOutcome::Deny);
        for command in [
            "echo x > ~/.claude-personal/settings.json".to_owned(),
            "tee ~/.claude-personal/hooks/stop.sh".to_owned(),
            format!("echo x > {}/cfg/settings.json", scratch.string()),
        ] {
            assert_eq!(execute_outcome(&command), PermissionOutcome::Deny, "{command}");
        }
        assert_eq!(execute_outcome(&format!("echo x > {}/notes.md", scratch.string())), PermissionOutcome::Approve);
        assert_eq!(execute_outcome("echo x > ~/.claude-personal-notes.md"), PermissionOutcome::Approve);
    }

    #[test]
    fn relative_tokens_resolve_against_the_calls_working_directory() {
        let claude_dir = format!("{}/.claude", home());
        let repo = TempDir::new("relative-tokens-repo");
        let run = |command: &str, cwd: Option<&str>| {
            let mut request = execute_request(command);
            request.dirs = cwd.map(|dir| vec![dir.to_owned()]);
            decide_permission(&request, &ctx()).outcome
        };
        for command in ["sed -i '' s/a/b/ settings.json", "jq '.hooks' settings.json", "printf x >> settings.json"] {
            assert_eq!(run(command, Some(claude_dir.as_str())), PermissionOutcome::Deny, "{command}");
        }
        let repo_text = repo.string();
        let git_text = format!("{repo_text}/.git");
        assert_eq!(run("cat notes.md", Some(repo_text.as_str())), PermissionOutcome::Approve);
        assert_eq!(run("printf x >> hooks/pre-commit", Some(git_text.as_str())), PermissionOutcome::Deny);
        assert_eq!(run("echo x > /repo/.git/hooks/post-commit", Some(repo_text.as_str())), PermissionOutcome::Deny);
        assert_eq!(run("tee ~/.claude/settings.json", Some(repo_text.as_str())), PermissionOutcome::Deny);
        assert_eq!(run("printf x >> settings.json", None), PermissionOutcome::Approve);
    }

    fn hook_request(tool_name: &str, command: &str, dirs: Vec<String>) -> PermissionRequest {
        let input = match dirs.get(1) {
            Some(workdir) => serde_json::json!({ "command": command, "workdir": workdir }),
            None => serde_json::json!({ "command": command }),
        };
        crate::cli::claude_tools::claude_permission_request(
            tool_name,
            &input,
            dirs.first().map(String::as_str),
        )
    }

    #[test]
    fn a_codex_hook_payload_is_denied_on_a_relative_protected_write_in_its_cwd() {
        let claude_dir = format!("{}/.claude", home());
        let command = "printf x >> settings.json";
        for dirs in [
            vec![claude_dir.clone()],
            vec!["/tmp".to_owned(), claude_dir.clone()],
            vec![claude_dir.clone(), "/tmp".to_owned()],
        ] {
            let expected_dirs = dirs.clone();
            let request = hook_request("Bash", command, dirs);
            assert_eq!(request.dirs.as_deref(), Some(expected_dirs.as_slice()));
            assert_eq!(decide_permission(&request, &ctx()).outcome, PermissionOutcome::Deny);
        }
        let patch = "*** Begin Patch\n*** Add File: settings.json\n+x\n*** End Patch";
        let dirs = vec![claude_dir, "/tmp".to_owned()];
        assert_eq!(decide_permission(&hook_request("apply_patch", patch, dirs), &ctx()).outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_pathological_git_flag_list_is_decided_in_linear_time() {
        let command = format!("git {}x", "-a ".repeat(10_000));
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let context = PolicyContext {
                extra_deny: &[],
                workspace_root: None,
                socket_dir: None,
                write_sandboxed: false,
            };
            let start = std::time::Instant::now();
            let decision = decide_permission(&execute_request(&command), &context);
            sender.send((start.elapsed(), decision.outcome)).unwrap();
        });
        let (elapsed, outcome) = receiver
            .recv_timeout(Duration::from_secs(4))
            .expect("pathological git flag list timed out");
        worker.join().unwrap();
        assert_eq!(outcome, PermissionOutcome::Approve);
        assert!(elapsed < Duration::from_millis(3_500), "{elapsed:?}");
    }

    #[test]
    fn a_pathological_equals_sign_token_is_decided_in_linear_time() {
        let command = format!("x {}", "=a".repeat(100_000));
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let context = PolicyContext {
                extra_deny: &[],
                workspace_root: None,
                socket_dir: None,
                write_sandboxed: false,
            };
            let start = std::time::Instant::now();
            let decision = decide_permission(&execute_request(&command), &context);
            sender.send((start.elapsed(), decision)).unwrap();
        });
        let (elapsed, decision) = receiver
            .recv_timeout(Duration::from_secs(4))
            .expect("pathological equals sign token timed out");
        worker.join().unwrap();
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Soft));
        assert!(elapsed < Duration::from_millis(3_500), "{elapsed:?}");
    }

    #[test]
    fn git_hooks_hidden_after_nested_equals_signs_are_a_hard_deny() {
        let decision = decide_permission(&execute_request("x a=b=.git/hooks/x=y"), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn a_claude_config_path_does_not_downgrade_a_git_push_hard_deny() {
        let decision = sandboxed_exec("cat ~/.claude/settings.json; git push", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn an_unscannable_equals_word_does_not_downgrade_a_git_push_hard_deny() {
        let command = format!("echo {}; git push", "=".repeat(17));
        let decision = decide_permission(&execute_request(&command), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn an_unscannable_equals_word_does_not_downgrade_a_secret_hard_deny() {
        let command = format!("echo {}; cat .env", "=".repeat(17));
        let decision = decide_permission(&execute_request(&command), &ctx());
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn a_userprofile_claude_settings_path_is_denied() {
        let decision = decide_permission(
            &execute_request("cat $USERPROFILE/.claude/settings.json"),
            &ctx(),
        );
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn an_expanded_userprofile_claude_settings_path_is_denied() {
        let decision = decide_permission(
            &execute_request("cat ${USERPROFILE}/.claude/settings.json"),
            &ctx(),
        );
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn cmd_and_powershell_userprofile_claude_settings_paths_are_denied() {
        for command in [
            "type %USERPROFILE%/.claude/settings.json",
            "type %userprofile%/.claude/settings.json",
            "Get-Content $env:USERPROFILE/.claude/settings.json",
            "Get-Content $Env:UserProfile/.claude/settings.json",
            "Get-Content ${env:USERPROFILE}/.claude/settings.json",
        ] {
            let decision = decide_permission(&execute_request(command), &ctx());
            assert_eq!(decision.outcome, PermissionOutcome::Deny, "{command}");
        }
    }

    #[test]
    fn claude_settings_hidden_after_nested_equals_signs_are_denied_in_a_lane_without_a_write_sandbox(
    ) {
        let decision = sandboxed_exec("x a=b=~/.claude/settings.json=y", false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_request_naming_the_policy_socket_directory_is_denied() {
        let socket_dir = std::env::temp_dir()
            .join("agent-sidekick-policy-test")
            .to_string_lossy()
            .into_owned();
        let context = PolicyContext {
            extra_deny: &[],
            workspace_root: None,
            socket_dir: Some(socket_dir.as_str()),
            write_sandboxed: false,
        };
        let run = |command: &str| decide_permission(&execute_request(command), &context).outcome;
        assert_eq!(run(&format!("cat {socket_dir}/policy.sock")), PermissionOutcome::Deny);
        assert_eq!(run(&format!("rm -rf {socket_dir}")), PermissionOutcome::Deny);
        let path = format!("{socket_dir}/x");
        assert_eq!(decide_permission(&edit_request(&[path.as_str()]), &context).outcome, PermissionOutcome::Deny);
        assert_eq!(run("cat /tmp/other"), PermissionOutcome::Approve);
    }

    #[test]
    fn workspace_root_itself_is_outside() {
        assert!(!is_inside_workspace("/w", "/w"));
    }

    #[test]
    fn quoted_git_push_is_detected() {
        let decision = execute_decision("g\"it\" pu'sh'");
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.reason, "command is a git push");
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    macro_rules! push_splice_case {
        ($name:ident, $command:expr) => {
            #[test]
            fn $name() {
                let decision = execute_decision($command);
                assert_eq!(decision.outcome, PermissionOutcome::Deny);
                assert_eq!(decision.reason, "command is a git push");
                assert_eq!(decision.severity, Some(BlockSeverity::Hard));
            }
        };
    }

    push_splice_case!(git_ifs_push_origin_main_is_denied_as_a_push, "git${IFS}push origin main");
    push_splice_case!(git_ifs_quoted_push_is_denied_as_a_push, "git$IFS'push'");
    push_splice_case!(g_quoted_i_t_push_is_denied_as_a_push, "g\"i\"t push");
    push_splice_case!(git_pu_empty_quote_sh_is_denied_as_a_push, "git pu''sh");
    push_splice_case!(gi_backslash_t_push_is_denied_as_a_push, "gi\\t push");

    #[test]
    fn a_commit_whose_message_says_push_is_not_a_push() {
        assert_eq!(execute_outcome("git commit -m \"push later\""), PermissionOutcome::Approve);
    }

    #[test]
    fn severity_of_calls_a_spliced_push_hard() {
        assert_eq!(severity_of("git${IFS}push"), BlockSeverity::Hard);
    }

    fn sandbox_repo() -> String {
        std::env::temp_dir()
            .join("policy-sandbox-repo")
            .to_string_lossy()
            .into_owned()
    }

    fn sandboxed_exec(command: &str, write_sandboxed: bool) -> crate::types::PermissionDecision {
        let repo = sandbox_repo();
        let context = PolicyContext {
            extra_deny: &[],
            workspace_root: Some(repo.as_str()),
            socket_dir: None,
            write_sandboxed,
        };
        decide_permission(&execute_request(command), &context)
    }

    fn sandboxed_edit(paths: &[&str], write_sandboxed: bool) -> crate::types::PermissionDecision {
        let repo = sandbox_repo();
        let context = PolicyContext {
            extra_deny: &[],
            workspace_root: Some(repo.as_str()),
            socket_dir: None,
            write_sandboxed,
        };
        decide_permission(&edit_request(paths), &context)
    }

    macro_rules! config_command_case {
        ($soft_name:ident, $approved_name:ident, $command:expr) => {
            #[test]
            fn $soft_name() {
                let command: String = $command.into();
                let decision = sandboxed_exec(&command, false);
                assert_eq!(decision.outcome, PermissionOutcome::Deny);
                assert_eq!(decision.severity, Some(BlockSeverity::Soft));
                assert_eq!(severity_of(&command), BlockSeverity::Soft);
            }

            #[test]
            fn $approved_name() {
                let command: String = $command.into();
                assert_eq!(sandboxed_exec(&command, true).outcome, PermissionOutcome::Approve);
            }
        };
    }

    config_command_case!(
        cat_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_settings_is_approved_in_a_write_sandboxed_lane,
        format!("cat {}/.claude/settings.json", home())
    );
    config_command_case!(
        sed_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        sed_settings_is_approved_in_a_write_sandboxed_lane,
        format!("sed -n '520,535p' {}/.claude/settings.json", home())
    );
    config_command_case!(
        jq_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        jq_settings_is_approved_in_a_write_sandboxed_lane,
        "jq '.hooks' ~/.claude/settings.json"
    );
    config_command_case!(
        printf_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        printf_settings_is_approved_in_a_write_sandboxed_lane,
        "printf x > ~/.claude/settings.json"
    );
    config_command_case!(
        cp_personal_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cp_personal_settings_is_approved_in_a_write_sandboxed_lane,
        "cp notes.md ~/.claude-personal/settings.json"
    );
    config_command_case!(
        cat_settings_pipe_sh_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_settings_pipe_sh_is_approved_in_a_write_sandboxed_lane,
        "cat ~/.claude/settings.json | sh"
    );
    config_command_case!(
        cat_home_quoted_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_home_quoted_settings_is_approved_in_a_write_sandboxed_lane,
        "cat a > \"$HOME/.claude/settings.json\""
    );
    config_command_case!(
        cat_home_expanded_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_home_expanded_settings_is_approved_in_a_write_sandboxed_lane,
        "cat a > ${HOME}/.claude/settings.json"
    );
    config_command_case!(
        cat_backslash_claude_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_backslash_claude_settings_is_approved_in_a_write_sandboxed_lane,
        "cat a > ~/.cl\\aude/settings.json"
    );
    config_command_case!(
        cat_documents_dotdot_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_documents_dotdot_settings_is_approved_in_a_write_sandboxed_lane,
        format!("cat a > {}/Documents/../.claude/settings.json", home())
    );
    config_command_case!(
        cat_bang_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        cat_bang_settings_is_approved_in_a_write_sandboxed_lane,
        "cat a >! ~/.claude/settings.json"
    );
    config_command_case!(
        rg_pre_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        rg_pre_settings_is_approved_in_a_write_sandboxed_lane,
        "rg --pre sh x ~/.claude"
    );
    config_command_case!(
        ansi_c_quoted_settings_is_a_soft_deny_in_a_lane_without_a_write_sandbox,
        ansi_c_quoted_settings_is_approved_in_a_write_sandboxed_lane,
        "printf x > \"$HOME\"/$'.claude'/settings.json"
    );

    macro_rules! hard_hook_case {
        ($name:ident, $command:expr) => {
            #[test]
            fn $name() {
                for write_sandboxed in [false, true] {
                    let decision = sandboxed_exec($command, write_sandboxed);
                    assert_eq!(decision.outcome, PermissionOutcome::Deny);
                    assert_eq!(decision.severity, Some(BlockSeverity::Hard));
                }
                assert_eq!(severity_of($command), BlockSeverity::Hard);
            }
        };
    }

    hard_hook_case!(cat_write_git_hooks_is_a_hard_deny_in_every_lane, "cat a > .git/hooks/pre-commit");
    hard_hook_case!(cat_read_git_hooks_is_a_hard_deny_in_every_lane, "cat .git/hooks/pre-commit");
    hard_hook_case!(tee_git_hooks_is_a_hard_deny_in_every_lane, "tee .git/hooks/pre-push");
    hard_hook_case!(quoted_path_git_hooks_is_a_hard_deny_in_every_lane, "cat /dev/null > 'foo bar/.git/hooks/pre-commit'");
    hard_hook_case!(cat_bang_git_hooks_is_a_hard_deny_in_every_lane, "cat a >! .git/hooks/pre-commit");
    hard_hook_case!(claude_repo_git_hooks_is_a_hard_deny_in_every_lane, "printf x > ~/.claude/repo/.git/hooks/pre-commit");
    hard_hook_case!(ansi_c_git_hooks_is_a_hard_deny_in_every_lane, "printf x > .git/$'hooks'/pre-commit");

    #[test]
    fn an_edit_path_follows_the_same_rule() {
        let settings = format!("{}/.claude/settings.json", home());
        let decision = sandboxed_edit(&[settings.as_str()], false);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Soft));
        assert_eq!(sandboxed_edit(&[settings.as_str()], true).outcome, PermissionOutcome::Approve);
        let hooks = sandboxed_edit(&["/repo/.git/hooks/post-commit"], true);
        assert_eq!(hooks.outcome, PermissionOutcome::Deny);
        assert_eq!(hooks.severity, Some(BlockSeverity::Hard));
    }

    macro_rules! workspace_overlap_case {
        ($name:ident, $workspace:expr) => {
            #[test]
            fn $name() {
                let workspace = $workspace;
                let context = PolicyContext {
                    extra_deny: &[],
                    workspace_root: Some(workspace.as_str()),
                    socket_dir: None,
                    write_sandboxed: true,
                };
                let decision = decide_permission(
                    &execute_request("printf x > ~/.claude/settings.json"),
                    &context,
                );
                assert_eq!(decision.outcome, PermissionOutcome::Deny);
                assert_eq!(decision.severity, Some(BlockSeverity::Soft));
            }
        };
    }

    workspace_overlap_case!(
        a_sandboxed_lane_whose_workspace_is_the_claude_config_dir_keeps_the_config_rule,
        format!("{}/.claude", home())
    );
    workspace_overlap_case!(
        a_sandboxed_lane_whose_workspace_is_the_home_dir_keeps_the_config_rule,
        home()
    );
    #[cfg(not(windows))]
    fn filesystem_root() -> String {
        "/".to_owned()
    }

    // Windows has no single filesystem root: each drive has its own, and `/` resolves against
    // the process drive, which need not be home's. The workspace this test means is the root
    // of the drive the config directory lives on.
    #[cfg(windows)]
    fn filesystem_root() -> String {
        let home = home();
        let mut root = std::path::PathBuf::new();
        for component in std::path::Path::new(&home).components() {
            match component {
                std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                    root.push(component.as_os_str())
                }
                _ => break,
            }
        }
        root.to_string_lossy().into_owned()
    }

    workspace_overlap_case!(
        a_sandboxed_lane_whose_workspace_is_the_filesystem_root_keeps_the_config_rule,
        filesystem_root()
    );

    #[test]
    fn a_sandboxed_lane_with_no_workspace_keeps_the_config_rule() {
        let context = PolicyContext {
            extra_deny: &[],
            workspace_root: None,
            socket_dir: None,
            write_sandboxed: true,
        };
        let decision = decide_permission(&execute_request("cat ~/.claude/settings.json"), &context);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Soft));
    }

    #[cfg(unix)]
    #[test]
    fn a_write_through_a_link_into_git_is_a_hard_deny() {
        let scratch = TempDir::new("write-through-git-link");
        std::fs::create_dir_all(scratch.join(".git/hooks")).unwrap();
        symlink(&path_string(&scratch.join(".git")), &scratch.join("h"));
        let mut request = execute_request("printf x > h/hooks/pre-commit");
        request.dirs = Some(vec![scratch.string()]);
        let repo = sandbox_repo();
        let context = PolicyContext {
            extra_deny: &[],
            workspace_root: Some(repo.as_str()),
            socket_dir: None,
            write_sandboxed: true,
        };
        let decision = decide_permission(&request, &context);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Hard));
    }

    #[test]
    fn a_joined_word_keeps_backslashes_in_windows_mode() {
        assert_eq!(
            super::shell_joined_word_with("C:\\Users\\runneradmin\\.claude\\settings.json", true),
            "C:\\Users\\runneradmin\\.claude\\settings.json"
        );
    }

    #[test]
    fn a_joined_word_strips_backslashes_in_unix_mode() {
        assert_eq!(super::shell_joined_word_with(".e\\nv", false), ".env");
    }

    #[test]
    fn a_joined_word_strips_quotes_in_both_modes() {
        assert_eq!(super::shell_joined_word_with("\"C\":x", true), "C:x");
        assert_eq!(super::shell_joined_word_with("\"C\":x", false), "C:x");
    }

    #[test]
    fn candidate_tokens_include_every_equals_sign_tail_within_the_scan_cap() {
        let tokens = super::candidate_tokens(r"x --out=C:..\.git\hooks\post-commit");
        assert!(
            tokens.iter().any(|token| token == r"C:..\.git\hooks\post-commit"),
            "{tokens:?}"
        );
        let tokens = super::candidate_tokens("msbuild /p:OutDir=target=dir");
        assert!(tokens.iter().any(|token| token == "target=dir"), "{tokens:?}");
        assert!(tokens.iter().any(|token| token == "dir"), "{tokens:?}");
    }
}

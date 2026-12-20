use crate::apply_patch::resolved_patch_paths;
use crate::types::{PermissionKind, PermissionRequest, PermissionTool};
use crate::util::is_record;
use serde_json::Value;

pub fn claude_update_kind(tool_name: &str) -> String {
    if tool_name.starts_with("mcp__") {
        return tool_name.to_owned();
    }
    match tool_name {
        "Read" => "read",
        "Glob" | "Grep" | "LS" => "search",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edit",
        "Bash" => "execute",
        "WebFetch" | "WebSearch" => "fetch",
        _ => "other",
    }
    .to_owned()
}

fn to_permission_kind(kind: &str) -> PermissionKind {
    match kind {
        "execute" => PermissionKind::Execute,
        "edit" | "write" => PermissionKind::Edit,
        "read" | "search" | "think" => PermissionKind::Read,
        "fetch" => PermissionKind::Fetch,
        _ if kind.contains("mcp") => PermissionKind::Mcp,
        _ => PermissionKind::Other,
    }
}

const PATH_KEYS: [&str; 4] = ["file_path", "filePath", "path", "notebook_path"];

fn push_unique(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|existing| existing == value) {
        values.push(value.to_owned());
    }
}

fn string_field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    if !is_record(input) {
        return None;
    }
    input.get(key).and_then(Value::as_str)
}

pub fn claude_permission_request(
    tool_name: &str,
    tool_input: &Value,
    cwd: Option<&str>,
) -> PermissionRequest {
    let mut dirs = Vec::new();
    if let Some(dir) = cwd {
        push_unique(&mut dirs, dir);
    }
    if let Some(dir) = string_field(tool_input, "workdir") {
        push_unique(&mut dirs, dir);
    }
    let dirs = (!dirs.is_empty()).then_some(dirs);

    if tool_name == "apply_patch" {
        let patch_text = string_field(tool_input, "command").unwrap_or("");
        let mut paths = Vec::new();
        match cwd {
            None => {
                for path in resolved_patch_paths(patch_text, None) {
                    push_unique(&mut paths, &path);
                }
            }
            Some(_) => {
                for dir in dirs.as_deref().unwrap_or(&[]) {
                    for path in resolved_patch_paths(patch_text, Some(dir.as_str())) {
                        push_unique(&mut paths, &path);
                    }
                }
            }
        }
        return PermissionRequest {
            kind: PermissionKind::Edit,
            command: None,
            paths: Some(paths),
            dirs,
            tool: Some(PermissionTool::ApplyPatch),
            session_id: None,
            tool_call_id: None,
        };
    }

    let command = string_field(tool_input, "command").map(str::to_owned);
    let mut paths = Vec::new();
    for key in PATH_KEYS {
        if let Some(path) = string_field(tool_input, key) {
            paths.push(path.to_owned());
        }
    }
    let kind = to_permission_kind(&claude_update_kind(tool_name));
    let kind = if kind == PermissionKind::Other
        && command.as_deref().is_some_and(|command| !command.is_empty())
    {
        PermissionKind::Execute
    } else {
        kind
    };
    PermissionRequest {
        kind,
        command,
        paths: (!paths.is_empty()).then_some(paths),
        dirs,
        tool: None,
        session_id: None,
        tool_call_id: None,
    }
}

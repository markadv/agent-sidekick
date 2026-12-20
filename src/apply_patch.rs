use std::path::{Component, Path};

pub fn apply_patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in patch.split('\n') {
        let line =
            raw.trim_matches(|character: char| character.is_whitespace() || character.is_control());
        if !line.starts_with("***")
            || matches!(
                line,
                "*** Begin Patch" | "*** End Patch" | "*** End of File"
            )
        {
            continue;
        }
        let target = line
            .strip_prefix("*** Add File: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "))
            .or_else(|| line.strip_prefix("*** Move to: "));
        let Some(target) = target else {
            return Vec::new();
        };
        if target.is_empty()
            || target
                .chars()
                .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
        {
            return Vec::new();
        }
        let target = target.trim_matches(|character: char| {
            (character.is_whitespace() && character != '\u{0085}') || character == '\u{feff}'
        });
        if target.is_empty() {
            return Vec::new();
        }
        paths.push(target.to_owned());
    }
    paths
}

pub fn resolved_patch_paths(patch: &str, cwd: Option<&str>) -> Vec<String> {
    let paths = apply_patch_paths(patch);
    if cwd.is_none() && paths.iter().any(|target| !target.starts_with('/')) {
        return Vec::new();
    }
    paths
        .into_iter()
        .map(|target| match cwd {
            None => target,
            Some(base) => resolve_posix(base, &target),
        })
        .collect()
}

fn resolve_posix(cwd: &str, target: &str) -> String {
    let mut resolved_path = String::new();
    let mut resolved_absolute = false;
    for piece in [target, cwd] {
        if piece.is_empty() {
            continue;
        }
        resolved_path = format!("{piece}/{resolved_path}");
        if piece.starts_with('/') {
            resolved_absolute = true;
            break;
        }
    }
    if !resolved_absolute {
        if let Ok(current) = std::env::current_dir() {
            let current = current.to_string_lossy();
            if !current.is_empty() {
                resolved_path = format!("{current}/{resolved_path}");
                resolved_absolute = current.starts_with('/');
            }
        }
    }

    let mut segments: Vec<String> = Vec::new();
    for component in Path::new(&resolved_path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::Normal(segment) => segments.push(segment.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if segments
                    .last()
                    .is_some_and(|segment| segment.as_str() != "..")
                {
                    segments.pop();
                } else if !resolved_absolute {
                    segments.push("..".to_owned());
                }
            }
        }
    }
    let normalized = segments.join("/");
    if resolved_absolute {
        format!("/{normalized}")
    } else if normalized.is_empty() {
        ".".to_owned()
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_patch_paths, resolved_patch_paths};

    fn add_file_patch(target: &str) -> String {
        format!("*** Begin Patch\n*** Add File: {target}\n+hello\n*** End Patch\n")
    }

    #[test]
    fn an_apply_patch_approved_twice_and_a_file_change_on_its_path_keeps_the_lane() {
        let patch = add_file_patch("a.txt");
        assert_eq!(apply_patch_paths(&patch), vec![String::from("a.txt")]);
        assert_eq!(
            resolved_patch_paths(&patch, Some("/repo")),
            vec![String::from("/repo/a.txt")]
        );
    }

    #[test]
    fn a_file_change_on_a_path_no_apply_patch_approved_closes_the_lane_naming_it() {
        let approved = resolved_patch_paths(&add_file_patch("a.txt"), Some("/repo"));
        let changed = resolved_patch_paths(&add_file_patch("b.txt"), Some("/repo"));
        assert_eq!(approved, vec![String::from("/repo/a.txt")]);
        assert_eq!(changed, vec![String::from("/repo/b.txt")]);
    }

    #[test]
    fn a_relative_and_an_absolute_spelling_of_the_approved_path_both_keep_the_lane() {
        let relative = resolved_patch_paths(&add_file_patch("a.txt"), Some("/repo"));
        let absolute =
            resolved_patch_paths(&add_file_patch("//repo/./sub/../a.txt"), Some("/elsewhere"));
        assert_eq!(relative, vec![String::from("/repo/a.txt")]);
        assert_eq!(absolute, vec![String::from("/repo/a.txt")]);
    }
}

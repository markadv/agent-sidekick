use crate::policy::{is_absolute_path, is_drive_relative, resolve_path_from};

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
    if paths.iter().any(|target| is_drive_relative(target))
        || (cwd.is_none() && paths.iter().any(|target| !is_absolute_path(target)))
    {
        return Vec::new();
    }
    paths
        .into_iter()
        .map(|target| match cwd {
            None => target,
            Some(base) => resolve_path_from(base, &target),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{apply_patch_paths, resolved_patch_paths};

    fn add_file_patch(target: &str) -> String {
        format!("*** Begin Patch\n*** Add File: {target}\n+hello\n*** End Patch\n")
    }

    #[test]
    fn an_apply_patch_approved_twice_and_a_file_change_on_its_path_keeps_the_lane() {
        #[cfg(not(windows))]
        let (root, expected) = ("/repo", "/repo/a.txt");
        #[cfg(windows)]
        let (root, expected) = (r"C:\repo", "C:/repo/a.txt");
        let patch = add_file_patch("a.txt");
        assert_eq!(apply_patch_paths(&patch), vec![String::from("a.txt")]);
        assert_eq!(
            resolved_patch_paths(&patch, Some(root)),
            vec![String::from(expected)]
        );
    }

    #[test]
    fn a_file_change_on_a_path_no_apply_patch_approved_closes_the_lane_naming_it() {
        #[cfg(not(windows))]
        let root = "/repo";
        #[cfg(windows)]
        let root = r"C:\repo";
        #[cfg(not(windows))]
        let (expected_a, expected_b) = ("/repo/a.txt", "/repo/b.txt");
        #[cfg(windows)]
        let (expected_a, expected_b) = ("C:/repo/a.txt", "C:/repo/b.txt");
        let approved = resolved_patch_paths(&add_file_patch("a.txt"), Some(root));
        let changed = resolved_patch_paths(&add_file_patch("b.txt"), Some(root));
        assert_eq!(approved, vec![String::from(expected_a)]);
        assert_eq!(changed, vec![String::from(expected_b)]);
    }

    #[test]
    fn a_relative_and_an_absolute_spelling_of_the_approved_path_both_keep_the_lane() {
        #[cfg(not(windows))]
        let (root, absolute_spelling, expected) = ("/repo", "//repo/./sub/../a.txt", "/repo/a.txt");
        #[cfg(windows)]
        let (root, absolute_spelling, expected) = (
            r"C:\repo",
            r"C:\repo\.\sub\..\a.txt",
            "C:/repo/a.txt",
        );
        let relative = resolved_patch_paths(&add_file_patch("a.txt"), Some(root));
        let absolute = resolved_patch_paths(
            &add_file_patch(absolute_spelling),
            Some("/elsewhere"),
        );
        assert_eq!(relative, vec![String::from(expected)]);
        assert_eq!(absolute, vec![String::from(expected)]);
    }
}

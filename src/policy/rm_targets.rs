//! Judges an `rm` by the paths it removes, not by every path its command names.
//!
//! The parser reads a small part of the shell language. Whatever it does not read is
//! `Unsure`, and an unsure command is blocked.

use super::{
    closing_line, compile, home_dir, is_absolute_path, is_home_prefixed, is_inside_workspace,
    matches_fail_closed, real_path, resolve_path, shell_joined_word, temp_roots, DESTRUCTIVE,
};
use fancy_regex::Regex;
use std::sync::LazyLock;

/// Delete calls of Python, Node, Ruby and Perl, and a link made or copied in the same command:
/// the link does not exist yet when its rm is judged.
/// Known limit: this matches text, so a delete behind an alias, `getattr` or a built string is
/// not recognised. These get the full scan only, which does not see a relative path: a script
/// file, a `sh -c` string, a here-string or `echo` fed to a shell, the input of `ssh`, and an rm
/// that another command runs (`timeout 5 rm`, `sudo -u root rm`).
static NEEDS_FULL_SCAN: LazyLock<Regex> = LazyLock::new(|| {
    compile(concat!(
        r"(?<![a-z0-9_])(?:os\s*\.\s*remove|(?:unlink|rmdir)(?:sync)?(?![a-z0-9_])|rmsync|rmtree|removedirs|rimraf",
        r"|rm_(?:r|f|rf)(?![a-z0-9_])|remove_(?:tree|entry|dir|file)|(?:file|dir|fileutils)\s*\.\s*(?:delete|remove)",
        r"|from\s+os\s+import\s[^\n;]*(?:remove|\*))|(?<![a-z0-9_-])ln(?![a-z0-9_])|symlink",
        r"|(?<![a-z0-9_-])(?:cp|rsync)\s(?:[^\n;|&]*\s)?-(?:[a-z]*[adlpr]|-(?:archive|links|no-dereference|preserve|recursive))",
    ))
});

/// `ssh` hands its input to the remote shell.
const SHELLS: [&str; 12] = [
    "sh", "bash", "zsh", "dash", "ksh", "mksh", "ash", "fish", "csh", "tcsh", "su", "ssh",
];
/// Commands that run the command in their arguments.
const WRAPPERS: [&str; 9] = [
    "sudo", "doas", "env", "command", "builtin", "exec", "nohup", "nice", "time",
];
const RUNNERS: [&str; 11] = [
    "xargs", "find", "parallel", "timeout", "gtimeout", "stdbuf", "setsid", "ionice", "caffeinate",
    "watch", "flock",
];
const MAX_FOLDERS: usize = 32;

type Unsure = &'static str;

#[derive(Default)]
pub(super) struct Verdict {
    /// A target outside the limits.
    pub outside: Option<String>,
    /// Why a target or the command could not be read.
    pub unresolved: Option<Unsure>,
    /// The scan of every path in the command is needed as well.
    pub full_scan: bool,
}

/// `folders` are the ones the command may start in.
pub(super) fn judge(command: &str, folders: &[String], workspace_root: Option<&str>) -> Verdict {
    if !names_rm(command) {
        return Verdict { full_scan: true, ..Verdict::default() };
    }
    let mut judge = Judge {
        roots: workspace_root.map(|root| [resolve_path(root), real_path(root)]),
        verdict: Verdict::default(),
        runs_script: false,
        has_data_body: false,
        data_names_rm: false,
        body_files: Vec::new(),
    };
    if let Err(reason) = judge.script(command, folders.to_vec()) {
        judge.verdict.unresolved = Some(reason);
    }
    let Judge { mut verdict, runs_script, has_data_body, .. } = judge;
    // The body may be the script, and its commands were matched as text only.
    verdict.full_scan |= cfg!(windows) || verdict.unresolved.is_some() || (runs_script && has_data_body);
    verdict
}

/// Quotes, backslashes and case do not change which program the shell runs (`r''m`, `\rm`, and
/// `RM` where file names ignore case).
fn spellings(text: &str) -> [String; 2] {
    let text = text.replace("\\\n", "").to_lowercase();
    [shell_joined_word(&text), text]
}

fn names_rm(command: &str) -> bool {
    static RM: LazyLock<Regex> = LazyLock::new(|| compile(r"(?<![a-z0-9_])rm(?![a-z0-9_])"));
    spellings(command).iter().any(|text| matches_fail_closed(&RM, text))
}

struct Judge {
    roots: Option<[String; 2]>,
    verdict: Verdict,
    runs_script: bool,
    has_data_body: bool,
    data_names_rm: bool,
    /// Names of the files a heredoc body may have been written to.
    body_files: Vec<String>,
}

impl Judge {
    /// `folders` grows with each `cd`: whether one ran, or failed, is not known here.
    fn script(&mut self, text: &str, mut folders: Vec<String>) -> Result<(), Unsure> {
        let mut in_loop = false;
        for command in parse(text)? {
            self.command(&command, &mut folders, &mut in_loop)?;
        }
        Ok(())
    }

    fn command(
        &mut self,
        command: &Command,
        folders: &mut Vec<String>,
        in_loop: &mut bool,
    ) -> Result<(), Unsure> {
        let words = &command.words;
        let head = command_word(words, in_loop)?;
        let name = head.map(|at| program_name(&words[at].text)).unwrap_or_default();
        let arguments = head.map(|at| &words[at + 1..]).unwrap_or_default();

        if name != "rm" {
            let named: Vec<&str> =
                words.iter().chain(&command.redirected).map(|word| word.text.as_str()).collect();
            self.scan(&named.join(" "));
            let moves_cd = |word: &&str| matches!(word.split(['=', '+']).next(), Some("HOME" | "CDPATH"));
            if named.iter().any(moves_cd) {
                return Err("a changed HOME or CDPATH");
            }
        }

        let mut shell_reads_body = false;
        let mut may_read_input = false;
        self.runs_script |= self.body_files.contains(&name);
        match name.as_str() {
            "rm" => self.targets(arguments, folders),
            "cd" | "chdir" => {
                if *in_loop {
                    return Err("a cd inside a loop");
                }
                add_folder(arguments, folders)?;
            }
            "pushd" | "popd" => return Err("a folder stack"),
            "eval" | "trap" | "alias" => return Err("a command inside a string"),
            "." | "source" => {
                // The file may hold a cd.
                self.verdict.full_scan = true;
                self.runs_script = true;
                may_read_input = true;
            }
            shell if SHELLS.contains(&shell) => {
                let names_file = |word: &Word| !word.expands && !word.text.starts_with(['-', '+']) && !word.text.starts_with("/dev/");
                if !command.bodies.is_empty() && reads_input(shell, arguments) {
                    shell_reads_body = true;
                } else if shell != "su" && arguments.first().is_some_and(names_file) {
                    self.runs_script = true;
                } else {
                    self.verdict.full_scan = true;
                    may_read_input = shell != "ssh";
                }
            }
            other => {
                let runs_arguments = WRAPPERS.contains(&other) || RUNNERS.contains(&other);
                let mut shells = arguments.iter().map(|word| program_name(&word.text)).filter(|word| SHELLS.contains(&word.as_str()));
                may_read_input = shells.clone().any(|shell| shell != "ssh");
                self.verdict.full_scan |=
                    (runs_arguments && arguments.iter().any(|word| word.expands)) || shells.next().is_some();
            }
        }
        if may_read_input && command.follows_pipe && self.data_names_rm {
            return Err("a heredoc that a pipe may feed to a shell");
        }

        for body in &command.bodies {
            if shell_reads_body && !body.quoted && body.text.contains(['$', '\\']) {
                return Err("a heredoc that the shell expands before it runs");
            }
            if shell_reads_body {
                self.script(&body.text, folders.clone())?;
            } else if may_read_input && names_rm(&body.text) {
                return Err("a heredoc fed to a shell with options the policy does not read");
            } else {
                self.has_data_body = true;
                self.data_names_rm |= names_rm(&body.text);
                self.body_files.extend(arguments.iter().chain(&command.redirected).map(|word| program_name(&word.text)));
                self.scan(&body.text);
            }
        }
        Ok(())
    }

    /// Another destructive word, or an rm that is not the command word, keeps the full scan.
    fn scan(&mut self, text: &str) {
        self.verdict.full_scan |= spellings(text)
            .iter()
            .any(|text| matches_fail_closed(&DESTRUCTIVE, text) || matches_fail_closed(&NEEDS_FULL_SCAN, text));
    }

    fn targets(&mut self, arguments: &[Word], folders: &[String]) {
        let mut options_ended = false;
        let mut has_target = false;
        for word in arguments {
            if word.expands || word.is_pattern || (word.has_tilde && word.is_quoted) {
                self.verdict.unresolved = Some("a shell variable, glob or brace");
                continue;
            }
            if !options_ended && word.text == "--" {
                options_ended = true;
                continue;
            }
            // BSD rm stops reading options at the first target, so a later `-x` is a file there.
            let is_option = word.text.starts_with('-') && word.text != "-" && !word.text.contains('/');
            if is_option && !options_ended && !has_target {
                continue;
            }
            has_target = true;
            let Some(target) = expand_tilde(word) else {
                self.verdict.outside = Some(word.text.clone());
                continue;
            };
            for folder in folders {
                match path_in(folder, &target) {
                    None => self.verdict.unresolved = Some("a relative path in an unknown folder"),
                    Some(path) if !self.may_remove(&path) => self.verdict.outside = Some(word.text.clone()),
                    Some(_) => {}
                }
            }
        }
    }

    fn may_remove(&self, path: &str) -> bool {
        let lexical = resolve_path(path);
        // `new/../link`: with `new` missing, only the lexical path shows the link.
        let places = [real_path(path), real_path(&lexical), lexical];
        let roots = self.roots.as_ref().map(|roots| roots.as_slice()).unwrap_or_default();
        let allowed = [temp_roots().as_slice(), roots].concat();
        places.iter().all(|place| {
            let folded = format!("{}/", place.to_lowercase());
            allowed.iter().any(|root| is_inside_workspace(place, root))
                && !folded.split(['/', '\\']).any(|part| part == ".git")
                && !allowed.iter().any(|root| format!("{}/", root.to_lowercase()).starts_with(&folded))
        })
    }
}

/// Whether the options leave a shell reading its commands from its input, in the same folder.
fn reads_input(shell: &str, arguments: &[Word]) -> bool {
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if matches!(word.text.as_str(), "--norc" | "--noprofile" | "--login" | "--posix") {
            continue;
        }
        let Some(flags) = word.text.strip_prefix(['-', '+']) else {
            return false;
        };
        if shell == "su" || flags.is_empty() || !flags.chars().all(|flag| "eEfilosuvx".contains(flag)) {
            return false;
        }
        // The option's name is the next word.
        if flags.contains('o') && words.next().is_some_and(|name| name.expands || name.text.starts_with(['-', '+'])) {
            return false;
        }
    }
    true
}

/// The index of the word that names the program, past keywords, assignments and wrappers.
fn command_word(words: &[Word], in_loop: &mut bool) -> Result<Option<usize>, Unsure> {
    for (at, word) in words.iter().enumerate() {
        let text = word.text.as_str();
        if !word.is_quoted {
            match text {
                "for" => {
                    *in_loop = true;
                    return Ok(None);
                }
                "while" | "until" => {
                    *in_loop = true;
                    continue;
                }
                "if" | "then" | "elif" | "else" | "fi" | "do" | "done" | "!" | "{" | "}" => continue,
                "[" | "[[" => return Ok(Some(at)),
                "case" | "select" | "function" | "coproc" | "repeat" | "foreach" => {
                    return Err("a shell construct the policy does not read");
                }
                _ => {}
            }
        }
        if is_assignment(text) {
            continue;
        }
        if word.expands || word.is_pattern {
            return Err("a command name the shell still has to expand");
        }
        let wraps_next = WRAPPERS.contains(&program_name(text).as_str())
            && words.get(at + 1).is_some_and(|next| !next.text.starts_with('-'));
        if !wraps_next {
            return Ok(Some(at));
        }
    }
    Ok(None)
}

fn is_assignment(text: &str) -> bool {
    text.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
            && name.chars().all(|character| character.is_ascii_alphanumeric() || character == '_')
    })
}

fn program_name(text: &str) -> String {
    let lower = text.to_lowercase();
    lower.rsplit('/').next().unwrap_or_default().to_owned()
}

fn add_folder(arguments: &[Word], folders: &mut Vec<String>) -> Result<(), Unsure> {
    let target = match arguments {
        [] => home_dir(),
        [word]
            if !(word.expands || word.is_pattern || word.text.starts_with(['-', '+']))
                && !(word.has_tilde && word.is_quoted) =>
        {
            expand_tilde(word).ok_or("a cd to another user's home")?
        }
        _ => return Err("a cd the policy cannot follow"),
    };
    for at in 0..folders.len() {
        if let Some(folder) = path_in(&folders[at], &target) {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
    }
    if folders.len() > MAX_FOLDERS {
        return Err("too many cd commands");
    }
    Ok(())
}

/// None for `~name`, another user's home.
fn expand_tilde(word: &Word) -> Option<String> {
    if !word.has_tilde {
        return Some(word.text.clone());
    }
    is_home_prefixed(&word.text).then(|| format!("{}{}", home_dir(), &word.text[1..]))
}

/// Not normalized: the kernel resolves `link/..` from the place the link points to.
fn path_in(folder: &str, target: &str) -> Option<String> {
    if is_absolute_path(target) {
        return Some(target.to_owned());
    }
    is_absolute_path(folder).then(|| format!("{folder}/{target}"))
}

#[derive(Default)]
struct Word {
    /// Without its quotes.
    text: String,
    is_quoted: bool,
    /// Holds a variable.
    expands: bool,
    /// Holds a glob, a brace or a leading `=`, which zsh expands to a program's path.
    is_pattern: bool,
    has_tilde: bool,
}

struct Body {
    text: String,
    quoted: bool,
}

#[derive(Default)]
struct Command {
    words: Vec<Word>,
    /// Redirect targets and here-strings.
    redirected: Vec<Word>,
    bodies: Vec<Body>,
    /// A pipe stands somewhere before it in the script.
    follows_pipe: bool,
}

struct PendingBody {
    command: usize,
    delimiter: Word,
    strip_tabs: bool,
}

/// The simple commands of a script in the order they are written.
fn parse(text: &str) -> Result<Vec<Command>, Unsure> {
    const REDIRECTS: [&str; 11] = ["&>>", "&>", "<<<", "<<-", "<<", "<>", "<&", ">>", ">|", ">&", "<"];
    let mut commands = vec![Command::default()];
    let mut pending: Vec<PendingBody> = Vec::new();
    let mut depth = 0;
    let mut has_pipe = false;
    let mut at = 0;
    while let Some(character) = text[at..].chars().next() {
        let rest = &text[at..];
        let last = commands.len() - 1;
        let redirect = REDIRECTS
            .into_iter()
            .find(|operator| rest.starts_with(operator))
            .or(rest.starts_with('>').then_some(">"));
        if let Some(operator) = redirect {
            at += operator.len();
            at += text[at..].len() - text[at..].trim_start_matches([' ', '\t']).len();
            let (word, end) = read_word(text, at)?;
            at = end;
            if matches!(operator, "<<" | "<<-") {
                if word.expands || word.text.contains('\n') {
                    return Err("a heredoc with an unusual end marker");
                }
                pending.push(PendingBody { command: last, delimiter: word, strip_tabs: operator == "<<-" });
            } else {
                commands[last].redirected.push(word);
            }
            continue;
        }
        match character {
            ' ' | '\t' => at += 1,
            '#' => at += rest.find('\n').unwrap_or(rest.len()),
            '\n' => {
                at += 1;
                for body in pending.drain(..) {
                    let (read, end) = read_body(text, at, &body)?;
                    commands[body.command].bodies.push(read);
                    at = end;
                }
                commands.push(Command::default());
            }
            ';' | '&' | '|' => {
                let width = if rest.starts_with("&&") || rest.starts_with("||") || rest.starts_with("|&") { 2 } else { 1 };
                if character == ';' && rest[1..].starts_with([';', '&', '|']) {
                    return Err("a case statement");
                }
                at += width;
                has_pipe |= character == '|' && !rest.starts_with("||");
                commands.push(Command::default());
            }
            '(' => {
                let starts_command = commands[last].words.is_empty() && commands[last].redirected.is_empty();
                if !starts_command || rest[1..].starts_with('(') {
                    return Err("a parenthesis the policy does not read");
                }
                depth += 1;
                at += 1;
            }
            ')' => {
                if depth == 0 {
                    return Err("an unmatched parenthesis");
                }
                depth -= 1;
                at += 1;
                commands.push(Command::default());
            }
            '\\' if rest.starts_with("\\\n") => {
                if !pending.is_empty() {
                    return Err("a heredoc whose start is unclear");
                }
                at += 2;
            }
            _ => {
                let (word, end) = read_word(text, at)?;
                if !pending.is_empty() && text[at..end].contains('\n') {
                    return Err("a heredoc whose start is unclear");
                }
                at = end;
                let is_descriptor = !word.is_quoted
                    && word.text.chars().all(|digit| digit.is_ascii_digit())
                    && text[at..].starts_with(['<', '>']);
                if !is_descriptor {
                    commands[last].follows_pipe = has_pipe;
                    commands[last].words.push(word);
                }
            }
        }
    }
    if depth != 0 || !pending.is_empty() {
        return Err("a subshell or heredoc with no end");
    }
    Ok(commands)
}

fn read_body(text: &str, start: usize, body: &PendingBody) -> Result<(Body, usize), Unsure> {
    let close = closing_line(text, start, &body.delimiter.text, body.strip_tabs)
        .ok_or("a heredoc with no end")?;
    let read = &text[start..close];
    let quoted = body.delimiter.is_quoted;
    // A backslash at the end of a line joins it to the next, which may be the end marker.
    if !quoted && (["`", "$(", "${", "$[", "$\\", "\\\n"].iter().any(|part| read.contains(part))) {
        return Err("a heredoc that runs a substitution");
    }
    let end = text[close..].find('\n').map_or(text.len(), |offset| close + offset + 1);
    Ok((Body { text: read.to_owned(), quoted }, end))
}

/// The word at `start` and the index after it.
fn read_word(text: &str, start: usize) -> Result<(Word, usize), Unsure> {
    let mut word = Word::default();
    let mut in_double_quotes = false;
    let mut at = start;
    while let Some(character) = text[at..].chars().next() {
        let next = text[at + character.len_utf8()..].chars().next();
        match character {
            '"' => {
                in_double_quotes = !in_double_quotes;
                word.is_quoted = true;
            }
            '`' => return Err("a command substitution"),
            '$' => {
                word.expands = true;
                word.text.push('$');
                at += 1 + read_variable(&text[at + 1..], in_double_quotes, &mut word.text)?;
                continue;
            }
            '\\' => {
                let escaped = next.ok_or("a backslash with nothing after it")?;
                // PowerShell and cmd read `.\.git` and `.\*` as paths; here the backslash would be
                // dropped. `C\:` is a drive.
                if cfg!(windows) && !in_double_quotes && !escaped.is_ascii_alphanumeric() && escaped != ':' {
                    return Err("a backslash that may separate folders");
                }
                let keeps_backslash = if in_double_quotes {
                    !matches!(escaped, '$' | '`' | '"' | '\\' | '\n')
                } else {
                    // `C:\x` is a path in cmd and PowerShell; the full scan always runs there too.
                    cfg!(windows) && escaped.is_ascii_alphanumeric()
                };
                if keeps_backslash {
                    word.text.push('\\');
                }
                if escaped != '\n' {
                    word.text.push(escaped);
                    word.is_quoted = true;
                }
                at += 1 + escaped.len_utf8();
                continue;
            }
            _ if in_double_quotes => word.text.push(character),
            '\'' => {
                let end = text[at + 1..].find('\'').ok_or("an open quote")?;
                word.text.push_str(&text[at + 1..at + 1 + end]);
                word.is_quoted = true;
                at += end + 2;
                continue;
            }
            ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | ')' => break,
            '(' => return Err("a parenthesis the policy does not read"),
            _ if character.is_control() || character.is_whitespace() => {
                return Err("a control character or unusual space");
            }
            _ => {
                let is_first = word.text.is_empty() && !word.is_quoted;
                word.has_tilde |= is_first && character == '~';
                word.is_pattern |= matches!(character, '*' | '?' | '[' | '{' | '}' | '^') || (is_first && character == '=');
                word.text.push(character);
            }
        }
        at += character.len_utf8();
    }
    if in_double_quotes {
        return Err("an open quote");
    }
    if word.text.is_empty() && !word.is_quoted {
        return Err("a redirect with no target");
    }
    Ok((word, at))
}

/// Reads `{name}` after a `$` and returns its width; a plain name is left for the caller.
fn read_variable(rest: &str, in_double_quotes: bool, text: &mut String) -> Result<usize, Unsure> {
    match rest.chars().next() {
        Some('(' | '[' | '\\') => Err("a command substitution"),
        Some('\'' | '"') if !in_double_quotes => Err("a $'...' string"),
        Some('{') => {
            let name = rest[1..].split('}').next().unwrap_or_default();
            let is_plain = !name.is_empty()
                && name.chars().all(|character| character.is_ascii_alphanumeric() || character == '_')
                && rest[1 + name.len()..].starts_with('}');
            if !is_plain {
                return Err("a computed variable");
            }
            text.push_str(&rest[..name.len() + 2]);
            Ok(name.len() + 2)
        }
        _ => Ok(0),
    }
}

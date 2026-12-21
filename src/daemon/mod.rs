//! The shared server. `serve` owns one pool behind a local socket and runs one MCP server per
//! connection; `connect` relays a session's stdio to it; `status` and `restart` are control
//! requests.
//!
//! Wire: the first line of every connection is JSON. `{"hello":"<version>","cwd":"<dir>"}` starts
//! an MCP session over the rest of the stream; `{"control":"status"}` or
//! `{"control":"restart","force":<bool>}` gets one JSON reply line and the connection closes.
//! A hello may carry `"terminal"`, the caller's Herdr terminal id (HC_TERMINAL_ID);
//! `{"watch":"<token>"}` streams one run's progress to its Herdr watcher (see `watch`).

pub mod connect;
pub mod control;
pub mod serve;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use interprocess::local_socket::tokio::prelude::*;
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{
    tokio::{Listener, Stream},
    ListenerOptions, Name,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::watch::valid_terminal;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// serve's stdout and stderr, beside the socket; `connect` names it when serve never answers.
pub const SERVE_LOG: &str = "agent-sidekick-serve.log";
/// Held by the one live serve for its whole life, beside the socket.
pub const LOCK_FILE: &str = "sidekick.lock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstLine {
    Hello { version: String, cwd: Option<String>, terminal: Option<String> },
    Control(ControlRequest),
    Watch { token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRequest {
    Status,
    Restart { force: bool },
}

/// What `status` prints: counts only, never a folder, lane name or prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub version: String,
    pub pid: u32,
    pub connections: usize,
    pub lanes: usize,
    pub turns_in_flight: usize,
    pub orphans: usize,
    pub uptime_s: u64,
    pub rss_bytes: Option<u64>,
    pub draining: bool,
}

pub fn parse_first_line(line: &str) -> Result<FirstLine, String> {
    let value: Value = serde_json::from_str(line.trim()).map_err(|error| format!("first line is not JSON: {error}"))?;
    if let Some(version) = value.get("hello").and_then(Value::as_str) {
        let cwd = value.get("cwd").and_then(Value::as_str).map(str::to_owned);
        let terminal = value
            .get("terminal")
            .and_then(Value::as_str)
            .filter(|id| valid_terminal(id))
            .map(str::to_owned);
        return Ok(FirstLine::Hello { version: version.to_owned(), cwd, terminal });
    }
    if let Some(token) = value.get("watch").and_then(Value::as_str) {
        return Ok(FirstLine::Watch { token: token.to_owned() });
    }
    match value.get("control").and_then(Value::as_str) {
        Some("status") => Ok(FirstLine::Control(ControlRequest::Status)),
        Some("restart") => {
            let force = value.get("force").and_then(Value::as_bool).unwrap_or(false);
            Ok(FirstLine::Control(ControlRequest::Restart { force }))
        }
        _ => Err("first line is neither a hello nor a control request".to_owned()),
    }
}

/// The hello line `connect` sends, newline included.
pub fn hello_line(cwd: Option<&str>, terminal: Option<&str>) -> String {
    let mut hello = json!({ "hello": VERSION });
    if let Some(cwd) = cwd {
        hello["cwd"] = json!(cwd);
    }
    if let Some(terminal) = terminal {
        hello["terminal"] = json!(terminal);
    }
    format!("{hello}\n")
}

/// The control line `status` and `restart` send, newline included.
pub fn control_line(request: ControlRequest) -> String {
    let line = match request {
        ControlRequest::Status => json!({ "control": "status" }),
        ControlRequest::Restart { force } => json!({ "control": "restart", "force": force }),
    };
    format!("{line}\n")
}

/// True when `theirs` has a higher semver precedence than `ours`, so `0.2.0-rc.1` is newer than
/// `0.1.0` and older than `0.2.0`. A version that does not parse is never newer: a garbled hello
/// must not drain the server.
pub fn is_newer(theirs: &str, ours: &str) -> bool {
    match (semver::Version::parse(theirs), semver::Version::parse(ours)) {
        (Ok(theirs), Ok(ours)) => theirs > ours,
        _ => false,
    }
}

/// The socket's name for interprocess: the file path on Unix, a pipe name derived from the
/// path on Windows (named pipes live in their own namespace and carry the creator's ACL).
pub fn socket_name(socket: &Path) -> io::Result<Name<'static>> {
    #[cfg(not(windows))]
    {
        socket.to_path_buf().to_fs_name::<GenericFilePath>()
    }
    #[cfg(windows)]
    {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(socket.to_string_lossy().as_bytes());
        let hex: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
        format!("agent-sidekick-{hex}").to_ns_name::<GenericNamespaced>()
    }
}

/// Every sidekick listener; a Windows pipe admits only the current user (interprocess sets FILE_FLAG_FIRST_PIPE_INSTANCE).
pub fn listen(name: Name<'_>) -> io::Result<Listener> {
    let options = ListenerOptions::new().name(name);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        use widestring::U16CString;
        let sddl = U16CString::from_str(format!("D:P(A;;GA;;;{})", current_user_sid()?)).map_err(io::Error::other)?;
        options.security_descriptor(SecurityDescriptor::deserialize(&sddl)?)
    };
    options.create_tokio()
}

#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use std::ptr::null_mut;
    use widestring::U16CStr;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut size = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut size) };
    // usize words keep TOKEN_USER's pointer field aligned.
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let filled = unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), size, &mut size) };
    let filled_error = io::Error::last_os_error();
    unsafe { CloseHandle(token) };
    if filled == 0 {
        return Err(filled_error);
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { U16CStr::from_ptr_str(text) }.to_string_lossy();
    unsafe { LocalFree(text.cast()) };
    Ok(sid)
}

pub fn lock_path(socket: &Path) -> PathBuf {
    socket.with_file_name(LOCK_FILE)
}

pub fn log_path(socket: &Path) -> PathBuf {
    socket.with_file_name(SERVE_LOG)
}

/// serve: creates the socket's parent dir 0700 (its ancestors with the umask), then checks it.
pub fn prepare_socket_dir(socket: &Path) -> Result<(), String> {
    let dir = socket_dir(socket)?;
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let mut builder = builder;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", dir.display())),
    }
    check_socket_dir(socket)
}

/// serve and connect: the socket's parent is a real directory, owned by this user, mode 0700.
/// Anything else may let another user reach or replace the socket, so both refuse it. The
/// long-path fallback lives under a shared, predictable base, which is why connect checks too.
pub fn check_socket_dir(socket: &Path) -> Result<(), String> {
    let dir = socket_dir(socket)?;
    let refuse = |why: String| Err(format!("refusing socket dir {}: {why}", dir.display()));
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) => return refuse(error.to_string()),
    };
    if meta.file_type().is_symlink() {
        return refuse("it is a symlink".to_owned());
    }
    if !meta.is_dir() {
        return refuse("it is not a directory".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return refuse(format!("owned by uid {}, not {euid}", meta.uid()));
        }
        let mode = meta.mode() & 0o777;
        if mode != 0o700 {
            return refuse(format!("mode {mode:o}, must be 700 (chmod 700 {})", dir.display()));
        }
    }
    Ok(())
}

fn socket_dir(socket: &Path) -> Result<&Path, String> {
    socket
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| format!("socket path {} has no directory", socket.display()))
}

/// Connects after the dir check, then checks that the server runs as this user. A missing dir
/// is "no server" (nothing can listen there; serve creates it 0700); any other dir fault, or a
/// peer of another uid (the dir swapped between check and connect), is refused.
pub async fn dial(socket: &Path) -> Result<Stream, DialError> {
    #[cfg(unix)]
    {
        let dir = socket_dir(socket).map_err(DialError::Refused)?;
        match fs::symlink_metadata(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(DialError::NoServer),
            _ => check_socket_dir(socket).map_err(DialError::Refused)?,
        }
    }
    let name = socket_name(socket).map_err(|error| DialError::Refused(error.to_string()))?;
    let stream = Stream::connect(name).await.map_err(|_| DialError::NoServer)?;
    #[cfg(unix)]
    {
        let Stream::UdSocket(uds) = &stream;
        let peer = uds.inner().peer_cred().map_err(|error| DialError::Refused(format!("peer credentials: {error}")))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if peer.uid() != euid {
            return Err(DialError::Refused(format!("server at {} runs as uid {}, not {euid}", socket.display(), peer.uid())));
        }
    }
    Ok(stream)
}

#[derive(Debug)]
pub enum DialError {
    /// The socket dir failed its check: never spawn or relay past this.
    Refused(String),
    /// Nothing answered: no socket file, a stale one, or a server that just exited.
    NoServer,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hello_with_and_without_cwd() {
        assert_eq!(
            parse_first_line(&hello_line(Some("/w"), None)).unwrap(),
            FirstLine::Hello { version: VERSION.to_owned(), cwd: Some("/w".to_owned()), terminal: None }
        );
        assert_eq!(
            parse_first_line(r#"{"hello":"1.2.3"}"#).unwrap(),
            FirstLine::Hello { version: "1.2.3".to_owned(), cwd: None, terminal: None }
        );
    }

    #[test]
    fn hello_carries_a_valid_terminal_and_drops_a_bad_one() {
        assert_eq!(
            parse_first_line(&hello_line(Some("/w"), Some("t1z"))).unwrap(),
            FirstLine::Hello {
                version: VERSION.to_owned(),
                cwd: Some("/w".to_owned()),
                terminal: Some("t1z".to_owned())
            }
        );
        assert_eq!(
            parse_first_line(r#"{"hello":"1.2.3","terminal":"t1; rm"}"#).unwrap(),
            FirstLine::Hello { version: "1.2.3".to_owned(), cwd: None, terminal: None }
        );
    }

    #[test]
    fn parses_a_watch_request() {
        assert_eq!(
            parse_first_line(&crate::watch::watch_request_line("42-1")).unwrap(),
            FirstLine::Watch { token: "42-1".to_owned() }
        );
    }

    #[test]
    fn parses_control_lines() {
        assert_eq!(
            parse_first_line(&control_line(ControlRequest::Status)).unwrap(),
            FirstLine::Control(ControlRequest::Status)
        );
        assert_eq!(
            parse_first_line(&control_line(ControlRequest::Restart { force: true })).unwrap(),
            FirstLine::Control(ControlRequest::Restart { force: true })
        );
        assert_eq!(
            parse_first_line(r#"{"control":"restart"}"#).unwrap(),
            FirstLine::Control(ControlRequest::Restart { force: false })
        );
    }

    #[test]
    fn refuses_other_first_lines() {
        assert!(parse_first_line("{\"jsonrpc\":\"2.0\"}").is_err());
        assert!(parse_first_line(r#"{"control":"stop"}"#).is_err());
        assert!(parse_first_line("hello").is_err());
    }

    #[test]
    fn compares_versions_by_number() {
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("9.x", "0.1.0"));
    }

    #[test]
    fn orders_release_candidates_by_semver() {
        assert!(is_newer("0.2.0-rc.1", "0.1.0"));
        assert!(is_newer("0.2.0", "0.2.0-rc.1"));
        assert!(is_newer("0.2.0-rc.10", "0.2.0-rc.2"));
        assert!(!is_newer("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer("0.2.0-rc.1", "0.2.0-rc.1"));
    }

    #[cfg(unix)]
    #[test]
    fn creates_the_socket_dir_0700_and_accepts_it() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let socket = base.path().join("state").join("sidekick.sock");
        prepare_socket_dir(&socket).unwrap();
        let mode = fs::metadata(base.path().join("state")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_0755_socket_dir() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let error = prepare_socket_dir(&dir.join("sidekick.sock")).unwrap_err();
        assert!(error.contains("mode 755"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_socket_dir() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let real = base.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.path().join("state");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = prepare_socket_dir(&link.join("sidekick.sock")).unwrap_err();
        assert!(error.contains("symlink"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_socket_dir_owned_by_another_user() {
        // The box has no second user; root's `/` stands in for one. Skipped as root.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let error = check_socket_dir(Path::new("/sidekick.sock")).unwrap_err();
        assert!(error.contains("owned by uid 0"), "{error}");
    }
}

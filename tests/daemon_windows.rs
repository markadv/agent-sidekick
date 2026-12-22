#![cfg(windows)]

#[path = "../src/daemon/socket_security.rs"]
mod socket_security;
#[path = "support/pipe_access.rs"]
mod pipe_access;
#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
use serde_json::json;
use stdio_client::{fake_acp_entry, sidekick_bin, write_setup, Setup};

struct Serve(Child);

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sidekick(dir: &std::path::Path, env: &[(String, String)], subcommand: &str) -> Command {
    let mut command = Command::new(sidekick_bin());
    command.arg(subcommand).current_dir(dir).envs(env.iter().cloned()).stdout(Stdio::piped()).stderr(Stdio::null());
    command
}

#[test]
fn the_serve_pipe_admits_only_the_current_user() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("state").join("sidekick.sock").to_string_lossy().into_owned();
    let env = write_setup(
        dir.path(),
        Setup::new(json!([fake_acp_entry("fake", &[], None)]))
            .config(json!({ "idle_exit_ms": 30_000, "socket_path": socket })),
    );
    let _serve = Serve(sidekick(dir.path(), &env, "serve").stdout(Stdio::null()).spawn().expect("serve starts"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&sidekick(dir.path(), &env, "status").output().expect("status runs").stdout).contains("pid: ") {
        assert!(Instant::now() < deadline, "serve answers status within 20 s");
        std::thread::sleep(Duration::from_millis(100));
    }

    let pipe = socket_security::pipe_name(std::path::Path::new(&socket));
    pipe_access::assert_pipe_admits_only_current_user(&pipe);
    // The dial check trusts the owner; an elevated runner's default owner would be BUILTIN\Administrators.
    let client = std::fs::OpenOptions::new().read(true).open(format!(r"\\.\pipe\{pipe}")).expect("client opens the pipe");
    let owner = socket_security::object_owner_sid(std::os::windows::io::AsRawHandle::as_raw_handle(&client)).expect("owner SID");
    assert_eq!(owner, socket_security::current_user_sid().expect("current user SID"));
}

#[tokio::test]
async fn the_serve_listener_refuses_a_taken_pipe_name() {
    let dir = tempfile::tempdir().expect("temp dir");
    let pipe = socket_security::pipe_name(&dir.path().join("state").join("sidekick.sock"));
    let name = pipe.to_ns_name::<GenericNamespaced>().expect("pipe name converts");
    let _squatter = ListenerOptions::new().name(name.clone()).create_sync().expect("squatter binds the pipe");

    let error = socket_security::listen(name).expect_err("serve's listener binds a taken pipe");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
#[ignore = "rewrites the real user PATH; CI runs it on a throwaway runner"]
fn install_path_update_preserves_the_registry_kind_and_expansion() {
    let script = r##"
$ErrorActionPreference = 'Stop'
$repo = $args[0]
$install = Join-Path $repo 'install.ps1'
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($install, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -ne 0) { throw "install.ps1 does not parse: $($parseErrors[0].Message)" }
$functionAst = $ast.Find({
  param($node)
  $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Update-AgentSidekickUserPath'
}, $true)
if ($null -eq $functionAst) { throw 'install.ps1 does not define Update-AgentSidekickUserPath' }
$updatePath = $functionAst.Body.GetScriptBlock()

$options = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
$expandKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
$stringKind = [Microsoft.Win32.RegistryValueKind]::String
$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
$hadPath = @($key.GetValueNames()) -contains 'Path'
$oldValue = $null
$oldKind = $expandKind
if ($hadPath) {
  $oldValue = $key.GetValue('Path', '', $options)
  $oldKind = $key.GetValueKind('Path')
}
$bindir = Join-Path ([IO.Path]::GetTempPath()) ('agent-sidekick-test-' + [guid]::NewGuid().ToString('N'))
try {
  $prefix = '%USERPROFILE%\agent-sidekick-test'
  $key.SetValue('Path', $prefix, $expandKind)
  & $updatePath $bindir
  $raw = [string]$key.GetValue('Path', '', $options)
  $kind = $key.GetValueKind('Path')
  if ($raw -ne ($prefix + ';' + $bindir)) { throw "expanded or changed the existing PATH: $raw" }
  if ($kind -ne $expandKind) { throw "PATH kind changed to $kind" }

  $key.SetValue('Path', '', $stringKind)
  & $updatePath $bindir
  $raw = [string]$key.GetValue('Path', '', $options)
  $kind = $key.GetValueKind('Path')
  if ($raw -ne $bindir) { throw "empty PATH gained a leading separator: $raw" }
  if ($kind -ne $stringKind) { throw "empty PATH kind changed to $kind" }
} finally {
  if ($hadPath) {
    $key.SetValue('Path', $oldValue, $oldKind)
  } else {
    $key.DeleteValue('Path', $false)
  }
  $probe = [guid]::NewGuid().ToString()
  [Environment]::SetEnvironmentVariable($probe, '1', 'User')
  [Environment]::SetEnvironmentVariable($probe, [NullString]::Value, 'User')
  $key.Dispose()
}
"##;
    let dir = tempfile::tempdir().expect("temp dir");
    let test = dir.path().join("install_path_test.ps1");
    std::fs::write(&test, script).expect("write PowerShell test");
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&test)
        .arg(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("powershell.exe runs the installer PATH test");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

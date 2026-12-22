//! Opens a lane's agent client by its adapter's transport, with the lane's policy decision wired in.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::acp::{connect_acp, deny_text, AcpDecide, AcpOptions, HookGate};
use crate::agent_client::{AgentClient, OnBlocked, OnUpdate};
use crate::cli::resume::{create_cli_resume_client, CliResumeOptions};
use crate::config::adapters::{adapter_args, Adapter, Transport};
use crate::policy::gate::{hook_command_line, start_policy_gate, GateCtx, GateDecide};
use crate::types::{PermissionDecision, PermissionOutcome, PermissionRequest};

const HOOK_CHECK_IN_TIMEOUT: Duration = Duration::from_secs(10);

/// The pool's policy decision. A cli-resume gate passes its context (socket dir, self test,
/// write sandboxing); an ACP lane passes none.
pub type Decide =
    Arc<dyn Fn(&PermissionRequest, &str, &str, Option<&GateCtx>) -> PermissionDecision + Send + Sync>;

pub struct SpawnRequest {
    pub cwd: String,
    pub adapter: Adapter,
    pub model: Option<String>,
    pub lane_name: String,
    pub on_update: OnUpdate,
    pub on_blocked: OnBlocked,
}

pub async fn create_transport_client(
    request: SpawnRequest,
    decide: Decide,
) -> Result<Arc<dyn AgentClient>, String> {
    let SpawnRequest { cwd, adapter, model, lane_name, on_update, on_blocked } = request;
    match adapter.transport {
        Transport::Acp => {
            let mut command = tokio::process::Command::new(&adapter.command);
            command
                .args(adapter_args(&adapter, model.as_deref()))
                .envs(&adapter.env)
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let hook_gate = if adapter.hook_gate {
                let check_in = Arc::new(Notify::new());
                let gate = start_policy_gate(hooked_decide(
                    decide.clone(),
                    lane_name.clone(),
                    cwd.clone(),
                    Arc::clone(&on_blocked),
                    Arc::clone(&check_in),
                ))
                .await?;
                command.env("SIDEKICK_POLICY_SOCKET", &gate.socket_path);
                command.env("SIDEKICK_POLICY_HOOK", hook_command_line());
                Some(HookGate { gate, check_in, timeout: HOOK_CHECK_IN_TIMEOUT })
            } else {
                command.env_remove("SIDEKICK_POLICY_SOCKET");
                command.env_remove("SIDEKICK_POLICY_HOOK");
                None
            };
            let child = command
                .spawn()
                .map_err(|err| format!("{} failed to start: {err}", adapter.name))?;
            let client = connect_acp(AcpOptions {
                name: adapter.name.clone(),
                child,
                cwd: cwd.clone(),
                on_update,
                on_blocked: Some(on_blocked),
                decide: acp_decide(decide, lane_name, cwd),
                hook_gate,
            })
            .await?;
            Ok(client)
        }
        Transport::CliResume => {
            let client = create_cli_resume_client(CliResumeOptions {
                adapter,
                cwd: cwd.clone(),
                lane_name: lane_name.clone(),
                model,
                decide: gate_decide(decide, lane_name, cwd),
                hook_command: hook_command_line(),
                on_update,
                on_blocked,
            })
            .await?;
            Ok(client)
        }
    }
}

fn acp_decide(decide: Decide, lane_name: String, cwd: String) -> AcpDecide {
    Arc::new(move |req| decide(req, &lane_name, &cwd, None))
}

fn gate_decide(decide: Decide, lane_name: String, cwd: String) -> GateDecide {
    Arc::new(move |req, ctx| decide(req, &lane_name, &cwd, Some(ctx)))
}

/// The decision behind an ACP agent's policy hook. A denied self-test proves the hook reaches this
/// policy, so it checks the session in; any other denial is reported like an ACP refusal.
pub(crate) fn hooked_decide(decide: Decide, lane_name: String, cwd: String, on_blocked: OnBlocked, check_in: Arc<Notify>) -> GateDecide {
    Arc::new(move |req, ctx| {
        let decision = decide(req, &lane_name, &cwd, Some(ctx));
        if decision.outcome == PermissionOutcome::Deny {
            if ctx.self_test { check_in.notify_one(); } else { on_blocked(deny_text(req, &decision)); }
        }
        decision
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::*;
    use crate::cli::resume_test_support::bin;
    use crate::config::adapters::ClaudeOptions;
    use crate::types::{PermissionKind, PermissionOutcome};

    type Call = (PermissionRequest, String, String, Option<String>);

    fn request() -> PermissionRequest {
        PermissionRequest {
            kind: PermissionKind::Execute,
            command: Some("ls".into()),
            paths: None,
            dirs: None,
            tool: None,
            session_id: Some("acp-1".into()),
            tool_call_id: Some("call-1".into()),
        }
    }

    fn approve() -> PermissionDecision {
        PermissionDecision { outcome: PermissionOutcome::Approve, reason: "ok".into(), severity: None }
    }

    /// A decide that records each call, with the context's socket dir when it has one.
    fn recording() -> (Decide, Arc<Mutex<Vec<Call>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let sink = calls.clone();
        let decide: Decide = Arc::new(move |req, lane, cwd, ctx| {
            let dir = ctx.map(|ctx| ctx.socket_dir.clone());
            sink.lock().unwrap().push((req.clone(), lane.to_string(), cwd.to_string(), dir));
            approve()
        });
        (decide, calls)
    }

    fn deny(reason: &str) -> PermissionDecision {
        PermissionDecision {
            outcome: PermissionOutcome::Deny,
            reason: reason.into(),
            severity: None,
        }
    }

    fn fixed(decision: PermissionDecision) -> Decide {
        Arc::new(move |_, _, _, _| decision.clone())
    }

    fn blocked() -> (OnBlocked, Arc<Mutex<Vec<String>>>) {
        let entries = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&entries);
        let on_blocked: OnBlocked = Arc::new(move |entry| sink.lock().unwrap().push(entry));
        (on_blocked, entries)
    }

    fn ctx(self_test: bool) -> GateCtx {
        GateCtx { socket_dir: "/tmp/policy".into(), self_test, write_sandboxed: false }
    }

    async fn checked_in(check_in: &Arc<Notify>) -> bool {
        tokio::time::timeout(Duration::from_millis(20), check_in.notified())
            .await
            .is_ok()
    }

    fn hooked(decision: PermissionDecision) -> (GateDecide, Arc<Notify>, Arc<Mutex<Vec<String>>>) {
        let check_in = Arc::new(Notify::new());
        let (on_blocked, entries) = blocked();
        let wrapped = hooked_decide(
            fixed(decision),
            "lane-1".into(),
            "/".into(),
            on_blocked,
            Arc::clone(&check_in),
        );
        (wrapped, check_in, entries)
    }

    #[tokio::test]
    async fn a_denied_self_test_checks_in_and_reports_nothing() {
        let (wrapped, check_in, entries) = hooked(deny("no push"));

        assert_eq!(wrapped(&request(), &ctx(true)), deny("no push"));
        assert!(checked_in(&check_in).await);
        assert_eq!(*entries.lock().unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_approved_self_test_does_not_check_in() {
        let (wrapped, check_in, _) = hooked(approve());

        assert_eq!(wrapped(&request(), &ctx(true)), approve());
        assert!(!checked_in(&check_in).await);
    }

    #[tokio::test]
    async fn an_approved_command_neither_checks_in_nor_reports() {
        let (wrapped, check_in, entries) = hooked(approve());

        assert_eq!(wrapped(&request(), &ctx(false)), approve());
        assert!(!checked_in(&check_in).await);
        assert_eq!(*entries.lock().unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_denied_command_reports_once_without_checking_in() {
        let (wrapped, check_in, entries) = hooked(deny("no ls"));

        assert_eq!(wrapped(&request(), &ctx(false)), deny("no ls"));
        assert!(!checked_in(&check_in).await);
        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].contains("no ls"));
        assert!(entries[0].ends_with(": ls"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_gated_acp_transport_opens_a_session_and_finishes_a_prompt() {
        let decide: Decide = Arc::new(|request, _, _, _| {
            if request.command.as_deref() == Some("git push") {
                deny("git push denied")
            } else {
                approve()
            }
        });
        let adapter = Adapter {
            name: "devin".to_owned(),
            transport: Transport::Acp,
            dialect: None,
            claude: ClaudeOptions::default(),
            command: bin("fake-agent").to_string_lossy().into_owned(),
            args: vec!["acp".to_owned(), "--fake-hook-check-in-from-env".to_owned()],
            model_flag: Some("--model".to_owned()),
            default_model: None,
            account: None,
            hook_gate: true,
            env: [("FAKE_HOOK_COMMAND".to_owned(), "git push".to_owned())].into(),
            allowed_models: None,
            usage_limit_patterns: Vec::new(),
            idle_stop_ms: None,
        };
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let on_update: OnUpdate = Arc::new(|_| {});
        let on_blocked: OnBlocked = Arc::new(|_| {});
        let client = create_transport_client(
            SpawnRequest {
                cwd: cwd.clone(),
                adapter,
                model: None,
                lane_name: "lane-1".to_owned(),
                on_update,
                on_blocked,
            },
            decide,
        )
        .await
        .expect("transport client spawns");

        let session_id = tokio::time::timeout(Duration::from_secs(2), client.new_session(&cwd))
            .await
            .expect("new session answers within 2s")
            .expect("new session opens");
        let outcome = tokio::time::timeout(Duration::from_secs(2), client.prompt(&session_id, "hello"))
            .await
            .expect("prompt answers within 2s")
            .expect("prompt resolves");
        assert_eq!(outcome.stop_reason, "end_turn");
        client.close().await;
    }

    #[test]
    fn acp_lane_decides_with_lane_name_and_cwd() {
        let (decide, calls) = recording();
        let wrapped = acp_decide(decide, "lane-1".into(), "/".into());
        assert_eq!(wrapped(&request()), approve());
        assert_eq!(*calls.lock().unwrap(), vec![(request(), "lane-1".into(), "/".into(), None)]);
    }

    #[test]
    fn cli_resume_lane_decides_with_lane_cwd_and_context() {
        let (decide, calls) = recording();
        let wrapped = gate_decide(decide, "lane-1".into(), "/".into());
        let ctx = GateCtx { socket_dir: "/tmp/policy".into(), self_test: false, write_sandboxed: false };
        assert_eq!(wrapped(&request(), &ctx), approve());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(request(), "lane-1".into(), "/".into(), Some("/tmp/policy".into()))]
        );
    }
}

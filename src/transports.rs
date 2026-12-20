//! Opens a lane's agent client by its adapter's transport, with the lane's policy decision wired in.

use std::process::Stdio;
use std::sync::Arc;

use crate::acp::{connect_acp, AcpDecide, AcpOptions};
use crate::agent_client::{AgentClient, OnBlocked, OnUpdate};
use crate::cli::resume::{create_cli_resume_client, CliResumeOptions};
use crate::config::adapters::{adapter_args, Adapter, Transport};
use crate::policy::gate::{hook_command_line, GateCtx, GateDecide};
use crate::types::{PermissionDecision, PermissionRequest};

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
            let child = tokio::process::Command::new(&adapter.command)
                .args(adapter_args(&adapter, model.as_deref()))
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|err| format!("{} failed to start: {err}", adapter.name))?;
            let client = connect_acp(AcpOptions {
                name: adapter.name.clone(),
                child,
                cwd: cwd.clone(),
                on_update,
                on_blocked: Some(on_blocked),
                decide: acp_decide(decide, lane_name, cwd),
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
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

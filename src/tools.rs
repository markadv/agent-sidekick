//! The six MCP tools over a lane pool (ts/src/tools.ts). Every result is compact JSON text; pool
//! failures are normal results, and only a refused call (no folder, role with adapter, no roles)
//! sets `isError`.

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::roles::Roles;
use crate::pool::role_send::send_with_role;
use crate::pool::{LanePool, SendOptions};

/// The lanes the caller still owes a verdict on, as `verdict owed: <lane> (--ref <row_key>)`.
pub type Owed = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

const LANE_ARGS_NOTE: &str =
    "'session' names a lane, whose context persists across calls; 'cwd' targets a repo; always pass it.";

#[derive(Deserialize)]
struct SendArgs {
    prompt: String,
    session: Option<String>,
    cwd: Option<String>,
    timeout_ms: Option<f64>,
    model: Option<String>,
    adapter: Option<String>,
    role: Option<String>,
}

#[derive(Deserialize)]
struct WaitArgs {
    session: Option<String>,
    cwd: Option<String>,
    timeout_ms: Option<f64>,
}

#[derive(Deserialize)]
struct LaneArgs {
    session: Option<String>,
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct StatusArgs {
    session: Option<String>,
    cwd: Option<String>,
    verbose: Option<bool>,
}

/// One per connection: stdio builds one with its launch folder, the daemon one per connection
/// with none.
#[derive(Clone)]
pub struct Tools {
    pool: LanePool,
    default_cwd: Option<String>,
    roles: Option<Arc<Roles>>,
    owed: Option<Owed>,
    default_timeout_ms: u64,
}

impl Tools {
    pub fn new(
        pool: LanePool,
        default_timeout_ms: u64,
        default_cwd: Option<String>,
        roles: Option<Arc<Roles>>,
        owed: Option<Owed>,
    ) -> Self {
        Tools { pool, default_cwd, roles, owed, default_timeout_ms }
    }

    pub fn definitions(&self) -> Vec<Tool> {
        let blocks_until = format!(
            "Blocks until the turn ends or timeout_ms (default {}ms) elapses",
            self.default_timeout_ms
        );
        let lane = json!({ "session": { "type": "string" }, "cwd": { "type": "string" } });
        let verdict_note = if self.owed.is_some() {
            " A lane in \"verdict_owed\" holds a result you have not judged yet: judge it with your own gate."
        } else {
            ""
        };
        vec![
            tool(
                "agent_send",
                format!(
                    "Send a prompt to a sidekick lane, a persistent coding session that edits and runs commands in the target repo. Use it for implementation and fix loops; keep judgement local. {blocks_until}; {{\"status\":\"running\"}} means collect it with agent_wait. A done result returns \"summary\" and a \"report\" file path. Escalate every \"blocked\" entry to the user verbatim; never retry a HARD BLOCK, and re-send a SOFT BLOCK only after the user agrees. 'adapter' (config/agent-adapters.json) and 'model' bind on the lane's first send; to escalate, use a new 'session'. 'role' (config/agent-roles.json) replaces 'adapter', with fallback on usage limits. \"health.did\" counts completed {{reads, edits, commands}}: a done turn with 0 edits and 0 commands changed nothing. advise \"continue\" is not task success; run your own gate. advise \"escalate\": re-brief on a stronger model in a new session.{verdict_note} {LANE_ARGS_NOTE}"
                ),
                json!({
                    "prompt": { "type": "string" },
                    "session": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "number" },
                    "model": { "type": "string" },
                    "adapter": { "type": "string" },
                    "role": { "type": "string" },
                }),
                &["prompt"],
            ),
            tool(
                "agent_wait",
                format!(
                    "Collect the result of a turn still running on a lane. {blocks_until}. \"report\" is the path of the full text. {LANE_ARGS_NOTE}"
                ),
                json!({
                    "session": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "number" },
                }),
                &[],
            ),
            tool(
                "agent_cancel",
                format!(
                    "Interrupt the turn currently running on a lane — sends session/cancel and frees the lane while keeping the sidekick session and its context alive (unlike agent_reset, which kills the process and starts fresh). {LANE_ARGS_NOTE}"
                ),
                lane.clone(),
                &[],
            ),
            tool(
                "agent_status",
                format!(
                    "Report a lane's state, model, cwd, session id and the \"blocked\" list from its last turn. Use it to recover denials when a turn result was lost or timed out; escalate every entry to the user. Pass verbose: true for the recent update tail. {LANE_ARGS_NOTE}"
                ),
                json!({
                    "session": { "type": "string" },
                    "cwd": { "type": "string" },
                    "verbose": { "type": "boolean" },
                }),
                &[],
            ),
            tool(
                "agent_reset",
                format!(
                    "Kill a lane's sidekick process; the next agent_send on it starts a fresh session with no prior context. {LANE_ARGS_NOTE}"
                ),
                lane,
                &[],
            ),
            tool(
                "agent_sessions",
                format!("List all sidekick lanes with their state, model and cwd. {LANE_ARGS_NOTE}"),
                json!({}),
                &[],
            ),
        ]
    }

    /// Runs one tool. `signal` fires when the caller abandons the request; a result it never saw
    /// stays unclaimed for a later agent_wait.
    pub async fn call(&self, name: &str, args: JsonObject, signal: CancellationToken) -> Option<CallToolResult> {
        let outcome = match name {
            "agent_send" => self.send(args, signal).await.map(|value| self.with_verdicts(value)),
            "agent_wait" => self.wait(args, signal).await.map(|value| self.with_verdicts(value)),
            "agent_cancel" => self.cancel(args, signal).await,
            "agent_status" => self.status(args).map(|value| self.with_verdicts(value)),
            "agent_reset" => self.reset(args).await,
            "agent_sessions" => Ok(to_json(&self.pool.list())),
            _ => return None,
        };
        Some(match outcome {
            Ok(value) => text_result(value.to_string(), None),
            Err(message) => text_result(message, Some(true)),
        })
    }

    fn cwd_of(&self, cwd: Option<String>) -> Result<String, String> {
        cwd.or_else(|| self.default_cwd.clone())
            .ok_or_else(|| "pass 'cwd': the shared server has no folder of its own".to_owned())
    }

    async fn send(&self, args: JsonObject, signal: CancellationToken) -> Result<Value, String> {
        let args: SendArgs = parse("agent_send", args)?;
        let cwd = self.cwd_of(args.cwd)?;
        let options = SendOptions {
            lane: args.session,
            timeout_ms: args.timeout_ms.map(millis),
            model: args.model,
            signal: Some(signal),
            ..SendOptions::default()
        };
        let Some(role) = args.role else {
            let options = SendOptions { adapter: args.adapter, ..options };
            return Ok(to_json(&self.pool.send(&cwd, &args.prompt, options).await));
        };
        if args.adapter.is_some() {
            return Err("pass either 'role' or 'adapter', not both".to_owned());
        }
        let Some(roles) = &self.roles else {
            return Err("no roles are loaded".to_owned());
        };
        Ok(to_json(&send_with_role(&self.pool, roles, &role, &cwd, &args.prompt, options).await))
    }

    async fn wait(&self, args: JsonObject, signal: CancellationToken) -> Result<Value, String> {
        let args: WaitArgs = parse("agent_wait", args)?;
        let cwd = self.cwd_of(args.cwd)?;
        let result = self
            .pool
            .wait(&cwd, args.session.as_deref(), args.timeout_ms.map(millis), Some(signal))
            .await;
        Ok(to_json(&result))
    }

    async fn cancel(&self, args: JsonObject, signal: CancellationToken) -> Result<Value, String> {
        let args: LaneArgs = parse("agent_cancel", args)?;
        let cwd = self.cwd_of(args.cwd)?;
        Ok(to_json(&self.pool.cancel(&cwd, args.session.as_deref(), Some(signal)).await))
    }

    fn status(&self, args: JsonObject) -> Result<Value, String> {
        let args: StatusArgs = parse("agent_status", args)?;
        let cwd = self.cwd_of(args.cwd)?;
        Ok(to_json(&self.pool.status(&cwd, args.session.as_deref(), args.verbose.unwrap_or(false))))
    }

    async fn reset(&self, args: JsonObject) -> Result<Value, String> {
        let args: LaneArgs = parse("agent_reset", args)?;
        let cwd = self.cwd_of(args.cwd)?;
        self.pool.reset(&cwd, args.session.as_deref()).await;
        Ok(json!({ "status": "reset" }))
    }

    /// `verdict_owed` goes last on an object result when the ledger names lanes.
    fn with_verdicts(&self, mut value: Value) -> Value {
        let lanes = self.owed.as_ref().map(|owed| owed()).unwrap_or_default();
        if let (Value::Object(map), false) = (&mut value, lanes.is_empty()) {
            map.insert("verdict_owed".to_owned(), json!(lanes));
        }
        value
    }
}

impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("agent-sidekick", crate::daemon::VERSION))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult { tools: self.definitions(), ..Default::default() })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = request.arguments.unwrap_or_default();
        match self.call(&request.name, args, context.ct.clone()).await {
            Some(result) => Ok(result.into()),
            None => Err(McpError::invalid_params(format!("Tool {} not found", request.name), None)),
        }
    }
}

fn tool(name: &'static str, description: String, properties: Value, required: &[&str]) -> Tool {
    let mut schema = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    let Value::Object(schema) = schema else { unreachable!("a json! object") };
    Tool::new(name, description, Arc::new(schema))
}

/// Unknown keys are dropped, as the TypeScript schemas strip them; a wrong type refuses the call.
fn parse<T: DeserializeOwned>(name: &str, args: JsonObject) -> Result<T, String> {
    serde_json::from_value(Value::Object(args)).map_err(|error| format!("invalid arguments for tool {name}: {error}"))
}

/// A JSON number of milliseconds; negative and NaN become 0, as setTimeout treats them.
fn millis(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        value as u64
    } else {
        0
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("tool results serialize")
}

/// `isError` is absent on success, as the TypeScript server sends it.
fn text_result(text: String, is_error: Option<bool>) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.is_error = is_error;
    result
}

#[cfg(test)]
#[path = "tools_tests_a.rs"]
mod tests_a;
#[cfg(test)]
#[path = "tools_tests_b.rs"]
mod tests_b;

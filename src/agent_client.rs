//! The one interface the lane pool drives, whatever runs the agent:
//! cli-resume (a process per turn) or ACP (one long-lived process).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// How a finished turn ended. `stop_reason` is "cancelled" for a cancelled turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptOutcome {
    pub stop_reason: String,
    pub usage: Option<Map<String, Value>>,
    pub session_id: Option<String>,
    pub rate_limited: bool,
    pub error_text: Option<String>,
    pub context_lost: bool,
}

/// A turn that failed. `rate_limited` marks a usage-limit failure.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptError {
    pub message: String,
    pub rate_limited: bool,
    pub unguarded: bool,
}

impl PromptError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), rate_limited: false, unguarded: false }
    }
}

impl std::fmt::Display for PromptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type OnUpdate = Arc<dyn Fn(Value) + Send + Sync>;
pub type OnBlocked = Arc<dyn Fn(String) + Send + Sync>;
pub type OnExit = Box<dyn Fn(Option<i32>) + Send + Sync>;

/// Every future is 'static: a turn keeps running when its caller stops awaiting it,
/// and cancel or close may run while a prompt is still pending.
pub trait AgentClient: Send + Sync {
    fn new_session(&self, cwd: &str) -> BoxFuture<Result<String, PromptError>>;
    fn load_session(&self, cwd: &str, session_id: &str) -> BoxFuture<Result<(), PromptError>>;
    fn prompt(&self, session_id: &str, text: &str) -> BoxFuture<Result<PromptOutcome, PromptError>>;
    fn cancel(&self, session_id: &str) -> BoxFuture<()>;
    /// The lane is dead: the callback runs once the client closed itself.
    fn on_exit(&self, cb: OnExit);
    fn close(&self) -> BoxFuture<()>;
}

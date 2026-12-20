//! Test harness for the pool: a fake agent client and pool deps. Port of ts/test/helpers/pool-harness.ts.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::{lock, PoolDeps, SpawnClient};
use crate::agent_client::{AgentClient, BoxFuture, OnBlocked, OnExit, OnUpdate, PromptError};
pub(crate) use crate::agent_client::PromptOutcome;
use crate::config::adapters::{parse_adapters, Adapter};

pub(crate) type PromptHook =
    Arc<dyn Fn(&str, &str) -> BoxFuture<Result<PromptOutcome, PromptError>> + Send + Sync>;
pub(crate) type LoadSessionHook =
    Arc<dyn Fn(&str, &str) -> BoxFuture<Result<(), PromptError>> + Send + Sync>;
type ExitCallback = Arc<dyn Fn(Option<i32>) + Send + Sync>;

#[derive(Default)]
struct FakeState {
    prompts: Vec<String>,
    loads: Vec<(String, String)>,
    cancels: Vec<String>,
    closed: bool,
    close_calls: u32,
    session_count: u32,
    exit_callbacks: Vec<ExitCallback>,
    prompt_impl: Option<PromptHook>,
    load_session_impl: Option<LoadSessionHook>,
    cancel_hangs: bool,
    session_id: Option<String>,
}

pub(crate) struct FakeClient {
    on_update: OnUpdate,
    on_blocked: OnBlocked,
    state: Mutex<FakeState>,
}

impl FakeClient {
    pub(crate) fn new(on_update: OnUpdate, on_blocked: OnBlocked) -> Self {
        Self { on_update, on_blocked, state: Mutex::new(FakeState::default()) }
    }

    pub(crate) fn sessions(&self) -> Vec<String> {
        let count = self.session_count();
        (1..=count).map(|number| format!("sess-{number}")).collect()
    }

    pub(crate) fn session_count(&self) -> u32 {
        lock(&self.state).session_count
    }

    pub(crate) fn prompts(&self) -> Vec<String> {
        lock(&self.state).prompts.clone()
    }

    pub(crate) fn loads(&self) -> Vec<(String, String)> {
        lock(&self.state).loads.clone()
    }

    pub(crate) fn cancels(&self) -> Vec<String> {
        lock(&self.state).cancels.clone()
    }

    pub(crate) fn closed(&self) -> bool {
        lock(&self.state).closed
    }

    pub(crate) fn close_calls(&self) -> u32 {
        lock(&self.state).close_calls
    }

    pub(crate) fn set_prompt_impl(&self, hook: Option<PromptHook>) {
        lock(&self.state).prompt_impl = hook;
    }

    /// A cancel that never returns, like a cancel write stalled on a full pipe.
    pub(crate) fn set_cancel_hangs(&self, hangs: bool) {
        lock(&self.state).cancel_hangs = hangs;
    }

    pub(crate) fn set_load_session_impl(&self, hook: Option<LoadSessionHook>) {
        lock(&self.state).load_session_impl = hook;
    }

    /// Every later `new_session` returns this id instead of `sess-<n>` (TS tests that override newSession).
    pub(crate) fn set_session_id(&self, session_id: &str) {
        lock(&self.state).session_id = Some(session_id.to_owned());
    }

    pub(crate) fn emit_chunk(&self, text: &str) {
        (self.on_update)(chunk_update(text));
    }

    pub(crate) fn emit_update(&self, update: Value) {
        (self.on_update)(update);
    }

    pub(crate) fn emit_blocked(&self, entry: &str) {
        (self.on_blocked)(entry.to_owned());
    }

    pub(crate) fn fire_exit(&self, code: Option<i32>) {
        let callbacks = lock(&self.state).exit_callbacks.clone();
        for callback in callbacks {
            callback(code);
        }
    }
}

impl AgentClient for FakeClient {
    fn new_session(&self, _cwd: &str) -> BoxFuture<Result<String, PromptError>> {
        let session_id = {
            let mut state = lock(&self.state);
            state.session_count += 1;
            state
                .session_id
                .clone()
                .unwrap_or_else(|| format!("sess-{}", state.session_count))
        };
        Box::pin(async move { Ok(session_id) })
    }

    fn load_session(&self, cwd: &str, session_id: &str) -> BoxFuture<Result<(), PromptError>> {
        let hook = {
            let mut state = lock(&self.state);
            state.loads.push((cwd.to_owned(), session_id.to_owned()));
            state.load_session_impl.clone()
        };
        if let Some(hook) = hook {
            return hook(cwd, session_id);
        }
        Box::pin(async move { Ok(()) })
    }

    fn prompt(&self, session_id: &str, text: &str) -> BoxFuture<Result<PromptOutcome, PromptError>> {
        let hook = {
            let mut state = lock(&self.state);
            state.prompts.push(text.to_owned());
            state.prompt_impl.clone()
        };
        if let Some(hook) = hook {
            return hook(session_id, text);
        }
        for text in ["chunk one", "chunk two"] {
            (self.on_update)(chunk_update(text));
        }
        Box::pin(async move {
            Ok(PromptOutcome { stop_reason: "end_turn".to_owned(), ..PromptOutcome::default() })
        })
    }

    fn cancel(&self, session_id: &str) -> BoxFuture<()> {
        let mut state = lock(&self.state);
        state.cancels.push(session_id.to_owned());
        if state.cancel_hangs {
            return Box::pin(std::future::pending());
        }
        Box::pin(async move {})
    }

    fn on_exit(&self, cb: OnExit) {
        let cb: ExitCallback = Arc::new(move |code: Option<i32>| cb(code));
        lock(&self.state).exit_callbacks.push(cb);
    }

    fn close(&self) -> BoxFuture<()> {
        let mut state = lock(&self.state);
        state.closed = true;
        state.close_calls += 1;
        drop(state);
        Box::pin(async move {})
    }
}

fn chunk_update(text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": text }
    })
}

enum DeferredState<T> {
    Pending(oneshot::Receiver<T>),
    Ready(T),
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeferredClosed;

pub(crate) struct DeferredReceiver<T> {
    inner: Arc<tokio::sync::Mutex<DeferredState<T>>>,
}

impl<T> Clone for DeferredReceiver<T> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl<T: Clone> DeferredReceiver<T> {
    pub(crate) async fn recv(&self) -> Result<T, DeferredClosed> {
        let mut state = self.inner.lock().await;
        if let DeferredState::Ready(value) = &*state {
            return Ok(value.clone());
        }
        if matches!(&*state, DeferredState::Closed) {
            return Err(DeferredClosed);
        }
        let result = {
            let DeferredState::Pending(receiver) = &mut *state else {
                unreachable!("deferred state was checked above")
            };
            receiver.await
        };
        match result {
            Ok(value) => {
                *state = DeferredState::Ready(value.clone());
                Ok(value)
            }
            Err(_) => {
                *state = DeferredState::Closed;
                Err(DeferredClosed)
            }
        }
    }
}

pub(crate) fn deferred<T>() -> (oneshot::Sender<T>, DeferredReceiver<T>) {
    let (sender, receiver) = oneshot::channel();
    (sender, DeferredReceiver { inner: Arc::new(tokio::sync::Mutex::new(DeferredState::Pending(receiver))) })
}

pub(crate) fn test_adapters() -> Vec<Adapter> {
    parse_adapters(
        r#"[
            {
                "name": "devin",
                "transport": "acp",
                "command": "devin",
                "args": ["acp"],
                "model_flag": "--model",
                "default_model": "swe-2-high",
                "account": "pro",
                "usage_limit_patterns": []
            },
            {
                "name": "other",
                "transport": "acp",
                "command": "other-agent",
                "args": ["acp"],
                "model_flag": "--model",
                "usage_limit_patterns": []
            },
            {
                "name": "claude",
                "transport": "acp",
                "command": "claude",
                "args": ["acp"],
                "model_flag": "--model",
                "usage_limit_patterns": []
            }
        ]"#,
        "test adapters",
    )
    .expect("test adapters are valid")
}

type SpawnCall = (String, String, Option<String>);

pub(crate) struct Harness {
    pub(crate) deps: PoolDeps,
    pub(crate) clients: Arc<Mutex<Vec<Arc<FakeClient>>>>,
    pub(crate) spawn_calls: Arc<Mutex<Vec<SpawnCall>>>,
}

pub(crate) fn harness() -> Harness {
    let clients = Arc::new(Mutex::new(Vec::new()));
    let spawn_calls = Arc::new(Mutex::new(Vec::new()));
    let spawned_clients = Arc::clone(&clients);
    let recorded_spawn_calls = Arc::clone(&spawn_calls);
    let spawn_client: SpawnClient = Arc::new(move |request| {
        lock(&recorded_spawn_calls).push((
            request.cwd.clone(),
            request.adapter.name.clone(),
            request.model.clone(),
        ));
        let client = Arc::new(FakeClient::new(request.on_update, request.on_blocked));
        lock(&spawned_clients).push(Arc::clone(&client));
        let client: Arc<dyn AgentClient> = client;
        Box::pin(async move { Ok::<Arc<dyn AgentClient>, String>(client) })
    });

    Harness {
        deps: PoolDeps {
            spawn_client,
            adapters: test_adapters(),
            default_timeout_ms: 240_000,
            update_buffer_size: None,
            cancel_drain_ms: Some(50),
            lanes_path: None,
            reports_dir: None,
            rules_file: Some("/r/RULES.md".to_owned()),
            brief_file: Some("/b/brief.md".to_owned()),
            record_run: None,
            freshness: None,
            launch_watcher: None,
        },
        clients,
        spawn_calls,
    }
}

pub(crate) fn temp_lanes_path() -> (TempDir, String) {
    let directory = tempfile::tempdir().expect("temporary lanes directory");
    let path = directory.path().join("lanes.json").to_string_lossy().into_owned();
    (directory, path)
}

pub(crate) fn held_turn(clients: &Arc<Mutex<Vec<Arc<FakeClient>>>>) -> oneshot::Sender<PromptOutcome> {
    let (sender, receiver) = deferred();
    let client = lock(clients)
        .first()
        .cloned()
        .expect("held_turn needs at least one client");
    let hook: PromptHook = Arc::new(move |_, _| {
        let receiver = receiver.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            receiver
                .recv()
                .await
                .map_err(|_| PromptError::new("held turn sender dropped"))
        });
        future
    });
    client.set_prompt_impl(Some(hook));
    sender
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_client::AgentClient;

    #[tokio::test]
    async fn default_prompt_emits_both_chunks_then_end_turn() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let on_update: OnUpdate = Arc::new(move |update| lock(&sink).push(update));
        let client = FakeClient::new(on_update, Arc::new(|_| {}));

        let outcome = client.prompt("sess-1", "hello").await.expect("default prompt succeeds");

        assert_eq!(outcome.stop_reason, "end_turn");
        assert_eq!(
            *lock(&updates),
            vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "chunk one" }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "chunk two" }
                }),
            ]
        );
    }

    #[test]
    fn fire_exit_runs_every_registered_exit_callback() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let client = FakeClient::new(Arc::new(|_| {}), Arc::new(|_| {}));
        for _ in 0..2 {
            let sink = Arc::clone(&calls);
            client.on_exit(Box::new(move |code| lock(&sink).push(code)));
        }

        client.fire_exit(Some(1));

        assert_eq!(*lock(&calls), vec![Some(1), Some(1)]);
    }
}

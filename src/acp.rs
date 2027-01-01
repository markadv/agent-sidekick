use std::collections::{HashMap, VecDeque};
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ContentBlock, FileSystemCapabilities, Implementation,
    InitializeRequest, LoadSessionRequest, NewSessionRequest, PermissionOption,
    PermissionOptionKind, PromptRequest, ReadTextFileRequest, RequestPermissionRequest, SessionId,
    TextContent, WriteTextFileRequest,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{
    is_connection_terminated, is_incoming_transport_closed, Agent, ByteStreams, Client,
    Error as AcpError, ErrorCode, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    UntypedMessage,
};
use serde_json::{json, Value};
use tokio::io::AsyncWrite;
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Notify};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::agent_client::{
    AgentClient, BoxFuture, OnBlocked, OnExit, OnUpdate, PromptError, PromptOutcome,
};
use crate::policy::gate::PolicyGate;
use crate::policy::{is_drive_relative, is_inside_workspace, real_path, severity_of, severity_of_paths};
use crate::types::{
    BlockSeverity, PermissionDecision, PermissionKind, PermissionOutcome, PermissionRequest,
};

pub type AcpDecide = Arc<dyn Fn(&PermissionRequest) -> PermissionDecision + Send + Sync>;

pub struct HookGate {
    pub gate: PolicyGate,
    pub check_in: Arc<Notify>,
    pub timeout: Duration,
}

impl HookGate {
    async fn wait_for_check_in(&self, agent: &str) -> Result<(), String> {
        tokio::time::timeout(self.timeout, self.check_in.notified())
            .await
            .map_err(|_| format!("{agent} did not check in with the sidekick's policy hook, so its commands could not be refused and the lane was not opened. For Pi, install the extension: mkdir -p ~/.pi/agent/extensions && agent-sidekick pi-extension > ~/.pi/agent/extensions/agent-sidekick.ts"))
    }
}

impl Drop for HookGate {
    fn drop(&mut self) {
        self.gate.close();
    }
}

pub struct AcpOptions {
    pub name: String,
    pub child: Child,
    pub cwd: String,
    pub on_update: OnUpdate,
    pub on_blocked: Option<OnBlocked>,
    pub decide: AcpDecide,
    pub hook_gate: Option<HookGate>,
}

pub struct AcpClient {
    shared: Arc<Shared>,
}

const MAX_REMEMBERED_TOOL_CALLS: usize = 200;
const EDITABLE_COMMAND_META: &str = "cognition.ai/editableCommand";
const SESSION_UPDATE_METHOD: &str = "session/update";
const REQUEST_PERMISSION_METHOD: &str = "session/request_permission";
const READ_TEXT_FILE_METHOD: &str = "fs/read_text_file";
const WRITE_TEXT_FILE_METHOD: &str = "fs/write_text_file";
const PROMPT_METHOD: &str = "session/prompt";

struct Shared {
    name: String,
    cwd: String,
    on_update: OnUpdate,
    on_blocked: Option<OnBlocked>,
    decide: AcpDecide,
    hook_gate: Option<HookGate>,
    seen_tool_calls: Mutex<SeenToolCalls>,
    connection: Mutex<Option<ConnectionTo<Agent>>>,
    exit: Arc<ExitState>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    stdin: Arc<Mutex<Option<Pin<Box<ChildStdin>>>>>,
}

#[derive(Clone, Default)]
struct SeenToolCall {
    kind: Option<String>,
    command: Option<String>,
    paths: Option<Vec<String>>,
}

#[derive(Default)]
struct SeenToolCalls {
    order: VecDeque<String>,
    calls: HashMap<String, SeenToolCall>,
}

impl SeenToolCalls {
    fn remember(&mut self, key: String, call: SeenToolCall) {
        if self.calls.len() >= MAX_REMEMBERED_TOOL_CALLS {
            if let Some(oldest) = self.order.pop_front() {
                self.calls.remove(&oldest);
            }
        }
        if !self.calls.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.calls.insert(key, call);
    }

    fn get(&self, key: &str) -> Option<SeenToolCall> {
        self.calls.get(key).cloned()
    }
}

struct ExitInner {
    exited: bool,
    code: Option<i32>,
    callbacks: Vec<OnExit>,
}

struct ExitState {
    inner: Mutex<ExitInner>,
    notify: Notify,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl ExitState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(ExitInner {
                exited: false,
                code: None,
                callbacks: Vec::new(),
            }),
            notify: Notify::new(),
            kill_tx: Mutex::new(None),
        }
    }

    fn mark_exited(&self, code: Option<i32>) {
        let callbacks = {
            let mut inner = lock(&self.inner);
            if inner.exited {
                return;
            }
            inner.exited = true;
            inner.code = code;
            std::mem::take(&mut inner.callbacks)
        };
        for callback in callbacks {
            callback(code);
        }
        self.notify.notify_waiters();
    }

    fn is_exited(&self) -> bool {
        lock(&self.inner).exited
    }

    fn code(&self) -> Option<i32> {
        lock(&self.inner).code
    }

    fn on_exit(&self, callback: OnExit) {
        let mut inner = lock(&self.inner);
        if inner.exited {
            let code = inner.code;
            drop(inner);
            callback(code);
        } else {
            inner.callbacks.push(callback);
        }
    }

    fn request_kill(&self) {
        if self.is_exited() {
            return;
        }
        let sender = lock(&self.kill_tx).take();
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if lock(&self.inner).exited {
                return;
            }
            notified.await;
        }
    }
}

struct SharedChildStdin {
    inner: Arc<Mutex<Option<Pin<Box<ChildStdin>>>>>,
}

impl AsyncWrite for SharedChildStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut stdin = lock(&self.inner);
        match stdin.as_mut() {
            Some(stdin) => stdin.as_mut().poll_write(cx, buf),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "acp stdin is closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut stdin = lock(&self.inner);
        match stdin.as_mut() {
            Some(stdin) => stdin.as_mut().poll_flush(cx),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "acp stdin is closed",
            ))),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut stdin = lock(&self.inner);
        match stdin.as_mut() {
            Some(stdin) => stdin.as_mut().poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

#[derive(Debug, Clone)]
struct RawSessionNotification {
    params: Value,
}

impl JsonRpcMessage for RawSessionNotification {
    fn matches_method(method: &str) -> bool {
        method == SESSION_UPDATE_METHOD
    }

    fn method(&self) -> &str {
        SESSION_UPDATE_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_UPDATE_METHOD, &self.params)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, AcpError> {
        if !Self::matches_method(method) {
            return Err(AcpError::method_not_found());
        }
        Ok(Self {
            params: params.clone(),
        })
    }
}

impl JsonRpcNotification for RawSessionNotification {}

#[derive(Debug, Clone)]
struct PromptValueRequest(PromptRequest);

impl PromptValueRequest {
    fn new(session_id: &str, text: &str) -> Self {
        Self(PromptRequest::new(
            SessionId::new(session_id),
            vec![ContentBlock::Text(TextContent::new(text))],
        ))
    }
}

impl JsonRpcMessage for PromptValueRequest {
    fn matches_method(method: &str) -> bool {
        method == PROMPT_METHOD
    }

    fn method(&self) -> &str {
        PROMPT_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(PROMPT_METHOD, &self.0)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, AcpError> {
        if !Self::matches_method(method) {
            return Err(AcpError::method_not_found());
        }
        Ok(Self(serde_json::from_value(params.clone())?))
    }
}

impl JsonRpcRequest for PromptValueRequest {
    type Response = Value;
}

#[derive(Debug, Clone)]
enum ClientRequest {
    Permission {
        request: Box<RequestPermissionRequest>,
        raw_params: Value,
    },
    ReadTextFile(ReadTextFileRequest),
    WriteTextFile(WriteTextFileRequest),
}

impl JsonRpcMessage for ClientRequest {
    fn matches_method(method: &str) -> bool {
        matches!(
            method,
            REQUEST_PERMISSION_METHOD | READ_TEXT_FILE_METHOD | WRITE_TEXT_FILE_METHOD
        )
    }

    fn method(&self) -> &str {
        match self {
            ClientRequest::Permission { .. } => REQUEST_PERMISSION_METHOD,
            ClientRequest::ReadTextFile(_) => READ_TEXT_FILE_METHOD,
            ClientRequest::WriteTextFile(_) => WRITE_TEXT_FILE_METHOD,
        }
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        match self {
            ClientRequest::Permission { raw_params, .. } => {
                UntypedMessage::new(REQUEST_PERMISSION_METHOD, raw_params)
            }
            ClientRequest::ReadTextFile(request) => {
                UntypedMessage::new(READ_TEXT_FILE_METHOD, request)
            }
            ClientRequest::WriteTextFile(request) => {
                UntypedMessage::new(WRITE_TEXT_FILE_METHOD, request)
            }
        }
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, AcpError> {
        match method {
            REQUEST_PERMISSION_METHOD => Ok(ClientRequest::Permission {
                request: Box::new(serde_json::from_value(params.clone())?),
                raw_params: params.clone(),
            }),
            READ_TEXT_FILE_METHOD => Ok(ClientRequest::ReadTextFile(serde_json::from_value(
                params.clone(),
            )?)),
            WRITE_TEXT_FILE_METHOD => Ok(ClientRequest::WriteTextFile(serde_json::from_value(
                params.clone(),
            )?)),
            _ => Err(AcpError::method_not_found()),
        }
    }
}

impl JsonRpcRequest for ClientRequest {
    type Response = Value;
}

pub async fn connect_acp(opts: AcpOptions) -> Result<Arc<AcpClient>, String> {
    let AcpOptions {
        name,
        mut child,
        cwd,
        on_update,
        on_blocked,
        decide,
        hook_gate,
    } = opts;
    if child.stdin.is_none() || child.stdout.is_none() {
        return Err("acp child process must be spawned with piped stdio".to_owned());
    }
    let stdin = child.stdin.take().expect("stdin checked above");
    let stdout = child.stdout.take().expect("stdout checked above");
    let stdin_slot = Arc::new(Mutex::new(Some(Box::pin(stdin))));
    let transport = ByteStreams::new(
        SharedChildStdin {
            inner: Arc::clone(&stdin_slot),
        }
        .compat_write(),
        stdout.compat(),
    );

    let exit = Arc::new(ExitState::new());
    let (kill_tx, kill_rx) = oneshot::channel();
    *lock(&exit.kill_tx) = Some(kill_tx);
    spawn_exit_task(child, Arc::clone(&exit), kill_rx);

    let shared = Arc::new(Shared {
        name,
        cwd,
        on_update,
        on_blocked,
        decide,
        hook_gate,
        seen_tool_calls: Mutex::new(SeenToolCalls::default()),
        connection: Mutex::new(None),
        exit,
        shutdown_tx: Mutex::new(None),
        stdin: stdin_slot,
    });

    let (connection_tx, connection_rx) = oneshot::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    *lock(&shared.shutdown_tx) = Some(shutdown_tx);

    let notification_shared = Arc::clone(&shared);
    let request_shared = Arc::clone(&shared);
    let connect = Client
        .v1()
        .on_receive_notification(
            async move |notification: RawSessionNotification, _cx| {
                handle_session_notification(&notification_shared, notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: ClientRequest, responder, _cx| match request {
                ClientRequest::Permission {
                    request,
                    raw_params,
                } => {
                    let response = answer_permission(&request_shared, &request, &raw_params);
                    responder.respond(response)
                }
                ClientRequest::ReadTextFile(request) => {
                    match read_text_file(request, &request_shared.cwd) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
                ClientRequest::WriteTextFile(request) => {
                    match write_text_file(&request_shared, request) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            if connection_tx.send(connection.clone()).is_err() {
                return Ok::<(), AcpError>(());
            }
            tokio::select! {
                _ = connection.incoming_closed() => {},
                _ = shutdown_rx => {}
            }
            Ok::<(), AcpError>(())
        });
    tokio::spawn(connect);

    let connection = match connection_rx.await {
        Ok(connection) => connection,
        Err(_) => {
            close_shared(&shared).await;
            return Err(format!("{} exited before the ACP connection opened", shared.name));
        }
    };
    *lock(&shared.connection) = Some(connection.clone());

    let initialize = InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(
            ClientCapabilities::new()
                .fs(FileSystemCapabilities::new()
                    .read_text_file(true)
                    .write_text_file(true))
                .terminal(false),
        )
        .client_info(Implementation::new("agent-sidekick", crate::daemon::VERSION));
    if let Err(error) = with_exit(&shared, connection.send_request(initialize).block_task()).await {
        close_shared(&shared).await;
        return Err(error.message);
    }

    Ok(Arc::new(AcpClient { shared }))
}

async fn close_shared(shared: &Arc<Shared>) {
    if let Some(hook_gate) = &shared.hook_gate {
        hook_gate.gate.close();
    }
    *lock(&shared.stdin) = None;
    let shutdown = lock(&shared.shutdown_tx).take();
    if let Some(shutdown) = shutdown {
        let _ = shutdown.send(());
    }
    shared.exit.request_kill();
    shared.exit.wait().await;
}

async fn wait_for_hook_gate(shared: &Arc<Shared>) -> Result<(), PromptError> {
    let Some(hook_gate) = &shared.hook_gate else {
        return Ok(());
    };
    let check_in = hook_gate.wait_for_check_in(&shared.name);
    tokio::pin!(check_in);
    let exit_wait = shared.exit.wait();
    tokio::pin!(exit_wait);
    let mut error = tokio::select! {
        biased;
        _ = &mut exit_wait => exit_error(shared),
        result = &mut check_in => {
            match result {
                Ok(()) => return Ok(()),
                Err(message) => PromptError::new(message),
            }
        }
    };
    error.unguarded = true;
    close_shared(shared).await;
    Err(error)
}

impl AgentClient for AcpClient {
    fn new_session(&self, cwd: &str) -> BoxFuture<Result<String, PromptError>> {
        let shared = Arc::clone(&self.shared);
        let cwd = cwd.to_owned();
        Box::pin(async move {
            let connection = connection(&shared);
            let response = with_exit(
                &shared,
                connection
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task(),
            )
            .await?;
            wait_for_hook_gate(&shared).await?;
            Ok(response.session_id.to_string())
        })
    }

    fn load_session(&self, cwd: &str, session_id: &str) -> BoxFuture<Result<(), PromptError>> {
        let shared = Arc::clone(&self.shared);
        let cwd = cwd.to_owned();
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let connection = connection(&shared);
            with_exit(
                &shared,
                connection
                    .send_request(LoadSessionRequest::new(SessionId::new(session_id), cwd))
                    .block_task(),
            )
            .await?;
            wait_for_hook_gate(&shared).await?;
            Ok(())
        })
    }

    fn prompt(
        &self,
        session_id: &str,
        text: &str,
    ) -> BoxFuture<Result<PromptOutcome, PromptError>> {
        let shared = Arc::clone(&self.shared);
        // Sent now, not at first poll: a cancel sent after this call must reach the agent after the prompt.
        let sent = connection(&shared)
            .send_request(PromptValueRequest::new(session_id, text))
            .block_task();
        Box::pin(async move {
            let response = with_exit(&shared, sent).await?;
            let stop_reason = response
                .get("stopReason")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    PromptError::new(format!(
                        "{} sent a prompt response with no stopReason",
                        shared.name
                    ))
                })?;
            let usage = response.get("usage").and_then(Value::as_object).cloned();
            Ok(PromptOutcome {
                stop_reason,
                usage,
                session_id: None,
                rate_limited: false,
                error_text: None,
                context_lost: false,
            })
        })
    }

    fn cancel(&self, session_id: &str) -> BoxFuture<()> {
        let shared = Arc::clone(&self.shared);
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let connection = connection(&shared);
            let _ =
                connection.send_notification(CancelNotification::new(SessionId::new(session_id)));
        })
    }

    fn on_exit(&self, cb: OnExit) {
        self.shared.exit.on_exit(cb);
    }

    fn close(&self) -> BoxFuture<()> {
        let shared = Arc::clone(&self.shared);
        Box::pin(async move {
            close_shared(&shared).await;
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn connection(shared: &Shared) -> ConnectionTo<Agent> {
    lock(&shared.connection)
        .clone()
        .expect("connect_acp stores the connection before returning")
}

fn spawn_exit_task(mut child: Child, exit: Arc<ExitState>, kill_rx: oneshot::Receiver<()>) {
    tokio::spawn(async move {
        let mut kill_rx = kill_rx;
        let code = tokio::select! {
            status = child.wait() => status.ok().and_then(|status| status.code()),
            _ = &mut kill_rx => {
                let _ = child.start_kill();
                child.wait().await.ok().and_then(|status| status.code())
            }
        };
        exit.mark_exited(code);
    });
}

fn connection_terminated(shared: &Shared) -> bool {
    lock(&shared.connection)
        .as_ref()
        .is_some_and(|connection| connection.termination().is_some())
}

/// The error's message, followed by its data when it has any. Some agents put the real cause,
/// such as a usage limit, only in the data.
pub(crate) fn acp_error_text(error: &AcpError) -> String {
    match &error.data {
        None | Some(Value::Null) => error.message.clone(),
        Some(Value::String(data)) => format!("{}: {data}", error.message),
        Some(data) => format!("{}: {data}", error.message),
    }
}

async fn with_exit<T, F>(shared: &Arc<Shared>, result: F) -> Result<T, PromptError>
where
    F: Future<Output = Result<T, AcpError>>,
{
    tokio::pin!(result);
    let exit_wait = shared.exit.wait();
    tokio::pin!(exit_wait);
    tokio::select! {
        output = &mut result => {
            match output {
                Ok(value) => Ok(value),
                Err(error) => {
                    if shared.exit.is_exited()
                        || connection_terminated(shared)
                        || is_connection_terminated(&error)
                        || is_incoming_transport_closed(&error)
                    {
                        shared.exit.wait().await;
                        Err(exit_error(shared))
                    } else {
                        Err(PromptError::new(acp_error_text(&error)))
                    }
                }
            }
        },
        _ = &mut exit_wait => Err(exit_error(shared)),
    }
}

fn exit_error(shared: &Shared) -> PromptError {
    let code = shared
        .exit
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "null".to_owned());
    PromptError::new(format!("{} exited (code {code})", shared.name))
}

fn handle_session_notification(shared: &Shared, notification: RawSessionNotification) {
    let Some(update) = notification.params.get("update").cloned() else {
        return;
    };
    let session_id = notification
        .params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("tool_call") => remember_tool_call(shared, session_id, &update),
        Some("tool_call_update") => {
            if let Some(entry) = upstream_deny_entry(shared, session_id, &update) {
                if let Some(on_blocked) = &shared.on_blocked {
                    on_blocked(entry);
                }
            }
        }
        _ => {}
    }
    (shared.on_update)(update);
}

fn remember_tool_call(shared: &Shared, session_id: &str, update: &Value) {
    let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else {
        return;
    };
    let key = tool_call_key(session_id, tool_call_id);
    let call = SeenToolCall {
        kind: update
            .get("kind")
            .and_then(Value::as_str)
            .map(str::to_owned),
        command: read_command(update.get("rawInput")),
        paths: read_paths(update),
    };
    lock(&shared.seen_tool_calls).remember(key, call);
}

fn upstream_deny_entry(shared: &Shared, session_id: &str, update: &Value) -> Option<String> {
    if update.get("status").and_then(Value::as_str) != Some("failed") {
        return None;
    }
    let text = tool_call_text(update).to_lowercase();
    if !text.contains("denied") && !text.contains("permission") {
        return None;
    }
    let tool_call_id = update.get("toolCallId").and_then(Value::as_str)?;
    let remembered = lock(&shared.seen_tool_calls).get(&tool_call_key(session_id, tool_call_id));
    let target = deny_target(update, remembered.as_ref(), tool_call_id);
    let names_paths = remembered.as_ref().is_some_and(|call| {
        call.command.as_deref().unwrap_or("").is_empty()
            && call.paths.as_ref().is_some_and(|paths| !paths.is_empty())
    });
    let severity = severity_name(if names_paths {
        severity_of_paths(&target)
    } else {
        severity_of(&target)
    });
    let kind = remembered
        .and_then(|call| call.kind)
        .unwrap_or_else(|| "tool".to_owned());
    Some(format!(
        "{severity} BLOCK — {kind} denied by {} config: {target}",
        shared.name
    ))
}

fn deny_target(update: &Value, remembered: Option<&SeenToolCall>, tool_call_id: &str) -> String {
    if let Some(command) = remembered.and_then(|call| call.command.clone()) {
        if !command.is_empty() {
            return command;
        }
    }
    if let Some(paths) = remembered.and_then(|call| call.paths.clone()) {
        if !paths.is_empty() {
            return paths.join(", ");
        }
    }
    if let Some(title) = update.get("title").and_then(Value::as_str) {
        return title.to_owned();
    }
    tool_call_id.to_owned()
}

fn tool_call_text(update: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(content) = update.get("content").and_then(Value::as_array) {
        for item in content {
            if item.get("type").and_then(Value::as_str) != Some("content") {
                continue;
            }
            let text = item
                .get("content")
                .filter(|content| content.get("type").and_then(Value::as_str) == Some("text"))
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str);
            if let Some(text) = text {
                parts.push(text);
            }
        }
    }
    parts.join(" ")
}

fn answer_permission(
    shared: &Shared,
    request: &RequestPermissionRequest,
    raw_params: &Value,
) -> Value {
    let mut judged: Option<(PermissionRequest, PermissionDecision)> = None;
    for candidate in permission_requests(shared, request, raw_params) {
        let decision = (shared.decide)(&candidate);
        let deny = decision.outcome == PermissionOutcome::Deny;
        if judged.is_none() || deny {
            judged = Some((candidate, decision));
        }
        if deny {
            break;
        }
    }
    let (permission_request, decision) = judged.expect("permission_requests yields at least one");
    report_deny(shared, &permission_request, &decision);
    match option_for(&request.options, decision.outcome) {
        Some(option_id) => json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

/// The id of the one-time option for this outcome. The agent picks its own ids, so only the kind
/// says what an option does. A permanent option is never chosen: the policy judges every command.
pub(crate) fn option_for(options: &[PermissionOption], outcome: PermissionOutcome) -> Option<String> {
    let wanted = match outcome {
        PermissionOutcome::Approve => PermissionOptionKind::AllowOnce,
        PermissionOutcome::Deny => PermissionOptionKind::RejectOnce,
    };
    options
        .iter()
        .find(|option| option.kind == wanted)
        .map(|option| option.option_id.0.to_string())
}

/// Runs the bridge policy on a request and reports a deny through on_blocked.
fn decide_and_report(shared: &Shared, request: &PermissionRequest) -> PermissionDecision {
    let decision = (shared.decide)(request);
    report_deny(shared, request, &decision);
    decision
}

pub(crate) fn deny_text(request: &PermissionRequest, decision: &PermissionDecision) -> String {
    let subject = request
        .command
        .clone()
        .unwrap_or_else(|| request.paths.clone().unwrap_or_default().join(", "));
    let severity = severity_name(decision.severity.unwrap_or(BlockSeverity::Soft));
    format!(
        "{severity} BLOCK — {} denied by bridge policy ({}): {subject}",
        request.kind.as_str(),
        decision.reason
    )
}

fn report_deny(shared: &Shared, request: &PermissionRequest, decision: &PermissionDecision) {
    if decision.outcome == PermissionOutcome::Deny {
        if let Some(on_blocked) = &shared.on_blocked {
            on_blocked(deny_text(request, decision));
        }
    }
}

/// The requests a permission request is judged as. The agent is untrusted and a toolCallId can be
/// reused, so every non-empty command it carries (payload rawInput, payload editable command, the
/// remembered tool_call with the same id) is judged as Execute, each with the paths of both. With no
/// command, each claimed kind is judged. Any deny wins.
fn permission_requests(
    shared: &Shared,
    request: &RequestPermissionRequest,
    raw_params: &Value,
) -> Vec<PermissionRequest> {
    let session_id = request.session_id.to_string();
    let tool_call_id = request.tool_call.tool_call_id.to_string();
    let raw_tool_call = raw_params.get("toolCall").cloned().unwrap_or(Value::Null);
    let remembered = lock(&shared.seen_tool_calls)
        .get(&tool_call_key(&session_id, &tool_call_id))
        .unwrap_or_default();
    let mut commands: Vec<String> = Vec::new();
    for command in [
        read_command(raw_tool_call.get("rawInput")),
        editable_command(&raw_tool_call),
        remembered.command,
    ]
    .into_iter()
    .flatten()
    {
        if !command.is_empty() && !commands.contains(&command) {
            commands.push(command);
        }
    }
    let mut paths: Vec<String> = Vec::new();
    for path in read_paths(&raw_tool_call)
        .into_iter()
        .chain(remembered.paths)
        .flatten()
    {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let paths = (!paths.is_empty()).then_some(paths);
    let reading = |kind: PermissionKind, command: Option<String>| PermissionRequest {
        kind,
        command,
        paths: paths.clone(),
        dirs: None,
        tool: None,
        session_id: Some(session_id.clone()),
        tool_call_id: Some(tool_call_id.clone()),
    };
    if !commands.is_empty() {
        return commands
            .into_iter()
            .map(|command| reading(PermissionKind::Execute, Some(command)))
            .collect();
    }
    let mut kinds: Vec<PermissionKind> = Vec::new();
    for kind in [
        raw_tool_call.get("kind").and_then(Value::as_str),
        remembered.kind.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(|kind| to_permission_kind(Some(kind)))
    {
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        kinds.push(PermissionKind::Other);
    }
    kinds.into_iter().map(|kind| reading(kind, None)).collect()
}

fn to_permission_kind(kind: Option<&str>) -> PermissionKind {
    match kind {
        Some("execute") => PermissionKind::Execute,
        Some("edit" | "write" | "delete" | "move") => PermissionKind::Edit,
        Some("read" | "search" | "think") => PermissionKind::Read,
        Some("fetch") => PermissionKind::Fetch,
        Some(kind) if kind.contains("mcp") => PermissionKind::Mcp,
        _ => PermissionKind::Other,
    }
}

fn read_text_file(request: ReadTextFileRequest, cwd: &str) -> Result<Value, AcpError> {
    let path = workspace_path(&request.path, cwd)?;
    let content = fs::read_to_string(path).map_err(AcpError::into_internal_error)?;
    if request.line.is_none() && request.limit.is_none() {
        return Ok(json!({ "content": content }));
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let start = request.line.unwrap_or(1).saturating_sub(1) as usize;
    let end = match request.limit {
        Some(limit) => start.saturating_add(limit as usize).min(lines.len()),
        None => lines.len(),
    };
    let content = if start >= lines.len() {
        String::new()
    } else {
        lines[start..end].join("\n")
    };
    Ok(json!({ "content": content }))
}

/// An fs write is an edit like any other: the bridge policy judges it, so protected paths such as
/// .git/hooks stay closed even inside the workspace.
fn write_text_file(shared: &Shared, request: WriteTextFileRequest) -> Result<Value, AcpError> {
    let path = workspace_path(&request.path, &shared.cwd)?;
    let edit = PermissionRequest {
        kind: PermissionKind::Edit,
        command: None,
        paths: Some(vec![path.to_string_lossy().into_owned()]),
        dirs: Some(vec![shared.cwd.clone()]),
        tool: None,
        session_id: Some(request.session_id.to_string()),
        tool_call_id: None,
    };
    let decision = decide_and_report(shared, &edit);
    if decision.outcome == PermissionOutcome::Deny {
        return Err(AcpError::new(
            ErrorCode::INVALID_PARAMS,
            format!("write denied by bridge policy: {}", decision.reason),
        )
        .data(json!({ "path": request.path.to_string_lossy().into_owned() })));
    }
    fs::write(path, request.content).map_err(AcpError::into_internal_error)?;
    Ok(json!({}))
}

/// Checks the path as spelled and with its links followed, so a symlink inside the workspace
/// cannot carry a read or write out of it.
fn workspace_path(file_path: &Path, cwd: &str) -> Result<PathBuf, AcpError> {
    if is_drive_relative(&file_path.to_string_lossy()) {
        return Err(AcpError::new(
            ErrorCode::INVALID_PARAMS,
            format!("path is outside the workspace {cwd}"),
        )
        .data(json!({ "path": file_path.to_string_lossy().into_owned() })));
    }
    let resolved = resolve_path(cwd, file_path);
    let spelled = resolved.to_string_lossy();
    let inside = is_inside_workspace(&spelled, cwd)
        && is_inside_workspace(&real_path(&spelled), &real_path(cwd));
    if !inside {
        return Err(AcpError::new(
            ErrorCode::INVALID_PARAMS,
            format!("path is outside the workspace {cwd}"),
        )
        .data(json!({ "path": file_path.to_string_lossy().into_owned() })));
    }
    Ok(resolved)
}

fn resolve_path(cwd: &str, file_path: &Path) -> PathBuf {
    let joined = Path::new(cwd).join(file_path);
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => resolved.push(part),
        }
    }
    resolved
}

fn tool_call_key(session_id: &str, tool_call_id: &str) -> String {
    serde_json::to_string(&(session_id, tool_call_id))
        .expect("string tuple serialization is infallible")
}

fn read_command(raw_input: Option<&Value>) -> Option<String> {
    raw_input
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn read_paths(call: &Value) -> Option<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    let mut push = |value: Option<&Value>| {
        if let Some(path) = value.and_then(Value::as_str) {
            if !paths.iter().any(|seen| seen == path) {
                paths.push(path.to_owned());
            }
        }
    };
    if let Some(locations) = call.get("locations").and_then(Value::as_array) {
        for location in locations {
            push(location.get("path"));
        }
    }
    let raw_input = call.get("rawInput").cloned().unwrap_or(Value::Null);
    if let Some(entries) = raw_input.get("paths").and_then(Value::as_array) {
        for entry in entries {
            push(Some(entry));
        }
    }
    for key in ["path", "filePath", "file_path"] {
        push(raw_input.get(key));
    }
    drop(push);
    (!paths.is_empty()).then_some(paths)
}

fn editable_command(tool_call: &Value) -> Option<String> {
    tool_call
        .get("_meta")
        .and_then(|meta| meta.get(EDITABLE_COMMAND_META))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn severity_name(severity: BlockSeverity) -> &'static str {
    match severity {
        BlockSeverity::Hard => "HARD",
        BlockSeverity::Soft => "SOFT",
    }
}

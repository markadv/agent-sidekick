//! Spawning a lane's client and running one turn. Port of ts/src/sidekick.ts 531-776.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fancy_regex::Regex;
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::lane::{build_reads_warning, turn_work, usage_of};
use super::lifecycle::close_quietly;
use super::owner::held_by_live_owner;
use super::{lock, persist_key, Lane, LaneRef, PendingTurn, Pool, SpawnOutcome, Turn};
use crate::agent_client::{AgentClient, OnBlocked, OnUpdate, PromptError};
use crate::model_routing::brief_sha;
use crate::run_event::RunRecord;
use crate::transports::SpawnRequest;
use crate::types::{LaneState, TurnResult, TurnStatus};
use crate::usage_limit::{is_usage_limited, LimitSignal};
use crate::watch::WatchState;
use crate::util::error_message;

static SUMMARY_LINE: OnceLock<Regex> = OnceLock::new();

impl Pool {
    /// sidekick.ts spawn 531-561 (with trySpawnClient 563-580, assignSession 584-601, failSpawn 603-607).
    pub(crate) async fn spawn(&self, lane: &LaneRef) -> SpawnOutcome {
        let generation = {
            let mut lane = lock(lane);
            lane.state = LaneState::Connecting;
            lane.last_error = None;
            lane.draining_turn = None;
            lane.generation += 1;
            lane.generation
        };
        let exited = Arc::new(Notify::new());
        let Some(client) = self.try_spawn_client(lane, generation).await else {
            return SpawnOutcome {
                ok: false,
                context_lost: false,
            };
        };
        let client_current = {
            let mut lane = lock(lane);
            if lane.generation == generation {
                lane.client = Some(Arc::clone(&client));
                true
            } else {
                false
            }
        };
        if !client_current {
            close_quietly(Arc::clone(&client)).await;
            return SpawnOutcome {
                ok: false,
                context_lost: false,
            };
        }

        let exit_lane = Arc::downgrade(lane);
        let exit_pool = self.clone();
        let exit_notify = Arc::clone(&exited);
        client.on_exit(Box::new(move |_code| {
            if let Some(lane) = exit_lane.upgrade() {
                exit_pool.handle_exit(&lane, generation, &exit_notify);
            }
        }));

        let assign_session = self.assign_session(lane, Arc::clone(&client));
        tokio::pin!(assign_session);
        let context_lost = tokio::select! {
            biased;
            result = &mut assign_session => match result {
                Ok(context_lost) => context_lost,
                Err(err) => {
                    close_quietly(Arc::clone(&client)).await;
                    self.fail_spawn(lane, generation, err);
                    return SpawnOutcome { ok: false, context_lost: false };
                }
            },
            _ = exited.notified() => false,
        };

        let spawned = {
            let mut state = self.state();
            let mut lane = lock(lane);
            if lane.generation != generation {
                false
            } else if lane.state != LaneState::Connecting {
                lane.last_error = Some("sidekick process exited".to_owned());
                false
            } else {
                lane.state = LaneState::Idle;
                state.ever_live.insert(lane.key.clone());
                true
            }
        };
        if !spawned {
            close_quietly(Arc::clone(&client)).await;
            return SpawnOutcome {
                ok: false,
                context_lost: false,
            };
        }
        SpawnOutcome {
            ok: true,
            context_lost,
        }
    }

    async fn try_spawn_client(
        &self,
        lane: &LaneRef,
        generation: u64,
    ) -> Option<Arc<dyn AgentClient>> {
        let update_buffer_size = self.inner.update_buffer_size;
        let update_lane = Arc::downgrade(lane);
        let on_update: OnUpdate = Arc::new(move |update| {
            if let Some(lane) = update_lane.upgrade() {
                lock(&lane).handle_update(generation, update, update_buffer_size);
            }
        });
        let blocked_lane = Arc::downgrade(lane);
        let on_blocked: OnBlocked = Arc::new(move |entry| {
            if let Some(lane) = blocked_lane.upgrade() {
                lock(&lane).handle_blocked(generation, entry);
            }
        });
        let request = {
            let lane = lock(lane);
            SpawnRequest {
                cwd: lane.cwd.clone(),
                adapter: lane.adapter.clone(),
                model: lane.model.clone(),
                lane_name: lane.name.clone(),
                on_update,
                on_blocked,
            }
        };

        match (self.deps().spawn_client)(request).await {
            Ok(client) => {
                let current = lock(lane).generation == generation;
                if current {
                    Some(client)
                } else {
                    close_quietly(client).await;
                    None
                }
            }
            Err(err) => {
                self.fail_spawn(lane, generation, err);
                None
            }
        }
    }

    async fn assign_session(
        &self,
        lane: &LaneRef,
        client: Arc<dyn AgentClient>,
    ) -> Result<bool, PromptError> {
        let (cwd, name, own_session_id, held_by_live) = {
            let state = self.state();
            let (owner, cwd, name, own_session_id) = {
                let lane = lock(lane);
                (
                    lane.owner.clone(),
                    lane.cwd.clone(),
                    lane.name.clone(),
                    lane.session_id.clone(),
                )
            };
            let held_by_live = held_by_live_owner(&state, &owner, &cwd, &name);
            (cwd, name, own_session_id, held_by_live)
        };
        let saved = persist_key(&cwd, &name);
        let persisted = if held_by_live {
            None
        } else {
            self.persisted_lane(&saved)
        };
        let session_id = own_session_id.or_else(|| {
            persisted
                .as_ref()
                .map(|persisted| persisted.session_id.clone())
        });
        let had_session = session_id.is_some();
        if let Some(session_id) = session_id {
            match client.load_session(&cwd, &session_id).await {
                Ok(()) => {
                    lock(lane).session_id = Some(session_id);
                    return Ok(false);
                }
                Err(err) => {
                    if err.unguarded {
                        return Err(err);
                    }
                    eprintln!(
                        "sidekick: saved session {} failed to load, starting fresh: {}",
                        session_id,
                        error_message(err)
                    );
                    if self
                        .persisted_lane(&saved)
                        .is_some_and(|persisted| persisted.session_id == session_id)
                    {
                        self.drop_persisted_lane(&saved);
                    }
                }
            }
        }

        let session_id = client.new_session(&cwd).await?;
        {
            let mut lane = lock(lane);
            lane.session_id = Some(session_id);
            self.persist_lane(&lane);
        }
        Ok(had_session)
    }

    fn fail_spawn(&self, lane: &LaneRef, generation: u64, err: impl std::fmt::Display) {
        let mut lane = lock(lane);
        if lane.generation != generation {
            return;
        }
        lane.state = LaneState::Dead;
        lane.last_error = Some(error_message(err));
    }

    /// sidekick.ts startTurn 609-628: the prompt runs on its own task, so a caller that stops
    /// awaiting does not stop the turn. `prompt` is the raw prompt (brief sha), `client_prompt` the shaped one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_turn(
        &self,
        lane: &LaneRef,
        prompt: &str,
        timeout_ms: u64,
        context_lost: bool,
        role: Option<String>,
        signal: Option<CancellationToken>,
        client_prompt: String,
    ) -> TurnResult {
        let owner;
        let (client, session_id, turn, lane_name, account, role, command) = {
            let mut lane = lock(lane);
            let (client, session_id) = match (lane.client.clone(), lane.session_id.clone()) {
                (Some(client), Some(session_id)) => (client, session_id),
                _ => {
                    lane.state = LaneState::Dead;
                    let mut result = empty_result(TurnStatus::Error);
                    result.error = Some("lane has no live session".to_owned());
                    result.updates_tail = Some(lane.tail());
                    return result;
                }
            };
            if let Some(idle_timer) = lane.idle_timer.take() {
                idle_timer.abort();
            }
            lane.state = LaneState::Running;
            lane.blocked.clear();
            lane.tool_status.clear();
            let watch_role = role.clone();
            let turn = PendingTurn::new(
                context_lost,
                role,
                lane.draining_turn.is_some(),
                brief_sha(prompt),
            );
            lane.pending_turn = Some(Arc::clone(&turn));
            owner = lane.owner.clone();
            (
                client,
                session_id,
                turn,
                lane.name.clone(),
                lane.adapter.account.clone(),
                watch_role,
                lane.adapter.command.clone(),
            )
        };
        self.launch_watcher_for(
            &owner,
            &turn,
            &lane_name,
            account.as_deref(),
            role.as_deref(),
            &command,
        );

        let pool = self.clone();
        let lane = Arc::clone(lane);
        let run_turn = Arc::clone(&turn);
        drop(tokio::spawn(async move {
            pool.run_prompt(lane, run_turn, client, session_id, client_prompt)
                .await;
        }));
        await_turn(&turn, timeout_ms, signal.as_ref()).await
    }

    async fn run_prompt(
        &self,
        lane: LaneRef,
        turn: Turn,
        client: Arc<dyn AgentClient>,
        session_id: String,
        prompt: String,
    ) {
        match client.prompt(&session_id, &prompt).await {
            Ok(result) => {
                self.end_drain(&lane, &turn);
                let prompt_usage = result
                    .usage
                    .as_ref()
                    .map(|usage| Value::Object(usage.clone()));
                {
                    let mut lane_guard = lock(&lane);
                    if same_turn(&lane_guard.pending_turn, &turn) {
                        if let Some(reply_usage) = usage_of(prompt_usage.as_ref()) {
                            lane_guard.usage = Some(reply_usage);
                        }
                        if lane_guard
                            .client
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &client))
                        {
                            if let Some(reply_session_id) = result.session_id.clone() {
                                if reply_session_id != session_id {
                                    lane_guard.session_id = Some(reply_session_id);
                                    self.persist_lane(&lane_guard);
                                }
                            }
                        }
                    }
                }

                let text = {
                    let mut turn_state = lock(&turn.state);
                    turn_state.prompt_usage = prompt_usage;
                    turn_state.text.clone()
                };
                let mut turn_result = empty_result(TurnStatus::Done);
                turn_result.stop_reason = Some(result.stop_reason);
                turn_result.text = Some(text);
                if result.context_lost {
                    turn_result.context_lost = Some(true);
                }
                self.settle_turn(
                    &lane,
                    &turn,
                    turn_result,
                    LimitSignal {
                        rate_limited: Some(result.rate_limited),
                        error_text: result.error_text,
                    },
                );
            }
            Err(err) => {
                self.end_drain(&lane, &turn);
                let rate_limited = err.rate_limited;
                let mut result = empty_result(TurnStatus::Error);
                result.error = Some(error_message(err));
                result.updates_tail = Some(lock(&lane).tail());
                self.settle_turn(
                    &lane,
                    &turn,
                    result,
                    LimitSignal {
                        rate_limited: Some(rate_limited),
                        error_text: None,
                    },
                );
            }
        }
    }

    fn end_drain(&self, lane: &LaneRef, turn: &Turn) {
        let mut lane = lock(lane);
        if same_turn(&lane.draining_turn, turn) || same_turn(&lane.pending_turn, turn) {
            lane.draining_turn = None;
        }
    }

    /// sidekick.ts settleTurn 681-710 (with resultForCaller 712-734, recordRun 745-762).
    pub(crate) fn settle_turn(
        &self,
        lane: &LaneRef,
        turn: &Turn,
        result: TurnResult,
        signal: LimitSignal,
    ) {
        let (drained, turn_context_lost) = {
            let mut turn_state = lock(&turn.state);
            if turn_state.settled {
                return;
            }
            turn_state.settled = true;
            (turn_state.drained, turn_state.context_lost)
        };
        self.end_watch(
            turn,
            if result.status == TurnStatus::Error { WatchState::Error } else { WatchState::Done },
        );
        let mut measured = result;
        if drained {
            measured.drained = Some(true);
        }

        let mut lane_guard = lock(lane);
        if !same_turn(&lane_guard.pending_turn, turn) {
            let deliverable = self.result_for_caller(&lane_guard, measured);
            drop(lane_guard);
            turn.resolve(deliverable);
            return;
        }
        lane_guard.pending_turn = None;
        if lane_guard.state == LaneState::Running {
            lane_guard.state = LaneState::Idle;
        }
        self.arm_idle_stop(lane, &mut lane_guard);
        let usage_limited = is_usage_limited(
            &lane_guard.adapter.usage_limit_patterns,
            &measured,
            Some(&signal),
        );
        let mut settled = measured;
        if usage_limited {
            settled.usage_limited = Some(true);
        }
        let lane_name = lane_guard.name.clone();
        if !drained {
            run_quietly(
                || lane_guard.record_health(&settled),
                "health bookkeeping",
                &lane_name,
            );
        }
        run_quietly(
            || self.record_run(&lane_guard, turn, &settled, usage_limited),
            "run recording",
            &lane_name,
        );

        let mut final_result = settled;
        if !lane_guard.blocked.is_empty() {
            final_result.blocked = Some(lane_guard.blocked.clone());
        }
        final_result.health = Some(lane_guard.health());
        let work = turn_work(&lane_guard.tool_status);
        if let Some(warning) = build_reads_warning(&lane_guard.adapter.name, work) {
            final_result.warning = Some(warning);
        }
        if turn_context_lost {
            final_result.context_lost = Some(true);
        }
        let deliverable = self.result_for_caller(&lane_guard, final_result);
        lane_guard.unclaimed = Some((Arc::clone(turn), deliverable.clone()));
        drop(lane_guard);
        turn.resolve(deliverable);
    }

    fn result_for_caller(&self, lane: &Lane, result: TurnResult) -> TurnResult {
        let mut without_text = result;
        without_text.model = Some(lane.model.clone().unwrap_or_else(|| "cli-default".to_owned()));
        let mut full_text = without_text.text.take().unwrap_or_default();
        if without_text.status != TurnStatus::Done {
            return without_text;
        }

        let summary_match = SUMMARY_LINE
            .get_or_init(|| {
                Regex::new(r"(?:^|(?<=[\n\r\u2028\u2029]))SUMMARY:[\u0009-\u000d\u0020\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]*([^\n\r\u2028\u2029]+)(?=[\n\r\u2028\u2029]|(?![\s\S]))")
                    .expect("summary regex compiles")
            })
            .captures(&full_text)
            .ok()
            .flatten()
            .and_then(|captures| {
                captures.get(1).map(|capture| {
                    capture
                        .as_str()
                        .trim_matches(|character: char| {
                            (character.is_whitespace() && character != '\u{0085}') || character == '\u{feff}'
                        })
                        .to_owned()
                })
            });
        let summary_source = summary_match.unwrap_or_else(|| full_text.clone());
        let mut units = 0;
        let mut end = summary_source.len();
        let mut ends_with_half_surrogate = false;
        for (index, character) in summary_source.char_indices() {
            let width = character.len_utf16();
            if units + width > 300 {
                end = index;
                ends_with_half_surrogate = width == 2;
                break;
            }
            units += width;
            if units == 300 {
                end = index + character.len_utf8();
                break;
            }
        }
        let mut summary = summary_source[..end].to_owned();
        if ends_with_half_surrogate {
            summary.push('\u{fffd}');
        }

        // A retry is a completed call first seen after the denial, with at least three quarters of its
        // distinct words in the denied entry. A retry written in other words is not recognised.
        // Some agents report their denials only when the turn ends; there the denied call itself,
        // failed and with the entry's exact command, shows what came after it.
        let blocked = without_text.blocked.as_deref().unwrap_or_default();
        for (index, entry) in blocked.iter().enumerate() {
            if index == 0 {
                if !full_text.is_empty() {
                    full_text.push_str("\n\n");
                }
                full_text.push_str("## Denied in this turn\n");
            }
            full_text.push_str(&format!("\n{entry}\n"));
            let denied_words: HashSet<&str> = entry.split_whitespace().collect();
            let same_before = blocked[..index].iter().filter(|other| *other == entry).count();
            let denied_at = lane
                .tool_status
                .iter()
                .enumerate()
                .filter(|(_, (_, call))| {
                    call.status == "failed"
                        && call.command.as_ref().is_some_and(|command| entry.ends_with(&format!(": {command}")))
                })
                .nth(same_before)
                .map(|(at, _)| at);
            for (at, (_, call)) in lane.tool_status.iter().enumerate() {
                let Some(command) = call.command.as_deref() else {
                    continue;
                };
                let words: HashSet<&str> = command.split_whitespace().collect();
                if (call.denials_before > index || denied_at.is_some_and(|denied_at| at > denied_at))
                    && call.status == "completed"
                    && !words.is_empty()
                    && words.intersection(&denied_words).count() * 4 >= words.len() * 3
                {
                    full_text.push_str(&format!(
                        "\nRetried after this denial, completed:\n{command}\n"
                    ));
                }
            }
        }

        let Some(reports_dir) = self.deps().reports_dir.as_deref() else {
            without_text.summary = Some(summary);
            return without_text;
        };
        if full_text.is_empty() {
            without_text.summary = Some(summary);
            return without_text;
        }
        let path = Path::new(reports_dir);
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .expect("current directory")
                .join(path)
        };
        let mut directory = PathBuf::new();
        for component in joined.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    directory.pop();
                }
                component => directory.push(component.as_os_str()),
            }
        }

        let timestamp = crate::util::iso_timestamp(SystemTime::now());
        let mut safe_name = String::new();
        for character in lane.name.chars() {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                safe_name.push(character);
            } else {
                for _ in 0..character.len_utf16() {
                    safe_name.push('_');
                }
            }
        }
        let report = directory.join(format!(
            "{}-{}.md",
            safe_name,
            timestamp.replace([':', '.'], "-")
        ));

        let write_result = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                builder.mode(0o700);
                builder.create(&directory)?;
            }
            #[cfg(not(unix))]
            fs::create_dir_all(&directory)?;
            prune_reports(&directory)?;
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&report)?;
                file.write_all(full_text.as_bytes())?;
            }
            #[cfg(not(unix))]
            fs::write(&report, full_text.as_bytes())?;
            Ok(())
        })();
        if let Err(err) = write_result {
            eprintln!(
                "sidekick: could not write report to {}: {}",
                report.display(),
                error_message(err)
            );
            without_text.summary = Some(summary);
            without_text.text = Some(full_text);
            return without_text;
        }
        without_text.summary = Some(summary);
        without_text.report = Some(report.to_string_lossy().into_owned());
        without_text
    }

    fn record_run(&self, lane: &Lane, turn: &Turn, result: &TurnResult, usage_limited: bool) {
        let Some(record_run) = self.deps().record_run.clone() else {
            return;
        };
        let (role, sha, usage, started_at, latency_ms, request_sum, subagents) = {
            let turn_state = lock(&turn.state);
            (
                turn_state.role.clone(),
                turn_state.brief_sha.clone(),
                turn_state.prompt_usage.clone(),
                turn_state.started_wall,
                turn_state.started_at.elapsed().as_millis() as u64,
                turn_state.request_sum,
                turn_state.subagent_ids.len() as u32,
            )
        };
        record_run(&RunRecord {
            lane: lane.name.clone(),
            route: lane.route.clone(),
            adapter: lane.adapter.name.clone(),
            model: lane.model.clone(),
            model_source: Some(lane.model_source),
            role,
            brief_sha: Some(sha),
            session_id: lane.session_id.clone(),
            result: result.clone(),
            usage,
            work: turn_work(&lane.tool_status),
            usage_limited,
            subagents,
            started_at,
            latency_ms,
            request_sum: Some(request_sum),
        });
    }
}

fn same_turn(candidate: &Option<Turn>, turn: &Turn) -> bool {
    candidate
        .as_ref()
        .is_some_and(|candidate| Arc::ptr_eq(candidate, turn))
}

fn empty_result(status: TurnStatus) -> TurnResult {
    TurnResult {
        model: None,
        status,
        stop_reason: None,
        summary: None,
        report: None,
        text: None,
        context_lost: None,
        usage_limited: None,
        error: None,
        updates_tail: None,
        blocked: None,
        health: None,
        warning: None,
        drained: None,
    }
}

fn run_quietly(run: impl FnOnce(), what: &str, lane_name: &str) {
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        let message = if let Some(message) = panic.downcast_ref::<String>() {
            message.clone()
        } else if let Some(message) = panic.downcast_ref::<&str>() {
            (*message).to_owned()
        } else {
            "unknown panic".to_owned()
        };
        eprintln!("sidekick: {what} failed for lane '{lane_name}': {message}");
    }
}

fn prune_reports(directory: &Path) -> std::io::Result<()> {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(7 * 24 * 60 * 60))
        .unwrap_or(UNIX_EPOCH);
    for entry in fs::read_dir(directory)? {
        let file = entry?.path();
        if fs::metadata(&file)?.modified()? < cutoff {
            fs::remove_file(file)?;
        }
    }
    Ok(())
}

/// sidekick.ts awaitTurn 764-776: the result, or `running` after `timeout_ms`.
pub(crate) async fn await_turn(
    turn: &Turn,
    timeout_ms: u64,
    signal: Option<&CancellationToken>,
) -> TurnResult {
    let result = match tokio::time::timeout(Duration::from_millis(timeout_ms), turn.outcome()).await
    {
        Ok(result) => result,
        Err(_) => return empty_result(TurnStatus::Running),
    };
    if result.status != TurnStatus::Running {
        mark_delivered_unless_abandoned(turn, signal).await;
    }
    result
}

/// How long a finished call waits for its client's cancel notice before its result counts as delivered.
/// rmcp's event loop polls the handler's response and the incoming notice without bias, and drops a notice
/// read after the response is written, so a client that left before the result existed can still look served.
const ABANDON_GRACE_MS: u64 = 50;

/// Claims `turn` at once, so no other wait or saved-result write takes it during the grace, and gives
/// this caller's claim back if its `signal` fires within [`ABANDON_GRACE_MS`]. A claim from a concurrent
/// caller (send, wait and cancel can await one turn together) keeps the result delivered.
pub(crate) async fn mark_delivered_unless_abandoned(turn: &Turn, signal: Option<&CancellationToken>) {
    lock(&turn.state).claims += 1;
    if let Some(signal) = signal {
        let grace = Duration::from_millis(ABANDON_GRACE_MS);
        if tokio::time::timeout(grace, signal.cancelled()).await.is_ok() {
            lock(&turn.state).claims -= 1;
        }
    }
}

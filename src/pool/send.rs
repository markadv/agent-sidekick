//! Sending, waiting, status, reset and lane lookup. Port of ts/src/sidekick.ts 301-529.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use super::owner::{adopt_orphan, held_by_live_owner};
use super::{
    executor_preamble, lane_key, lock, persist_key, with_rules_pointer, Lane, LaneRef, LaneStatus,
    PersistedLane, Pool, PoolState, SendOptions, DEFAULT_LANE, DRAINING_ERROR,
};
use crate::config::adapters::{find_adapter, model_allowed, Adapter};
use crate::model_routing::route_label;
use crate::run_event::ModelSource;
use crate::types::{LaneState, TurnResult, TurnStatus};
use crate::util::iso_timestamp;

struct PreparedSend {
    lane_ref: LaneRef,
    lane_state: LaneState,
    executor_send: bool,
    context_lost: bool,
}

impl Pool {
    /// sidekick.ts sendAs 301-368: guards, lane lookup or adoption, prompt shaping, spawn, turn.
    pub(crate) async fn send_as(
        &self,
        owner: &str,
        cwd: &str,
        prompt: &str,
        options: SendOptions,
    ) -> TurnResult {
        if self.state().draining {
            return error_result(DRAINING_ERROR.to_owned());
        }
        if let Some(error) = self.stale_error() {
            return error_result(error);
        }

        let name = options.lane.as_deref().unwrap_or(DEFAULT_LANE);
        let timeout = options.timeout_ms.unwrap_or(self.deps().default_timeout_ms);
        let prepared = match self.prepare_send(owner, cwd, name, prompt, &options) {
            Ok(prepared) => prepared,
            Err(result) => return *result,
        };
        let PreparedSend { lane_ref, lane_state, executor_send, context_lost } = prepared;

        let with_preamble = |text: &str| {
            if executor_send {
                format!(
                    "{}\n\n{}",
                    executor_preamble(self.deps().brief_file.as_deref()),
                    text
                )
            } else {
                text.to_owned()
            }
        };
        if lane_state == LaneState::Idle {
            return self
                .start_turn(
                    &lane_ref,
                    prompt,
                    timeout,
                    false,
                    options.role.clone(),
                    options.signal.clone(),
                    with_preamble(prompt),
                )
                .await;
        }

        let spawned = self.spawn(&lane_ref).await;
        if !spawned.ok {
            let (last_error, tail) = {
                let lane = lock(&lane_ref);
                (lane.last_error.clone(), lane.tail())
            };
            let mut result = error_result_with_tail(
                last_error.unwrap_or_else(|| "sidekick failed to start".to_owned()),
                tail,
            );
            if context_lost {
                result.context_lost = Some(true);
            }
            return result;
        }
        if self.state().draining {
            return error_result(DRAINING_ERROR.to_owned());
        }

        let pointed = with_rules_pointer(prompt, self.deps().rules_file.as_deref());
        self.start_turn(
            &lane_ref,
            prompt,
            timeout,
            context_lost || spawned.context_lost,
            options.role.clone(),
            options.signal.clone(),
            with_preamble(&pointed),
        )
        .await
    }

    /// The synchronous part of sendAs (lookup, guards, shaping flags) with the pool and lane locked,
    /// kept out of the async body so no guard lives across an await.
    fn prepare_send(
        &self,
        owner: &str,
        cwd: &str,
        name: &str,
        prompt: &str,
        options: &SendOptions,
    ) -> Result<PreparedSend, Box<TurnResult>> {
        let key = lane_key(owner, cwd, name);
        let mut state = self.state();
        let owned =
            state.get(&key).is_some() || adopt_orphan(&mut state, owner, cwd, name).is_some();
        let persisted = if owned || held_by_live_owner(&state, owner, cwd, name) {
            None
        } else {
            self.persisted_lane(&persist_key(cwd, name))
        };
        let Some(lane_ref) = self.lane_for(
            &mut state,
            owner,
            cwd,
            name,
            options,
            persisted.as_ref(),
            prompt,
        ) else {
            return Err(Box::new(error_result(self.unknown_adapter_error(name, options, persisted.as_ref()))));
        };

        let mut lane = lock(&lane_ref);
        if !model_allowed(&lane.adapter, lane.model.as_deref()) {
            let allowed = lane
                .adapter
                .allowed_models
                .as_ref()
                .expect("model_allowed is false only when a pattern exists");
            let error = format!(
                "adapter {} runs only models matching /{}/; refused {}",
                lane.adapter.name,
                allowed.as_str(),
                lane.model.as_deref().unwrap_or("no model")
            );
            drop(lane);
            state.remove(&key);
            return Err(Box::new(error_result(error)));
        }
        if lane.generation == 0 && lane.model.is_some() && lane.adapter.model_flag.is_none() {
            let error = format!(
                "adapter {} cannot choose a model; set it in the agent's own settings and send without a model",
                lane.adapter.name
            );
            drop(lane);
            state.remove(&key);
            return Err(Box::new(error_result(error)));
        }
        if let Some(requested_adapter) = options.adapter.as_deref() {
            if requested_adapter != lane.adapter.name {
                return Err(Box::new(error_result_with_tail(
                    format!(
                        "lane '{name}' is already bound to adapter {}; use a different session name to run {requested_adapter}",
                        lane.adapter.name
                    ),
                    lane.tail(),
                )));
            }
        }
        if lane.generation > 0 {
            if let Some(requested_model) = options.model.as_deref() {
                if lane.model.as_deref() != Some(requested_model) {
                    return Err(Box::new(error_result_with_tail(
                        format!(
                            "lane '{name}' is already bound to model {}; use a different session name to run {requested_model}",
                            lane.model.as_deref().unwrap_or("undefined")
                        ),
                        lane.tail(),
                    )));
                }
            }
        }
        if matches!(lane.state, LaneState::Connecting | LaneState::Running) {
            return Err(Box::new(error_result_with_tail(
                format!("lane '{name}' is busy — use another session name or agent_wait"),
                lane.tail(),
            )));
        }

        lane.unclaimed = None;
        let lane_state = lane.state;
        let lane_key_value = lane.key.clone();
        let review = lane.name.starts_with("review")
            || matches!(
                options.role.as_deref(),
                Some("reviewer" | "verifier" | "labeller")
            );
        let executor_send = !review
            && (options.role.as_deref() == Some("executor")
                || lane.adapter.name != "claude");
        drop(lane);
        let context_lost =
            lane_state != LaneState::Idle && state.ever_live.contains(&lane_key_value);
        drop(state);
        Ok(PreparedSend { lane_ref, lane_state, executor_send, context_lost })
    }

    /// sidekick.ts waitAs 370-384, except that a wait whose caller already cancelled claims
    /// nothing: TS handed it the unclaimed or saved result, which no one then received.
    pub(crate) async fn wait_as(
        &self,
        owner: &str,
        cwd: &str,
        lane: Option<&str>,
        timeout_ms: Option<u64>,
        signal: Option<CancellationToken>,
    ) -> TurnResult {
        let name = lane.unwrap_or(DEFAULT_LANE);
        let abandoned = signal.as_ref().is_some_and(CancellationToken::is_cancelled);
        let mut pending = None;
        let mut immediate = None;
        {
            if let Some(lane_ref) = self.own_or_adopt(owner, cwd, name) {
                let mut lane = lock(&lane_ref);
                if let Some(turn) = &lane.pending_turn {
                    pending = Some(turn.clone());
                } else if let Some((turn, result)) = lane.unclaimed.as_ref().filter(|_| !abandoned) {
                    let mut turn_state = lock(&turn.state);
                    if turn_state.claims == 0 {
                        turn_state.claims = 1;
                        drop(turn_state);
                        let result = result.clone();
                        lane.unclaimed = None;
                        immediate = Some(result);
                    }
                }
            }
        }

        if let Some(turn) = pending {
            return super::turn::await_turn(
                &turn,
                timeout_ms.unwrap_or(self.deps().default_timeout_ms),
                signal.as_ref(),
            )
            .await;
        }
        if let Some(result) = immediate {
            return result;
        }
        if abandoned {
            return error_result(format!("wait on lane '{name}' was cancelled by its caller"));
        }
        self.take_saved_result(&persist_key(cwd, name))
            .unwrap_or_else(|| error_result(format!("no turn running on lane '{name}'")))
    }

    /// sidekick.ts statusAs 415-426.
    pub(crate) fn status_as(
        &self,
        owner: &str,
        cwd: &str,
        lane: Option<&str>,
        verbose: bool,
    ) -> LaneStatus {
        let name = lane.unwrap_or(DEFAULT_LANE);
        if let Some(lane_ref) = self.own_or_adopt(owner, cwd, name) {
            return lock(&lane_ref).to_status(verbose);
        }
        let state = self.state();
        let persisted = if held_by_live_owner(&state, owner, cwd, name) {
            None
        } else {
            self.persisted_lane(&persist_key(cwd, name))
        };
        if let Some(persisted) = persisted {
            return LaneStatus {
                name: name.to_owned(),
                state: LaneState::None,
                adapter: persisted.adapter,
                model: persisted.model,
                cwd: cwd.to_owned(),
                session_id: Some(persisted.session_id),
                updates_tail: None,
                usage: None,
                blocked: None,
                health: None,
                unclaimed: None,
                owner: None,
                orphan: None,
            };
        }
        let adapter = find_adapter(&self.deps().adapters, None);
        LaneStatus {
            name: name.to_owned(),
            state: LaneState::None,
            adapter: adapter
                .map(|adapter| adapter.name.clone())
                .unwrap_or_default(),
            model: adapter.and_then(|adapter| adapter.default_model.clone()),
            cwd: cwd.to_owned(),
            session_id: None,
            updates_tail: None,
            usage: None,
            blocked: None,
            health: None,
            unclaimed: None,
            owner: None,
            orphan: None,
        }
    }

    /// sidekick.ts resetAs 428-440.
    pub(crate) async fn reset_as(&self, owner: &str, cwd: &str, lane: Option<&str>) {
        let name = lane.unwrap_or(DEFAULT_LANE);
        let key = lane_key(owner, cwd, name);
        let mut lane_ref = None;
        let mut drop_persisted = false;
        {
            let mut state = self.state();
            if let Some(found) = state.get(&key) {
                let (stored_key, idle_stopped) = {
                    let lane = lock(&found);
                    (
                        lane.key.clone(),
                        lane.session_id.is_some() && lane.client.is_none(),
                    )
                };
                state.remove(&stored_key);
                if idle_stopped {
                    state.ever_live.insert(stored_key);
                }
                lane_ref = Some(found);
            } else {
                drop_persisted = !held_by_live_owner(&state, owner, cwd, name);
            }
        }

        if let Some(lane_ref) = lane_ref {
            {
                let lane = lock(&lane_ref);
                self.drop_own_persisted_lane(&lane);
            }
            let reason = format!("lane '{name}' was reset");
            self.teardown(&lane_ref, &reason).await;
            return;
        }
        if drop_persisted {
            self.drop_persisted_lane(&persist_key(cwd, name));
        }
    }

    /// sidekick.ts listAs 442-444.
    pub(crate) fn list_as(&self, owner: &str) -> Vec<LaneStatus> {
        let state = self.state();
        state
            .lanes
            .iter()
            .filter_map(|(_, lane_ref)| {
                let lane = lock(lane_ref);
                (lane.owner == owner || lane.orphan).then(|| lane.to_status(false))
            })
            .collect()
    }

    fn stale_error(&self) -> Option<String> {
        let freshness = self.deps().freshness.as_ref()?;
        let built = (freshness.built_at)();
        if built <= freshness.started_at {
            return None;
        }
        Some(format!(
            "sidekick is stale: dist/ rebuilt at {} after this server started at {}; {}",
            iso_timestamp(built),
            iso_timestamp(freshness.started_at),
            freshness.reload
        ))
    }

    fn unknown_adapter_error(
        &self,
        name: &str,
        options: &SendOptions,
        persisted: Option<&PersistedLane>,
    ) -> String {
        let known = self
            .deps()
            .adapters
            .iter()
            .map(|adapter| adapter.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(persisted) = persisted {
            return format!(
                "lane '{name}' is bound to adapter '{}', which is not in the adapter file (known: {known}); agent_reset the lane or use a different session name",
                persisted.adapter
            );
        }
        format!(
            "unknown adapter '{}'; known: {known}",
            options.adapter.as_deref().unwrap_or("undefined")
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn lane_for(
        &self,
        state: &mut PoolState,
        owner: &str,
        cwd: &str,
        name: &str,
        options: &SendOptions,
        persisted: Option<&PersistedLane>,
        prompt: &str,
    ) -> Option<LaneRef> {
        let key = lane_key(owner, cwd, name);
        if let Some(existing) = state.get(&key) {
            return Some(existing);
        }
        let adapter = find_adapter(
            &self.deps().adapters,
            persisted
                .map(|persisted| persisted.adapter.as_str())
                .or(options.adapter.as_deref()),
        )?;
        let (model, model_source) = pick_model(adapter, options, persisted);
        let route = match persisted {
            Some(persisted) => persisted.route.clone(),
            None => route_label(prompt),
        };
        let lane = Arc::new(Mutex::new(Lane {
            key: key.clone(),
            owner: owner.to_owned(),
            orphan: false,
            name: name.to_owned(),
            cwd: cwd.to_owned(),
            adapter: adapter.clone(),
            model,
            model_source,
            route,
            state: LaneState::None,
            client: None,
            session_id: None,
            last_error: None,
            pending_turn: None,
            draining_turn: None,
            unclaimed: None,
            updates: VecDeque::new(),
            blocked: Vec::new(),
            usage: None,
            generation: 0,
            did: None,
            turns: 0,
            unproductive: 0,
            last_stop_reason: None,
            escalate_now: false,
            tool_status: Vec::new(),
            idle_timer: None,
        }));
        state.insert(key, lane.clone());
        Some(lane)
    }
}

fn pick_model(
    adapter: &Adapter,
    options: &SendOptions,
    persisted: Option<&PersistedLane>,
) -> (Option<String>, ModelSource) {
    if let Some(model) = &options.model {
        return (Some(model.clone()), ModelSource::Explicit);
    }
    if let Some(model) = persisted.and_then(|persisted| persisted.model.as_ref()) {
        return (Some(model.clone()), ModelSource::Persisted);
    }
    (adapter.default_model.clone(), ModelSource::Default)
}



pub(crate) fn error_result(error: String) -> TurnResult {
    TurnResult {
        model: None,
        status: TurnStatus::Error,
        stop_reason: None,
        summary: None,
        report: None,
        text: None,
        context_lost: None,
        usage_limited: None,
        error: Some(error),
        updates_tail: None,
        blocked: None,
        health: None,
        warning: None,
        drained: None,
    }
}

fn error_result_with_tail(error: String, tail: Vec<serde_json::Value>) -> TurnResult {
    let mut result = error_result(error);
    result.updates_tail = Some(tail);
    result
}

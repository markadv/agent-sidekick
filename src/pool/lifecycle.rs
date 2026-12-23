//! Cancel, idle stop, process exit, teardown and shutdown. Port of ts/src/sidekick.ts 294-299, 386-413, 853-902, 1048-1051.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{lock, Lane, LaneRef, Pool, CANCEL_DRAIN_TIMEOUT_MS, DEFAULT_LANE};
use crate::agent_client::AgentClient;
use crate::types::{LaneState, TurnResult, TurnStatus};
use crate::usage_limit::LimitSignal;

impl Pool {
    /// sidekick.ts cancelAs 386-413: the drain timer is armed before the cancel is sent.
    pub(crate) async fn cancel_as(
        &self,
        owner: &str,
        cwd: &str,
        lane: Option<&str>,
        signal: Option<CancellationToken>,
    ) -> TurnResult {
        let name = lane.unwrap_or(DEFAULT_LANE);
        let Some(lane_ref) = self.own_or_adopt(owner, cwd, name) else {
            return error_result(format!("no turn running on lane '{name}'"), None);
        };
        let drain_ms = self.deps().cancel_drain_ms.unwrap_or(CANCEL_DRAIN_TIMEOUT_MS);
        let (turn, timer, cancel_target) = {
            let lane_guard = lock(&lane_ref);
            let Some(turn) = lane_guard.pending_turn.clone() else {
                return error_result(format!("no turn running on lane '{name}'"), None);
            };
            let timer = {
                let pool = self.clone();
                let lane_ref = Arc::clone(&lane_ref);
                let timer_turn = Arc::clone(&turn);
                tokio::spawn(async move {
                    sleep(Duration::from_millis(drain_ms)).await;
                    let text = {
                        let mut lane = lock(&lane_ref);
                        lane.draining_turn = Some(Arc::clone(&timer_turn));
                        lock(&timer_turn.state).text.clone()
                    };
                    pool.settle_turn(
                        &lane_ref,
                        &timer_turn,
                        TurnResult {
                            model: None,
                            status: TurnStatus::Done,
                            stop_reason: Some("cancelled".to_owned()),
                            summary: None,
                            report: None,
                            text: Some(text),
                            context_lost: None,
                            usage_limited: None,
                            error: None,
                            updates_tail: None,
                            blocked: None,
                            health: None,
                            warning: None,
                            drained: None,
                        },
                        LimitSignal::default(),
                    );
                })
            };
            let cancel_target = lane_guard
                .client
                .as_ref()
                .zip(lane_guard.session_id.as_ref())
                .map(|(client, session_id)| (Arc::clone(client), session_id.clone()));
            (turn, timer, cancel_target)
        };
        if let Some((client, session_id)) = cancel_target {
            tokio::spawn(async move {
                client.cancel(&session_id).await;
            });
        }

        let result = turn.outcome().await;
        if !signal.as_ref().is_some_and(|signal| signal.is_cancelled()) {
            lock(&turn.state).delivered = true;
        }
        timer.abort();
        result
    }

    /// sidekick.ts armIdleStop 853-859 (stopIdle 861-869 runs when the timer fires). Called with `lane` locked.
    pub(crate) fn arm_idle_stop(&self, lane_ref: &LaneRef, lane: &mut Lane) {
        if let Some(timer) = lane.idle_timer.take() {
            timer.abort();
        }
        let Some(idle_stop_ms) = lane.adapter.idle_stop_ms else {
            return;
        };
        if lane.state != LaneState::Idle || lane.client.is_none() {
            return;
        }

        let weak_lane = Arc::downgrade(lane_ref);
        let pool = self.clone();
        lane.idle_timer = Some(tokio::spawn(async move {
            sleep(Duration::from_millis(idle_stop_ms)).await;
            let Some(lane_ref) = weak_lane.upgrade() else {
                return;
            };
            let client = {
                let mut state = pool.state();
                let mut lane = lock(&lane_ref);
                if lane.state != LaneState::Idle || lane.pending_turn.is_some() {
                    return;
                }
                let Some(client) = lane.client.take() else {
                    return;
                };
                lane.generation += 1;
                lane.state = LaneState::None;
                state.ever_live.remove(&lane.key);
                client
            };
            close_quietly(client).await;
        }));
    }

    /// sidekick.ts handleExit 871-887; `exited` wakes a spawn still waiting on its session.
    pub(crate) fn handle_exit(&self, lane: &LaneRef, generation: u64, exited: &Notify) {
        let mut settlement = None;
        {
            let mut lane_guard = lock(lane);
            if lane_guard.generation == generation {
                if let Some(timer) = lane_guard.idle_timer.take() {
                    timer.abort();
                }
                lane_guard.state = LaneState::Dead;
                self.drop_own_persisted_lane(&lane_guard);
                let turn = lane_guard.pending_turn.clone();
                lane_guard.client = None;
                match turn {
                    Some(turn) => settlement = Some((turn, lane_guard.tail())),
                    // The session died with its process: a respawn must not reload it.
                    None => lane_guard.session_id = None,
                }
            }
            exited.notify_one();
        }

        let Some((turn, updates_tail)) = settlement else {
            return;
        };
        // The run record of the failed turn still names the session it ran in.
        self.settle_turn(
            lane,
            &turn,
            error_result("sidekick process exited".to_owned(), Some(updates_tail)),
            LimitSignal::default(),
        );
        let mut lane_guard = lock(lane);
        if lane_guard.generation == generation {
            lane_guard.session_id = None;
        }
    }

    /// sidekick.ts teardown 889-902.
    pub(crate) async fn teardown(&self, lane: &LaneRef, reason: &str) {
        let (turn, updates_tail, client) = {
            let mut lane_guard = lock(lane);
            lane_guard.generation += 1;
            if let Some(timer) = lane_guard.idle_timer.take() {
                timer.abort();
            }
            let turn = lane_guard.pending_turn.clone();
            let updates_tail = turn.as_ref().map(|_| lane_guard.tail());
            let client = lane_guard.client.take();
            (turn, updates_tail, client)
        };

        if let Some(turn) = turn {
            self.settle_turn(
                lane,
                &turn,
                error_result(reason.to_owned(), updates_tail),
                LimitSignal::default(),
            );
        }
        if let Some(client) = client {
            close_quietly(client).await;
        }
    }

    /// sidekick.ts shutdown 294-299.
    pub async fn shutdown(&self) {
        let lanes = {
            let mut state = self.state();
            let lanes = state
                .lanes
                .iter()
                .map(|(_, lane)| Arc::clone(lane))
                .collect::<Vec<_>>();
            self.save_unclaimed(&lanes);
            state.lanes.clear();
            lanes
        };

        let mut teardowns = JoinSet::new();
        for lane in lanes {
            let pool = self.clone();
            teardowns.spawn(async move {
                pool.teardown(&lane, "sidekick pool shut down").await;
            });
        }
        while let Some(teardown) = teardowns.join_next().await {
            teardown.expect("lane teardown task panicked");
        }
    }
}

/// sidekick.ts closeQuietly 1048-1051.
pub(crate) async fn close_quietly(client: Arc<dyn AgentClient>) {
    client.close().await;
}

fn error_result(error: String, updates_tail: Option<Vec<serde_json::Value>>) -> TurnResult {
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
        updates_tail,
        blocked: None,
        health: None,
        warning: None,
        drained: None,
    }
}

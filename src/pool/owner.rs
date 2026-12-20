//! Lane ownership: an owner is one connection. A released owner's lanes become orphans that the
//! next caller with the same folder and lane name adopts, on send, wait, status or cancel alike,
//! so a lane whose agent is still running is never reported as `none` to the session that took
//! over (sidekick.ts statusAs and cancelAs looked up only the caller's own key).

use super::{lane_key, lock, LaneRef, Pool, PoolState};

impl Pool {
    /// The caller's own lane for this folder and lane name, else an orphan it now adopts.
    pub(crate) fn own_or_adopt(&self, owner: &str, cwd: &str, name: &str) -> Option<LaneRef> {
        let mut state = self.state();
        let key = lane_key(owner, cwd, name);
        state.get(&key).or_else(|| adopt_orphan(&mut state, owner, cwd, name))
    }
}

/// Moves an orphan with this folder and lane name to `owner`, keeping its context_lost history.
pub(crate) fn adopt_orphan(
    state: &mut PoolState,
    owner: &str,
    cwd: &str,
    name: &str,
) -> Option<LaneRef> {
    let index = state.lanes.iter().position(|(_, lane_ref)| {
        let lane = lock(lane_ref);
        lane.orphan && lane.cwd == cwd && lane.name == name
    })?;
    let (old_key, lane_ref) = state.lanes.remove(index);
    let new_key = lane_key(owner, cwd, name);
    {
        let mut lane = lock(&lane_ref);
        lane.owner = owner.to_owned();
        lane.orphan = false;
        lane.key = new_key.clone();
    }
    state.insert(new_key.clone(), lane_ref.clone());
    if state.ever_live.remove(&old_key) {
        state.ever_live.insert(new_key);
    }
    Some(lane_ref)
}

/// sidekick.ts heldByLiveOwner 461-466: another live owner holds this folder and lane name.
pub(crate) fn held_by_live_owner(state: &PoolState, owner: &str, cwd: &str, name: &str) -> bool {
    state.lanes.iter().any(|(_, lane_ref)| {
        let lane = lock(lane_ref);
        lane.owner != owner && !lane.orphan && lane.cwd == cwd && lane.name == name
    })
}

//! lanes.json and the unclaimed-results file beside it. Port of ts/src/sidekick.ts 937-1046.
//! Keys are `persist_key(cwd, name)`; files written by the TS server must load unchanged.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use super::{lock, persist_key, Lane, LaneRef, PersistedLane, Pool};
use crate::types::TurnResult;
use crate::util::error_message;

impl Pool {
    /// sidekick.ts persistedLane 937-949.
    pub(crate) fn persisted_lane(&self, key: &str) -> Option<PersistedLane> {
        let lanes = self.read_persisted_lanes();
        let entry = lanes.get(key)?.as_object()?;
        let session_id = entry.get("sessionId")?.as_str()?;
        let adapter = entry.get("adapter")?.as_str()?;
        Some(PersistedLane {
            session_id: session_id.to_owned(),
            cwd: entry.get("cwd").and_then(Value::as_str).unwrap_or("").to_owned(),
            adapter: adapter.to_owned(),
            model: entry.get("model").and_then(Value::as_str).map(|model| model.to_owned()),
            route: entry.get("route").and_then(Value::as_str).map(|route| route.to_owned()),
        })
    }

    /// sidekick.ts persistLane 962-973.
    pub(crate) fn persist_lane(&self, lane: &Lane) {
        if self.deps().lanes_path.is_none() {
            return;
        }
        let Some(session_id) = &lane.session_id else {
            return;
        };
        let mut lanes = self.read_persisted_lanes();
        let persisted = PersistedLane {
            session_id: session_id.clone(),
            cwd: lane.cwd.clone(),
            adapter: lane.adapter.name.clone(),
            model: lane.model.clone(),
            route: lane.route.clone(),
        };
        lanes.insert(
            persist_key(&lane.cwd, &lane.name),
            serde_json::to_value(persisted).expect("PersistedLane serialization is infallible"),
        );
        self.write_persisted_lanes(&lanes);
    }

    /// sidekick.ts dropPersistedLane 975-981.
    pub(crate) fn drop_persisted_lane(&self, key: &str) {
        if self.deps().lanes_path.is_none() {
            return;
        }
        let mut lanes = self.read_persisted_lanes();
        if !lanes.contains_key(key) {
            return;
        }
        lanes.remove(key);
        self.write_persisted_lanes(&lanes);
    }

    /// sidekick.ts dropOwnPersistedLane 984-987.
    pub(crate) fn drop_own_persisted_lane(&self, lane: &Lane) {
        let Some(session_id) = &lane.session_id else {
            return;
        };
        let saved = persist_key(&lane.cwd, &lane.name);
        if self
            .persisted_lane(&saved)
            .is_some_and(|persisted| persisted.session_id.as_str() == session_id.as_str())
        {
            self.drop_persisted_lane(&saved);
        }
    }

    /// sidekick.ts saveUnclaimed 1017-1023.
    pub(crate) fn save_unclaimed(&self, lanes: &[LaneRef]) {
        let pending: Vec<(String, TurnResult)> = lanes
            .iter()
            .filter_map(|lane_ref| {
                let lane = lock(lane_ref);
                let (turn, result) = lane.unclaimed.as_ref()?;
                if lock(&turn.state).claims > 0 {
                    return None;
                }
                Some((persist_key(&lane.cwd, &lane.name), result.clone()))
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut results = self.read_saved_results();
        for (key, result) in pending {
            results.insert(
                key,
                serde_json::to_value(result).expect("TurnResult serialization is infallible"),
            );
        }
        self.write_saved_results(&results);
    }

    /// sidekick.ts takeSavedResult 1025-1032.
    pub(crate) fn take_saved_result(&self, key: &str) -> Option<TurnResult> {
        let mut results = self.read_saved_results();
        let value = results.remove(key)?;
        self.write_saved_results(&results);
        serde_json::from_value(value).ok()
    }

    /// sidekick.ts readPersistedLanes 951-960.
    fn read_persisted_lanes(&self) -> Map<String, Value> {
        let Some(lanes_path) = &self.deps().lanes_path else {
            return Map::new();
        };
        let Ok(text) = fs::read_to_string(lanes_path.as_str()) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(lanes)) => lanes,
            _ => Map::new(),
        }
    }

    /// sidekick.ts writePersistedLanes 1034-1043.
    fn write_persisted_lanes(&self, lanes: &Map<String, Value>) {
        let Some(lanes_path) = &self.deps().lanes_path else {
            return;
        };
        let contents = serde_json::to_string(lanes).expect("JSON object serialization is infallible");
        if let Err(error) = write_with_parent(lanes_path.as_str(), &contents) {
            eprintln!(
                "sidekick: could not persist lanes to {lanes_path}: {}",
                error_message(error)
            );
        }
    }

    /// sidekick.ts unclaimedPath 990-993.
    fn unclaimed_path(&self) -> Option<String> {
        let lanes_path = &self.deps().lanes_path;
        let lanes_path = lanes_path.as_ref()?;
        let directory = Path::new(lanes_path.as_str()).parent().unwrap_or_else(|| Path::new(""));
        Some(
            directory
                .join("agent-sidekick-unclaimed.json")
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// sidekick.ts readSavedResults 995-1004.
    fn read_saved_results(&self) -> Map<String, Value> {
        let Some(file) = self.unclaimed_path() else {
            return Map::new();
        };
        let Ok(text) = fs::read_to_string(file) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(results)) => results,
            _ => Map::new(),
        }
    }

    /// sidekick.ts writeSavedResults 1006-1015.
    fn write_saved_results(&self, results: &Map<String, Value>) {
        let Some(file) = self.unclaimed_path() else {
            return;
        };
        let contents = serde_json::to_string(results).expect("JSON object serialization is infallible");
        if let Err(error) = write_with_parent(&file, &contents) {
            eprintln!(
                "sidekick: could not save unclaimed results to {file}: {}",
                error_message(error)
            );
        }
    }
}

/// Owner-only, like the report files: session ids and an inline reply can sit in these files.
fn write_with_parent(path: &str, contents: &str) -> std::io::Result<()> {
    let parent = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let mut dir = fs::DirBuilder::new();
    dir.recursive(true);
    let mut file = fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        dir.mode(0o700);
        file.mode(0o600);
        dir.create(parent)?;
        let mut opened = file.open(path)?;
        // mode() applies only on create: a file the TS server wrote keeps its old mode otherwise.
        opened.set_permissions(fs::Permissions::from_mode(0o600))?;
        std::io::Write::write_all(&mut opened, contents.as_bytes())
    }
    #[cfg(not(unix))]
    {
        dir.create(parent)?;
        std::io::Write::write_all(&mut file.open(path)?, contents.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use tempfile::{tempdir, TempDir};

    use crate::agent_client::{AgentClient, BoxFuture};
    use crate::config::adapters::{parse_adapters, Adapter};
    use crate::pool::{
        lane_key, persist_key, Lane, LaneRef, PendingTurn, PersistedLane, Pool, PoolDeps, SpawnClient,
    };
    use crate::run_event::ModelSource;
    use crate::transports::SpawnRequest;
    use crate::types::{LaneState, TurnResult, TurnStatus};

    fn fixture() -> (Pool, TempDir) {
        let directory = tempdir().unwrap();
        let pool = pool(Some(lanes_file(&directory)));
        (pool, directory)
    }

    fn lanes_file(directory: &TempDir) -> String {
        directory.path().join("lanes.json").to_string_lossy().into_owned()
    }

    fn pool(lanes_path: Option<String>) -> Pool {
        let spawn_client: SpawnClient = Arc::new(
            |_: SpawnRequest| -> BoxFuture<Result<Arc<dyn AgentClient>, String>> {
                panic!("spawn_client is never called")
            },
        );
        Pool::new(PoolDeps {
            spawn_client,
            adapters: vec![adapter()],
            default_timeout_ms: 1_000,
            update_buffer_size: None,
            cancel_drain_ms: None,
            lanes_path,
            reports_dir: None,
            rules_file: None,
            brief_file: None,
            record_run: None,
            freshness: None,
            launch_watcher: None,
        })
    }

    fn adapter() -> Adapter {
        parse_adapters(
            r#"[{"name":"devin","transport":"acp","command":"devin","args":[],"model_flag":"--model","usage_limit_patterns":[]}]"#,
            "test",
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
    }

    fn lane(session_id: &str) -> Lane {
        Lane {
            key: lane_key("owner", "/w", "default"),
            owner: "owner".to_owned(),
            orphan: false,
            name: "default".to_owned(),
            cwd: "/w".to_owned(),
            adapter: adapter(),
            model: None,
            model_source: ModelSource::Default,
            route: None,
            state: LaneState::Idle,
            client: None,
            session_id: Some(session_id.to_owned()),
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
        }
    }

    #[test]
    fn written_lane_reads_back() {
        let (pool, directory) = fixture();
        let lane = lane("s1");

        pool.persist_lane(&lane);

        assert_eq!(
            fs::read_to_string(lanes_file(&directory)).unwrap(),
            r#"{"[\"/w\",\"default\"]":{"sessionId":"s1","cwd":"/w","adapter":"devin","route":null}}"#
        );
        assert_eq!(
            pool.persisted_lane(&persist_key("/w", "default")),
            Some(PersistedLane {
                session_id: "s1".to_owned(),
                cwd: "/w".to_owned(),
                adapter: "devin".to_owned(),
                model: None,
                route: None,
            })
        );
    }

    #[test]
    fn ts_shaped_file_reads_as_one_lane() {
        let (pool, directory) = fixture();
        fs::write(
            lanes_file(&directory),
            r#"{"[\"/w\",\"default\"]":{"sessionId":"s1","cwd":"/w","adapter":"devin","route":null}}"#,
        )
        .unwrap();

        assert_eq!(
            pool.persisted_lane(&persist_key("/w", "default")),
            Some(PersistedLane {
                session_id: "s1".to_owned(),
                cwd: "/w".to_owned(),
                adapter: "devin".to_owned(),
                model: None,
                route: None,
            })
        );
    }

    #[test]
    fn drop_keeps_other_entries_in_order() {
        let (pool, directory) = fixture();
        fs::write(
            lanes_file(&directory),
            r#"{"[\"/z\",\"default\"]":{"sessionId":"s1","cwd":"/z","adapter":"devin","route":null},"[\"/w\",\"default\"]":{"sessionId":"s2","cwd":"/w","adapter":"devin","route":null},"[\"/a\",\"default\"]":{"sessionId":"s3","cwd":"/a","adapter":"devin","route":null}}"#,
        )
        .unwrap();

        pool.drop_persisted_lane(&persist_key("/w", "default"));

        assert_eq!(
            fs::read_to_string(lanes_file(&directory)).unwrap(),
            r#"{"[\"/z\",\"default\"]":{"sessionId":"s1","cwd":"/z","adapter":"devin","route":null},"[\"/a\",\"default\"]":{"sessionId":"s3","cwd":"/a","adapter":"devin","route":null}}"#
        );
    }

    #[test]
    fn drop_own_skips_an_entry_naming_another_session() {
        let (pool, directory) = fixture();
        let text = r#"{
  "[\"/w\",\"default\"]":{"sessionId":"s1","cwd":"/w","adapter":"devin","route":null}
}"#;
        fs::write(lanes_file(&directory), text).unwrap();

        pool.drop_own_persisted_lane(&lane("s2"));

        assert_eq!(fs::read_to_string(lanes_file(&directory)).unwrap(), text);
    }

    #[test]
    fn saved_result_is_taken_once() {
        let (pool, directory) = fixture();
        let mut lane = lane("s1");
        let result = TurnResult {
            model: None,
            status: TurnStatus::Done,
            stop_reason: Some("end_turn".to_owned()),
            summary: None,
            report: None,
            text: Some("reply".to_owned()),
            context_lost: Some(false),
            usage_limited: Some(false),
            error: None,
            updates_tail: None,
            blocked: None,
            health: None,
            warning: None,
            drained: None,
        };
        lane.unclaimed = Some((PendingTurn::new(false, None, false, String::new()), result.clone()));
        let lane_ref: LaneRef = Arc::new(Mutex::new(lane));
        let unclaimed_file = directory.path().join("agent-sidekick-unclaimed.json");

        pool.save_unclaimed(&[lane_ref]);

        assert_eq!(
            fs::read_to_string(&unclaimed_file).unwrap(),
            r#"{"[\"/w\",\"default\"]":{"status":"done","stopReason":"end_turn","text":"reply","context_lost":false,"usage_limited":false}}"#
        );
        let key = persist_key("/w", "default");
        assert_eq!(pool.take_saved_result(&key), Some(result));
        assert_eq!(pool.take_saved_result(&key), None);
        assert_eq!(fs::read_to_string(&unclaimed_file).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn lanes_file_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("state/lanes.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::write_with_parent(&path.to_string_lossy(), "{}").expect("writes");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

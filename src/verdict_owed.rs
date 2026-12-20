use crate::events::{events_path, SidekickEvent};
use crate::util::is_record;
use serde_json::Value;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

pub struct VerdictLedger {
    path: PathBuf,
    last_run: Vec<(String, String)>,
    judged: HashSet<String>,
    offset: u64,
}

impl VerdictLedger {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: path.unwrap_or_else(|| PathBuf::from(events_path())),
            last_run: Vec::new(),
            judged: HashSet::new(),
            offset: 0,
        }
    }

    pub fn track(&mut self, event: &SidekickEvent) {
        if event.get("kind").and_then(Value::as_str) != Some("agent_run") {
            return;
        }
        let detail = event.get("detail").filter(|value| is_record(value));
        let lane = detail
            .and_then(|value| value.get("lane"))
            .and_then(Value::as_str);
        let row_key = event.get("row_key").and_then(Value::as_str);
        let (lane, row_key) = match (lane, row_key) {
            (Some(lane), Some(row_key)) => (lane, row_key),
            _ => return,
        };
        if lane.starts_with("review-")
            || lane.starts_with("review3-")
            || event.get("role").and_then(Value::as_str) == Some("reviewer")
        {
            return;
        }
        if detail
            .and_then(|value| value.get("usage_limited"))
            .and_then(Value::as_bool)
            == Some(true)
            || detail
                .and_then(|value| value.get("drained"))
                .and_then(Value::as_bool)
                == Some(true)
        {
            return;
        }
        if let Some(index) = self
            .last_run
            .iter()
            .position(|(existing_lane, _)| existing_lane.as_str() == lane)
        {
            self.last_run[index].1 = row_key.to_string();
        } else {
            self.last_run
                .push((lane.to_string(), row_key.to_string()));
        }
    }

    pub fn owed(&mut self) -> Vec<String> {
        if self.last_run.is_empty() {
            return Vec::new();
        }
        if let Err(error) = self.read_appended() {
            eprintln!("agent-sidekick: could not read the events log for verdicts: {error}");
        }
        self.last_run
            .iter()
            .filter(|(_, row_key)| !self.judged.contains(row_key))
            .map(|(lane, row_key)| format!("verdict owed: {lane} (--ref {row_key})"))
            .collect()
    }

    fn read_appended(&mut self) -> std::io::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let size = std::fs::metadata(&self.path)?.len();
        if size < self.offset {
            self.offset = 0;
            self.judged.clear();
        }
        if size == self.offset {
            return Ok(());
        }
        let length = (size - self.offset) as usize;
        let mut buffer = vec![0; length];
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        file.read_exact(&mut buffer)?;
        let end = buffer
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        self.offset += end as u64;
        let text = String::from_utf8_lossy(&buffer[..end]);
        for line in text.split('\n') {
            if !line.contains("\"agent_verdict\"") {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event.get("kind").and_then(Value::as_str) == Some("agent_verdict") {
                if let Some(reference) = event.get("ref").and_then(Value::as_str) {
                    self.judged.insert(reference.to_string());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::VerdictLedger;
    use crate::events::SidekickEvent;
    use serde_json::{json, Value};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn run_event(lane: &str, row_key: &str) -> SidekickEvent {
        let mut detail = serde_json::Map::new();
        detail.insert(
            "lane".to_string(),
            Value::String(lane.to_string()),
        );
        let mut event = SidekickEvent::new();
        event.insert(
            "kind".to_string(),
            Value::String("agent_run".to_string()),
        );
        event.insert(
            "ts".to_string(),
            Value::String("2026-10-10T01:00:00.000Z".to_string()),
        );
        event.insert(
            "row_key".to_string(),
            Value::String(row_key.to_string()),
        );
        event.insert(
            "role".to_string(),
            Value::String("executor".to_string()),
        );
        event.insert("detail".to_string(), Value::Object(detail));
        event
    }

    fn verdict_line(reference: &str) -> String {
        json!({
            "kind": "agent_verdict",
            "ts": "2026-10-10T02:00:00.000Z",
            "ref": reference,
            "detail": { "lane": "work" }
        })
        .to_string()
    }

    fn temp_log(lines: &[String]) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let contents = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        std::fs::write(&file, contents).unwrap();
        (dir, file)
    }

    fn append(path: &Path, contents: &str) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
    }

    #[test]
    fn a_tracked_run_with_no_verdict_is_owed_in_first_tracked_order_with_its_ref() {
        let (_dir, log) = temp_log(&[]);
        let mut ledger = VerdictLedger::new(Some(log));
        ledger.track(&run_event("work", "k1"));
        ledger.track(&run_event("other", "k2"));
        assert_eq!(
            ledger.owed(),
            vec![
                "verdict owed: work (--ref k1)".to_string(),
                "verdict owed: other (--ref k2)".to_string()
            ]
        );
    }

    #[test]
    fn a_verdict_whose_ref_is_the_lanes_last_run_clears_the_lane() {
        let (_dir, log) = temp_log(&[verdict_line("k1")]);
        let mut ledger = VerdictLedger::new(Some(log));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(ledger.owed(), Vec::<String>::new());
    }

    #[test]
    fn a_later_run_on_a_cleared_lane_makes_it_owed_again() {
        let (_dir, log) = temp_log(&[verdict_line("k1")]);
        let mut ledger = VerdictLedger::new(Some(log));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(ledger.owed(), Vec::<String>::new());
        ledger.track(&run_event("work", "k2"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k2)".to_string()]
        );
    }

    #[test]
    fn a_verdict_for_another_run_of_the_same_lane_name_does_not_clear_it() {
        let (_dir, log) = temp_log(&[verdict_line("peer-run"), verdict_line("k0")]);
        let mut ledger = VerdictLedger::new(Some(log));
        ledger.track(&run_event("work", "k0"));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );
    }

    #[test]
    fn review_and_review3_lanes_are_never_owed_other_lane_names_are() {
        let (_dir, log) = temp_log(&[]);
        let mut ledger = VerdictLedger::new(Some(log));
        ledger.track(&run_event("review-x", "k1"));
        ledger.track(&run_event("review3-x", "k2"));
        assert_eq!(ledger.owed(), Vec::<String>::new());
        ledger.track(&run_event("review2-x", "k3"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: review2-x (--ref k3)".to_string()]
        );
    }

    #[test]
    fn a_reviewer_role_run_is_never_owed() {
        let (_dir, log) = temp_log(&[]);
        let mut ledger = VerdictLedger::new(Some(log));
        let mut event = run_event("work", "k1");
        event.insert(
            "role".to_string(),
            Value::String("reviewer".to_string()),
        );
        ledger.track(&event);
        assert_eq!(ledger.owed(), Vec::<String>::new());
    }

    #[test]
    fn usage_limited_and_drained_runs_are_never_owed() {
        let (_dir, log) = temp_log(&[]);
        let mut ledger = VerdictLedger::new(Some(log));
        let mut limited = run_event("limited", "k1");
        limited
            .get_mut("detail")
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert("usage_limited".to_string(), Value::Bool(true));
        let mut drained = run_event("drained", "k2");
        drained
            .get_mut("detail")
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert("drained".to_string(), Value::Bool(true));
        ledger.track(&limited);
        ledger.track(&drained);
        assert_eq!(ledger.owed(), Vec::<String>::new());
    }

    #[test]
    fn an_untracked_run_in_the_file_before_or_appended_by_another_server_after_is_never_owed() {
        let initial = serde_json::to_string(&run_event("old", "k0")).unwrap();
        let (_dir, log) = temp_log(&[initial]);
        let appended = serde_json::to_string(&run_event("peer", "k9")).unwrap();
        append(&log, &format!("{appended}\n"));
        let mut ledger = VerdictLedger::new(Some(log));
        assert_eq!(ledger.owed(), Vec::<String>::new());
        ledger.track(&run_event("work", "k1"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );
    }

    #[test]
    fn a_verdict_appended_after_an_earlier_owed_call_clears_the_lane_once_its_line_is_complete() {
        let (_dir, log) = temp_log(&[]);
        let mut ledger = VerdictLedger::new(Some(log.clone()));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );
        let line = verdict_line("k1");
        append(&log, &line[..20]);
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );
        append(&log, &format!("{}\n", &line[20..]));
        assert_eq!(ledger.owed(), Vec::<String>::new());
    }

    #[test]
    fn a_log_that_shrank_is_read_again_from_the_start() {
        let (_dir, log) = temp_log(&[verdict_line("k1"), verdict_line("k2")]);
        let mut ledger = VerdictLedger::new(Some(log.clone()));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(ledger.owed(), Vec::<String>::new());
        std::fs::write(&log, format!("{}\n", verdict_line("k3"))).unwrap();
        ledger.track(&run_event("work", "k3"));
        assert_eq!(ledger.owed(), Vec::<String>::new());
        ledger.track(&run_event("work", "k2"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k2)".to_string()]
        );
    }

    #[test]
    fn a_missing_file_still_lists_the_owed_lane_and_an_unparsable_line_is_skipped() {
        let missing_dir = tempfile::tempdir().unwrap();
        let missing = missing_dir.path().join("events.jsonl");
        let mut ledger = VerdictLedger::new(Some(missing));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );

        let (_dir, log) = temp_log(&[
            "{\"kind\":\"agent_verdict\", broken".to_string(),
            verdict_line("k1"),
        ]);
        let mut skipped = VerdictLedger::new(Some(log));
        skipped.track(&run_event("work", "k1"));
        assert_eq!(skipped.owed(), Vec::<String>::new());
    }

    #[test]
    fn an_unreadable_log_still_lists_the_owed_lane() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = VerdictLedger::new(Some(dir.path().to_path_buf()));
        ledger.track(&run_event("work", "k1"));
        assert_eq!(
            ledger.owed(),
            vec!["verdict owed: work (--ref k1)".to_string()]
        );
    }
}

//! Per-agent state storage.
//!
//! Each agent has its own state file at `.rite/agents/<AgentName>/state.json`
//! to avoid conflicts when multiple agents share a project.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::locked_json::LockedJson;

/// Per-agent state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentState {
    /// Read cursor offsets per channel (byte offsets into JSONL files)
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub read_offsets: HashMap<String, u64>,

    /// Last read message ID per channel (for robustness across compaction)
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub last_read_ids: HashMap<String, String>,

    /// Last read timestamp per channel
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub last_read_times: HashMap<String, DateTime<Utc>>,

    /// Channels this agent is subscribed to
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribed_channels: Vec<String>,

    /// Timestamp of the agent's most recent heartbeat.
    ///
    /// Written on every `rite` invocation that resolves this agent's
    /// identity (see `record_heartbeat_at` and `main.rs`), so it doubles as a
    /// "last seen alive" marker. Used by `crate::core::presence` to derive
    /// whether the agent is currently live, without the agent having to
    /// remember to set or clear anything itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<DateTime<Utc>>,
}

impl AgentState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Get the path to an agent's state file.
pub fn agent_state_path(project_root: &Path, agent_name: &str) -> PathBuf {
    project_root
        .join(".rite")
        .join("agents")
        .join(agent_name)
        .join("state.json")
}

/// Manager for per-agent state with file locking.
///
/// Backed by [`LockedJson`] (see `storage::locked_json` for the locking and
/// atomic-write scheme); this type just fixes the value type to
/// [`AgentState`] and keeps the same method names/signatures callers
/// already depend on.
pub struct AgentStateManager {
    inner: LockedJson<AgentState>,
}

impl AgentStateManager {
    /// Create a new manager for the given agent.
    pub fn new(project_root: &Path, agent_name: &str) -> Self {
        Self {
            inner: LockedJson::new(agent_state_path(project_root, agent_name)),
        }
    }

    /// Create from an explicit path (for testing).
    pub fn from_path(path: impl AsRef<Path>) -> Self {
        Self {
            inner: LockedJson::new(path),
        }
    }

    /// Load the agent's state from disk.
    pub fn load(&self) -> Result<AgentState> {
        self.inner.load()
    }

    /// Save the agent's state to disk.
    pub fn save(&self, state: &AgentState) -> Result<()> {
        self.inner.save(state)
    }

    /// Update the state atomically using a closure.
    ///
    /// Holds an exclusive lock across the entire read-modify-write operation
    /// to prevent race conditions between concurrent updates.
    pub fn update<F>(&self, f: F) -> Result<AgentState>
    where
        F: FnOnce(&mut AgentState),
    {
        self.inner.update(f)
    }

    /// Get the read offset for a channel.
    pub fn get_read_offset(&self, channel: &str) -> Result<u64> {
        Ok(self.load()?.read_offsets.get(channel).copied().unwrap_or(0))
    }

    /// Set the read offset for a channel unconditionally (no monotone
    /// guard). Not currently called by any production path — only tests use
    /// it directly to seed or assert cursor state. If a production caller
    /// ever needs to advance a cursor from a value computed before taking
    /// the lock, it should use [`AgentStateManager::advance_read`] instead,
    /// for the same reason `mark_read` shouldn't be used for that (see its
    /// doc comment).
    pub fn set_read_offset(&self, channel: &str, offset: u64) -> Result<()> {
        self.update(|s| {
            s.read_offsets.insert(channel.to_string(), offset);
        })?;
        Ok(())
    }

    /// Get the last read message ID for a channel.
    pub fn get_last_read_id(&self, channel: &str) -> Result<Option<String>> {
        Ok(self.load()?.last_read_ids.get(channel).cloned())
    }

    /// Set the last read message ID for a channel.
    pub fn set_last_read_id(&self, channel: &str, id: &str) -> Result<()> {
        self.update(|s| {
            s.last_read_ids.insert(channel.to_string(), id.to_string());
        })?;
        Ok(())
    }

    /// Mark a channel as read up to a specific offset and message ID.
    ///
    /// This sets the cursor unconditionally, including backwards. That is
    /// correct for a deliberate reset — an explicit `--offset` on `rite
    /// mark-read` (offset 0 marks a channel fully unread again), or a
    /// channel file that was rewritten/truncated so the old offset no
    /// longer means anything.
    ///
    /// It is the wrong tool for "advance the cursor to what I just read":
    /// that offset is normally computed from a cursor snapshot taken
    /// *before* this call takes the lock, so an overlapping writer that
    /// already advanced further would have its progress overwritten (last
    /// writer wins). Use [`AgentStateManager::advance_read`] instead, which
    /// resolves the race under the same lock that reads the current value.
    ///
    /// `now` is the read time recorded with the cursor; the caller takes it
    /// from its `Env` so storage never reads the clock.
    pub fn mark_read(
        &self,
        channel: &str,
        offset: u64,
        last_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.update(|s| {
            s.read_offsets.insert(channel.to_string(), offset);
            s.last_read_times.insert(channel.to_string(), now);
            if let Some(id) = last_id {
                s.last_read_ids.insert(channel.to_string(), id.to_string());
            } else {
                s.last_read_ids.remove(channel);
            }
        })?;
        Ok(())
    }

    /// Advance the read cursor for a channel, monotonically.
    ///
    /// This is the safe counterpart to [`AgentStateManager::mark_read`] for
    /// the common case: "I read up through `offset`, record that". Callers
    /// (`inbox --mark-read`, `mentions --mark-read`, plain `mark-read` with
    /// no explicit `--offset`) compute `offset` from data read *before*
    /// taking the state-file lock — a `history` scan, or the channel's
    /// current size. Under overlapping readers, that snapshot can be stale
    /// by the time the write lands: process A reads cursor 100, process B
    /// reads the same 100, races ahead and advances to 500, and only then
    /// does A's write for 100 land. An unconditional set would regress the
    /// cursor from 500 back to 100 and re-deliver messages 100..500.
    ///
    /// `advance_read` closes that window by comparing `offset` against the
    /// stored offset *while holding the exclusive lock* (inside
    /// `update`'s closure), and only applying the write when `offset` is at
    /// least as large as what's already there — so a call built from a
    /// stale snapshot can never overwrite a cursor that has since moved
    /// further ahead.
    ///
    /// `last_id` and the read timestamp travel with `offset` as one unit:
    /// whichever call's `offset` wins (is `>=` the stored offset) also
    /// supplies the stored `last_id`/time. They are never combined from
    /// different calls (e.g. taking `max(offset)` from one call and
    /// `max(last_id)` from another) — that could describe a cursor state
    /// that no single call ever actually asked for.
    ///
    /// On a tie (same offset, e.g. `inbox --limit-per-channel` holding the
    /// offset while it pages by id), `last_id` only moves forward in ULID
    /// order, so two overlapping pagers can't regress each other either.
    ///
    /// `channel_len` is the channel file's current length, if known. A
    /// stored offset past it no longer describes this file (it was
    /// rewritten, replaced, or recreated shorter), so the guard yields and
    /// the cursor is re-seated at `offset`. Without this, a shrunken file
    /// would pin the cursor beyond EOF and every later advance would be
    /// rejected as stale.
    ///
    /// For a deliberate backward move (an explicit reset), use
    /// [`AgentStateManager::mark_read`], which sets unconditionally.
    ///
    /// `now` is the read time recorded when the advance wins.
    pub fn advance_read(
        &self,
        channel: &str,
        offset: u64,
        last_id: Option<&str>,
        channel_len: Option<u64>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.advance_checked(channel, offset, last_id, channel_len, now, None)
    }

    /// A page resolved its starting ID against the actual log. Older
    /// versions paired that ID with EOF, so the true next boundary may
    /// even be smaller. Only correct such a cursor if it is still the
    /// one we read. Never interpret a concurrent advance as a truncation.
    pub fn advance_page(
        &self,
        channel: &str,
        snapshot: &ReadCursor,
        offset: u64,
        last_id: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.advance_checked(channel, offset, Some(last_id), None, now, Some(snapshot))
    }

    fn advance_checked(
        &self,
        channel: &str,
        offset: u64,
        last_id: Option<&str>,
        channel_len: Option<u64>,
        now: DateTime<Utc>,
        snapshot: Option<&ReadCursor>,
    ) -> Result<()> {
        self.update(|s| {
            let current = s.read_offsets.get(channel).copied().unwrap_or(0);
            if let Some(expected) = snapshot
                && (expected.offset != current
                    || s.last_read_ids.get(channel) != expected.last_id.as_ref()
                    || s.last_read_times.get(channel) != expected.last_time.as_ref())
            {
                return;
            }
            let stored_is_valid =
                snapshot.is_none() && channel_len.is_none_or(|len| current <= len);
            if offset < current && stored_is_valid {
                // Stale advance: someone else already moved the cursor
                // further ahead. Leave everything as-is.
                return;
            }
            if offset == current && stored_is_valid {
                let stored = s.last_read_ids.get(channel).map(String::as_str);
                let newer = match (last_id, stored) {
                    (Some(new), Some(old)) => new > old,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if !newer {
                    return;
                }
            }
            s.read_offsets.insert(channel.to_string(), offset);
            s.last_read_times.insert(channel.to_string(), now);
            match last_id {
                Some(id) => {
                    s.last_read_ids.insert(channel.to_string(), id.to_string());
                }
                None => {
                    s.last_read_ids.remove(channel);
                }
            }
        })?;
        Ok(())
    }

    /// Get read cursor info for a channel.
    pub fn get_read_cursor(&self, channel: &str) -> Result<ReadCursor> {
        let state = self.load()?;
        Ok(ReadCursor {
            offset: state.read_offsets.get(channel).copied().unwrap_or(0),
            last_id: state.last_read_ids.get(channel).cloned(),
            last_time: state.last_read_times.get(channel).copied(),
        })
    }

    /// Subscribe to a channel.
    pub fn subscribe(&self, channel: &str) -> Result<bool> {
        let mut added = false;
        self.update(|s| {
            if !s.subscribed_channels.contains(&channel.to_string()) {
                s.subscribed_channels.push(channel.to_string());
                added = true;
            }
        })?;
        Ok(added)
    }

    /// Unsubscribe from a channel.
    pub fn unsubscribe(&self, channel: &str) -> Result<bool> {
        let mut removed = false;
        self.update(|s| {
            if let Some(pos) = s.subscribed_channels.iter().position(|c| c == channel) {
                s.subscribed_channels.remove(pos);
                removed = true;
            }
        })?;
        Ok(removed)
    }

    /// Get list of subscribed channels.
    pub fn get_subscribed_channels(&self) -> Result<Vec<String>> {
        Ok(self.load()?.subscribed_channels)
    }

    /// Record a heartbeat for this agent at `now` (the caller's clock: see
    /// `core::presence::record_heartbeat`, which `main` calls with
    /// `env.now()`). Returns `now`.
    pub fn record_heartbeat_at(&self, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
        self.update(|s| {
            s.last_heartbeat = Some(now);
        })?;
        Ok(now)
    }

    /// Get this agent's most recent heartbeat timestamp, if any has ever
    /// been recorded.
    pub fn get_last_heartbeat(&self) -> Result<Option<DateTime<Utc>>> {
        Ok(self.load()?.last_heartbeat)
    }
}

/// Read cursor information for a channel.
#[derive(Debug, Clone, Default)]
pub struct ReadCursor {
    /// Byte offset into the channel file
    pub offset: u64,
    /// Last read message ID (ULID)
    pub last_id: Option<String>,
    /// Timestamp when mark-read was called
    pub last_time: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn page_can_correct_legacy_eof_but_cannot_replace_another_read() {
        let temp = TempDir::new().unwrap();
        let m = AgentStateManager::new(temp.path(), "reader");
        let now = Utc::now();
        m.mark_read("ops", 900, Some("first"), now).unwrap();
        let old = m.get_read_cursor("ops").unwrap();
        m.advance_page("ops", &old, 200, "second", now).unwrap();
        assert_eq!(m.get_read_offset("ops").unwrap(), 200);
        let page = m.get_read_cursor("ops").unwrap();
        m.advance_read("ops", 1000, Some("later"), None, now)
            .unwrap();
        m.advance_page("ops", &page, 300, "third", now).unwrap();
        let current = m.get_read_cursor("ops").unwrap();
        assert_eq!(
            (current.offset, current.last_id.as_deref()),
            (1000, Some("later"))
        );
    }

    #[test]
    fn test_agent_state_roundtrip() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("agent_state.json");
        let manager = AgentStateManager::from_path(&path);

        let mut state = AgentState::new();
        state.read_offsets.insert("general".to_string(), 1234);
        state
            .last_read_ids
            .insert("general".to_string(), "01ABC".to_string());

        manager.save(&state).unwrap();
        let loaded = manager.load().unwrap();

        assert_eq!(loaded.read_offsets.get("general"), Some(&1234));
        assert_eq!(
            loaded.last_read_ids.get("general"),
            Some(&"01ABC".to_string())
        );
    }

    #[test]
    fn test_load_nonexistent() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("nonexistent.json");
        let manager = AgentStateManager::from_path(&path);

        let state = manager.load().unwrap();
        assert!(state.read_offsets.is_empty());
    }

    #[test]
    fn test_set_read_offset() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager.set_read_offset("general", 5678).unwrap();
        assert_eq!(manager.get_read_offset("general").unwrap(), 5678);
    }

    #[test]
    fn test_mark_read() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager
            .mark_read("general", 9999, Some("01XYZ"), Utc::now())
            .unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 9999);
        assert_eq!(cursor.last_id, Some("01XYZ".to_string()));
        assert!(cursor.last_time.is_some());
    }

    /// The read time is the caller's `now`, not the wall clock: a stale
    /// advance keeps the earlier stamp, a winning one records its own.
    #[test]
    fn read_times_are_the_callers_now() {
        let temp = TempDir::new().unwrap();
        let manager = AgentStateManager::from_path(temp.path().join("state.json"));
        let t0 = DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + chrono::Duration::hours(1);

        manager.mark_read("general", 10, Some("01A"), t0).unwrap();
        assert_eq!(
            manager.get_read_cursor("general").unwrap().last_time,
            Some(t0)
        );

        manager
            .advance_read("general", 5, Some("01B"), None, t1)
            .unwrap();
        assert_eq!(
            manager.get_read_cursor("general").unwrap().last_time,
            Some(t0),
            "a stale advance changes nothing, its time included"
        );

        manager
            .advance_read("general", 20, Some("01C"), None, t1)
            .unwrap();
        assert_eq!(
            manager.get_read_cursor("general").unwrap().last_time,
            Some(t1)
        );
    }

    #[test]
    fn test_mark_read_without_last_id_clears_stale_id() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager
            .mark_read("general", 9999, Some("01XYZ"), Utc::now())
            .unwrap();
        manager.mark_read("general", 0, None, Utc::now()).unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 0);
        assert_eq!(cursor.last_id, None);
        assert!(cursor.last_time.is_some());
    }

    /// Regression test for bn-8vog: two overlapping readers computing an
    /// advance from the same stale cursor must not regress each other.
    ///
    /// This reproduces the shape described in the bone: agent A reads the
    /// cursor (offset 100), then agent B — reading the same stale cursor
    /// concurrently but racing ahead (e.g. it saw more messages, or simply
    /// wrote first) — advances to 500. A's write, built from its earlier
    /// snapshot, lands last. With `mark_read` (unconditional set) this
    /// would regress the cursor back to 100 and re-deliver messages
    /// 100..500. With `advance_read`, A's stale write is rejected because
    /// it is compared against the *current* stored offset under the same
    /// lock that performs the write, not against A's snapshot.
    ///
    /// Verified this goes red: temporarily changed the two `advance_read`
    /// calls below to `mark_read` (i.e. reintroducing last-writer-wins) —
    /// the test failed with `cursor.offset == 100` / `last_id == Some("01A")`
    /// instead of 500 / "01B", then reverted.
    #[test]
    fn test_advance_read_regression_two_overlapping_readers() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        // Both readers start from the same baseline cursor.
        manager
            .advance_read("general", 100, Some("01A"), None, Utc::now())
            .unwrap();

        // B races ahead first and advances further.
        manager
            .advance_read("general", 500, Some("01B"), None, Utc::now())
            .unwrap();

        // A's write, computed from a snapshot taken before B's write landed,
        // arrives second. It must not regress the cursor.
        manager
            .advance_read("general", 100, Some("01A"), None, Utc::now())
            .unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(
            cursor.offset, 500,
            "advance_read must not regress the offset"
        );
        assert_eq!(
            cursor.last_id,
            Some("01B".to_string()),
            "last_id must travel with the offset that won, not be independently overwritten"
        );
    }

    /// `advance_read` must still allow a same-offset call to move `last_id`
    /// forward (the `inbox --mark-read` per-channel-limit path: offset is
    /// held steady while precise ID-based tracking advances within the same
    /// byte window). This is forward progress, not a regression, so it must
    /// not be rejected by the `offset < current` guard.
    #[test]
    fn test_advance_read_same_offset_advances_last_id() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager
            .advance_read("general", 100, None, None, Utc::now())
            .unwrap();
        manager
            .advance_read("general", 100, Some("01A"), None, Utc::now())
            .unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 100);
        assert_eq!(cursor.last_id, Some("01A".to_string()));
    }

    /// A cursor past the end of a channel file that has since shrunk no
    /// longer describes that file; the next advance must re-seat it rather
    /// than be rejected as stale forever.
    #[test]
    fn test_advance_read_reseats_cursor_beyond_shrunken_file() {
        let temp = TempDir::new().unwrap();
        let manager = AgentStateManager::new(temp.path(), "reader");

        manager
            .advance_read("general", 500, Some("01B"), Some(500), Utc::now())
            .unwrap();
        // File rewritten to 120 bytes; the reader re-read it from the start.
        manager
            .advance_read("general", 120, Some("01C"), Some(120), Utc::now())
            .unwrap();
        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 120);
        assert_eq!(cursor.last_id.as_deref(), Some("01C"));

        // While the file still covers the stored offset, the guard holds.
        manager
            .advance_read("general", 50, Some("01A"), Some(120), Utc::now())
            .unwrap();
        assert_eq!(manager.get_read_cursor("general").unwrap().offset, 120);
    }

    /// On an offset tie, `last_id` only moves forward: two pagers holding
    /// the same offset can't regress each other's id cursor.
    #[test]
    fn test_advance_read_tie_keeps_newer_last_id() {
        let temp = TempDir::new().unwrap();
        let manager = AgentStateManager::new(temp.path(), "reader");

        manager
            .advance_read("general", 100, Some("01B"), None, Utc::now())
            .unwrap();
        manager
            .advance_read("general", 100, Some("01A"), None, Utc::now())
            .unwrap();
        manager
            .advance_read("general", 100, None, None, Utc::now())
            .unwrap();
        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.last_id.as_deref(), Some("01B"));
    }

    /// `advance_read` never moves the offset backwards, even when called
    /// directly with a smaller value (not just via a stale snapshot).
    #[test]
    fn test_advance_read_rejects_smaller_offset() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager
            .advance_read("general", 500, Some("01B"), None, Utc::now())
            .unwrap();
        manager
            .advance_read("general", 100, Some("01A"), None, Utc::now())
            .unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 500);
        assert_eq!(cursor.last_id, Some("01B".to_string()));
    }

    /// `mark_read` remains the explicit, unconditional reset path: it must
    /// still be able to move a cursor backwards (e.g. `--offset 0` to mark a
    /// channel unread again), unlike `advance_read`.
    #[test]
    fn test_mark_read_still_allows_explicit_backward_reset() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        manager
            .advance_read("general", 500, Some("01B"), None, Utc::now())
            .unwrap();
        manager
            .mark_read("general", 100, Some("01A"), Utc::now())
            .unwrap();

        let cursor = manager.get_read_cursor("general").unwrap();
        assert_eq!(cursor.offset, 100);
        assert_eq!(cursor.last_id, Some("01A".to_string()));
    }

    #[test]
    fn test_per_agent_isolation() {
        let temp = TempDir::new().unwrap();
        let project = temp.path();

        let agent1 = AgentStateManager::new(project, "Agent1");
        let agent2 = AgentStateManager::new(project, "Agent2");

        agent1.set_read_offset("general", 100).unwrap();
        agent2.set_read_offset("general", 200).unwrap();

        // Each agent has its own offset
        assert_eq!(agent1.get_read_offset("general").unwrap(), 100);
        assert_eq!(agent2.get_read_offset("general").unwrap(), 200);
    }

    /// Stress test for concurrent agent state updates (bd-k7r).
    ///
    /// Spawns multiple threads that concurrently increment a read offset.
    /// Verifies that no updates are lost due to race conditions.
    #[test]
    fn test_concurrent_agent_state_updates() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("agent_state.json");
        let manager = Arc::new(AgentStateManager::from_path(&path));

        // Initialize the counter
        manager
            .update(|s| {
                s.read_offsets.insert("counter".to_string(), 0);
            })
            .unwrap();

        const NUM_THREADS: usize = 10;
        const INCREMENTS_PER_THREAD: usize = 50;

        let mut handles = Vec::new();
        for _ in 0..NUM_THREADS {
            let manager = Arc::clone(&manager);
            let handle = std::thread::spawn(move || {
                for _ in 0..INCREMENTS_PER_THREAD {
                    manager
                        .update(|s| {
                            let current = s.read_offsets.get("counter").copied().unwrap_or(0);
                            s.read_offsets.insert("counter".to_string(), current + 1);
                        })
                        .unwrap();
                }
            });
            handles.push(handle);
        }

        // Wait for all threads to complete
        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Verify no updates were lost
        let state = manager.load().unwrap();
        let final_count = state.read_offsets.get("counter").copied().unwrap_or(0);
        let expected = (NUM_THREADS * INCREMENTS_PER_THREAD) as u64;

        assert_eq!(
            final_count, expected,
            "Expected {} increments but got {} - updates were lost!",
            expected, final_count
        );
    }

    #[test]
    fn test_subscribe_channel() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        // Subscribe to a channel
        let added = manager.subscribe("general").unwrap();
        assert!(added);

        // Verify subscription
        let channels = manager.get_subscribed_channels().unwrap();
        assert_eq!(channels, vec!["general"]);

        // Subscribe to same channel again (should be idempotent)
        let added = manager.subscribe("general").unwrap();
        assert!(!added);

        let channels = manager.get_subscribed_channels().unwrap();
        assert_eq!(channels, vec!["general"]);
    }

    #[test]
    fn test_unsubscribe_channel() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        // Subscribe to channels
        manager.subscribe("general").unwrap();
        manager.subscribe("dev").unwrap();

        // Unsubscribe from one
        let removed = manager.unsubscribe("general").unwrap();
        assert!(removed);

        let channels = manager.get_subscribed_channels().unwrap();
        assert_eq!(channels, vec!["dev"]);

        // Unsubscribe from non-existent (should be idempotent)
        let removed = manager.unsubscribe("general").unwrap();
        assert!(!removed);
    }

    #[test]
    fn test_remove_channel_from_agent_states() {
        let temp = TempDir::new().unwrap();
        let manager = AgentStateManager::new(temp.path(), "test-agent");

        manager.subscribe("old-channel").unwrap();
        manager.set_read_offset("old-channel", 100).unwrap();
        manager
            .set_last_read_id("old-channel", "test-id-123")
            .unwrap();
        manager
            .mark_read("old-channel", 100, Some("test-id-123"), Utc::now())
            .unwrap();

        let updated = remove_channel_from_agent_states(temp.path(), "old-channel").unwrap();
        assert_eq!(updated, 1);

        let state = manager.load().unwrap();
        assert!(
            !state
                .subscribed_channels
                .contains(&"old-channel".to_string())
        );
        assert_eq!(state.read_offsets.get("old-channel"), None);
        assert_eq!(state.last_read_ids.get("old-channel"), None);
        assert_eq!(state.last_read_times.get("old-channel"), None);
    }

    /// Regression test for bn-202k.
    ///
    /// `rename_channel_in_agent_states` and `remove_channel_from_agent_states`
    /// used to do `manager.load()` → mutate an in-memory copy → `manager.save()`
    /// — two separate lock acquisitions instead of one `update()` closure. A
    /// concurrent agent-state write landing in the gap between the load and
    /// the save (e.g. `rite inbox`'s `advance_read`/`mark_read`, or
    /// `subscribe`) was silently lost: the save writes back a state built
    /// from a stale snapshot taken *before* the concurrent write landed,
    /// clobbering it.
    ///
    /// This reproduces that exact shape directly against
    /// `AgentStateManager::load`/`save` — still public, and used elsewhere
    /// for tests and other non-atomic reads — interleaved with a real
    /// `advance_read` call standing in for "another process", rather than
    /// against a hand-reverted copy of the production functions. It then
    /// contrasts with the fix: performing the identical rename mutation
    /// inside `update`'s closure instead keeps the concurrent write, because
    /// the closure's `state` is read fresh under the same lock that then
    /// writes it back — it can never be built from a pre-concurrent-write
    /// snapshot, regardless of when the concurrent write lands relative to
    /// the call.
    ///
    /// Verified this discriminates: temporarily changed the "fixed shape"
    /// block below to use the same load-mutate-save sequence as the "old
    /// shape" block (i.e. pretending the fix had not been applied) and
    /// confirmed its assertion went RED (final offset landed on the stale
    /// 100, not 9000); reverted back to `update`.
    #[test]
    fn test_load_then_save_loses_concurrent_write_bn_202k() {
        // --- Old shape: load() -> mutate a copy -> save(). This is the
        // exact shape rename_channel_in_agent_states/
        // remove_channel_from_agent_states used to have. ---
        {
            let temp = TempDir::new().unwrap();
            let manager = AgentStateManager::new(temp.path(), "agent");
            manager.subscribe("old-name").unwrap();
            manager.set_read_offset("old-name", 100).unwrap();

            // Step 1: the rename's first step under the old shape — a plain
            // load(), taking a snapshot that will go stale.
            let mut snapshot = manager.load().unwrap();

            // Step 2: a concurrent write from "another process" (e.g. `rite
            // inbox --mark-read` advancing the same channel's cursor) lands
            // and completes in full, via the real manager API, before the
            // rename's save.
            manager
                .advance_read("old-name", 9000, Some("01CONCURRENT"), None, Utc::now())
                .unwrap();

            // Step 3: the rename's mutation, applied to the now-stale
            // snapshot from step 1, followed by the old shape's save.
            if let Some(offset) = snapshot.read_offsets.remove("old-name") {
                snapshot.read_offsets.insert("new-name".to_string(), offset);
            }
            manager.save(&snapshot).unwrap();

            let final_state = manager.load().unwrap();
            assert_eq!(
                final_state.read_offsets.get("new-name"),
                Some(&100),
                "sanity: the rename's own mutation should still have applied"
            );
            assert_ne!(
                final_state.read_offsets.get("new-name"),
                Some(&9000),
                "BUG: the old load-then-save shape must lose the concurrent \
                 advance_read write landing between the load and the save"
            );
        }

        // --- Fixed shape: the identical rename mutation, but inside
        // `update`'s closure — exactly what rename_channel_in_agent_states
        // does today. ---
        {
            let temp = TempDir::new().unwrap();
            let manager = AgentStateManager::new(temp.path(), "agent");
            manager.subscribe("old-name").unwrap();
            manager.set_read_offset("old-name", 100).unwrap();

            manager
                .advance_read("old-name", 9000, Some("01CONCURRENT"), None, Utc::now())
                .unwrap();

            manager
                .update(|state| {
                    if let Some(offset) = state.read_offsets.remove("old-name") {
                        state.read_offsets.insert("new-name".to_string(), offset);
                    }
                })
                .unwrap();

            let final_state = manager.load().unwrap();
            assert_eq!(
                final_state.read_offsets.get("new-name"),
                Some(&9000),
                "the update-based fix must keep the concurrent advance_read write"
            );
        }
    }

    /// Multi-thread stress test for bn-202k, mirroring
    /// `test_concurrent_agent_state_updates` above but exercising the real
    /// `rename_channel_in_agent_states` entry point instead of calling
    /// `update` directly. Several threads race `advance_read` against
    /// unrelated channels on the same agent's state file while another
    /// thread renames a different channel on that same file.
    ///
    /// Both paths now go through `update`'s single exclusive lock, so every
    /// write is guaranteed to land regardless of thread scheduling — this
    /// test's assertions hold unconditionally under the fix, so it is not
    /// flaky.
    ///
    /// Confirmed by mutation: temporarily reverted
    /// `rename_channel_in_agent_states` to the old load-then-save shape
    /// (with a 5ms sleep inserted between the load and the save to widen
    /// the window) and ran this test repeatedly — it failed intermittently
    /// (several times out of 15 runs) with a `chan-N lost a concurrent
    /// advance_read write` assertion, exactly as expected, since which
    /// write(s) land in the gap is timing-dependent. That confirms it's not
    /// suitable as *the* deterministic regression test — see
    /// `test_load_then_save_loses_concurrent_write_bn_202k` above for that —
    /// but does add real-concurrency confidence beyond the scripted
    /// version. Reverted back to `update` afterwards; this test passed
    /// every run once reverted.
    #[test]
    fn test_rename_channel_in_agent_states_survives_concurrent_advance_read() {
        let temp = TempDir::new().unwrap();
        let project_root = temp.path().to_path_buf();
        let manager = Arc::new(AgentStateManager::new(&project_root, "agent"));

        manager.subscribe("to-rename").unwrap();
        manager.set_read_offset("to-rename", 1).unwrap();

        const NUM_THREADS: usize = 8;
        const ADVANCES_PER_THREAD: usize = 25;

        let mut handles = Vec::new();
        for t in 0..NUM_THREADS {
            let manager = Arc::clone(&manager);
            let channel = format!("chan-{t}");
            handles.push(std::thread::spawn(move || {
                for i in 0..ADVANCES_PER_THREAD {
                    manager
                        .advance_read(&channel, (i + 1) as u64, None, None, Utc::now())
                        .unwrap();
                }
            }));
        }

        let rename_project_root = project_root.clone();
        handles.push(std::thread::spawn(move || {
            rename_channel_in_agent_states(&rename_project_root, "to-rename", "renamed").unwrap();
        }));

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        let final_state = manager.load().unwrap();

        // The rename must have landed.
        assert_eq!(final_state.read_offsets.get("renamed"), Some(&1));
        assert!(final_state.read_offsets.get("to-rename").is_none());

        // Every concurrent advance_read write must have landed too — none
        // silently dropped by an overlapping save.
        for t in 0..NUM_THREADS {
            let channel = format!("chan-{t}");
            assert_eq!(
                final_state.read_offsets.get(&channel).copied(),
                Some(ADVANCES_PER_THREAD as u64),
                "channel {channel} lost a concurrent advance_read write"
            );
        }
    }

    #[test]
    fn test_record_and_get_heartbeat() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        assert_eq!(manager.get_last_heartbeat().unwrap(), None);

        let recorded = manager.record_heartbeat_at(Utc::now()).unwrap();
        let loaded = manager.get_last_heartbeat().unwrap();
        assert_eq!(loaded, Some(recorded));
    }

    #[test]
    fn test_heartbeat_overwrites_previous() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        let first = manager.record_heartbeat_at(Utc::now()).unwrap();
        // Force a distinguishable second timestamp regardless of clock resolution.
        manager
            .update(|s| {
                s.last_heartbeat = Some(first + chrono::Duration::seconds(5));
            })
            .unwrap();

        let loaded = manager.get_last_heartbeat().unwrap().unwrap();
        assert!(loaded > first);
    }

    #[test]
    fn test_multiple_subscriptions() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("state.json");
        let manager = AgentStateManager::from_path(&path);

        // Subscribe to multiple channels
        manager.subscribe("general").unwrap();
        manager.subscribe("dev").unwrap();
        manager.subscribe("ops").unwrap();

        let channels = manager.get_subscribed_channels().unwrap();
        assert_eq!(channels.len(), 3);
        assert!(channels.contains(&"general".to_string()));
        assert!(channels.contains(&"dev".to_string()));
        assert!(channels.contains(&"ops".to_string()));
    }

    /// Property coverage for bn-8vog's monotone-advance contract.
    ///
    /// Kept as a deterministic manager-API interleaving (rather than real
    /// racing `rite` subprocesses): a two-process CLI race is what
    /// `test_advance_read_regression_two_overlapping_readers` demonstrates
    /// directly, but driving that through proptest's shrinker with real
    /// processes would be slow and flaky (process scheduling jitter, not
    /// the property under test, would decide most failures). Calling
    /// `AgentStateManager::advance_read` directly in an arbitrary order
    /// still exercises the exact production code path two overlapping CLI
    /// invocations would hit (each `advance_read` call is a full
    /// lock-read-compare-write cycle against the same on-disk file, exactly
    /// as it would be from separate processes) while staying fast and
    /// deterministic enough for the default `cargo test` case count.
    mod advance_read_props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(
                std::env::var("PROPTEST_CASES")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(64)
            ))]

            /// For any interleaving of `advance_read(offset)` calls against
            /// the same channel, the final stored offset is the max of the
            /// offsets passed in — never less, regardless of call order.
            #[test]
            fn final_cursor_is_max_of_all_advances(offsets in proptest::collection::vec(0u64..10_000, 1..30)) {
                let temp = TempDir::new().unwrap();
                let path = temp.path().join("state.json");
                let manager = AgentStateManager::from_path(&path);

                let expected_max = offsets.iter().copied().max().unwrap();

                for (i, offset) in offsets.iter().enumerate() {
                    manager.advance_read("general", *offset, Some(&format!("{:05}", i)), None, Utc::now()).unwrap();
                }

                let cursor = manager.get_read_cursor("general").unwrap();
                prop_assert_eq!(cursor.offset, expected_max);
            }

            /// Single-step contract: after `advance_read(to)`, the cursor is
            /// `>= ` both its pre-call value and `to`. The N-step property
            /// above follows from this by transitivity: each call in a
            /// sequence only ever holds or raises the offset, so the value
            /// after the last call is `>=` every offset seen along the way,
            /// i.e. the max.
            #[test]
            fn single_step_never_decreases(before in 0u64..10_000, to in 0u64..10_000) {
                let temp = TempDir::new().unwrap();
                let path = temp.path().join("state.json");
                let manager = AgentStateManager::from_path(&path);

                manager.advance_read("general", before, Some("00000"), None, Utc::now()).unwrap();
                manager.advance_read("general", to, Some("00001"), None, Utc::now()).unwrap();

                let cursor = manager.get_read_cursor("general").unwrap();
                prop_assert!(cursor.offset >= before);
                prop_assert!(cursor.offset >= to);
            }
        }
    }
}

/// Rename a channel in all agent state files.
///
/// This function scans all agent directories and updates any references to the old channel name
/// in their state files. It updates:
/// - Keys in `read_offsets` HashMap
/// - Keys in `last_read_ids` HashMap
/// - Keys in `last_read_times` HashMap
/// - Entries in `subscribed_channels` Vec
///
/// Returns the number of agent states that were updated.
pub fn rename_channel_in_agent_states(
    project_root: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<usize> {
    let agents_dir = project_root.join(".rite").join("agents");

    // If agents directory doesn't exist, no states to update
    if !agents_dir.exists() {
        return Ok(0);
    }

    let mut updated_count = 0;

    // Iterate through all agent directories
    let entries = std::fs::read_dir(&agents_dir)
        .with_context(|| format!("Failed to read agents directory: {}", agents_dir.display()))?;

    for entry in entries {
        let entry = entry.with_context(|| "Failed to read agent directory entry")?;
        let agent_path = entry.path();

        // Only process directories
        if !agent_path.is_dir() {
            continue;
        }

        let agent_name = match agent_path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name,
            None => continue,
        };

        let manager = AgentStateManager::new(project_root, agent_name);
        let mut changed = false;

        // Read, mutate, and write back under a single exclusive lock so a
        // concurrent agent-state write (advance_read/mark_read, subscribe,
        // ...) landing between a separate load() and save() can't be
        // silently overwritten (bn-202k).
        manager.update(|state| {
            // Update read_offsets
            if let Some(offset) = state.read_offsets.remove(old_name) {
                state.read_offsets.insert(new_name.to_string(), offset);
                changed = true;
            }

            // Update last_read_ids
            if let Some(last_id) = state.last_read_ids.remove(old_name) {
                state.last_read_ids.insert(new_name.to_string(), last_id);
                changed = true;
            }

            // Update last_read_times
            if let Some(last_time) = state.last_read_times.remove(old_name) {
                state
                    .last_read_times
                    .insert(new_name.to_string(), last_time);
                changed = true;
            }

            // Update subscribed_channels
            if let Some(pos) = state.subscribed_channels.iter().position(|c| c == old_name) {
                state.subscribed_channels[pos] = new_name.to_string();
                changed = true;
            }
        })?;

        if changed {
            updated_count += 1;
        }
    }

    Ok(updated_count)
}

/// Remove a channel from all agent state files.
///
/// This removes:
/// - Keys in `read_offsets`
/// - Keys in `last_read_ids`
/// - Keys in `last_read_times`
/// - Entries in `subscribed_channels`
///
/// Returns the number of agent states that were updated.
pub fn remove_channel_from_agent_states(project_root: &Path, channel: &str) -> Result<usize> {
    let agents_dir = project_root.join(".rite").join("agents");

    if !agents_dir.exists() {
        return Ok(0);
    }

    let mut updated_count = 0;
    let entries = std::fs::read_dir(&agents_dir)
        .with_context(|| format!("Failed to read agents directory: {}", agents_dir.display()))?;

    for entry in entries {
        let entry = entry.with_context(|| "Failed to read agent directory entry")?;
        let agent_path = entry.path();

        if !agent_path.is_dir() {
            continue;
        }

        let agent_name = match agent_path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name,
            None => continue,
        };

        let manager = AgentStateManager::new(project_root, agent_name);
        let mut changed = false;

        // Same single-lock read-modify-write as rename_channel_in_agent_states
        // above, for the same reason (bn-202k).
        manager.update(|state| {
            changed |= state.read_offsets.remove(channel).is_some();
            changed |= state.last_read_ids.remove(channel).is_some();
            changed |= state.last_read_times.remove(channel).is_some();

            let before_len = state.subscribed_channels.len();
            state.subscribed_channels.retain(|c| c != channel);
            changed |= state.subscribed_channels.len() != before_len;
        })?;

        if changed {
            updated_count += 1;
        }
    }

    Ok(updated_count)
}

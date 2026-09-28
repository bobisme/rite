use anyhow::{Context, Result};

use super::fts::SearchIndex;
use crate::core::message::{Message, MessageMeta};
use crate::core::project::Paths;
use crate::storage::jsonl::read_records_from_offset;

/// Syncs JSONL logs to the FTS index.
pub struct IndexSyncer {
    index: SearchIndex,
    /// Where the channel logs it indexes live. Held rather than read from
    /// `RITE_DATA_DIR` so two syncers over two data directories can run in
    /// one process (and one test binary) side by side.
    channels: std::path::PathBuf,
}

impl IndexSyncer {
    /// Open the index under `paths` over the channels under `paths`.
    pub fn new(paths: &Paths) -> Result<Self> {
        let idx_path = paths.index_path();
        let index = SearchIndex::open(&idx_path)
            .with_context(|| format!("Failed to open index at {}", idx_path.display()))?;

        Ok(Self {
            index,
            channels: paths.channels_dir(),
        })
    }

    /// Get a reference to the underlying index.
    pub fn index(&self) -> &SearchIndex {
        &self.index
    }

    /// Get a mutable reference to the underlying index.
    pub fn index_mut(&mut self) -> &mut SearchIndex {
        &mut self.index
    }

    /// Sync all channels incrementally.
    pub fn sync_all(&mut self) -> Result<SyncStats> {
        let channels = self.channels.clone();

        if !channels.exists() {
            return Ok(SyncStats::default());
        }

        let mut stats = SyncStats::default();

        for entry in std::fs::read_dir(&channels)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(channel) = path.file_stem().and_then(|s| s.to_str())
            {
                match self.sync_channel(channel) {
                    Ok(count) => {
                        stats.messages_indexed += count;
                        stats.channels_synced += 1;
                    }
                    Err(e) => {
                        stats.errors.push(format!("{}: {}", channel, e));
                    }
                }
            }
        }

        Ok(stats)
    }

    /// Sync a specific channel incrementally.
    ///
    /// When encountering tombstone records, deletes the original message from the
    /// FTS index rather than indexing the tombstone itself.
    pub fn sync_channel(&mut self, channel: &str) -> Result<usize> {
        let path = self.channels.join(format!("{}.jsonl", channel));

        if !path.exists() {
            return Ok(0);
        }

        let offset = self.index.get_sync_offset(channel)?;
        let (messages, new_offset): (Vec<Message>, u64) = read_records_from_offset(&path, offset)?;

        if messages.is_empty() {
            return Ok(0);
        }

        // Separate tombstones from regular messages
        let mut regular_messages = Vec::new();
        let mut deleted_ids = Vec::new();

        for msg in messages {
            if let Some(MessageMeta::Deleted { target_id, .. }) = &msg.meta {
                deleted_ids.push(target_id.to_string());
            } else {
                regular_messages.push(msg);
            }
        }

        // Index regular messages *before* applying deletions. A message and
        // its tombstone can land in the same batch (post, then delete,
        // before any sync ran) — deleting first is a no-op against an index
        // that has never seen the message, and the insert that follows
        // would resurrect exactly what the tombstone just buried. See
        // bn-3far: the model-based test that compares this against
        // `rebuild()` (which filters tombstones out before inserting
        // anything, so it never had this ordering problem) caught this with
        // its very first shrunk case: post an empty message, then delete it,
        // with nothing synced in between.
        let count = self.index.index_messages(&regular_messages)?;

        // Delete tombstoned messages from FTS index
        for id in &deleted_ids {
            self.index.delete_message(id)?;
        }

        self.index.set_sync_offset(channel, new_offset)?;

        Ok(count)
    }

    /// Rebuild the entire index from scratch.
    ///
    /// This performs a full rebuild:
    /// 1. Reads all messages from all JSONL files
    /// 2. Deduplicates by message ID (ULID)
    /// 3. Sorts by ULID (chronological order)
    /// 4. Clears existing FTS tables
    /// 5. Bulk inserts into FTS index using transactions
    pub fn rebuild(&mut self) -> Result<SyncStats> {
        use std::collections::HashMap;

        let channels = self.channels.clone();

        if !channels.exists() {
            return Ok(SyncStats::default());
        }

        let mut stats = SyncStats::default();
        let mut messages_by_id: HashMap<String, Message> = HashMap::new();

        // 1. Read all messages from all JSONL files
        for entry in std::fs::read_dir(&channels)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(channel) = path.file_stem().and_then(|s| s.to_str())
            {
                stats.channels_synced += 1;

                // Read all messages from this channel (with deletion filtering)
                match crate::core::message::read_messages(&path) {
                    Ok(messages) => {
                        // 2. Deduplicate by message ID
                        for msg in messages {
                            messages_by_id.insert(msg.id.to_string(), msg);
                        }
                    }
                    Err(e) => {
                        stats.errors.push(format!("{}: {}", channel, e));
                    }
                }
            }
        }

        // 3. Sort by ULID (chronological order)
        let mut messages: Vec<Message> = messages_by_id.into_values().collect();
        messages.sort_by_key(|m| m.id);

        // 4. Clear existing FTS tables
        self.index.clear()?;

        // 5. Bulk insert into FTS index
        let count = self.index.index_messages(&messages)?;
        stats.messages_indexed = count;

        // Update sync offsets to the end of each file
        for entry in std::fs::read_dir(&channels)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(channel) = path.file_stem().and_then(|s| s.to_str())
            {
                // Get the file size as the new offset
                let metadata = std::fs::metadata(&path)?;
                let offset = metadata.len();
                self.index.set_sync_offset(channel, offset)?;
            }
        }

        Ok(stats)
    }
}

/// Statistics from a sync operation.
#[derive(Debug, Default)]
pub struct SyncStats {
    pub channels_synced: usize,
    pub messages_indexed: usize,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    // Each test owns a temporary data directory and hands its `Paths` to the
    // syncer, so none of them touch `RITE_DATA_DIR` and they run in parallel.

    use super::*;
    use crate::core::message::{Message, MessageMeta};
    use crate::storage::jsonl::append_record;
    use chrono::Utc;
    use tempfile::TempDir;

    struct TestEnv {
        _dir: TempDir,
        paths: Paths,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let paths = Paths::new(dir.path());
            paths.ensure_data_dir().unwrap();
            Self { _dir: dir, paths }
        }

        fn write(&self, channel: &str, msg: &Message) {
            append_record(&self.paths.channel_path(channel), msg).unwrap();
        }

        fn syncer(&self) -> IndexSyncer {
            IndexSyncer::new(&self.paths).unwrap()
        }
    }

    /// The index is derived, so a rebuild has to land on the same reply edges
    /// the incremental path produced. If it does not, `rite index rebuild`
    /// becomes a way to lose threads.
    #[test]
    fn rebuild_reproduces_the_reply_edges_incremental_sync_built() {
        let env = TestEnv::new();

        let question = Message::new(
            "alice",
            "general",
            "who owns review 42?",
            Utc::now(),
            ulid::Ulid::new(),
        );
        let first = Message::new("bob", "general", "I do", Utc::now(), ulid::Ulid::new())
            .with_reply_to(question.id);
        let second = Message::new("carol", "general", "so do I", Utc::now(), ulid::Ulid::new())
            .with_reply_to(question.id);
        let nested = Message::new("dave", "general", "thanks", Utc::now(), ulid::Ulid::new())
            .with_reply_to(first.id);
        let unrelated = Message::new(
            "erin",
            "general",
            "different topic",
            Utc::now(),
            ulid::Ulid::new(),
        );
        let elsewhere = Message::new(
            "frank",
            "backend",
            "deploying",
            Utc::now(),
            ulid::Ulid::new(),
        )
        .with_reply_to(question.id);

        for msg in [&question, &first, &second, &nested, &unrelated] {
            env.write("general", msg);
        }
        env.write("backend", &elsewhere);

        let mut syncer = env.syncer();
        syncer.sync_all().unwrap();

        let parent = question.id.to_string();
        let incremental: Vec<String> = syncer
            .index()
            .replies_to(&parent)
            .unwrap()
            .into_iter()
            .map(|edge| edge.id)
            .collect();
        assert_eq!(incremental.len(), 3, "two here, one from #backend");
        let incremental_total = syncer.index().reply_edge_count().unwrap();
        assert_eq!(incremental_total, 4, "only replies take a row");

        syncer.rebuild().unwrap();

        let rebuilt: Vec<String> = syncer
            .index()
            .replies_to(&parent)
            .unwrap()
            .into_iter()
            .map(|edge| edge.id)
            .collect();
        assert_eq!(rebuilt, incremental, "rebuild must reproduce the edges");
        assert_eq!(
            syncer.index().reply_edge_count().unwrap(),
            incremental_total
        );

        // The reverse direction survives too.
        assert_eq!(
            syncer.index().parent_of(&nested.id.to_string()).unwrap(),
            Some(first.id.to_string())
        );
        assert_eq!(
            syncer.index().parent_of(&unrelated.id.to_string()).unwrap(),
            None
        );

        // And a second rebuild is idempotent, not additive.
        syncer.rebuild().unwrap();
        assert_eq!(
            syncer.index().reply_edge_count().unwrap(),
            incremental_total
        );
    }

    /// A rebuild reads through `read_messages`, which drops tombstoned
    /// records. The deleted message must take its own edge with it, and leave
    /// its children's edges alone so they stay dangling rather than promoted.
    #[test]
    fn rebuild_drops_edges_for_deleted_messages() {
        let env = TestEnv::new();

        let question = Message::new(
            "alice",
            "general",
            "question",
            Utc::now(),
            ulid::Ulid::new(),
        );
        let answer = Message::new("bob", "general", "answer", Utc::now(), ulid::Ulid::new())
            .with_reply_to(question.id);
        let nested = Message::new(
            "carol",
            "general",
            "follow-up",
            Utc::now(),
            ulid::Ulid::new(),
        )
        .with_reply_to(answer.id);
        for msg in [&question, &answer, &nested] {
            env.write("general", msg);
        }

        let mut syncer = env.syncer();
        syncer.sync_all().unwrap();
        assert_eq!(syncer.index().reply_edge_count().unwrap(), 2);

        // Tombstone the middle message.
        let tombstone = Message::new(
            "alice",
            "general",
            "[message deleted]",
            Utc::now(),
            ulid::Ulid::new(),
        )
        .with_meta(MessageMeta::Deleted {
            target_id: answer.id,
            deleted_by: "alice".to_string(),
            deleted_at: Utc::now(),
        });
        env.write("general", &tombstone);

        // Both paths must agree.
        syncer.sync_all().unwrap();
        let after_sync = (
            syncer
                .index()
                .reply_count(&question.id.to_string())
                .unwrap(),
            syncer.index().parent_of(&nested.id.to_string()).unwrap(),
        );

        syncer.rebuild().unwrap();
        let after_rebuild = (
            syncer
                .index()
                .reply_count(&question.id.to_string())
                .unwrap(),
            syncer.index().parent_of(&nested.id.to_string()).unwrap(),
        );

        assert_eq!(after_sync, after_rebuild);
        assert_eq!(after_rebuild.0, 0, "the deleted reply no longer answers");
        assert_eq!(
            after_rebuild.1,
            Some(answer.id.to_string()),
            "the child keeps its anchor and stays dangling"
        );
    }

    /// A channel that never uses threading must add nothing to the table.
    #[test]
    fn a_flat_channel_stores_no_reply_edges() {
        let env = TestEnv::new();

        for body in ["one", "two", "three"] {
            env.write(
                "general",
                &Message::new("alice", "general", body, Utc::now(), ulid::Ulid::new()),
            );
        }

        let mut syncer = env.syncer();
        syncer.sync_all().unwrap();
        assert_eq!(syncer.index().reply_edge_count().unwrap(), 0);

        syncer.rebuild().unwrap();
        assert_eq!(syncer.index().reply_edge_count().unwrap(), 0);
    }

    // ------------------------------------------------------------------
    // Model-based property test (bn-3far)
    //
    // The example tests above check specific, hand-picked histories. This
    // generalizes: a random sequence of channel operations (post, reply to
    // an existing/missing/deleted/self message, tombstone, sync_channel,
    // sync_all) is applied to real JSONL files under a temp data directory,
    // interleaved with syncs on one long-lived `IndexSyncer`. After every
    // sync, its index is compared against a *second*, freshly-rebuilt index
    // reading the same channel files. The two must always agree, or
    // `rite index rebuild` is not a safe way to recover from a stale index.
    // ------------------------------------------------------------------

    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;
    use ulid::Ulid;

    const CHANNELS: [&str; 3] = ["general", "backend", "random"];
    const AGENTS: [&str; 3] = ["alice", "bob", "carol"];

    /// How a generated post anchors itself, mirroring what `rite reply`
    /// (`src/cli/send.rs`) lets an agent do: reply to nothing, to a message
    /// that exists (possibly one later tombstoned), to an id nobody ever
    /// wrote (a typo, or a reply to a message from a channel this agent
    /// never fetched), or to itself.
    #[derive(Debug, Clone)]
    enum ReplyChoice {
        None,
        Existing(usize),
        Missing,
        SelfRef,
    }

    #[derive(Debug, Clone)]
    enum Op {
        /// Post a message, matching `Message::new(.., ulid::Ulid::new()).with_reply_to(..)` —
        /// the exact shape `src/cli/send.rs` writes.
        Post {
            channel: usize,
            agent: usize,
            body: String,
            reply: ReplyChoice,
        },
        /// Tombstone a previously-created record (message or, if picked
        /// twice, a prior tombstone — a real race between two `rite
        /// messages delete` calls on the same id can produce exactly this,
        /// since the "already deleted?" check and the append are not
        /// atomic). Written to the target's own channel with the tombstone
        /// shape from `src/cli/messages.rs::delete`.
        Delete {
            agent: usize,
            target: usize,
        },
        SyncChannel(usize),
        SyncAll,
    }

    fn reply_choice_strategy() -> impl Strategy<Value = ReplyChoice> {
        prop_oneof![
            3 => Just(ReplyChoice::None),
            3 => (0usize..64).prop_map(ReplyChoice::Existing),
            1 => Just(ReplyChoice::Missing),
            1 => Just(ReplyChoice::SelfRef),
        ]
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            5 => (
                0..CHANNELS.len(),
                0..AGENTS.len(),
                "[a-zA-Z0-9 ]{0,12}",
                reply_choice_strategy(),
            )
                .prop_map(|(channel, agent, body, reply)| Op::Post {
                    channel,
                    agent,
                    body,
                    reply,
                }),
            2 => (0..AGENTS.len(), 0usize..64)
                .prop_map(|(agent, target)| Op::Delete { agent, target }),
            2 => (0..CHANNELS.len()).prop_map(Op::SyncChannel),
            2 => Just(Op::SyncAll),
        ]
    }

    fn ops_strategy() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(op_strategy(), 1..24)
    }

    /// Default to a cheap case count for plain `cargo test`; `just verify`
    /// (and anyone else) can raise it with `PROPTEST_CASES`, same as the
    /// crate-wide convention.
    fn case_count() -> u32 {
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(32)
    }

    fn to_tc(e: anyhow::Error) -> TestCaseError {
        TestCaseError::fail(format!("{e:#}"))
    }

    /// Build a fresh `IndexSyncer` over a brand new sqlite file and rebuild
    /// it from whatever is currently on disk in `incremental`'s channels
    /// directory, then compare its tables against `incremental`'s.
    ///
    /// Constructing `IndexSyncer` directly (rather than via `new()`, which
    /// opens the data directory's one `index_path()`) is what lets this be a
    /// *second*, independent index over the *same* channel files.
    ///
    /// `channel`, when given, restricts the comparison to that one channel.
    /// `rebuild()` always processes every channel file, but a lone
    /// `sync_channel(x)` only catches `incremental` up on `x` — other
    /// channels it has written but not yet synced are expected to be
    /// (correctly) missing from `incremental` and present in the rebuild.
    /// That is a sync being behind, not a divergence, so an unscoped
    /// comparison right after a single-channel sync would be testing the
    /// wrong thing. A comparison after `sync_all()` needs no such scoping:
    /// every channel is caught up by then.
    fn assert_matches_fresh_rebuild(
        incremental: &mut IndexSyncer,
        channel: Option<&str>,
    ) -> Result<(), TestCaseError> {
        let rebuild_scratch = TempDir::new().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let index =
            SearchIndex::open(&rebuild_scratch.path().join("rebuild.sqlite")).map_err(to_tc)?;
        let mut rebuilt = IndexSyncer {
            index,
            channels: incremental.channels.clone(),
        };
        rebuilt.rebuild().map_err(to_tc)?;

        let inc_messages = incremental.index().dump_messages(channel).map_err(to_tc)?;
        let inc_edges = incremental
            .index()
            .dump_reply_edges(channel)
            .map_err(to_tc)?;
        let rebuilt_messages = rebuilt.index().dump_messages(channel).map_err(to_tc)?;
        let rebuilt_edges = rebuilt.index().dump_reply_edges(channel).map_err(to_tc)?;

        // `sync_state` (offsets + `last_sync`) is deliberately excluded from
        // this comparison:
        // - `offset` should coincide once both indexes are caught up (both
        //   land on the channel file's current length), but is not itself
        //   part of the derived content this bone is about — it is
        //   recovery bookkeeping, not search/thread data.
        // - `last_sync` is a wall-clock `Utc::now()` written at whichever
        //   moment each run happened to execute, so it is *never* expected
        //   to match between the two indexes.
        prop_assert_eq!(
            inc_messages,
            rebuilt_messages,
            "FTS content diverged from a fresh rebuild"
        );
        prop_assert_eq!(
            inc_edges,
            rebuilt_edges,
            "reply edges diverged from a fresh rebuild"
        );
        Ok(())
    }

    fn run_case(ops: &[Op]) -> Result<(), TestCaseError> {
        let env = TestEnv::new();

        // Every record ever appended (messages and tombstones alike), so
        // later ops can target one: (id, channel it was written to).
        let mut created: Vec<(Ulid, String)> = Vec::new();
        let mut incremental = IndexSyncer::new(&env.paths).map_err(to_tc)?;

        for op in ops {
            match op {
                Op::Post {
                    channel,
                    agent,
                    body,
                    reply,
                } => {
                    let ch = CHANNELS[channel % CHANNELS.len()];
                    let ag = AGENTS[agent % AGENTS.len()];
                    let mut msg = Message::new(ag, ch, body.clone(), Utc::now(), ulid::Ulid::new());

                    match reply {
                        ReplyChoice::None => {}
                        ReplyChoice::Existing(idx) => {
                            if !created.is_empty() {
                                let (target, _) = &created[idx % created.len()];
                                msg = msg.with_reply_to(*target);
                            }
                        }
                        ReplyChoice::Missing => {
                            msg = msg.with_reply_to(Ulid::new());
                        }
                        ReplyChoice::SelfRef => {
                            let id = msg.id;
                            msg = msg.with_reply_to(id);
                        }
                    }

                    append_record(&env.paths.channel_path(ch), &msg).map_err(to_tc)?;
                    created.push((msg.id, ch.to_string()));
                }
                Op::Delete { agent, target } => {
                    if created.is_empty() {
                        continue;
                    }
                    let ag = AGENTS[agent % AGENTS.len()];
                    let (target_id, ch) = created[target % created.len()].clone();
                    let tombstone = Message::new(
                        ag,
                        ch.as_str(),
                        "[message deleted]",
                        Utc::now(),
                        ulid::Ulid::new(),
                    )
                    .with_meta(MessageMeta::Deleted {
                        target_id,
                        deleted_by: ag.to_string(),
                        deleted_at: Utc::now(),
                    });
                    append_record(&env.paths.channel_path(&ch), &tombstone).map_err(to_tc)?;
                    created.push((tombstone.id, ch));
                }
                Op::SyncChannel(channel) => {
                    let ch = CHANNELS[channel % CHANNELS.len()];
                    incremental.sync_channel(ch).map_err(to_tc)?;
                    assert_matches_fresh_rebuild(&mut incremental, Some(ch))?;
                }
                Op::SyncAll => {
                    incremental.sync_all().map_err(to_tc)?;
                    assert_matches_fresh_rebuild(&mut incremental, None)?;
                }
            }
        }

        // Land on a synced state even when the last op wasn't a sync, so
        // every case ends with a comparison.
        incremental.sync_all().map_err(to_tc)?;
        assert_matches_fresh_rebuild(&mut incremental, None)
    }

    /// The property: after any sync, incremental and rebuilt indexes agree.
    #[test]
    fn incremental_sync_matches_rebuild_after_any_operation_sequence() {
        let config = ProptestConfig {
            cases: case_count(),
            ..ProptestConfig::default()
        };
        let mut runner = TestRunner::new(config);
        let result = runner.run(&ops_strategy(), |ops| run_case(&ops));
        if let Err(e) = result {
            panic!("{e}");
        }
    }
}

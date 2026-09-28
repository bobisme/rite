//! Following one channel file as it grows, and as sync rewrites it.
//!
//! `watch`, `wait`, the TUI, the Telegram bridge and `history --follow` each
//! tail a channel. They used to keep a raw byte offset and read what came
//! after it. That holds only while the file is append-only, and a data
//! directory shared through `rite sync` is not: a git merge (fast-forward or
//! not) can insert another host's lines *before* the offset. A raw offset
//! then skips the inserted messages, and, since the old offset now points
//! into the middle of some line, can start parsing mid-record or deliver a
//! shifted message twice (bn-10ov).
//!
//! [`ChannelFollower`] follows the model of `rite mentions` (see
//! `crate::cli::mentions`): its position is a
//! [`Continuation`](crate::storage::jsonl::Continuation), which the storage
//! layer resumes from only while the file still has exactly the prefix that
//! was consumed. Otherwise the file is read again from the start, and the set
//! of message ids already read is what keeps that re-read from delivering
//! anything twice. So after any rewrite, each message in the file is handed
//! on exactly once, in file order, including lines inserted mid-file.
//!
//! The price is that a pass reads the whole file to verify the prefix, and
//! the follower keeps every id it has read. A poll first compares the file's
//! identity, length and modification time with those seen before the last
//! read, and skips the read when none changed, so a follower that polls on a
//! timer (the Telegram bridge) pays for a read only when the file changed.
//! Appends always change the length and git replaces files (a new inode), so
//! the one change this can miss is an in-place rewrite to the same length
//! within the filesystem's timestamp granularity; the next change to the
//! file delivers it.

use std::collections::HashSet;
use std::path::Path;
use std::time::SystemTime;

use anyhow::Result;
use ulid::Ulid;

use crate::core::message::{Message, filter_deleted, read_messages_continuing};
use crate::storage::jsonl::Continuation;

/// What `stat` said about a file: enough to tell that it has not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

fn stat(path: &Path) -> Option<Stat> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(Stat {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// What one pass found: records in file order, where each one's line ends,
/// and whether the pass resumed from the previous position.
struct Pass {
    records: Vec<Message>,
    ends: Vec<u64>,
    resumed: bool,
}

/// A position in one channel file, and every message id read through it.
#[derive(Debug, Default)]
pub struct ChannelFollower {
    position: Option<Continuation>,
    seen: HashSet<Ulid>,
    /// The file as it was just before the last read, if that read happened.
    /// Equal on the next poll means nothing was written since.
    last_stat: Option<Stat>,
}

/// One poll of a channel.
#[derive(Debug)]
pub struct Polled {
    /// Messages not handed on before, in file order, with deletions applied.
    pub messages: Vec<Message>,
    /// Whether the read resumed from the previous position. `false` means the
    /// file was read again from its start (first read, or the file was
    /// rewritten or replaced).
    pub resumed: bool,
}

impl ChannelFollower {
    /// A follower that has read nothing: its first poll delivers every live
    /// message in the file. For a channel that appears after startup, so
    /// that its very first message is not missed.
    pub fn from_start() -> Self {
        Self::default()
    }

    /// Start at the end of `path`: everything in it now counts as read.
    /// Returns the live messages it holds, for context (`watch` shows the
    /// last few, the TUI the last hundred) — taken from the same read, so no
    /// message can fall between what is shown and where following starts. A
    /// missing file starts empty.
    pub fn at_end(path: &Path) -> Result<(Self, Vec<Message>)> {
        let mut follower = Self::default();
        let Some(read) = follower.read(path)? else {
            return Ok((follower, Vec::new()));
        };
        let live = filter_deleted(follower.remember(read.records));
        Ok((follower, live))
    }

    /// Start after the bytes `[0, offset)` of `path`, as a raw offset cursor
    /// from an earlier read left it: every record whose line ends at or
    /// before `offset` counts as read. Returns the live messages after it
    /// (the backlog), which are marked read too. A missing file starts
    /// empty.
    pub fn starting_at(path: &Path, offset: u64) -> Result<(Self, Vec<Message>)> {
        let mut follower = Self::default();
        let Some(read) = follower.read(path)? else {
            return Ok((follower, Vec::new()));
        };
        let mut backlog = Vec::new();
        for (msg, end) in read.records.into_iter().zip(read.ends) {
            if follower.seen.insert(msg.id) && end > offset {
                backlog.push(msg);
            }
        }
        Ok((follower, filter_deleted(backlog)))
    }

    /// Read what is new in `path`. After a rewrite (a sync merge that
    /// inserted lines, a file replaced by git), the file is read from its
    /// start and only messages not read before are returned. A file that is
    /// gone yields nothing; the ids read so far are kept, so a file that
    /// comes back replays nothing already handed on.
    pub fn poll(&mut self, path: &Path) -> Result<Polled> {
        let Some(read) = self.read(path)? else {
            return Ok(Polled {
                messages: Vec::new(),
                resumed: false,
            });
        };
        let resumed = read.resumed;
        let messages = filter_deleted(self.remember(read.records));
        Ok(Polled { messages, resumed })
    }

    /// One pass over `path` from the current position, or `None` when there
    /// is nothing to read: the file is gone, or unchanged since the last
    /// read (a skipped read reports as resumed with nothing new).
    fn read(&mut self, path: &Path) -> Result<Option<Pass>> {
        let before = stat(path);
        if before.is_none() {
            self.position = None;
            self.last_stat = None;
            return Ok(None);
        }
        if before == self.last_stat && self.position.is_some() {
            return Ok(Some(Pass {
                records: Vec::new(),
                ends: Vec::new(),
                resumed: true,
            }));
        }
        let read = match read_messages_continuing(path, self.position.as_ref()) {
            Ok(read) => read,
            // Removed between the stat and the open.
            Err(_) if !path.exists() => {
                self.position = None;
                self.last_stat = None;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.position = Some(read.position);
        self.last_stat = before;
        Ok(Some(Pass {
            records: read.records,
            ends: read.record_ends,
            resumed: read.resumed,
        }))
    }

    /// Record every id in `records` as read, and return the ones that were
    /// not. Tombstones and their targets are remembered like any record,
    /// before deletion is applied, as `crate::cli::mentions` does.
    fn remember(&mut self, records: Vec<Message>) -> Vec<Message> {
        records
            .into_iter()
            .filter(|m| self.seen.insert(m.id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::jsonl::append_record;
    use std::io::Write;

    fn msg(body: &str) -> Message {
        Message::new(
            "alice",
            "general",
            body,
            chrono::Utc::now(),
            ulid::Ulid::new(),
        )
    }

    fn line(m: &Message) -> String {
        format!("{}\n", serde_json::to_string(m).unwrap())
    }

    fn bodies(msgs: &[Message]) -> Vec<&str> {
        msgs.iter().map(|m| m.body.as_str()).collect()
    }

    /// Rewrite `path` in place with `content`, as a merge that keeps the
    /// inode would (git usually replaces the file; both must work).
    fn rewrite_in_place(path: &Path, content: &str) {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    /// Replace `path` with a new file holding `content`, as git checkout
    /// and merge do.
    fn replace(path: &Path, content: &str) {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, content).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    #[test]
    fn appends_are_delivered_once_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("general.jsonl");
        append_record(&path, &msg("old")).unwrap();
        let (mut f, live) = ChannelFollower::at_end(&path).unwrap();
        assert_eq!(bodies(&live), ["old"]);

        assert!(f.poll(&path).unwrap().messages.is_empty());
        append_record(&path, &msg("one")).unwrap();
        append_record(&path, &msg("two")).unwrap();
        let p = f.poll(&path).unwrap();
        assert!(p.resumed);
        assert_eq!(bodies(&p.messages), ["one", "two"]);
        assert!(f.poll(&path).unwrap().messages.is_empty());
    }

    /// bn-10ov: a sync merge inserts another host's lines *before* the
    /// follower's offset. They must be delivered, and nothing already
    /// delivered may come again, whether git rewrote the file in place or
    /// replaced it.
    #[test]
    fn lines_a_merge_inserts_mid_file_are_delivered_once() {
        for in_place in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("general.jsonl");
            let (a, b, c) = (msg("a"), msg("b"), msg("c"));
            std::fs::write(&path, line(&a) + &line(&b)).unwrap();
            let (mut f, _) = ChannelFollower::at_end(&path).unwrap();

            // The merged file: the remote's r1 and r2 land between a and b,
            // and this host's c is appended after.
            let (r1, r2) = (msg("remote-1"), msg("remote-2"));
            let merged = line(&a) + &line(&r1) + &line(&r2) + &line(&b) + &line(&c);
            if in_place {
                rewrite_in_place(&path, &merged);
            } else {
                replace(&path, &merged);
            }
            let p = f.poll(&path).unwrap();
            assert!(!p.resumed, "the prefix changed, so this is a re-read");
            assert_eq!(bodies(&p.messages), ["remote-1", "remote-2", "c"]);
            assert!(f.poll(&path).unwrap().messages.is_empty());

            // And following continues normally from there.
            append_record(&path, &msg("d")).unwrap();
            let p = f.poll(&path).unwrap();
            assert!(p.resumed);
            assert_eq!(bodies(&p.messages), ["d"]);
        }
    }

    #[test]
    fn starting_at_an_offset_delivers_the_backlog_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("general.jsonl");
        let (a, b) = (msg("a"), msg("b"));
        std::fs::write(&path, line(&a) + &line(&b)).unwrap();
        let offset = line(&a).len() as u64;
        let (mut f, backlog) = ChannelFollower::starting_at(&path, offset).unwrap();
        assert_eq!(bodies(&backlog), ["b"]);
        assert!(f.poll(&path).unwrap().messages.is_empty());

        // A merge inserting before the old offset is still caught.
        let r = msg("remote");
        replace(&path, &(line(&r) + &line(&a) + &line(&b)));
        assert_eq!(bodies(&f.poll(&path).unwrap().messages), ["remote"]);
    }

    #[test]
    fn a_torn_tail_is_delivered_once_it_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("general.jsonl");
        let (mut f, _) = ChannelFollower::at_end(&path).unwrap();
        let m = msg("torn");
        let full = line(&m);
        let (head, tail) = full.split_at(10);
        std::fs::write(&path, head).unwrap();
        assert!(f.poll(&path).unwrap().messages.is_empty());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tail.as_bytes())
            .unwrap();
        assert_eq!(bodies(&f.poll(&path).unwrap().messages), ["torn"]);
    }

    #[test]
    fn a_file_that_goes_and_comes_back_replays_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("general.jsonl");
        let a = msg("a");
        std::fs::write(&path, line(&a)).unwrap();
        let (mut f, _) = ChannelFollower::at_end(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(f.poll(&path).unwrap().messages.is_empty());
        let b = msg("b");
        std::fs::write(&path, line(&a) + &line(&b)).unwrap();
        assert_eq!(bodies(&f.poll(&path).unwrap().messages), ["b"]);
    }

    #[test]
    fn a_missing_file_starts_empty_and_is_read_from_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.jsonl");
        let (mut f, live) = ChannelFollower::at_end(&path).unwrap();
        assert!(live.is_empty());
        append_record(&path, &msg("first")).unwrap();
        assert_eq!(bodies(&f.poll(&path).unwrap().messages), ["first"]);
    }

    #[test]
    fn deletions_are_applied_and_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("general.jsonl");
        let (mut f, _) = ChannelFollower::at_end(&path).unwrap();
        let doomed = msg("doomed");
        let mut tombstone = msg("");
        tombstone.meta = Some(crate::core::message::MessageMeta::Deleted {
            target_id: doomed.id,
            deleted_by: "alice".to_string(),
            deleted_at: chrono::Utc::now(),
        });
        std::fs::write(&path, line(&doomed) + &line(&tombstone)).unwrap();
        assert!(f.poll(&path).unwrap().messages.is_empty());
        // A copy without the tombstone must not present the target as new.
        replace(&path, &line(&doomed));
        assert!(f.poll(&path).unwrap().messages.is_empty());
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        #[derive(Debug, Clone)]
        enum Op {
            /// Append `n` messages, as a local writer does.
            Append(u8),
            /// Insert `n` messages before line `at` (mod the line count),
            /// as a sync merge does; `in_place` rewrites the file's bytes
            /// rather than replacing the file.
            Insert {
                at: u8,
                n: u8,
                in_place: bool,
            },
            Poll,
        }

        fn arb_op() -> impl Strategy<Value = Op> {
            prop_oneof![
                3 => (1u8..3).prop_map(Op::Append),
                2 => (any::<u8>(), 1u8..3, any::<bool>())
                    .prop_map(|(at, n, in_place)| Op::Insert { at, n, in_place }),
                3 => Just(Op::Poll),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            /// Whatever mix of appends and mid-file inserts happens between
            /// polls, every message written after the follower started is
            /// delivered exactly once, nothing written before it is, and
            /// every delivered message was in the file when it was
            /// delivered.
            #[test]
            fn every_message_is_delivered_exactly_once(
                initial in 0u8..4,
                ops in proptest::collection::vec(arb_op(), 0..12),
            ) {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("general.jsonl");
                let mut lines: Vec<Message> = (0..initial).map(|i| msg(&format!("old{i}"))).collect();
                let render = |lines: &[Message]| lines.iter().map(line).collect::<String>();
                std::fs::write(&path, render(&lines)).unwrap();
                let (mut f, _) = ChannelFollower::at_end(&path).unwrap();
                let before: HashSet<Ulid> = lines.iter().map(|m| m.id).collect();

                let mut written = 0usize;
                let mut delivered: Vec<Ulid> = Vec::new();
                let mut poll = |f: &mut ChannelFollower, lines: &[Message], delivered: &mut Vec<Ulid>| {
                    let on_disk: HashSet<Ulid> = lines.iter().map(|m| m.id).collect();
                    for m in f.poll(&path).unwrap().messages {
                        assert!(on_disk.contains(&m.id), "delivered a message not in the file");
                        delivered.push(m.id);
                    }
                };
                for op in ops {
                    match op {
                        Op::Append(n) => {
                            for _ in 0..n {
                                let m = msg(&format!("new{written}"));
                                written += 1;
                                append_record(&path, &m).unwrap();
                                lines.push(m);
                            }
                        }
                        Op::Insert { at, n, in_place } => {
                            let at = at as usize % (lines.len() + 1);
                            for k in 0..n as usize {
                                let m = msg(&format!("remote{written}"));
                                written += 1;
                                lines.insert(at + k, m);
                            }
                            if in_place {
                                rewrite_in_place(&path, &render(&lines));
                            } else {
                                replace(&path, &render(&lines));
                            }
                        }
                        Op::Poll => poll(&mut f, &lines, &mut delivered),
                    }
                }
                poll(&mut f, &lines, &mut delivered);

                let unique: HashSet<Ulid> = delivered.iter().copied().collect();
                prop_assert_eq!(unique.len(), delivered.len(), "a message was delivered twice");
                let expected: HashSet<Ulid> =
                    lines.iter().map(|m| m.id).filter(|id| !before.contains(id)).collect();
                prop_assert_eq!(unique, expected);
                prop_assert_eq!(written, delivered.len());
            }
        }
    }
}

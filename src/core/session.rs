//! Live harness sessions: which agent is reachable in which running harness.
//!
//! An *attachment* binds one rite agent to one exact harness session (a
//! Claude Code or Codex session id). It is the fact the routing layer needs
//! and that nothing else records: registration says an agent exists,
//! presence says it ran a rite command recently, a claim says it is occupied.
//! None of them says "there is a live process that can take a message for
//! this agent, and this is its id".
//!
//! Attachments are host-local and append-only (`local/sessions.jsonl`). They
//! never sync: a session id only means something on the machine that hosts
//! the harness. The file's line order is the fold order — one host, one file,
//! one writer lock — so no separate sequence number is needed.
//!
//! Attaching stakes the ordinary `agent://<name>` claim, which is what the
//! deployed responder hooks already gate on. Detaching releases only the
//! claim that attachment staked. Both are recorded here so a detach for a
//! session that was never attached is a no-op instead of a guess: a harness
//! can emit a late SessionEnd for a placeholder thread a minute after the real
//! thread started, and that must not retire the real one.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ulid::Ulid;

use crate::core::hook::UnknownFields;
use crate::core::project::Paths;
use crate::core::wire::{self, ForwardCompatible};

/// How long an `attaching` record may stay uncommitted before any session
/// command treats it as an abandoned attach and retires it. An attach that
/// takes longer than this has crashed between its two appends.
pub const PENDING_TTL_SECS: i64 = 30;

/// How long an attachment whose latest event this build does not recognize
/// still reserves its identity, measured from that record's own `ts`.
///
/// The event was written by a newer rite and may mean "still live"
/// (`is_reserved` treats it that way — see the reasoning there), but
/// unconditionally forever is the bug this bounds: one record from a newer
/// build would otherwise lock `agent://<name>` for every older build
/// permanently, with no way back short of editing the log. That is the same
/// hazard `crate::core::claims`' "Held" section fixes for claims, by
/// honouring the claim's own `expires_at` even when its event is unknown. A
/// `SessionRecord` has no `expires_at` to read back, so this uses a fixed
/// window instead: `PENDING_TTL_SECS` (30s) is right for a crashed attach
/// but far too short to be a conservative guess about a session that is
/// merely between two known events, so this reuses the occupancy claim's
/// documented default lifetime instead (`notes/agent-sessions.md`; `rite
/// sessions reserve|attach|renew --ttl`, default 8h). A session still
/// within its default TTL is never mistaken for gone; one whose unknown
/// event is older than that eventually frees the identity rather than
/// blocking it forever.
pub const UNKNOWN_EVENT_WINDOW_SECS: i64 = 8 * 60 * 60;

/// The claim pattern that marks an agent identity as occupied.
pub fn occupancy_pattern(agent: &str) -> String {
    format!("agent://{agent}")
}

/// One event in an attachment's life. The latest record per
/// `attachment_id` is the attachment's current state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub ts: DateTime<Utc>,

    /// Immutable id of the attachment this record belongs to.
    pub attachment_id: Ulid,

    /// rite agent name.
    pub agent: String,

    /// Which harness hosts the session: `claude`, `codex`, or anything else.
    /// Informational.
    pub harness: String,

    /// The harness's own session id, verbatim.
    pub session: String,

    /// How text enters the session.
    pub kind: SessionKind,

    pub event: SessionEvent,

    /// The `agent://` claim this attachment staked, if it staked one. Absent
    /// when the claim was already held by the same agent, so detach releases
    /// nothing it did not take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<Ulid>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,

    /// For a successor created by `attach --replace`: the attachment it
    /// takes over from. Recorded so a crash after the claim changed hands but
    /// before the successor committed can be undone: reconciliation hands the
    /// claim back to this attachment instead of releasing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Ulid>,

    /// For a pending record: when the reservation lapses if it is never
    /// committed. Absent means `ts` plus [`PENDING_TTL_SECS`]. A launcher's
    /// `rite sessions reserve` sets a longer window because the harness it
    /// is about to start may take a while to report its session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_until: Option<DateTime<Utc>>,

    /// For a push-kind session: the *name* of the adapter `rite send` runs to
    /// deliver into it, resolved on the sending host against its own adapter
    /// table (`local/adapters.json`) or the built-in table. A record never
    /// carries a command: a recipient must not be able to choose what a
    /// sender's process executes. Absent means the harness's built-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,

    /// The pid of the harness process that hosts the session on this
    /// machine, as [`host_pid`] found it when the attachment was made. It
    /// binds the attachment to one live harness process: a channel server
    /// takes over a placeholder attachment only when both were made under
    /// the same harness process. Absent when it could not be determined,
    /// which forbids the takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,

    /// Session fields this build does not know, preserved across every
    /// rewrite of the record (`committed`, `detached`, `replacing` all read
    /// an existing record and append a modified copy). See
    /// `crate::core::hook::UnknownFields`, whose `Hook::extra` this mirrors.
    ///
    /// Keep this field last, and add new named fields *above* it, so a
    /// record with nothing unknown still serializes exactly as it did
    /// before.
    #[serde(flatten)]
    pub extra: UnknownFields,
}

/// The pid of the harness process this process runs under, on this
/// machine: `RITE_HOST_PID` when set (a launcher or a test that knows
/// better; anything unparseable means unknown, not a fallback), else the
/// nearest ancestor process whose name is `harness`, read from `/proc`.
/// `None` when there is no such ancestor or `/proc` cannot be read.
pub fn host_pid(harness: &str) -> Option<u32> {
    if let Ok(given) = std::env::var("RITE_HOST_PID") {
        return given.trim().parse().ok();
    }
    let wanted = harness.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let mut pid = std::process::id();
    for _ in 0..64 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid ...`; comm may contain spaces and parens,
        // so split after the last ')'.
        let rest = &stat[stat.rfind(')')? + 1..];
        let parent: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
        if parent <= 1 {
            return None;
        }
        let comm = std::fs::read_to_string(format!("/proc/{parent}/comm")).ok()?;
        if comm.trim().eq_ignore_ascii_case(&wanted) {
            return Some(parent);
        }
        pid = parent;
    }
    None
}

/// Host-configured push adapters by name. Each value is an argument vector
/// with the placeholders [`SessionRecord::push_command`] documents.
pub type AdapterTable = HashMap<String, Vec<String>>;

/// The adapters every host has without configuration.
pub fn builtin_adapters() -> AdapterTable {
    let mut t = HashMap::new();
    t.insert(
        "codex".to_string(),
        [
            "codex",
            "queue",
            "--thread",
            "{session}",
            "--message",
            "{rendered}",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    );
    t
}

impl SessionRecord {
    /// The pending record an attach writes first. It reserves the agent and
    /// session id under the sessions lock; it becomes live only once
    /// [`SessionRecord::committed`] follows it, after the claim exists.
    pub fn attaching(
        agent: impl Into<String>,
        harness: impl Into<String>,
        session: impl Into<String>,
        kind: SessionKind,
        claim_id: Ulid,
        now: DateTime<Utc>,
        attachment_id: Ulid,
    ) -> Self {
        Self {
            ts: now,
            attachment_id,
            agent: agent.into(),
            harness: harness.into(),
            session: session.into(),
            kind,
            event: SessionEvent::Attaching,
            claim_id: Some(claim_id),
            note: None,
            replaces: None,
            pending_until: None,
            adapter: None,
            host_pid: None,
            extra: UnknownFields::new(),
        }
    }

    /// Bind this attachment to the harness process that hosts it.
    pub fn with_host_pid(mut self, pid: Option<u32>) -> Self {
        self.host_pid = pid;
        self
    }

    /// Name the adapter that pushes into this session.
    pub fn with_adapter(mut self, name: Option<String>) -> Self {
        self.adapter = name.filter(|n| !n.is_empty());
        self
    }

    /// The adapter name this session resolves to: the record's, else the
    /// harness name.
    pub fn adapter_name(&self) -> String {
        self.adapter
            .clone()
            .unwrap_or_else(|| self.harness.to_ascii_lowercase())
    }

    /// The command that pushes one message into this session, as an argument
    /// vector with placeholders: `{id}`, `{channel}`, `{from}`, `{reply_target}`,
    /// `{route}`, `{session}`, `{body}`, and `{rendered}` (the full envelope).
    /// Resolved against the sending host's `adapters` table, then the
    /// built-ins. `None` means this session cannot be pushed into: a stream
    /// session, or an adapter this host does not have.
    pub fn push_command(&self, adapters: &AdapterTable) -> Option<Vec<String>> {
        if self.kind != SessionKind::Push {
            return None;
        }
        let name = self.adapter_name();
        adapters
            .get(&name)
            .cloned()
            .or_else(|| builtin_adapters().remove(&name))
    }

    /// Give this reservation an explicit window instead of the default.
    pub fn with_pending_window(mut self, secs: i64) -> Self {
        self.pending_until = Some(self.ts + chrono::Duration::seconds(secs));
        self
    }

    /// The commit record for a reservation made before the session id was
    /// known (`rite sessions reserve`), binding it now.
    pub fn committed_with_session(&self, session: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self {
            session: session.into(),
            ..self.committed(now)
        }
    }

    /// Mark this reservation as a takeover of `old`.
    pub fn replacing(mut self, old: Ulid) -> Self {
        self.replaces = Some(old);
        self
    }

    /// A record that is live from the start. Tests and callers that already
    /// hold occupancy use it; `attach` goes through [`Self::attaching`].
    pub fn attached(
        agent: impl Into<String>,
        harness: impl Into<String>,
        session: impl Into<String>,
        kind: SessionKind,
        claim_id: Option<Ulid>,
        now: DateTime<Utc>,
        attachment_id: Ulid,
    ) -> Self {
        Self {
            ts: now,
            attachment_id,
            agent: agent.into(),
            harness: harness.into(),
            session: session.into(),
            kind,
            event: SessionEvent::Attached,
            claim_id,
            note: None,
            replaces: None,
            pending_until: None,
            adapter: None,
            host_pid: None,
            extra: UnknownFields::new(),
        }
    }

    /// The commit record for a pending attach.
    pub fn committed(&self, now: DateTime<Utc>) -> Self {
        Self {
            ts: now,
            event: SessionEvent::Attached,
            note: None,
            ..self.clone()
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.event, SessionEvent::Attaching)
    }

    /// Pending or attached: either reserves the agent and the session id.
    /// Pending, attached, or an unknown event within its window. An unknown
    /// latest event was written by a newer rite and may mean "still live",
    /// so it reserves the identity for a while rather than not at all:
    /// failing open here would let an older binary attach or spawn a second
    /// agent beside a live session after an upgrade. It does not reserve
    /// forever, though — see [`UNKNOWN_EVENT_WINDOW_SECS`].
    pub fn is_reserved(&self, now: DateTime<Utc>) -> bool {
        self.is_pending() || self.is_attached() || self.is_unknown_and_live(now)
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self.event, SessionEvent::Unknown(_))
    }

    /// An unknown latest event, and still inside
    /// [`UNKNOWN_EVENT_WINDOW_SECS`] of its own `ts`. See [`Self::is_reserved`]
    /// and the constant's docs for why this is bounded at all.
    pub fn is_unknown_and_live(&self, now: DateTime<Utc>) -> bool {
        self.is_unknown() && now <= self.ts + chrono::Duration::seconds(UNKNOWN_EVENT_WINDOW_SECS)
    }

    /// A pending record older than [`PENDING_TTL_SECS`]: its attach crashed
    /// between the two appends.
    pub fn is_abandoned(&self, now: DateTime<Utc>) -> bool {
        if !self.is_pending() {
            return false;
        }
        let until = self
            .pending_until
            .unwrap_or_else(|| self.ts + chrono::Duration::seconds(PENDING_TTL_SECS));
        now > until
    }

    /// The detach record for this attachment.
    pub fn detached(&self, note: Option<String>, now: DateTime<Utc>) -> Self {
        Self {
            ts: now,
            event: SessionEvent::Detached,
            note,
            ..self.clone()
        }
    }

    pub fn is_attached(&self) -> bool {
        matches!(self.event, SessionEvent::Attached)
    }
}

/// How a message gets into the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionKind {
    /// A local adapter runs a command for the exact session (Codex: `codex queue`).
    Push,
    /// A connected adapter writes harness notifications (Claude channel server).
    Stream,
    /// Nothing attached; a finishing-turn hook takes pending work.
    Pull,
    /// A kind written by a newer rite, kept verbatim.
    #[serde(untagged)]
    Unknown(Value),
}

impl SessionKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "push" => Some(Self::Push),
            "stream" => Some(Self::Stream),
            "pull" => Some(Self::Pull),
            _ => None,
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            Self::Push => "push".to_string(),
            Self::Stream => "stream".to_string(),
            Self::Pull => "pull".to_string(),
            Self::Unknown(v) => v.as_str().unwrap_or("unknown").to_string(),
        }
    }
}

impl ForwardCompatible for SessionKind {
    const WIRE_NAME: &'static str = "session kind";
    const KNOWN_TAGS: &'static [&'static str] = &["push", "stream", "pull"];

    fn tag(value: &Value) -> Option<&str> {
        wire::external_tag(value)
    }

    fn parse_known(value: &Value) -> Result<Self, serde_json::Error> {
        SessionKind::deserialize(value)
    }

    fn unknown(value: Value) -> Self {
        SessionKind::Unknown(value)
    }

    fn is_unknown(&self) -> bool {
        matches!(self, SessionKind::Unknown(_))
    }
}

impl Serialize for SessionKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionKind::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for SessionKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        wire::deserialize(deserializer)
    }
}

/// Why a [`SessionRecord`] was written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionEvent {
    /// Reserved, claim not yet staked. Not live.
    Attaching,
    Attached,
    Detached,
    /// An event written by a newer rite, kept verbatim. Not treated as
    /// attached: an unknown event must not keep an identity occupied.
    #[serde(untagged)]
    Unknown(Value),
}

impl ForwardCompatible for SessionEvent {
    const WIRE_NAME: &'static str = "session event";
    const KNOWN_TAGS: &'static [&'static str] = &["attaching", "attached", "detached"];

    fn tag(value: &Value) -> Option<&str> {
        wire::external_tag(value)
    }

    fn parse_known(value: &Value) -> Result<Self, serde_json::Error> {
        SessionEvent::deserialize(value)
    }

    fn unknown(value: Value) -> Self {
        SessionEvent::Unknown(value)
    }

    fn is_unknown(&self) -> bool {
        matches!(self, SessionEvent::Unknown(_))
    }
}

impl Serialize for SessionEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionEvent::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for SessionEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        wire::deserialize(deserializer)
    }
}

/// Whether `agent` has a reservation that lapsed without being bound. Such a
/// record still owns an `agent://` claim with a much longer TTL; hook
/// admission reconciles it before deciding, so a crashed launcher does not
/// block a responder for hours.
pub fn has_abandoned(paths: &Paths, agent: &str, now: DateTime<Utc>) -> bool {
    use crate::storage::jsonl::read_records_reporting;
    let path = paths.sessions_path();
    if !path.exists() {
        return false;
    }
    match read_records_reporting::<SessionRecord>(&path) {
        Ok((records, issues)) if issues.is_empty() => fold(&records)
            .iter()
            .any(|r| r.agent.eq_ignore_ascii_case(agent) && r.is_abandoned(now)),
        _ => false,
    }
}

/// Whether `agent` is reserved by a live or pending attachment on this host.
///
/// Used by hook admission so a responder does not cold-spawn beside a
/// session that is between its reservation and its claim. Fails closed: a
/// session log this build cannot read cleanly counts as reserved, because
/// spawning beside a possibly live session is the worse error.
pub fn agent_is_reserved(paths: &Paths, agent: &str, now: DateTime<Utc>) -> bool {
    use crate::storage::jsonl::read_records_reporting;
    let path = paths.sessions_path();
    if !path.exists() {
        return false;
    }
    match read_records_reporting::<SessionRecord>(&path) {
        Ok((records, issues)) if issues.is_empty() => {
            !reserved_for_agent(&fold(&records), agent, now).is_empty()
        }
        _ => true,
    }
}

/// Fold the log into current state: the latest record per attachment, in
/// first-seen order.
pub fn fold(records: &[SessionRecord]) -> Vec<SessionRecord> {
    let mut order: Vec<Ulid> = Vec::new();
    let mut latest: HashMap<Ulid, SessionRecord> = HashMap::new();
    for record in records {
        if !latest.contains_key(&record.attachment_id) {
            order.push(record.attachment_id);
        }
        latest.insert(record.attachment_id, record.clone());
    }
    order
        .into_iter()
        .filter_map(|id| latest.remove(&id))
        .collect()
}

/// The live attachment for an agent, if any. During a replace two are
/// briefly live; the newest wins.
pub fn active_for_agent<'a>(state: &'a [SessionRecord], agent: &str) -> Option<&'a SessionRecord> {
    state
        .iter()
        .filter(|r| r.is_attached() && r.agent.eq_ignore_ascii_case(agent))
        .max_by_key(|r| (r.ts, r.attachment_id))
}

/// Every record that reserves this agent: live, pending and not yet
/// abandoned, or an unknown latest event within its window (see
/// [`UNKNOWN_EVENT_WINDOW_SECS`]).
pub fn reserved_for_agent<'a>(
    state: &'a [SessionRecord],
    agent: &str,
    now: DateTime<Utc>,
) -> Vec<&'a SessionRecord> {
    state
        .iter()
        .filter(|r| r.agent.eq_ignore_ascii_case(agent))
        .filter(|r| {
            r.is_attached()
                || r.is_unknown_and_live(now)
                || (r.is_pending() && !r.is_abandoned(now))
        })
        .collect()
}

/// The live attachment for a harness session id, if any.
pub fn active_for_session<'a>(
    state: &'a [SessionRecord],
    session: &str,
) -> Option<&'a SessionRecord> {
    if session.is_empty() {
        return None;
    }
    state
        .iter()
        .find(|r| r.is_attached() && r.session == session)
}

/// The record reserving a session id, live, pending, or an unknown latest
/// event within its window (see [`UNKNOWN_EVENT_WINDOW_SECS`]), if any.
pub fn reserved_for_session<'a>(
    state: &'a [SessionRecord],
    session: &str,
    now: DateTime<Utc>,
) -> Option<&'a SessionRecord> {
    if session.is_empty() {
        return None;
    }
    state.iter().find(|r| {
        r.session == session
            && (r.is_attached()
                || r.is_unknown_and_live(now)
                || (r.is_pending() && !r.is_abandoned(now)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_pid_env_wins_and_unparseable_means_unknown() {
        // Env is process-global: run the cases in one test, restoring after.
        let saved = std::env::var("RITE_HOST_PID").ok();
        // SAFETY: single-threaded within this test; restored below.
        unsafe { std::env::set_var("RITE_HOST_PID", "4242") };
        assert_eq!(host_pid("claude"), Some(4242));
        unsafe { std::env::set_var("RITE_HOST_PID", "none") };
        assert_eq!(host_pid("claude"), None);
        unsafe { std::env::set_var("RITE_HOST_PID", "") };
        assert_eq!(host_pid("claude"), None);
        match saved {
            Some(v) => unsafe { std::env::set_var("RITE_HOST_PID", v) },
            None => unsafe { std::env::remove_var("RITE_HOST_PID") },
        }
    }

    #[test]
    fn roundtrip() {
        let r = SessionRecord::attached(
            "rite-dev",
            "codex",
            "01a0a711",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let json = serde_json::to_string(&r).unwrap();
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.attachment_id, r.attachment_id);
        assert_eq!(back.kind, SessionKind::Push);
        assert!(back.is_attached());
        assert!(json.contains("\"kind\":\"push\""));
        assert!(json.contains("\"event\":\"attached\""));
    }

    #[test]
    fn unknown_kind_and_event_are_preserved_not_fatal() {
        let json = r#"{"ts":"2026-09-15T18:02:11Z","attachment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"a","harness":"codex","session":"s","kind":"teleport","event":"suspended"}"#;
        let r: SessionRecord = serde_json::from_str(json).unwrap();
        assert!(matches!(r.kind, SessionKind::Unknown(_)));
        assert!(matches!(r.event, SessionEvent::Unknown(_)));
        assert!(
            !r.is_attached(),
            "an unknown event must not count as attached"
        );
        let out = serde_json::to_string(&r).unwrap();
        assert!(out.contains("\"kind\":\"teleport\""));
        assert!(out.contains("\"event\":\"suspended\""));
    }

    #[test]
    fn fold_keeps_latest_per_attachment_in_first_seen_order() {
        let a = SessionRecord::attached(
            "a",
            "codex",
            "s-a",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let b = SessionRecord::attached(
            "b",
            "claude",
            "s-b",
            SessionKind::Stream,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let a_done = a.detached(None, Utc::now());
        let state = fold(&[a.clone(), b.clone(), a_done]);
        assert_eq!(state.len(), 2);
        assert_eq!(state[0].attachment_id, a.attachment_id);
        assert!(!state[0].is_attached());
        assert!(state[1].is_attached());
        assert!(active_for_agent(&state, "a").is_none());
        assert_eq!(active_for_agent(&state, "B").unwrap().session, "s-b");
        assert_eq!(active_for_session(&state, "s-b").unwrap().agent, "b");
        assert!(active_for_session(&state, "s-a").is_none());
    }

    #[test]
    fn pending_reserves_but_is_not_live_until_committed() {
        let p = SessionRecord::attaching(
            "a",
            "codex",
            "s",
            SessionKind::Push,
            Ulid::new(),
            Utc::now(),
            ulid::Ulid::new(),
        );
        let now = Utc::now();
        assert!(p.is_pending() && p.is_reserved(now) && !p.is_attached() && !p.is_abandoned(now));
        let state = fold(&[p.clone()]);
        assert!(active_for_agent(&state, "a").is_none());
        assert_eq!(reserved_for_agent(&state, "a", now).len(), 1);
        assert!(reserved_for_session(&state, "s", now).is_some());
        let state = fold(&[p.clone(), p.committed(Utc::now())]);
        assert!(active_for_agent(&state, "a").is_some());
        let mut old = p.clone();
        old.ts = now - chrono::Duration::seconds(PENDING_TTL_SECS + 1);
        assert!(old.is_abandoned(now));
        assert!(reserved_for_agent(&fold(&[old]), "a", now).is_empty());
    }

    /// An unknown latest event reserves the identity while it is inside
    /// [`UNKNOWN_EVENT_WINDOW_SECS`] of its own `ts`. This is the case
    /// `is_reserved` treats as "may still be live" — see its docs.
    #[test]
    fn an_unknown_latest_event_reserves_the_identity_within_its_window() {
        let a = SessionRecord::attached(
            "a",
            "codex",
            "s",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let now = Utc::now();
        let ts = now - chrono::Duration::seconds(UNKNOWN_EVENT_WINDOW_SECS - 5);
        let json = format!(
            r#"{{"ts":"{}","attachment_id":"{}","agent":"a","harness":"codex","session":"s","kind":"push","event":"suspended"}}"#,
            ts.to_rfc3339(),
            a.attachment_id
        );
        let newer: SessionRecord = serde_json::from_str(&json).unwrap();
        let state = fold(&[a, newer]);
        assert!(state[0].is_unknown() && state[0].is_reserved(now) && !state[0].is_attached());
        assert_eq!(reserved_for_agent(&state, "a", now).len(), 1);
        assert!(reserved_for_session(&state, "s", now).is_some());
        assert!(
            active_for_agent(&state, "a").is_none(),
            "not live, but not free either"
        );
    }

    /// Regression for the bug this bounds (bn-285q): before
    /// `UNKNOWN_EVENT_WINDOW_SECS` existed, an unknown latest event reserved
    /// its identity forever, no matter how old. Reverting the bound (making
    /// `is_unknown_and_live` return `self.is_unknown()` unconditionally)
    /// makes this test fail.
    #[test]
    fn an_unknown_latest_event_stops_reserving_after_its_window() {
        let a = SessionRecord::attached(
            "a",
            "codex",
            "s",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let now = Utc::now();
        let ts = now - chrono::Duration::seconds(UNKNOWN_EVENT_WINDOW_SECS + 5);
        let json = format!(
            r#"{{"ts":"{}","attachment_id":"{}","agent":"a","harness":"codex","session":"s","kind":"push","event":"suspended"}}"#,
            ts.to_rfc3339(),
            a.attachment_id
        );
        let newer: SessionRecord = serde_json::from_str(&json).unwrap();
        let state = fold(&[a, newer]);
        assert!(state[0].is_unknown());
        assert!(
            !state[0].is_reserved(now),
            "an unknown event older than its window must not reserve the identity forever"
        );
        assert!(reserved_for_agent(&state, "a", now).is_empty());
        assert!(reserved_for_session(&state, "s", now).is_none());
    }

    #[test]
    fn push_command_resolves_names_on_the_sending_host() {
        let none = AdapterTable::new();
        let codex = SessionRecord::attached(
            "a",
            "codex",
            "s",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        assert_eq!(codex.push_command(&none).unwrap()[0], "codex");
        let named = SessionRecord::attached(
            "a",
            "codex",
            "s",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        )
        .with_adapter(Some("mine".into()));
        assert!(named.push_command(&none).is_none(), "unknown on this host");
        let mut table = AdapterTable::new();
        table.insert("mine".into(), vec!["my-push".into(), "{rendered}".into()]);
        assert_eq!(named.push_command(&table).unwrap()[0], "my-push");
        let unknown = SessionRecord::attached(
            "a",
            "tmux",
            "s",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        assert!(unknown.push_command(&none).is_none());
        let stream = SessionRecord::attached(
            "a",
            "codex",
            "s",
            SessionKind::Stream,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        assert!(stream.push_command(&table).is_none());
        let json = serde_json::to_string(&named).unwrap();
        assert!(!json.contains("my-push"), "records never carry a command");
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.adapter.as_deref(), Some("mine"));
    }

    #[test]
    fn known_tags_match_variants() {
        for tag in SessionKind::KNOWN_TAGS {
            assert!(SessionKind::parse(tag).is_some(), "{tag}");
        }
        assert_eq!(SessionKind::parse("push").unwrap().as_str(), "push");
    }

    #[test]
    fn empty_session_id_is_never_reserved_even_if_stored() {
        // Nothing constructs a record this way today, but nothing stops one
        // arriving with an empty `session` either (a mangled adapter, a
        // future field default). The guard in `reserved_for_session` and
        // `active_for_session` must hold regardless.
        let r = SessionRecord::attached(
            "a",
            "codex",
            "",
            SessionKind::Push,
            None,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let state = fold(&[r]);
        assert!(reserved_for_session(&state, "", Utc::now()).is_none());
        assert!(active_for_session(&state, "").is_none());
    }

    /// A field this build has never heard of must survive `committed` and
    /// `detached` — both read an existing record and append a modified copy,
    /// exactly the rewrite that dropped a field before `Hook::extra` existed
    /// (bn-14o5). `SessionRecord::extra` gives attachments the same
    /// guarantee.
    #[test]
    fn unknown_field_survives_commit_and_detach() {
        let json = r#"{"ts":"2026-01-01T00:00:00Z","attachment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"a","harness":"codex","session":"s","kind":"push","event":"attaching","steer_mode":"inject"}"#;
        let pending: SessionRecord =
            serde_json::from_str(json).expect("unknown field must not fail the parse");
        assert_eq!(
            pending.extra.get("steer_mode").unwrap(),
            "inject",
            "unknown field must be captured"
        );

        for rewritten in [
            pending.committed(Utc::now()),
            pending.detached(None, Utc::now()),
        ] {
            let value = serde_json::to_value(&rewritten).unwrap();
            assert_eq!(
                value["steer_mode"], "inject",
                "an unknown field must survive the rewrite: {value}"
            );
            assert!(
                value.get("extra").is_none(),
                "the catch-all must flatten, never appear as a key: {value}"
            );
        }
    }
}

/// Property tests over randomly generated session logs.
///
/// `SessionRecord` fields are set directly (they are all `pub`) so the
/// generator has full control without going through the constructors, which
/// bake in choices (e.g. `attached` always writes `SessionEvent::Attached`)
/// that would narrow what gets covered here.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::collection::vec as pvec;
    use proptest::prelude::*;

    /// Small pool of attachment ids, shared across generated records so a
    /// vector of them actually contains repeats for `fold` to collapse.
    const ATTACHMENT_POOL: usize = 5;

    fn attachment_id_for(i: usize) -> Ulid {
        Ulid::from_parts(1_700_000_000_000 + i as u64, i as u128)
    }

    const AGENTS: &[&str] = &["alice", "bob-agent", "zeta9"];

    /// Re-case an ASCII string byte by byte, one mask bit per byte (cycling
    /// through the mask's 32 bits for longer strings). Used to prove agent
    /// matching does not care how either side spelled the name.
    fn recase(s: &str, mask: u32) -> String {
        s.bytes()
            .enumerate()
            .map(|(i, b)| {
                if b.is_ascii_alphabetic() && (mask >> (i % 32)) & 1 == 1 {
                    b.to_ascii_uppercase()
                } else {
                    b.to_ascii_lowercase()
                }
            })
            .map(|b| b as char)
            .collect()
    }

    fn arb_kind() -> impl Strategy<Value = SessionKind> {
        prop_oneof![
            Just(SessionKind::Push),
            Just(SessionKind::Stream),
            Just(SessionKind::Pull),
        ]
    }

    fn arb_event() -> impl Strategy<Value = SessionEvent> {
        prop_oneof![
            3 => Just(SessionEvent::Attaching),
            3 => Just(SessionEvent::Attached),
            3 => Just(SessionEvent::Detached),
            // An event a newer rite wrote and this build does not
            // recognize: reserves the identity/session but never counts as
            // attached, and only within its window (see `arb_ts_offset`).
            // Without this arm the generator never exercises `is_unknown()`,
            // so a bug that dropped it from a `reserved_*` predicate would
            // pass unnoticed (found via mutation testing).
            1 => Just(SessionEvent::Unknown(serde_json::json!("suspended"))),
        ]
    }

    /// How far in the past (seconds) a generated record's `ts` sits, spanning
    /// well inside and well outside `UNKNOWN_EVENT_WINDOW_SECS` so property
    /// tests exercise both sides of the bound in `is_unknown_and_live`, not
    /// just the "just now" case a plain `Utc::now()` would always hit.
    fn arb_ts_offset() -> impl Strategy<Value = i64> {
        0..(2 * UNKNOWN_EVENT_WINDOW_SECS)
    }

    fn arb_record() -> impl Strategy<Value = SessionRecord> {
        (
            0..ATTACHMENT_POOL,
            0..AGENTS.len(),
            any::<u32>(),
            "[a-z]{1,6}",
            "[a-z0-9]{1,8}",
            arb_kind(),
            arb_event(),
            arb_ts_offset(),
        )
            .prop_map(
                |(att, agent_idx, mask, harness, session, kind, event, ts_offset)| SessionRecord {
                    ts: Utc::now() - chrono::Duration::seconds(ts_offset),
                    attachment_id: attachment_id_for(att),
                    agent: recase(AGENTS[agent_idx], mask),
                    harness,
                    session,
                    kind,
                    event,
                    claim_id: None,
                    note: None,
                    replaces: None,
                    pending_until: None,
                    adapter: None,
                    host_pid: None,
                    extra: UnknownFields::new(),
                },
            )
    }

    fn arb_records() -> impl Strategy<Value = Vec<SessionRecord>> {
        pvec(arb_record(), 0..24)
    }

    /// Field-by-field equality. `SessionRecord` has no `PartialEq` (its
    /// `Unknown` variants hold raw `Value`s that do implement it, but the
    /// derive was never added to the outer struct), so tests compare this
    /// way instead of deriving one just for test code to use.
    fn same_record(a: &SessionRecord, b: &SessionRecord) -> bool {
        a.ts == b.ts
            && a.attachment_id == b.attachment_id
            && a.agent == b.agent
            && a.harness == b.harness
            && a.session == b.session
            && a.kind == b.kind
            && a.event == b.event
            && a.claim_id == b.claim_id
            && a.note == b.note
            && a.replaces == b.replaces
            && a.pending_until == b.pending_until
            && a.host_pid == b.host_pid
            && a.extra == b.extra
    }

    fn same_records(a: &[SessionRecord], b: &[SessionRecord]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_record(x, y))
    }

    /// Independent reference for `fold`: last record per attachment id, in
    /// first-seen order. Tracks the winning *index* per id rather than
    /// cloning into a running map on every record, so it is not just `fold`
    /// retyped.
    fn reference_fold(records: &[SessionRecord]) -> Vec<SessionRecord> {
        let mut order: Vec<Ulid> = Vec::new();
        let mut winner: HashMap<Ulid, usize> = HashMap::new();
        for (i, r) in records.iter().enumerate() {
            if !winner.contains_key(&r.attachment_id) {
                order.push(r.attachment_id);
            }
            winner.insert(r.attachment_id, i);
        }
        order
            .into_iter()
            .map(|id| records[winner[&id]].clone())
            .collect()
    }

    proptest! {
        #[test]
        fn fold_matches_reference(records in arb_records()) {
            let got = fold(&records);
            let want = reference_fold(&records);
            prop_assert!(same_records(&got, &want));
        }

        #[test]
        fn fold_is_idempotent(records in arb_records()) {
            let once = fold(&records);
            let twice = fold(&once);
            prop_assert!(same_records(&once, &twice));
        }

        /// The property that makes log compaction safe: replacing an
        /// already-folded prefix with its fold, then appending whatever
        /// comes after, folds to the same thing as folding everything at
        /// once — order included, not just the resulting set of latest
        /// records. See the module-level comment below for why this holds.
        #[test]
        fn fold_is_safe_to_compact_before_appending(x in arb_records(), y in arb_records()) {
            let whole: Vec<SessionRecord> = x.iter().chain(y.iter()).cloned().collect();
            let compacted: Vec<SessionRecord> =
                fold(&x).into_iter().chain(y.iter().cloned()).collect();
            prop_assert!(same_records(&fold(&whole), &fold(&compacted)));
        }

        /// Agent matching is ASCII case-insensitive on both sides: however
        /// the record's `agent` was cased when stored, and however the
        /// caller spells the query.
        #[test]
        fn agent_matching_is_case_insensitive(
            records in arb_records(),
            agent_idx in 0..AGENTS.len(),
            mask_a in any::<u32>(),
            mask_b in any::<u32>(),
        ) {
            let state = fold(&records);
            let now = Utc::now();
            let query_a = recase(AGENTS[agent_idx], mask_a);
            let query_b = recase(AGENTS[agent_idx], mask_b);

            let active_a = active_for_agent(&state, &query_a).map(|r| r.attachment_id);
            let active_b = active_for_agent(&state, &query_b).map(|r| r.attachment_id);
            prop_assert_eq!(active_a, active_b);

            let reserved_a: Vec<Ulid> = reserved_for_agent(&state, &query_a, now)
                .iter()
                .map(|r| r.attachment_id)
                .collect();
            let reserved_b: Vec<Ulid> = reserved_for_agent(&state, &query_b, now)
                .iter()
                .map(|r| r.attachment_id)
                .collect();
            prop_assert_eq!(reserved_a, reserved_b);
        }

        /// `reserved_for_session` matches a plain linear-scan reference. The
        /// query is usually drawn from a session id actually present in
        /// `state`, so the "found" branch gets exercised, not just "absent".
        /// `records` (via `arb_ts_offset`) spans both sides of
        /// `UNKNOWN_EVENT_WINDOW_SECS`, so the reference and the real
        /// function are compared on both an unknown event that still
        /// reserves and one that no longer does.
        #[test]
        fn reserved_for_session_matches_reference(records in arb_records(), pick in 0..8usize) {
            let state = fold(&records);
            let now = Utc::now();
            let session = state
                .get(pick % state.len().max(1))
                .map(|r| r.session.clone())
                .unwrap_or_else(|| "nowhere".to_string());

            let want = state.iter().find(|r| {
                r.session == session
                    && (r.is_attached() || r.is_unknown_and_live(now) || (r.is_pending() && !r.is_abandoned(now)))
            });
            let got = reserved_for_session(&state, &session, now);
            prop_assert_eq!(
                got.map(|r| r.attachment_id),
                want.map(|r| r.attachment_id)
            );
        }
    }
}

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ulid::Ulid;

use crate::core::hook::UnknownFields;
use crate::core::wire::{self, ForwardCompatible};

/// A claim on files/patterns for editing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileClaim {
    /// Timestamp when claim was created
    pub ts: DateTime<Utc>,

    /// Unique identifier
    pub id: Ulid,

    /// Agent that owns this claim
    pub agent: String,

    /// Glob patterns being claimed (e.g., "src/auth/**/*.rs")
    pub patterns: Vec<String>,

    /// When the claim expires (UTC)
    pub expires_at: DateTime<Utc>,

    /// Whether this claim is still active
    pub active: bool,

    /// Event type (created, released, expired)
    pub event: ClaimEvent,

    /// Optional message
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,

    /// Who may release or extend this claim, when that is narrower than the
    /// agent: `rite sessions` binds an `agent://` claim to one attachment id
    /// so a stale operation from an earlier attachment cannot touch it. Absent
    /// for ordinary claims, and ignored by everything except the owner's own
    /// checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,

    /// Claim fields this build does not know, preserved across every rewrite
    /// of the record (`release`, `extend`, `expire`, and the session re-tag
    /// in `rite sessions attach --replace`). See [`UnknownFields`] and
    /// `crate::core::hook`, whose `Hook::extra` this mirrors.
    ///
    /// Keep this field last, and add new named fields *above* it, so a claim
    /// with nothing unknown still serializes exactly as it did before.
    #[serde(flatten)]
    pub extra: UnknownFields,
}

impl FileClaim {
    /// Create a new file claim with the given TTL in seconds.
    pub fn new(
        agent: impl Into<String>,
        patterns: Vec<String>,
        ttl_secs: u64,
        now: DateTime<Utc>,
        id: Ulid,
    ) -> Self {
        Self::with_message(agent, patterns, ttl_secs, None, now, id)
    }

    /// Create a new file claim with an optional message.
    pub fn with_message(
        agent: impl Into<String>,
        patterns: Vec<String>,
        ttl_secs: u64,
        message: Option<String>,
        now: DateTime<Utc>,
        id: Ulid,
    ) -> Self {
        Self {
            ts: now,
            id,
            agent: agent.into(),
            patterns,
            expires_at: now + Duration::seconds(ttl_secs as i64),
            active: true,
            event: ClaimEvent::Created,
            message,
            owner: None,
            extra: UnknownFields::new(),
        }
    }

    /// Bind release and extension authority to `owner`.
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// The `ts` for a record derived from this one: now, or just after
    /// `self.ts` if this host's clock is behind the host that wrote `self`.
    ///
    /// Claims fold by `ts` (see `crate::core::claims`), so a release or
    /// extension must sort after the record it acts on even when that record
    /// came from a host whose clock runs ahead; otherwise the release would
    /// lose to the very record it releases. Only records written without
    /// seeing each other are left to compare host clocks.
    fn next_ts(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.max(self.ts + Duration::nanoseconds(1))
    }

    /// Create a release event for this claim.
    pub fn release(&self, now: DateTime<Utc>) -> Self {
        Self {
            ts: self.next_ts(now),
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: self.expires_at,
            active: false,
            event: ClaimEvent::Released,
            message: self.message.clone(),
            owner: self.owner.clone(),
            extra: self.extra.clone(),
        }
    }

    /// Create an expiration event for this claim.
    pub fn expire(&self, now: DateTime<Utc>) -> Self {
        Self {
            ts: self.next_ts(now),
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: self.expires_at,
            active: false,
            event: ClaimEvent::Expired,
            message: self.message.clone(),
            owner: self.owner.clone(),
            extra: self.extra.clone(),
        }
    }

    /// Extend this claim's TTL by the given number of seconds from `now`.
    pub fn extend(&self, ttl_secs: u64, now: DateTime<Utc>) -> Self {
        Self {
            ts: self.next_ts(now),
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: now + Duration::seconds(ttl_secs as i64),
            active: true,
            event: ClaimEvent::Extended,
            message: self.message.clone(),
            owner: self.owner.clone(),
            extra: self.extra.clone(),
        }
    }
}

/// Why a [`FileClaim`] record was written.
///
/// Same forward-compatibility contract as `crate::core::session::SessionEvent`:
/// an event kind this build does not recognize becomes [`ClaimEvent::Unknown`]
/// rather than failing the read of the whole claims log. Before this, an
/// unrecognized event failed the parse of the *whole record* — and since
/// bn-14u3 made claims decisions fail closed on any unreadable line, one new
/// `ClaimEvent` variant from a newer rite would stop every claim operation
/// (`claims stake|check|release|refresh`, hook admission, `rite sessions`) on
/// an older binary. See [`crate::core::claims::is_active`] for how a claim
/// whose latest record carries `Unknown` is treated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ClaimEvent {
    Created,
    Released,
    Expired,
    Extended,
    /// An event kind written by a newer rite, kept verbatim.
    #[serde(untagged)]
    Unknown(Value),
}

impl ForwardCompatible for ClaimEvent {
    const WIRE_NAME: &'static str = "claim event";
    const KNOWN_TAGS: &'static [&'static str] = &["created", "released", "expired", "extended"];

    fn tag(value: &Value) -> Option<&str> {
        wire::external_tag(value)
    }

    fn parse_known(value: &Value) -> Result<Self, serde_json::Error> {
        ClaimEvent::deserialize(value)
    }

    fn unknown(value: Value) -> Self {
        ClaimEvent::Unknown(value)
    }

    fn is_unknown(&self) -> bool {
        matches!(self, ClaimEvent::Unknown(_))
    }
}

impl Serialize for ClaimEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ClaimEvent::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ClaimEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        wire::deserialize(deserializer)
    }
}

/// Represents a conflict between claims.
#[derive(Debug, Clone)]
pub struct ClaimConflict {
    pub your_pattern: String,
    pub existing_pattern: String,
    pub holder: String,
    pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_claim_roundtrip() {
        let claim = FileClaim::new(
            "Agent1",
            vec!["src/**/*.rs".to_string()],
            3600,
            Utc::now(),
            ulid::Ulid::new(),
        );

        let json = serde_json::to_string(&claim).unwrap();
        let parsed: FileClaim = serde_json::from_str(&json).unwrap();

        assert_eq!(claim.id, parsed.id);
        assert_eq!(claim.agent, parsed.agent);
        assert_eq!(claim.patterns, parsed.patterns);
    }

    // Whether a claim is held is `crate::core::claims::is_active`, tested
    // there with the one expiry boundary.
    #[test]
    fn test_claim_validity() {
        use crate::core::claims::is_active;
        let now = Utc::now();
        let claim = FileClaim::new(
            "Agent1",
            vec!["*.rs".to_string()],
            3600,
            Utc::now(),
            ulid::Ulid::new(),
        );
        assert!(is_active(&claim, now));

        let released = claim.release(Utc::now());
        assert!(!is_active(&released, now));
        assert_eq!(released.event, ClaimEvent::Released);
    }

    #[test]
    fn test_claim_expiration() {
        use crate::core::claims::{is_active, is_expired};
        let now = Utc::now();
        let mut claim = FileClaim::new(
            "Agent1",
            vec!["*.rs".to_string()],
            0,
            Utc::now(),
            ulid::Ulid::new(),
        );
        claim.expires_at = now - Duration::seconds(1);

        assert!(is_expired(&claim, now));
        assert!(!is_active(&claim, now));
    }

    /// A record derived from another sorts after it even when the source
    /// was stamped by a host whose clock is ahead (bn-10ov): a release must
    /// never lose the fold to the extend it releases.
    #[test]
    fn test_derived_records_are_stamped_after_their_source() {
        let mut ahead = FileClaim::new(
            "a",
            vec!["x".to_string()],
            60,
            Utc::now(),
            ulid::Ulid::new(),
        );
        ahead.ts = Utc::now() + Duration::hours(1);
        for derived in [
            ahead.release(Utc::now()),
            ahead.expire(Utc::now()),
            ahead.extend(60, Utc::now()),
        ] {
            assert!(derived.ts > ahead.ts, "{:?} <= {:?}", derived.ts, ahead.ts);
        }
        let set = crate::core::claims::ClaimSet::fold(&[ahead.clone(), ahead.release(Utc::now())]);
        assert_eq!(set.get(ahead.id).unwrap().event, ClaimEvent::Released);
        // A source in the past leaves the real clock alone.
        let past = FileClaim::new(
            "a",
            vec!["x".to_string()],
            60,
            Utc::now(),
            ulid::Ulid::new(),
        );
        let before = Utc::now();
        assert!(past.release(Utc::now()).ts >= before);
    }

    /// A field this build has never heard of must survive `release`,
    /// `extend`, and `expire` — the same guarantee `Hook::extra` gives a
    /// firing's rewrite (bn-14o5), now for the record every claim mutation
    /// rewrites.
    #[test]
    fn test_unknown_field_survives_every_rewrite() {
        let json = r#"{"ts":"2026-01-01T00:00:00Z","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"a","patterns":["src/**"],"expires_at":"2026-01-01T01:00:00Z","active":true,"event":"created","priority":"high"}"#;
        let claim: FileClaim =
            serde_json::from_str(json).expect("unknown field must not fail the parse");
        assert_eq!(claim.extra.get("priority").unwrap(), "high");

        for rewritten in [
            claim.release(Utc::now()),
            claim.expire(Utc::now()),
            claim.extend(60, Utc::now()),
        ] {
            let value: Value = serde_json::to_value(&rewritten).unwrap();
            assert_eq!(
                value["priority"], "high",
                "an unknown field must survive the rewrite: {value}"
            );
            assert!(
                value.get("extra").is_none(),
                "the catch-all must flatten, never appear as a key: {value}"
            );
        }
    }

    /// An event kind added by a newer rite must parse into `Unknown` and
    /// round-trip verbatim instead of failing the whole record's read — the
    /// bn-14u3 interaction this bone exists to close.
    #[test]
    fn test_unknown_claim_event_round_trips() {
        let json = r#"{"ts":"2026-01-01T00:00:00Z","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"a","patterns":["src/**"],"expires_at":"2026-01-01T01:00:00Z","active":false,"event":"suspended"}"#;
        let claim: FileClaim =
            serde_json::from_str(json).expect("unknown event must not fail parsing");
        assert!(matches!(claim.event, ClaimEvent::Unknown(_)));

        assert_eq!(
            serde_json::to_value(&claim).unwrap(),
            serde_json::from_str::<Value>(json).unwrap()
        );

        let known: ClaimEvent = serde_json::from_str(r#""created""#).unwrap();
        assert!(matches!(known, ClaimEvent::Created));
    }

    /// A recognized event kind with a damaged body is corruption, not a
    /// future format, and must fail the parse rather than degrading to
    /// `Unknown` — the same distinction `SessionEvent`/`AgentEvent` draw.
    #[test]
    fn test_corrupt_known_claim_event_is_an_error() {
        // "created" carries no payload, so the shape it can be damaged into is
        // a struct-style variant with the same name; use an object form.
        let error = serde_json::from_str::<ClaimEvent>(r#"{"created":{}}"#)
            .expect_err("a damaged known variant must not deserialize");
        assert!(error.to_string().contains("corrupt"), "{}", error);

        // The identical shape with an unrecognized kind stays benign.
        assert!(matches!(
            serde_json::from_str::<ClaimEvent>(r#"{"suspended":{}}"#).unwrap(),
            ClaimEvent::Unknown(_)
        ));
    }

    /// Guard against `KNOWN_TAGS` drifting away from the variants. The match
    /// is exhaustive, so adding a variant fails to compile until it is
    /// listed here too.
    #[test]
    fn test_claim_event_known_tags_match_variants() {
        fn tag_of(event: &ClaimEvent) -> Option<&'static str> {
            match event {
                ClaimEvent::Created => Some("created"),
                ClaimEvent::Released => Some("released"),
                ClaimEvent::Expired => Some("expired"),
                ClaimEvent::Extended => Some("extended"),
                ClaimEvent::Unknown(_) => None,
            }
        }

        let samples = [
            ClaimEvent::Created,
            ClaimEvent::Released,
            ClaimEvent::Expired,
            ClaimEvent::Extended,
        ];
        assert_eq!(samples.len(), ClaimEvent::KNOWN_TAGS.len());

        for sample in &samples {
            let tag = tag_of(sample).expect("samples are known variants");
            assert!(
                ClaimEvent::KNOWN_TAGS.contains(&tag),
                "missing tag: {}",
                tag
            );

            let value = serde_json::to_value(sample).unwrap();
            assert_eq!(ClaimEvent::tag(&value), Some(tag));
            let parsed: ClaimEvent = serde_json::from_value(value).unwrap();
            assert!(!parsed.is_unknown(), "{} fell into the fallback", tag);
        }
    }
}

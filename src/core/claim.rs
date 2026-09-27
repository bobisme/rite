use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use ulid::Ulid;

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
}

impl FileClaim {
    /// Create a new file claim with the given TTL in seconds.
    pub fn new(agent: impl Into<String>, patterns: Vec<String>, ttl_secs: u64) -> Self {
        Self::with_message(agent, patterns, ttl_secs, None)
    }

    /// Create a new file claim with an optional message.
    pub fn with_message(
        agent: impl Into<String>,
        patterns: Vec<String>,
        ttl_secs: u64,
        message: Option<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            ts: now,
            id: Ulid::new(),
            agent: agent.into(),
            patterns,
            expires_at: now + Duration::seconds(ttl_secs as i64),
            active: true,
            event: ClaimEvent::Created,
            message,
            owner: None,
        }
    }

    /// Bind release and extension authority to `owner`.
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// Create a release event for this claim.
    pub fn release(&self) -> Self {
        Self {
            ts: Utc::now(),
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: self.expires_at,
            active: false,
            event: ClaimEvent::Released,
            message: self.message.clone(),
            owner: self.owner.clone(),
        }
    }

    /// Create an expiration event for this claim.
    pub fn expire(&self) -> Self {
        Self {
            ts: Utc::now(),
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: self.expires_at,
            active: false,
            event: ClaimEvent::Expired,
            message: self.message.clone(),
            owner: self.owner.clone(),
        }
    }

    /// Extend this claim's TTL by the given number of seconds from now.
    pub fn extend(&self, ttl_secs: u64) -> Self {
        let now = Utc::now();
        Self {
            ts: now,
            id: self.id,
            agent: self.agent.clone(),
            patterns: self.patterns.clone(),
            expires_at: now + Duration::seconds(ttl_secs as i64),
            active: true,
            event: ClaimEvent::Extended,
            message: self.message.clone(),
            owner: self.owner.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaimEvent {
    Created,
    Released,
    Expired,
    Extended,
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
        let claim = FileClaim::new("Agent1", vec!["src/**/*.rs".to_string()], 3600);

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
        let claim = FileClaim::new("Agent1", vec!["*.rs".to_string()], 3600);
        assert!(is_active(&claim, now));

        let released = claim.release();
        assert!(!is_active(&released, now));
        assert_eq!(released.event, ClaimEvent::Released);
    }

    #[test]
    fn test_claim_expiration() {
        use crate::core::claims::{is_active, is_expired};
        let now = Utc::now();
        let mut claim = FileClaim::new("Agent1", vec!["*.rs".to_string()], 0);
        claim.expires_at = now - Duration::seconds(1);

        assert!(is_expired(&claim, now));
        assert!(!is_active(&claim, now));
    }
}

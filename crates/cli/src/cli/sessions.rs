//! Commands for reserving, attaching, renewing, detaching, and listing sessions.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use ulid::Ulid;

use super::OutputFormat;
use super::output::{CommandOutput, emit};
use crate::core::claims::ClaimSet;
use crate::core::session::{SessionKind, SessionRecord, occupancy_pattern};
use crate::env::Env;
use rite_chat_core::sessions::{self, AttachRequest, DetachOutcome};

pub use rite_chat_core::sessions::{
    Delivery, SESSION_GONE_EXIT, attachment_holds_occupancy, push_deliveries,
    reconcile_best_effort, with_owned_occupancy,
};

#[derive(Debug, Serialize)]
struct ClaimSummary {
    id: Ulid,
    pattern: String,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct AttachOutput {
    attachment_id: Ulid,
    agent: String,
    harness: String,
    session: String,
    kind: String,
    /// The occupancy claim this attachment owns.
    claim: Option<ClaimSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced: Option<Ulid>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

impl CommandOutput for AttachOutput {
    fn pretty(&self) -> String {
        let mut out = format!(
            "{} {} attached to {} session {} as {}\n",
            "✓".green(),
            self.agent.cyan(),
            self.harness,
            self.session,
            self.attachment_id.to_string().dimmed()
        );
        if let Some(c) = &self.claim {
            out.push_str(&format!(
                "  holds {} until {}\n",
                c.pattern,
                c.expires_at.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        if let Some(old) = self.replaced {
            out.push_str(&format!("  replaced attachment {}\n", old));
        }
        out
    }
}

pub struct AttachOptions {
    pub harness: Option<String>,
    /// Name of the push adapter, resolved on the sending host; default is the harness's built-in.
    pub adapter: Option<String>,
    pub session: String,
    pub kind: String,
    pub ttl_secs: u64,
    pub replace: Option<String>,
    /// Bind the session id to a reservation made earlier with `reserve`.
    pub attachment: Option<String>,
    pub agent: Option<String>,
    pub format: OutputFormat,
}

pub struct ReserveOptions {
    pub harness: String,
    pub adapter: Option<String>,
    pub kind: String,
    pub ttl_secs: u64,
    /// How long the reservation may stay unbound before it is abandoned.
    pub window_secs: i64,
    pub agent: Option<String>,
    pub format: OutputFormat,
}

#[derive(Debug, Serialize)]
struct ReserveOutput {
    attachment_id: Ulid,
    agent: String,
    harness: String,
    kind: String,
    claim: ClaimSummary,
    pending_until: DateTime<Utc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

impl CommandOutput for ReserveOutput {
    fn pretty(&self) -> String {
        format!(
            "{} {} reserved as {} until {}; holds {}\n",
            "✓".green(),
            self.agent.cyan(),
            self.attachment_id.to_string().dimmed(),
            self.pending_until.format("%H:%M:%S UTC"),
            self.claim.pattern
        )
    }
}

/// Reserve this agent's identity before its harness exists, so no responder
/// can start in the gap between launching the harness and learning its
/// session id. The reservation already holds the occupancy claim; `attach
/// --attachment <id> --session <sid>` binds the session id once known. An
/// unbound reservation lapses after `window_secs` and is reconciled away.
pub fn reserve(env: &Env, options: ReserveOptions) -> Result<()> {
    let agent = env.require_agent(options.agent.as_deref())?;
    let kind = SessionKind::parse(&options.kind).with_context(|| {
        format!(
            "Unknown session kind '{}': use push, stream, or pull",
            options.kind
        )
    })?;
    let (pending, claim) = sessions::reserve(
        env,
        &agent,
        &options.harness,
        options.adapter,
        kind,
        options.ttl_secs,
        options.window_secs,
    )?;
    let attachment = pending.attachment_id;
    let pattern = occupancy_pattern(&agent);
    let output = ReserveOutput {
        attachment_id: attachment,
        agent,
        harness: options.harness,
        kind: pending.kind.as_str(),
        claim: ClaimSummary {
            id: claim.id,
            pattern,
            expires_at: claim.expires_at,
        },
        pending_until: pending.pending_until.unwrap_or(pending.ts),
        advice: vec![
            format!(
                "rite sessions attach --attachment {} --session <harness session id>   # once the harness reports it",
                attachment
            ),
            format!(
                "rite sessions detach --attachment {}   # if the harness never starts",
                attachment
            ),
        ],
    };
    emit(&output, options.format)
}

pub fn attach(env: &Env, options: AttachOptions) -> Result<()> {
    let agent = env.require_agent(options.agent.as_deref())?;
    if options.session.trim().is_empty() {
        bail!("--session must be the harness's session id");
    }

    if let Some(attachment) = options.attachment.as_deref() {
        let id: Ulid = attachment
            .parse()
            .with_context(|| format!("'{attachment}' is not an attachment id"))?;
        let bound =
            sessions::bind_reservation(env, id, &options.session, &agent, options.ttl_secs)?;
        let claims = sessions::claims_for_display(env)?;
        let claim = bound.claim_id.and_then(|cid| claims.get(cid).cloned());
        let pattern = occupancy_pattern(&agent);
        let output = AttachOutput {
            attachment_id: id,
            agent: agent.clone(),
            harness: bound.harness.clone(),
            session: options.session.clone(),
            kind: bound.kind.as_str(),
            claim: claim.map(|c| ClaimSummary {
                id: c.id,
                pattern: pattern.clone(),
                expires_at: c.expires_at,
            }),
            replaced: None,
            advice: vec![format!(
                "rite sessions detach --session {}   # from the harness's SessionEnd hook",
                options.session
            )],
        };
        emit(&output, options.format)?;
        return Ok(());
    }

    let harness = options
        .harness
        .clone()
        .with_context(|| "--harness is required unless --attachment names a reservation")?;
    let kind = SessionKind::parse(&options.kind).with_context(|| {
        format!(
            "Unknown session kind '{}': use push, stream, or pull",
            options.kind
        )
    })?;
    let replace: Option<Ulid> = match options.replace.as_deref() {
        Some(id) => Some(
            id.parse()
                .with_context(|| format!("'{id}' is not an attachment id"))?,
        ),
        None => None,
    };

    let (bound, claim) = sessions::attach(
        env,
        &agent,
        AttachRequest {
            harness: &harness,
            session: &options.session,
            kind,
            adapter: options.adapter,
            replace,
            ttl_secs: options.ttl_secs,
        },
    )?;
    let attachment = bound.attachment_id;
    let pattern = occupancy_pattern(&agent);
    let advice = vec![
        format!(
            "rite sessions detach --session {}   # from the harness's SessionEnd hook",
            options.session
        ),
        format!(
            "rite sessions renew --attachment {}   # from the bridge, before the claim expires",
            attachment
        ),
    ];
    let output = AttachOutput {
        attachment_id: attachment,
        agent,
        harness,
        session: options.session,
        kind: bound.kind.as_str(),
        claim: Some(ClaimSummary {
            id: claim.id,
            pattern,
            expires_at: claim.expires_at,
        }),
        replaced: bound.replaces,
        advice,
    };
    emit(&output, options.format)
}

#[derive(Debug, Serialize)]
struct DetachOutput {
    /// The attachment that was retired, or `null` for a no-op.
    detached: Option<Ulid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    /// The claim released, or `null` if this attachment did not own one.
    released_claim: Option<Ulid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

impl CommandOutput for DetachOutput {
    fn pretty(&self) -> String {
        match (&self.detached, &self.agent) {
            (Some(id), Some(agent)) => {
                let mut out = format!(
                    "{} detached {} ({})\n",
                    "✓".green(),
                    agent.cyan(),
                    id.to_string().dimmed()
                );
                if self.released_claim.is_some() {
                    out.push_str(&format!("  released {}\n", occupancy_pattern(agent)));
                }
                out
            }
            _ => format!("{} no live attachment; nothing to do\n", "·".dimmed()),
        }
    }
}

/// Detach by harness session id or attachment id. Needs no agent identity:
/// a SessionEnd hook knows only the session id. A session that was never
/// attached, or is already detached, is a no-op with exit 0.
pub fn detach(
    env: &Env,
    session: Option<String>,
    attachment: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let output = match sessions::detach(env, session.as_deref(), attachment.as_deref())? {
        DetachOutcome::NotFound => DetachOutput {
            detached: None,
            agent: None,
            session,
            released_claim: None,
            reason: Some("no live attachment for that session; nothing to retire".to_string()),
            advice: vec!["rite sessions list --all".to_string()],
        },
        DetachOutcome::AlreadyRetired(current) => DetachOutput {
            detached: None,
            agent: Some(current.agent),
            session: Some(current.session),
            released_claim: None,
            reason: Some("attachment was already retired".to_string()),
            advice: vec!["rite sessions list --all".to_string()],
        },
        DetachOutcome::Detached {
            record,
            released_claim,
        } => DetachOutput {
            detached: Some(record.attachment_id),
            agent: Some(record.agent),
            session: Some(record.session),
            released_claim,
            reason: None,
            advice: vec![],
        },
    };
    emit(&output, format)
}

#[derive(Debug, Serialize)]
struct RenewOutput {
    attachment_id: Ulid,
    agent: String,
    claim: Option<ClaimSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

impl CommandOutput for RenewOutput {
    fn pretty(&self) -> String {
        match &self.claim {
            Some(c) => format!(
                "{} {} occupied until {}\n",
                "✓".green(),
                self.agent.cyan(),
                c.expires_at.format("%Y-%m-%d %H:%M:%S UTC")
            ),
            None => format!("{} {} renewed\n", "✓".green(), self.agent.cyan()),
        }
    }
}

pub fn renew(env: &Env, attachment: &str, ttl_secs: u64, format: OutputFormat) -> Result<()> {
    let id: Ulid = attachment
        .parse()
        .with_context(|| format!("'{attachment}' is not an attachment id"))?;
    let (current, claim) = sessions::renew(env, id, ttl_secs)?;
    let pattern = occupancy_pattern(&current.agent);
    let output = RenewOutput {
        attachment_id: id,
        agent: current.agent,
        claim: Some(ClaimSummary {
            id: claim.id,
            pattern,
            expires_at: claim.expires_at,
        }),
        advice: vec![],
    };
    emit(&output, format)
}

#[derive(Debug, Serialize)]
pub struct SessionInfo {
    pub attachment_id: Ulid,
    pub agent: String,
    pub harness: String,
    pub session: String,
    pub kind: String,
    /// `attached`, `attaching`, or `detached`.
    pub state: String,
    pub attached: bool,
    pub since: DateTime<Utc>,
    /// `held`, `lapsed`, or `none`: the state of the `agent://` claim this
    /// attachment owns.
    pub occupancy: String,
    /// The harness process this attachment was made under, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
}

#[derive(Debug, Serialize)]
struct ListOutput {
    sessions: Vec<SessionInfo>,
    /// Records in the session log this build could not read. Non-zero means
    /// state-changing session commands are refused until it is repaired.
    #[serde(skip_serializing_if = "is_zero")]
    unreadable_records: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

impl CommandOutput for ListOutput {
    fn pretty(&self) -> String {
        if self.sessions.is_empty() {
            return "No live sessions.\n".to_string();
        }
        let mut out = String::new();
        for s in &self.sessions {
            let mark = if s.attached {
                "●".green()
            } else {
                "○".dimmed()
            };
            out.push_str(&format!(
                "  {} {:<20} {:<7} {:<7} {:<9} {:<7} {}  {}\n",
                mark,
                s.agent.cyan(),
                s.harness,
                s.kind,
                s.state,
                s.occupancy,
                s.session,
                s.attachment_id.to_string().dimmed()
            ));
        }
        out
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for s in &self.sessions {
            out.push_str(&format!(
                "{}  {}  {}  {}  {}  {}  {}\n",
                s.agent, s.harness, s.kind, s.state, s.occupancy, s.session, s.attachment_id
            ));
        }
        out
    }

    /// The list is the whole answer to `sessions list`, not a report about
    /// one: `-q` leaves it alone.
    fn quiet_exempt(&self) -> bool {
        true
    }
}

/// Session infos for every live attachment, for other commands to embed.
pub fn live_sessions(env: &Env) -> Result<Vec<SessionInfo>> {
    let state = sessions::load_state(env)?;
    let claims = sessions::claims_for_display(env)?;
    let now = env.now();
    Ok(state
        .iter()
        .filter(|r| r.is_attached())
        .map(|r| info_for(r, &claims, now))
        .collect())
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn info_for(r: &SessionRecord, claims: &ClaimSet, now: DateTime<Utc>) -> SessionInfo {
    let pattern = occupancy_pattern(&r.agent);
    let owned = r.claim_id.and_then(|cid| claims.get(cid));
    let occupancy = if !r.is_attached() {
        "none"
    } else if claims
        .holder_of(&pattern, now)
        .is_some_and(|h| Some(h.id) == r.claim_id)
    {
        "held"
    } else if owned.is_some_and(|c| c.active) {
        "lapsed"
    } else {
        "none"
    };
    SessionInfo {
        attachment_id: r.attachment_id,
        agent: r.agent.clone(),
        harness: r.harness.clone(),
        session: if r.session.is_empty() {
            "(reserved)".to_string()
        } else {
            r.session.clone()
        },
        kind: r.kind.as_str(),
        state: if r.is_attached() {
            "attached"
        } else if r.is_pending() {
            "attaching"
        } else {
            "detached"
        }
        .to_string(),
        attached: r.is_attached(),
        since: r.ts,
        occupancy: occupancy.to_string(),
        host_pid: r.host_pid,
    }
}

pub fn list(
    env: &Env,
    name: Option<String>,
    all: bool,
    agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let filter = name.or_else(|| env.resolve_agent(agent)).filter(|_| !all);
    let (state, issues) = sessions::load_state_reporting(env)?;
    if !issues.is_empty() {
        eprintln!(
            "warning: {} unreadable record(s) and {} damaged field(s) in {}; attach, detach, and renew are refused until it is repaired",
            issues.skipped.len(),
            issues.damaged.len(),
            env.paths.sessions_path().display()
        );
    }
    let claims = sessions::claims_for_display(env)?;
    let now = env.now();
    let sessions: Vec<SessionInfo> = state
        .iter()
        .filter(|r| all || r.is_attached())
        .filter(|r| {
            filter
                .as_deref()
                .is_none_or(|f| r.agent.eq_ignore_ascii_case(f))
        })
        .map(|r| info_for(r, &claims, now))
        .collect();

    let advice = if sessions.is_empty() {
        vec!["rite sessions attach --harness <h> --session <id>".to_string()]
    } else {
        vec![]
    };
    let output = ListOutput {
        sessions,
        unreadable_records: issues.skipped.len(),
        advice,
    };

    emit(&output, format)
}

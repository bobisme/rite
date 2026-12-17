use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use std::path::Path;
use tracing::instrument;
use ulid::Ulid;

use super::OutputFormat;
use super::output::{self, CommandError, CommandOutput, ErrorBody, ErrorKind};
use crate::core::claim::FileClaim;
use crate::core::claim_pattern::{self, is_uri};
use crate::core::claims::{self as claimset, ClaimSet};
use crate::core::message::{Message, MessageMeta};
use crate::core::presence::{self, Presence};
use crate::env::Env;
use crate::storage::jsonl::{append_record, read_records_reporting};
use crate::sync::auto_commit::{auto_commit_after_claim, auto_commit_after_release};

/// Whether a typed path is absolute: rooted at `/`, or (on Windows) a drive
/// or UNC path.
fn is_absolute_path(typed: &str) -> bool {
    typed.starts_with('/') || Path::new(typed).is_absolute()
}

/// Normalize a slash-separated Windows base after joining it to the cwd.
/// Work on the claim spelling so escapes in a literal cwd remain intact.
#[cfg(any(windows, test))]
fn windows_base(base: &str) -> String {
    let (prefix, rest, floor) = if let Some(rest) = base.strip_prefix("//") {
        ("//", rest, 2) // Never ascend out of a UNC share.
    } else if matches!(base.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'/', ..]) {
        (&base[..3], &base[3..], 0)
    } else {
        return base.to_owned();
    };
    let mut parts = Vec::new();
    for part in rest.split('/') {
        if parts.len() < floor && !part.is_empty() {
            parts.push(part);
            continue;
        }
        // Claims use ordinary Win32 spelling even for verbatim inputs:
        // claim_path strips the extended-length prefix. Resolve navigation
        // before trimming periods so `..` still moves up a directory.
        match part.trim_end_matches(' ') {
            "" | "." => {}
            ".." => {
                if parts.len() > floor {
                    parts.pop();
                }
            }
            _ => {
                let name = part.trim_end_matches([' ', '.']);
                if !name.is_empty() {
                    parts.push(name);
                }
            }
        }
    }
    format!("{prefix}{}", parts.join("/"))
}

/// Expand a claim pattern to an absolute, canonicalized path.
/// Relative patterns are expanded from current working directory.
/// Glob wildcards are preserved.
/// URIs (patterns with schemes like "bead://") are passed through unchanged.
///
/// # Security
/// Canonicalizes the base path portion to resolve symlinks and normalize
/// path components like `.` and `..`, preventing path confusion attacks.
fn expand_pattern(pattern: &str) -> String {
    // Windows interprets C://dir as a drive path, even with repeated `/`.
    let drive = cfg!(windows)
        && matches!(
            pattern.as_bytes(),
            [b'a'..=b'z' | b'A'..=b'Z', b':', b'/', ..]
        );
    if !drive && is_uri(pattern) {
        return pattern.to_string();
    }
    let pattern = &*crate::platform::typed_claim_pattern(pattern);
    // Get cwd for expansion
    let cwd = std::env::current_dir().unwrap_or_default();

    // Split into base (canonicalizable) and glob suffix
    let (base, suffix) = if let Some(idx) = pattern.find("**") {
        let base_end = pattern[..idx].rfind('/').map(|i| i + 1).unwrap_or(idx);
        (&pattern[..base_end], &pattern[base_end..])
    } else if pattern.contains('*') || pattern.contains('?') || pattern.contains('[') {
        // Simple glob - find last / before any glob char
        let glob_start = pattern.find(['*', '?', '[']).unwrap_or(pattern.len());
        let base_end = pattern[..glob_start].rfind('/').map(|i| i + 1).unwrap_or(0);
        (&pattern[..base_end], &pattern[base_end..])
    } else {
        // No glob - entire path is base
        (pattern, "")
    };

    // Build absolute base path. Characters that came from the filesystem
    // (the cwd, or a path that canonicalizes, so it exists) are literal and
    // are escaped: a checkout under `~/src/[wip]/` must not turn into a
    // character class. Characters the user typed keep their glob meaning.
    let (abs_base, typed) = if is_absolute_path(base) {
        (Path::new(base).to_path_buf(), base)
    } else if base.is_empty() {
        (cwd.clone(), "")
    } else {
        (cwd.join(base), base)
    };

    // Try to canonicalize the base path (resolve symlinks, normalize ..)
    // If it fails (e.g., path doesn't exist yet), keep the cleaned absolute
    // path and escape only the cwd prefix that came from the filesystem.
    let canonical = abs_base.canonicalize();
    let is_dir = canonical.as_ref().is_ok_and(|c| c.is_dir());
    let escaped_base = match canonical {
        Ok(canonical) => claim_pattern::escape(&crate::platform::claim_path(&canonical)),
        Err(_) if is_absolute_path(typed) => typed.to_string(),
        Err(_) if typed.is_empty() => claim_pattern::escape(&crate::platform::claim_path(&cwd)),
        Err(_) => {
            let cwd = claim_pattern::escape(&crate::platform::claim_path(&cwd));
            format!("{}/{}", cwd.trim_end_matches('/'), typed)
        }
    };

    // Recombine before Win32 normalization: `*.rs.` and `*.rs` are aliases too.
    let mut expanded = if suffix.is_empty() {
        escaped_base
    } else {
        let base_str = escaped_base.trim_end_matches('/');
        let suffix_str = suffix.trim_start_matches('/');
        format!("{}/{}", base_str, suffix_str)
    };
    #[cfg(windows)]
    {
        expanded = windows_base(&expanded);
    }
    if suffix.is_empty() {
        // A literal claims its subtree only when it ends in `/` (see
        // `claim_pattern`). Mark directories that exist, and keep a slash
        // the user typed, which canonicalization strips. A file stays exact,
        // so `src/a.rs` never collides with `src/*.md` via `src/a.rs/x.md`.
        if (is_dir || pattern.ends_with('/')) && !expanded.ends_with('/') {
            expanded.push('/');
        }
    }
    expanded
}

/// Expand a pattern and refuse one that does not parse. A stored invalid
/// pattern would overlap everything in its namespace (see
/// `claim_pattern`), so it is rejected here rather than written.
pub(super) fn expand_valid_pattern(pattern: &str) -> Result<String> {
    let expanded = expand_pattern(pattern);
    claim_pattern::validate(&expanded)
        .with_context(|| format!("Invalid claim pattern {expanded:?}"))?;
    Ok(expanded)
}

/// Whether `claimed` (a pattern already on a claim) is the pattern `release`
/// was asked to release, treating one trailing `/` as insignificant.
///
/// A directory expands with a trailing `/` only once it exists on disk (see
/// `expand_pattern`), so the very same claim can be stored with or without
/// one depending on whether the directory existed at stake time. `release`
/// must match its own claim either way. This is intentionally narrower than
/// `claim_pattern::overlap`: `src/` and `src/a.rs` differ by more than a
/// trailing slash, so releasing a directory never releases a claim on a file
/// inside it.
fn same_claim_pattern(claimed: &str, release: &str) -> bool {
    claimed == release
        || claimed.strip_suffix('/').unwrap_or(claimed)
            == release.strip_suffix('/').unwrap_or(release)
}

/// Display a claim pattern as-is (absolute paths for clarity).
/// URIs are displayed unchanged.
fn display_pattern(pattern: &str) -> String {
    // Always show full pattern for clarity - no relative path conversion
    pattern.to_string()
}

pub struct ClaimOptions {
    pub patterns: Vec<String>,
    pub ttl: u64,
    pub message: Option<String>,
    /// Extend TTL on existing claims matching this pattern
    pub extend: Option<Vec<String>>,
    pub agent: Option<String>,
    pub format: OutputFormat,
}

/// One pattern of a claim, as `claims stake` reports it.
#[derive(Debug, Serialize)]
pub struct StakedPattern {
    pub pattern: String,
    pub expires_at: DateTime<Utc>,
    /// The claim's id: every pattern of one stake shares it.
    pub id: Ulid,
}

/// Output of `claims stake`.
#[derive(Debug, Serialize)]
pub struct StakeOutput {
    pub agent: String,
    pub claimed: Vec<StakedPattern>,
    pub ttl_secs: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

impl CommandOutput for StakeOutput {
    fn pretty(&self) -> String {
        let mut out = format!(
            "{} Claimed {} pattern(s) for {}\n",
            "Success:".green(),
            self.claimed.len(),
            format_duration(self.ttl_secs)
        );
        for claimed in &self.claimed {
            out.push_str(&format!("  {}\n", claimed.pattern.cyan()));
        }
        out
    }
}

/// An active claim that blocks a stake, as the `claim_conflict` error
/// envelope lists it under `holders`.
#[derive(Debug, Serialize)]
pub struct ConflictHolder {
    /// The held pattern that overlaps.
    pub pattern: String,
    /// The requested pattern it overlaps.
    pub requested: String,
    pub agent: String,
    pub id: Ulid,
    pub expires_at: DateTime<Utc>,
    /// The session attachment the claim is bound to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// A claim `claims refresh` or `claims release` changed or skipped.
#[derive(Debug, Serialize)]
pub struct ClaimRef {
    pub id: Ulid,
    pub patterns: Vec<String>,
    /// The new expiry, for a refreshed claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// The session attachment that owns a skipped claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl ClaimRef {
    fn of(claim: &FileClaim) -> Self {
        Self {
            id: claim.id,
            patterns: claim.patterns.iter().map(|p| display_pattern(p)).collect(),
            expires_at: None,
            owner: None,
        }
    }

    fn skipped(claim: &FileClaim) -> Self {
        Self {
            owner: claim.owner.clone(),
            ..Self::of(claim)
        }
    }
}

/// Output of `claims refresh`.
#[derive(Debug, Serialize)]
pub struct RefreshOutput {
    pub extended: Vec<ClaimRef>,
    pub count: usize,
    pub ttl_secs: u64,
    /// Claims owned by a session attachment, left alone (see stderr).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<ClaimRef>,
}

impl CommandOutput for RefreshOutput {
    fn pretty(&self) -> String {
        if self.count == 0 {
            "No matching claims to extend.\n".to_string()
        } else {
            format!(
                "{} Extended {} claim(s) for {}\n",
                "Success:".green(),
                self.count,
                format_duration(self.ttl_secs)
            )
        }
    }
}

/// Output of `claims release`.
#[derive(Debug, Serialize)]
pub struct ReleaseOutput {
    pub released: Vec<ClaimRef>,
    pub count: usize,
    /// Claims owned by a session attachment, left alone (see stderr).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<ClaimRef>,
}

impl CommandOutput for ReleaseOutput {
    fn pretty(&self) -> String {
        if self.count == 0 {
            "No claims to release.\n".to_string()
        } else {
            format!("{} Released {} claim(s)\n", "Success:".green(), self.count)
        }
    }
}

/// Claim files for editing.
#[instrument(skip(options), fields(pattern_count = options.patterns.len(), ttl = options.ttl, extend = options.extend.is_some()))]
pub fn claim(env: &Env, options: ClaimOptions) -> Result<()> {
    let agent_name = env.require_agent(options.agent.as_deref())?;

    // Handle --extend option: extend TTL on existing claims
    if let Some(extend_patterns) = &options.extend {
        // No pattern means the current directory, as it always has.
        let default = [String::new()];
        let requested = if extend_patterns.is_empty() {
            &default[..]
        } else {
            &extend_patterns[..]
        };
        let expanded: Vec<String> = requested
            .iter()
            .map(|p| expand_valid_pattern(p))
            .collect::<Result<_>>()?;
        return extend_claims(env, &expanded, options.ttl, &agent_name, options.format);
    }

    // Expand patterns to absolute paths
    let expanded_patterns: Vec<String> = options
        .patterns
        .iter()
        .map(|p| expand_valid_pattern(p))
        .collect::<Result<_>>()?;

    // Create the claim with expanded (absolute) patterns and optional message
    let claim = FileClaim::with_message(
        &agent_name,
        expanded_patterns.clone(),
        options.ttl,
        options.message.clone(),
        env.now(),
        env.new_id(),
    );

    // Atomic check-and-stake: fail if ANY active claim (including our own) holds overlapping patterns
    // This prevents double-firing hooks and ensures claim semantics are strict
    // A damaged log refuses the stake: the unreadable line could be the
    // claim it would collide with.
    let acquired = claimset::append_if(&env.paths.claims_path(), &claim, |set| {
        stake_conflicts(set, &expanded_patterns, env.now()).is_empty()
    })
    .with_context(|| "Failed to stake claim")?;

    if !acquired {
        // Re-read claims to provide helpful error message
        let now = env.now();
        let set = claimset::read_for_display(&env.paths.claims_path())?;
        let conflicts = stake_conflicts(&set, &expanded_patterns, now);
        let holders: Vec<ConflictHolder> = set
            .conflicts(&expanded_patterns, None, now)
            .into_iter()
            .map(|c| ConflictHolder {
                pattern: display_pattern(c.held),
                requested: c.requested.to_string(),
                agent: c.claim.agent.clone(),
                id: c.claim.id,
                expires_at: c.claim.expires_at,
                owner: c.claim.owner.clone(),
            })
            .collect();

        eprintln!("{}", "Error: Conflict with existing claim(s)".red().bold());
        eprintln!();

        for (pattern, holder, expires) in &conflicts {
            let remaining_secs = (*expires - now).num_seconds().max(0);
            let remaining_mins = (remaining_secs / 60).max(0);

            eprintln!("  Pattern: {}", pattern.cyan());
            eprintln!("  Claimed by: {}", holder.yellow());
            eprintln!("  Expires at: {}", expires.to_rfc3339().dimmed());
            eprintln!(
                "  Time remaining: {}s ({}m)",
                remaining_secs, remaining_mins
            );
            eprintln!();
        }

        if !conflicts.is_empty() {
            // Get the first conflicting agent for suggestions
            let first_holder = &conflicts[0].1;
            let first_expires = &conflicts[0].2;
            let wait_secs = (*first_expires - now).num_seconds().max(0);

            eprintln!("{}", "Options:".bold());
            eprintln!();
            eprintln!("1. {} Wait for claim to expire:", "Wait:".green());
            eprintln!(
                "   {}",
                format!(
                    "sleep {} && rite claims stake {}",
                    wait_secs + 5,
                    options.patterns.join(" ")
                )
                .dimmed()
            );
            eprintln!();

            if first_holder != &agent_name {
                eprintln!(
                    "2. {} Ask holder to release or narrow their claim:",
                    "Communicate:".green()
                );
                eprintln!(
                    "   {}",
                    format!(
                        "rite send @{} \"Can you release {}? I need to work on it\"",
                        first_holder,
                        options.patterns.join(", ")
                    )
                    .dimmed()
                );
            } else {
                eprintln!(
                    "2. {} Release your existing claim first:",
                    "Release:".green()
                );
                eprintln!(
                    "   {}",
                    format!("rite claims release {}", options.patterns.join(" ")).dimmed()
                );
            }
        }

        // The human text above stays on stderr in every format; under
        // `--format json` main also prints this as the error envelope.
        return Err(CommandError::new(
            ErrorKind::ClaimConflict,
            "Cannot claim - conflicts with existing claims",
        )
        .with("holders", holders)
        .into());
    }

    // Post message to #claims (use absolute patterns for clarity)
    let display_patterns: Vec<String> = expanded_patterns.clone();
    let body = if let Some(msg) = &options.message {
        format!("Claimed {} ({})", display_patterns.join(", "), msg)
    } else {
        format!("Claimed {}", display_patterns.join(", "))
    };

    let claim_msg = Message::new(&agent_name, "claims", &body, env.now(), env.new_id()).with_meta(
        MessageMeta::Claim {
            patterns: display_patterns.clone(),
            ttl_secs: options.ttl,
        },
    );

    append_record(&env.paths.channel_path("claims"), &claim_msg)?;
    auto_commit_after_claim(env.paths.data_dir(), &display_patterns);

    // Output (use absolute patterns for clarity)
    let output = StakeOutput {
        agent: agent_name,
        claimed: display_patterns
            .into_iter()
            .map(|pattern| StakedPattern {
                pattern,
                expires_at: claim.expires_at,
                id: claim.id,
            })
            .collect(),
        ttl_secs: options.ttl,
        advice: vec!["rite claims release --all".to_string()],
    };
    output::emit(&output, options.format)
}

/// Extend TTL on existing claims matching the given pattern.
fn extend_claims(
    env: &Env,
    patterns: &[String],
    ttl: u64,
    agent_name: &str,
    format: OutputFormat,
) -> Result<()> {
    // Extending grants time, so a damaged log refuses it.
    let set = claimset::read_for_decision(&env.paths.claims_path())?;
    let now = env.now();

    let selection = select_own(&set, agent_name, now, |claim| {
        claim
            .patterns
            .iter()
            .any(|p| patterns.iter().any(|q| claim_pattern::overlap(p, q)))
    });
    report_owned_skips(&selection.owned);

    let mut output = RefreshOutput {
        extended: Vec::new(),
        count: 0,
        ttl_secs: ttl,
        skipped: selection
            .owned
            .iter()
            .map(|c| ClaimRef::skipped(c))
            .collect(),
    };

    for claim in selection.chosen {
        // Create extended claim (new record with same ID but new expiry)
        let extended = claim.extend(ttl, env.now());
        append_record(&env.paths.claims_path(), &extended)?;
        output.extended.push(ClaimRef {
            expires_at: Some(extended.expires_at),
            ..ClaimRef::of(claim)
        });
        output.count += 1;

        // Post system message for claim extension
        let display_patterns: Vec<String> =
            claim.patterns.iter().map(|p| display_pattern(p)).collect();
        let body = format!(
            "Claim extended: {} by {} (expires in {})",
            display_patterns.join(", "),
            agent_name,
            format_duration(ttl)
        );
        let msg = Message::new(agent_name, "claims", &body, env.now(), env.new_id()).with_meta(
            MessageMeta::ClaimExtended {
                patterns: display_patterns,
                ttl_secs: ttl,
            },
        );
        append_record(&env.paths.channel_path("claims"), &msg)?;
    }

    output::emit(&output, format)
}

/// Output for claims list.
#[derive(Debug, Serialize)]
pub struct ClaimsOutput {
    pub claims: Vec<ClaimInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ClaimInfo {
    pub agent: String,
    pub patterns: Vec<String>,
    pub active: bool,
    pub expires_at: DateTime<Utc>,
    pub expires_in_secs: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// True when the claim's holder has a lapsed presence heartbeat (see
    /// `crate::core::presence`) — i.e. the holder is presumed gone, not
    /// just quiet. This is a REPORT only: rite never auto-releases another
    /// agent's claim on the strength of this field. A claim holder with no
    /// heartbeat history at all (predates this feature) reports `false`
    /// here rather than a false positive.
    pub stale: bool,
}

/// Parse a time specification (absolute or relative).
/// Supports:
/// - Relative: "2h", "30m", "1d", "2h ago"
/// - Absolute: "2026-01-28", "2026-01-28T12:00:00Z", "2026-01-28 12:00:00"
fn parse_time_spec(env: &Env, s: &str) -> Result<DateTime<Utc>> {
    // Remove " ago" suffix if present
    let s = s.trim().strip_suffix(" ago").unwrap_or(s).trim();

    // Try parsing as relative time (e.g., "2h", "30m", "1d")
    if s.len() >= 2 {
        let unit = s.chars().last().unwrap();
        let number_part = &s[..s.len() - 1];

        if let Ok(amount) = number_part.parse::<i64>() {
            let duration = match unit {
                's' => Some(chrono::Duration::seconds(amount)),
                'm' => Some(chrono::Duration::minutes(amount)),
                'h' => Some(chrono::Duration::hours(amount)),
                'd' => Some(chrono::Duration::days(amount)),
                _ => None,
            };

            if let Some(dur) = duration {
                return Ok(env.now() - dur);
            }
        }
    }

    // Try parsing as RFC3339
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }

    // Try parsing as just a date
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = date.and_hms_opt(0, 0, 0).unwrap();
        return Ok(DateTime::from_naive_utc_and_offset(dt, Utc));
    }

    // Try parsing as date + time
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Ok(DateTime::from_naive_utc_and_offset(dt, Utc));
    }

    anyhow::bail!("Could not parse time: {}", s)
}

/// List active file claims.
pub fn claims(
    env: &Env,
    format: OutputFormat,
    show_all: bool,
    mine_only: bool,
    limit: Option<usize>,
    since: Option<String>,
    agent: Option<&str>,
) -> Result<()> {
    let current_agent = env.resolve_agent(agent).unwrap_or_default();

    // A listing: it shows what it could read (the storage layer warns about
    // any unreadable line) rather than refusing. `--all` shows history, and
    // claims that ended long ago are only in the sealed segments.
    let set = if show_all {
        claimset::read_history_for_display(&env.paths.claims_path())?
    } else {
        claimset::read_for_display(&env.paths.claims_path())?
    };

    // Parse --since time if provided
    let since_time = if let Some(ref since_str) = since {
        Some(parse_time_spec(env, since_str)?)
    } else {
        None
    };

    let now = env.now();
    let claims_list = list_claims(
        &set,
        &ListFilter {
            show_all,
            mine: mine_only.then_some(current_agent.as_str()),
            since: since_time,
            by_recency: since.is_some() || limit.is_some(),
            limit,
        },
        now,
    );

    // Prepare structured output. Cache presence lookups per agent - multiple
    // claims are commonly held by the same agent, and each lookup is a
    // small file read.
    let mut presence_cache: std::collections::HashMap<String, Presence> =
        std::collections::HashMap::new();
    let claim_infos: Vec<ClaimInfo> = claims_list
        .iter()
        .map(|c| {
            let presence = *presence_cache
                .entry(c.agent.clone())
                .or_insert_with(|| presence::agent_presence(&env.paths, &c.agent, env.now()));
            ClaimInfo {
                agent: c.agent.clone(),
                patterns: c.patterns.clone(),
                active: c.active,
                expires_at: c.expires_at,
                expires_in_secs: (c.expires_at - now).num_seconds(),
                message: c.message.clone(),
                stale: presence.is_stale(),
            }
        })
        .collect();

    // Build advice
    let mut advice = Vec::new();
    if !claim_infos.is_empty() && !current_agent.is_empty() {
        // Suggest releasing claims if the agent has any
        let has_agent_claims = claim_infos.iter().any(|c| c.agent == current_agent);
        if has_agent_claims {
            advice.push("rite claims release --all".to_string());
        }
    }

    match format {
        OutputFormat::Json => {
            let output = ClaimsOutput {
                claims: claim_infos,
                advice,
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            return Ok(());
        }
        OutputFormat::Pretty => {
            if claims_list.is_empty() {
                println!("No active claims.");
                return Ok(());
            }

            // Group claims by type: files vs URI schemes
            let mut file_claims: Vec<_> = Vec::new();
            let mut uri_claims: std::collections::HashMap<String, Vec<_>> =
                std::collections::HashMap::new();

            for claim in &claims_list {
                let first_pattern = claim.patterns.first().map(|s| s.as_str()).unwrap_or("");
                if is_uri(first_pattern) {
                    let scheme = first_pattern
                        .split("://")
                        .next()
                        .unwrap_or("uri")
                        .to_string();
                    uri_claims.entry(scheme).or_default().push(claim);
                } else {
                    file_claims.push(claim);
                }
            }

            let format_claim = |claim: &&FileClaim, current_agent: &str, now: DateTime<Utc>| {
                let remaining = (claim.expires_at - now).num_minutes();
                let status = if claimset::is_expired(claim, now) {
                    "expired".red()
                } else if !claim.active {
                    "released".dimmed()
                } else {
                    format!("expires in {}m", remaining).green()
                };

                let agent_display = if claim.agent == current_agent {
                    claim.agent.cyan().bold()
                } else {
                    claim.agent.yellow().normal()
                };

                // Display patterns relative to cwd when possible
                let display_patterns: Vec<String> =
                    claim.patterns.iter().map(|p| display_pattern(p)).collect();

                // Presence is reported, never used to change lock behavior -
                // a stale claim still shows its normal expiry status above.
                let stale_marker =
                    if presence::agent_presence(&env.paths, &claim.agent, env.now()).is_stale() {
                        " [STALE - holder unreachable]".red().to_string()
                    } else {
                        String::new()
                    };

                println!(
                    "  {:<16} {:<30} {}{}",
                    agent_display,
                    display_patterns.join(", ").dimmed(),
                    status,
                    stale_marker
                );
            };

            // Display file claims first
            if !file_claims.is_empty() {
                println!("{}", "File Claims:".bold());
                for claim in &file_claims {
                    format_claim(claim, &current_agent, now);
                }
            }

            // Display URI claims grouped by scheme
            let mut schemes: Vec<_> = uri_claims.keys().collect();
            schemes.sort();
            for scheme in schemes {
                if let Some(claims) = uri_claims.get(scheme) {
                    println!("{}", format!("{} Claims:", scheme).bold());
                    for claim in claims {
                        format_claim(claim, &current_agent, now);
                    }
                }
            }

            // Fallback if we had claims but no groupings (shouldn't happen)
            if file_claims.is_empty() && uri_claims.is_empty() {
                println!("{}", "Active Claims:".bold());
                for claim in &claims_list {
                    format_claim(claim, &current_agent, now);
                }
            }
        }
        OutputFormat::Text => {
            for claim in &claims_list {
                let display_patterns: Vec<String> =
                    claim.patterns.iter().map(|p| display_pattern(p)).collect();
                let remaining_mins = (claim.expires_at - now).num_minutes().max(0);
                let stale =
                    presence::agent_presence(&env.paths, &claim.agent, env.now()).is_stale();
                let reason = claim
                    .message
                    .as_ref()
                    .map(|m| format!("  \"{}\"", m))
                    .unwrap_or_default();

                println!(
                    "{}  {}  {}m remaining  stale:{}{}",
                    display_patterns.join(", "),
                    claim.agent,
                    remaining_mins,
                    stale,
                    reason
                );
            }
        }
    }

    Ok(())
}

/// Release file claims.
#[instrument(skip(patterns, agent), fields(pattern_count = patterns.len(), release_all))]
pub fn release(
    env: &Env,
    patterns: Vec<String>,
    release_all: bool,
    agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let agent_name = env.require_agent(agent)?;

    // Expand release patterns to absolute paths
    let expanded_patterns: Vec<String> = patterns.iter().map(|p| expand_pattern(p)).collect();

    // Releasing acts on what the log says we own. A damaged log refuses:
    // the unreadable line could be the re-tag that bound a claim to a
    // session attachment.
    let set = claimset::read_for_decision(&env.paths.claims_path())?;

    let now = env.now();

    // Matching is exact modulo one trailing `/`, not overlap: a directory is
    // stored with a trailing `/` only once it exists (see `expand_pattern`),
    // so the same claim can be recorded with or without one depending on
    // when it was staked. `release src/` must still not release a claim on
    // `src/a.rs` -- that is an overlap, not the same pattern.
    let selection = select_own(&set, &agent_name, now, |claim| {
        release_all
            || expanded_patterns.is_empty()
            || expanded_patterns.iter().any(|p| {
                claim
                    .patterns
                    .iter()
                    .any(|claimed| same_claim_pattern(claimed, p))
            })
    });
    report_owned_skips(&selection.owned);

    let mut output = ReleaseOutput {
        released: Vec::new(),
        count: 0,
        skipped: selection
            .owned
            .iter()
            .map(|c| ClaimRef::skipped(c))
            .collect(),
    };

    for claim in selection.chosen {
        let release_record = claim.release(env.now());
        append_record(&env.paths.claims_path(), &release_record)?;
        output.released.push(ClaimRef::of(claim));
        output.count += 1;

        // Post release message (use absolute patterns for clarity)
        let display_patterns: Vec<String> =
            claim.patterns.iter().map(|p| display_pattern(p)).collect();
        let msg = Message::new(
            &agent_name,
            "claims",
            format!("Released {}", display_patterns.join(", ")),
            env.now(),
            env.new_id(),
        )
        .with_meta(MessageMeta::Release {
            patterns: display_patterns,
        });
        append_record(&env.paths.channel_path("claims"), &msg)?;
    }

    if output.count > 0 {
        auto_commit_after_release(env.paths.data_dir(), "claims");
    }
    output::emit(&output, format)
}

/// Output from the `claims check` command.
#[derive(Debug, Serialize)]
pub struct CheckClaimOutput {
    /// The file/pattern that was checked
    pub path: String,
    /// Whether the path is safe to edit (no conflicts)
    pub safe: bool,
    /// Conflicting claims (if any)
    pub conflicts: Vec<ClaimConflict>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ClaimConflict {
    /// Agent who holds the claim
    pub agent: String,
    /// The pattern that matches
    pub pattern: String,
    /// When the claim expires
    pub expires_at: DateTime<Utc>,
    /// Seconds until expiration
    pub expires_in_secs: i64,
    /// True when the blocking agent's presence heartbeat has lapsed - a
    /// caller can use this to tell "blocked by a live agent" (false, go
    /// coordinate) from "blocked by a corpse" (true, holder is presumed
    /// gone) apart. Report only: the conflict still stands either way,
    /// nothing here releases the blocking claim.
    pub stale: bool,
}

/// Exit status when the path is safe to edit (no active claim overlaps it).
pub const EXIT_SAFE: i32 = 0;
/// Exit status when an active claim overlaps the path.
pub const EXIT_CONFLICT: i32 = 1;
/// Exit status when the claims log could not be read: an I/O or lock error,
/// or a record this build could not read cleanly. Distinct from
/// [`EXIT_CONFLICT`] on purpose -- `claims check` is a safety gate other
/// commands script against, and a caller must be able to tell "rite could
/// not tell" from "someone else has it" apart. See AGENTS.md's `claims
/// check` exit codes.
pub const EXIT_READ_ERROR: i32 = 2;

/// Report that the claims log could not be read cleanly, and exit
/// [`EXIT_READ_ERROR`].
///
/// This is not an anyhow error because the exit status carries meaning (see
/// [`EXIT_READ_ERROR`]) and must not collapse into `main`'s generic exit `1`
/// for an `Err` -- that is [`EXIT_CONFLICT`]'s code, and a caller must be
/// able to tell "rite could not tell" from "someone else has it" apart.
/// `problem` describes what went wrong: either an I/O or lock error opening
/// or reading the file, or -- a damaged record is not itself an `Err` from
/// `read_records_reporting`, it comes back as `Ok` with issues attached,
/// same as `sessions::ensure_readable` treats it -- a summary of what was
/// unreadable.
fn unreadable_claims_log(
    problem: &str,
    kind: ErrorKind,
    checked_path: &str,
    format: OutputFormat,
) -> ! {
    let human = format!(
        "{problem}; cannot confirm {checked_path} is unclaimed. Inspect with `rite doctor`, quarantine torn or junk lines with `rite doctor --repair --yes`, then retry."
    );
    match format {
        OutputFormat::Json => {
            // The error envelope, plus `path` and `safe: null` so a caller
            // reading `.safe` gets neither true nor false.
            #[derive(Serialize)]
            struct ErrorOutput<'a> {
                path: &'a str,
                safe: Option<bool>,
                error: ErrorBody,
            }
            let output = ErrorOutput {
                path: checked_path,
                safe: None,
                error: ErrorBody {
                    kind,
                    message: human.clone(),
                    exit_code: EXIT_READ_ERROR,
                    fields: Default::default(),
                },
            };
            match serde_json::to_string_pretty(&output) {
                Ok(text) => println!("{}", text),
                Err(_) => eprintln!("{}", human),
            }
        }
        OutputFormat::Pretty => {
            eprintln!("{} {}", "Error:".red().bold(), human);
        }
        OutputFormat::Text => {
            eprintln!("error  {}  \"{}\"", checked_path, human);
        }
    }
    std::process::exit(EXIT_READ_ERROR);
}

/// Check if a file/pattern conflicts with existing claims.
/// Returns Ok(true) if safe, Ok(false) if conflict exists.
/// Exits with code [`EXIT_CONFLICT`] on conflict for easy shell scripting,
/// and with [`EXIT_READ_ERROR`] if the claims log cannot be read cleanly --
/// this is a safety gate, so it fails closed rather than reporting "safe" on
/// an I/O or lock error or a damaged record.
pub fn check_claim(
    env: &Env,
    path: String,
    format: OutputFormat,
    agent: Option<&str>,
) -> Result<bool> {
    let current_agent = env.resolve_agent(agent).unwrap_or_default();
    let now = env.now();

    // Expand path to absolute for matching against stored claims
    let expanded_path = expand_valid_pattern(&path)?;

    // Fail closed: an I/O or lock error must not read as "no claims", and a
    // damaged record must not read as "no holder" -- either could hide an
    // active claim this path would otherwise collide with. Both branches
    // below exit directly rather than propagating an `Err`, since `main`'s
    // generic handling of a propagated `Err` would exit `1` -- the same
    // code as [`EXIT_CONFLICT`].
    let set = match read_records_reporting::<FileClaim>(&env.paths.claims_path()) {
        Ok((records, issues)) => match ClaimSet::from_log(&records, &issues) {
            Ok(set) => set,
            Err(damage) => unreadable_claims_log(
                &format!("{} has {damage}", env.paths.claims_path().display()),
                ErrorKind::DamagedLog,
                &path,
                format,
            ),
        },
        Err(e) => unreadable_claims_log(
            &format!(
                "Failed to read {}: {e:#}",
                env.paths.claims_path().display()
            ),
            ErrorKind::Io,
            &path,
            format,
        ),
    };

    // Exactly the test `claims stake` applies, so a check predicts the
    // stake: a directory is not safe while a claim covers anything in it.
    // Our own claims are not conflicts here.
    let requested = [expanded_path];
    let conflicts: Vec<ClaimConflict> = set
        .conflicts(&requested, Some(&current_agent), now)
        .into_iter()
        .map(|c| ClaimConflict {
            agent: c.claim.agent.clone(),
            pattern: display_pattern(c.held),
            expires_at: c.claim.expires_at,
            expires_in_secs: (c.claim.expires_at - now).num_seconds(),
            stale: presence::agent_presence(&env.paths, &c.claim.agent, env.now()).is_stale(),
        })
        .collect();

    let safe = conflicts.is_empty();

    let output = CheckClaimOutput {
        path: path.clone(),
        safe,
        conflicts,
        advice: vec![], // Informational command, no advice needed
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Pretty => {
            if safe {
                println!("{} {} is safe to edit", "✓".green(), path.cyan());
            } else {
                println!("{} {} has conflicts:", "✗".red(), path.cyan());
                for conflict in &output.conflicts {
                    let expires = format_duration(conflict.expires_in_secs as u64);
                    let stale_marker = if conflict.stale {
                        " [STALE - holder unreachable]".red().to_string()
                    } else {
                        String::new()
                    };
                    println!(
                        "  {} claimed {} (expires in {}){}",
                        conflict.agent.yellow(),
                        conflict.pattern.dimmed(),
                        expires,
                        stale_marker
                    );
                }
            }
        }
        OutputFormat::Text => {
            if safe {
                println!("unclaimed  {}", path);
            } else {
                for conflict in &output.conflicts {
                    let expires = format_duration(conflict.expires_in_secs as u64);
                    println!(
                        "claimed  {}  {}  \"expires in {}\"  stale:{}",
                        conflict.agent, path, expires, conflict.stale
                    );
                }
            }
        }
    }

    Ok(safe)
}

/// What blocks a stake of `patterns`: every held claim that overlaps one of
/// them, the staker's own included, as (requested pattern, holder, expiry).
/// Stake refuses unless this is empty, so claim semantics stay strict and a
/// hook never double-fires on a re-stake.
fn stake_conflicts(
    set: &ClaimSet,
    patterns: &[String],
    now: DateTime<Utc>,
) -> Vec<(String, String, DateTime<Utc>)> {
    set.conflicts(patterns, None, now)
        .into_iter()
        .map(|c| {
            (
                c.requested.to_string(),
                c.claim.agent.clone(),
                c.claim.expires_at,
            )
        })
        .collect()
}

/// `agent`'s held claims that `wanted` selects, split into those the generic
/// claim commands may change (`chosen`) and those bound to a session
/// attachment (`owned`). `owned` holds every owned claim of the agent,
/// wanted or not, as it always has: each is reported as skipped.
struct OwnSelection<'a> {
    chosen: Vec<&'a FileClaim>,
    owned: Vec<&'a FileClaim>,
}

fn select_own<'a>(
    set: &'a ClaimSet,
    agent: &str,
    now: DateTime<Utc>,
    wanted: impl Fn(&FileClaim) -> bool,
) -> OwnSelection<'a> {
    let mut selection = OwnSelection {
        chosen: Vec::new(),
        owned: Vec::new(),
    };
    for claim in set.active(now).filter(|c| c.agent == agent) {
        // A claim bound to a session attachment is mutated only by
        // `rite sessions detach|renew` with the matching attachment id.
        if claim.owner.is_some() {
            selection.owned.push(claim);
        } else if wanted(claim) {
            selection.chosen.push(claim);
        }
    }
    selection
}

fn report_owned_skips(owned: &[&FileClaim]) {
    for claim in owned {
        eprintln!(
            "{} {} is owned by session attachment {}; use rite sessions detach or renew",
            "Skipped:".yellow(),
            claim.patterns.join(", "),
            claim.owner.as_deref().unwrap_or_default()
        );
    }
}

/// Which claims `claims list` shows, in display order.
struct ListFilter<'a> {
    /// Released and expired claims too.
    show_all: bool,
    /// Only this agent's claims.
    mine: Option<&'a str>,
    /// Only claims whose latest record is at least this recent.
    since: Option<DateTime<Utc>>,
    /// Most recent first; otherwise soonest expiry first.
    by_recency: bool,
    limit: Option<usize>,
}

fn list_claims<'a>(
    set: &'a ClaimSet,
    filter: &ListFilter<'_>,
    now: DateTime<Utc>,
) -> Vec<&'a FileClaim> {
    let mut list: Vec<&FileClaim> = set
        .latest()
        .iter()
        .filter(|c| filter.mine.is_none_or(|a| a == c.agent))
        .filter(|c| filter.show_all || claimset::is_active(c, now))
        .filter(|c| filter.since.is_none_or(|since| c.ts >= since))
        .collect();
    if filter.by_recency {
        list.sort_by_key(|claim| std::cmp::Reverse(claim.ts));
    } else {
        list.sort_by_key(|claim| claim.expires_at);
    }
    if let Some(n) = filter.limit {
        list.truncate(n);
    }
    list
}

fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_future_base_aliases() {
        assert_eq!(
            windows_base("C://repo/./sub/../NewFile.rs"),
            "C:/repo/NewFile.rs"
        );
        assert_eq!(windows_base("C:/../../leaf"), "C:/leaf");
        assert_eq!(windows_base("C:/dir. /file . ."), "C:/dir/file");
        assert_eq!(windows_base("C:/dir*/sub. /*.rs. "), "C:/dir*/sub/*.rs");
        assert_eq!(
            windows_base("//host/share/dir./file "),
            "//host/share/dir/file"
        );
        assert_eq!(
            windows_base("//host/share/../dir//file"),
            "//host/share/dir/file"
        );
        assert_eq!(windows_base(r"C:/\[wip\]/sub/../file"), r"C:/\[wip\]/file");
    }

    #[test]
    fn test_expand_pattern() {
        // Absolute paths pass through unchanged
        assert_eq!(expand_pattern("/home/user/src/**"), "/home/user/src/**");

        // Relative paths get expanded (depends on cwd, so just check it's absolute)
        let expanded = expand_pattern("src/**");
        assert!(
            is_absolute_path(&expanded) && !expanded.contains('\\'),
            "Should be absolute and /-separated: {}",
            expanded
        );
        assert!(
            expanded.ends_with("src/**"),
            "Should preserve glob: {}",
            expanded
        );
    }

    #[test]
    fn test_display_pattern() {
        // All patterns are displayed as-is (absolute paths for clarity)
        assert_eq!(
            display_pattern("/some/other/path/**"),
            "/some/other/path/**"
        );
        assert_eq!(display_pattern("/home/user/src/**"), "/home/user/src/**");

        // URIs pass through unchanged
        assert_eq!(
            display_pattern("bead://project/bd-123"),
            "bead://project/bd-123"
        );
    }

    #[test]
    fn test_expand_pattern_uri() {
        // URIs pass through unchanged
        assert_eq!(expand_pattern("bead://rite/bd-123"), "bead://rite/bd-123");
        assert_eq!(expand_pattern("db://myapp/users"), "db://myapp/users");
        assert_eq!(expand_pattern("port://8080"), "port://8080");
    }

    #[test]
    fn test_display_pattern_uri() {
        // URIs display as-is
        assert_eq!(display_pattern("bead://rite/bd-123"), "bead://rite/bd-123");
        assert_eq!(display_pattern("db://myapp/*"), "db://myapp/*");
    }

    // Integration tests that need project setup are moved to tests/integration/
    // since they require the global data directory to be mocked
}

/// Differential tests: the ClaimSet-based selections above against the
/// hand-written folds they replaced (bn-14u3), transcribed from 0307d18 with
/// `Utc::now()` lifted to a parameter. Generated input is undamaged, never
/// sits on the expiry boundary, and, for the owner-sensitive selections,
/// keeps each claim's owner fixed (the old code never inherited owners).
/// Outside that domain the behaviour changed on purpose; see CHANGELOG.
#[cfg(test)]
mod legacy_differential {
    use super::*;
    use crate::core::claims::testgen::*;
    use proptest::prelude::*;
    use std::collections::HashMap;
    use ulid::Ulid;

    /// `claim`'s `append_if` predicate: true when the stake may proceed.
    fn legacy_stake_allowed(
        existing_claims: &[FileClaim],
        patterns_for_check: &[String],
        now: DateTime<Utc>,
    ) -> bool {
        let mut active: HashMap<Ulid, &FileClaim> = HashMap::new();
        for c in existing_claims {
            active.insert(c.id, c);
        }
        for c in active.values() {
            if !c.active || c.expires_at < now {
                continue;
            }
            for new_pat in patterns_for_check {
                for existing_pat in &c.patterns {
                    if claim_pattern::overlap(new_pat, existing_pat) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// `check_conflicts_including_self`.
    fn legacy_conflicts_including_self(
        new_patterns: &[String],
        claims: &[FileClaim],
        now: DateTime<Utc>,
    ) -> Vec<(String, String, DateTime<Utc>)> {
        let mut conflicts = Vec::new();
        let mut active: HashMap<Ulid, &FileClaim> = HashMap::new();
        for claim in claims {
            active.insert(claim.id, claim);
        }
        for claim in active.values() {
            if !claim.active || claim.expires_at < now {
                continue;
            }
            for new_pat in new_patterns {
                for existing_pat in &claim.patterns {
                    if claim_pattern::overlap(new_pat, existing_pat) {
                        conflicts.push((new_pat.clone(), claim.agent.clone(), claim.expires_at));
                    }
                }
            }
        }
        conflicts
    }

    /// `check_claim`'s conflict loop, as (agent, pattern, expires_at).
    fn legacy_check(
        all_claims: Vec<FileClaim>,
        expanded_path: &str,
        current_agent: &str,
        now: DateTime<Utc>,
    ) -> Vec<(String, String, DateTime<Utc>)> {
        let mut active: HashMap<Ulid, FileClaim> = HashMap::new();
        for claim in all_claims {
            active.insert(claim.id, claim);
        }
        let mut conflicts = Vec::new();
        for claim in active.values() {
            if claim.agent == current_agent {
                continue;
            }
            if !claim.active || claim.expires_at < now {
                continue;
            }
            for pattern in &claim.patterns {
                if claim_pattern::overlap(expanded_path, pattern) {
                    conflicts.push((claim.agent.clone(), pattern.clone(), claim.expires_at));
                }
            }
        }
        conflicts
    }

    /// The selection loop shared by `extend_claims` and `release`: ids
    /// acted on, and ids reported as skipped because a session owns them.
    fn legacy_select_own(
        all_claims: Vec<FileClaim>,
        agent_name: &str,
        now: DateTime<Utc>,
        wanted: impl Fn(&FileClaim) -> bool,
    ) -> (Vec<Ulid>, Vec<Ulid>) {
        let mut active: HashMap<Ulid, FileClaim> = HashMap::new();
        for claim in all_claims {
            active.insert(claim.id, claim);
        }
        let (mut chosen, mut owned) = (Vec::new(), Vec::new());
        for claim in active.values() {
            if claim.agent != agent_name {
                continue;
            }
            if !claim.active || claim.expires_at < now {
                continue;
            }
            if claim.owner.is_some() {
                owned.push(claim.id);
                continue;
            }
            if wanted(claim) {
                chosen.push(claim.id);
            }
        }
        (chosen, owned)
    }

    /// `claims`'s filter, sort and limit, as the listed records.
    #[allow(clippy::too_many_arguments)]
    fn legacy_list(
        all_claims: Vec<FileClaim>,
        show_all: bool,
        mine_only: bool,
        current_agent: &str,
        since_time: Option<DateTime<Utc>>,
        by_recency: bool,
        limit: Option<usize>,
        now: DateTime<Utc>,
    ) -> Vec<FileClaim> {
        let mut active: HashMap<Ulid, FileClaim> = HashMap::new();
        for claim in all_claims {
            active.insert(claim.id, claim);
        }
        let mut claims_list: Vec<_> = active
            .values()
            .filter(|c| {
                if mine_only && c.agent != current_agent {
                    return false;
                }
                if !show_all && (!c.active || c.expires_at < now) {
                    return false;
                }
                if let Some(since_dt) = since_time
                    && c.ts < since_dt
                {
                    return false;
                }
                true
            })
            .collect();
        if by_recency {
            claims_list.sort_by_key(|claim| std::cmp::Reverse(claim.ts));
        } else {
            claims_list.sort_by_key(|claim| claim.expires_at);
        }
        if let Some(n) = limit {
            claims_list.truncate(n);
        }
        claims_list.into_iter().cloned().collect()
    }

    fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
        v.sort();
        v
    }

    fn arb_patterns() -> impl Strategy<Value = Vec<String>> {
        proptest::collection::vec(arb_pattern(), 1..3)
    }

    proptest! {
        #[test]
        fn stake_matches_legacy(log in arb_log(), now in arb_now(), patterns in arb_patterns()) {
            let set = ClaimSet::fold(&log);
            let new = stake_conflicts(&set, &patterns, now);
            prop_assert_eq!(new.is_empty(), legacy_stake_allowed(&log, &patterns, now));
            prop_assert_eq!(
                sorted(new),
                sorted(legacy_conflicts_including_self(&patterns, &log, now))
            );
        }

        #[test]
        fn check_matches_legacy(
            log in arb_log(),
            now in arb_now(),
            path in arb_pattern(),
            me in proptest::sample::select(AGENTS),
        ) {
            let set = ClaimSet::fold(&log);
            let requested = [path.clone()];
            let new: Vec<_> = set
                .conflicts(&requested, Some(me), now)
                .into_iter()
                .map(|c| (c.claim.agent.clone(), c.held.to_string(), c.claim.expires_at))
                .collect();
            prop_assert_eq!(sorted(new), sorted(legacy_check(log, &path, me, now)));
        }

        #[test]
        fn extend_and_release_select_as_legacy(
            log in arb_owner_stable_log(),
            now in arb_now(),
            me in proptest::sample::select(AGENTS),
            patterns in arb_patterns(),
            release_all in any::<bool>(),
        ) {
            let set = ClaimSet::fold(&log);
            let ids = |v: &[&FileClaim]| sorted(v.iter().map(|c| c.id).collect::<Vec<_>>());
            // extend_claims
            let wanted = |c: &FileClaim| {
                c.patterns.iter().any(|p| patterns.iter().any(|q| claim_pattern::overlap(p, q)))
            };
            let new = select_own(&set, me, now, wanted);
            let (chosen, owned) = legacy_select_own(log.clone(), me, now, wanted);
            prop_assert_eq!(ids(&new.chosen), sorted(chosen));
            prop_assert_eq!(ids(&new.owned), sorted(owned));
            // release
            let wanted = |c: &FileClaim| {
                release_all
                    || patterns.iter().any(|p| c.patterns.iter().any(|q| same_claim_pattern(q, p)))
            };
            let new = select_own(&set, me, now, wanted);
            let (chosen, owned) = legacy_select_own(log, me, now, wanted);
            prop_assert_eq!(ids(&new.chosen), sorted(chosen));
            prop_assert_eq!(ids(&new.owned), sorted(owned));
        }

        #[test]
        fn list_matches_legacy(
            log in arb_log(),
            now in arb_now(),
            show_all in any::<bool>(),
            mine in proptest::option::of(proptest::sample::select(AGENTS)),
            since in proptest::option::of(arb_now()),
            limit in proptest::option::of(0usize..6),
            recency in any::<bool>(),
        ) {
            let set = ClaimSet::fold(&log);
            // `claims` sorts by recency whenever --limit is given.
            let by_recency = recency || limit.is_some();
            let filter = ListFilter { show_all, mine, since, by_recency, limit };
            // `claims list` never shows `owner`, the one field the owner
            // rule can change.
            let unowned = |c: FileClaim| FileClaim { owner: None, ..c };
            let new: Vec<FileClaim> =
                list_claims(&set, &filter, now).into_iter().cloned().map(unowned).collect();
            let old: Vec<FileClaim> = legacy_list(
                log, show_all, mine.is_some(), mine.unwrap_or_default(), since, by_recency, limit, now,
            )
            .into_iter()
            .map(unowned)
            .collect();
            if by_recency {
                // Every `ts` is distinct, so the order is total.
                prop_assert_eq!(new, old);
            } else {
                // Equal expiries tie; the old order among them was hash order.
                let key = |v: &[FileClaim]| {
                    sorted(v.iter().map(|c| (c.expires_at, c.id)).collect::<Vec<_>>())
                };
                prop_assert_eq!(key(&new), key(&old));
                prop_assert!(new.windows(2).all(|w| w[0].expires_at <= w[1].expires_at));
            }
        }
    }
}

#[derive(Serialize)]
struct CompactOutput {
    rotated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pruned_claims: Option<usize>,
}

/// `rite claims compact`: rotate the claims log now (see `core::claims`,
/// "Rotation"), waiting for the data directory if it is busy.
pub fn compact(env: &Env, format: OutputFormat) -> Result<()> {
    let dir = env.paths.data_dir().to_path_buf();
    let rotated = claimset::rotate(
        &env.paths.claims_path(),
        claimset::Wait::Block,
        env.now(),
        || claimset::sync_anchor(&dir),
    )?;
    let output = match &rotated {
        claimset::Rotated::Done(r) => {
            crate::sync::auto_commit::auto_commit_after_rotation(&dir, &r.segment);
            CompactOutput {
                rotated: true,
                reason: None,
                segment: Some(r.segment.display().to_string()),
                records_before: Some(r.records_before),
                records_after: Some(r.records_after),
                bytes_before: Some(r.bytes_before),
                bytes_after: Some(r.bytes_after),
                pruned_claims: Some(r.pruned_claims),
            }
        }
        claimset::Rotated::Busy | claimset::Rotated::Skipped(_) => CompactOutput {
            rotated: false,
            reason: Some(match &rotated {
                claimset::Rotated::Skipped(reason) => reason.clone(),
                _ => "the data directory is busy".to_string(),
            }),
            segment: None,
            records_before: None,
            records_after: None,
            bytes_before: None,
            bytes_after: None,
            pruned_claims: None,
        },
    };
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&output)?),
        _ => match &rotated {
            claimset::Rotated::Done(r) => println!(
                "Sealed {} records ({} bytes) as {}; claims.jsonl keeps {} records ({} bytes), {} ended claims left out.",
                r.records_before,
                r.bytes_before,
                r.segment.display(),
                r.records_after,
                r.bytes_after,
                r.pruned_claims
            ),
            _ => println!(
                "Not rotated: {}.",
                output.reason.as_deref().unwrap_or_default()
            ),
        },
    }
    Ok(())
}

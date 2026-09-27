use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use std::path::Path;
use tracing::instrument;

use super::OutputFormat;
use crate::core::claim::FileClaim;
use crate::core::claim_pattern::{self, is_uri};
use crate::core::identity::{require_agent, resolve_agent};
use crate::core::message::{Message, MessageMeta};
use crate::core::presence::{self, Presence};
use crate::core::project::{channel_path, claims_path, data_dir};
use crate::storage::jsonl::{append_if, append_record, read_records, read_records_reporting};
use crate::sync::auto_commit::{auto_commit_after_claim, auto_commit_after_release};

/// Expand a claim pattern to an absolute, canonicalized path.
/// Relative patterns are expanded from current working directory.
/// Glob wildcards are preserved.
/// URIs (patterns with schemes like "bead://") are passed through unchanged.
///
/// # Security
/// Canonicalizes the base path portion to resolve symlinks and normalize
/// path components like `.` and `..`, preventing path confusion attacks.
fn expand_pattern(pattern: &str) -> String {
    // URIs pass through unchanged - they're not file paths
    if is_uri(pattern) {
        return pattern.to_string();
    }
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
    let (abs_base, typed) = if base.starts_with('/') {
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
        Ok(canonical) => claim_pattern::escape(&canonical.to_string_lossy()),
        Err(_) if typed.starts_with('/') => typed.to_string(),
        Err(_) if typed.is_empty() => claim_pattern::escape(&cwd.to_string_lossy()),
        Err(_) => {
            let cwd = claim_pattern::escape(&cwd.to_string_lossy());
            format!("{}/{}", cwd.trim_end_matches('/'), typed)
        }
    };

    // Recombine with glob suffix
    if suffix.is_empty() {
        // A literal claims its subtree only when it ends in `/` (see
        // `claim_pattern`). Mark directories that exist, and keep a slash
        // the user typed, which canonicalization strips. A file stays exact,
        // so `src/a.rs` never collides with `src/*.md` via `src/a.rs/x.md`.
        let mut expanded = escaped_base;
        if (is_dir || pattern.ends_with('/')) && !expanded.ends_with('/') {
            expanded.push('/');
        }
        expanded
    } else {
        let base_str = escaped_base.trim_end_matches('/');
        let suffix_str = suffix.trim_start_matches('/');
        format!("{}/{}", base_str, suffix_str)
    }
}

/// Expand a pattern and refuse one that does not parse. A stored invalid
/// pattern would overlap everything in its namespace (see
/// `claim_pattern`), so it is rejected here rather than written.
fn expand_valid_pattern(pattern: &str) -> Result<String> {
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
}

/// Claim files for editing.
#[instrument(skip(options), fields(pattern_count = options.patterns.len(), ttl = options.ttl, extend = options.extend.is_some()))]
pub fn claim(options: ClaimOptions) -> Result<()> {
    let agent_name = require_agent(options.agent.as_deref())?;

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
        return extend_claims(&expanded, options.ttl, &agent_name);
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
    );

    // Atomic check-and-stake: fail if ANY active claim (including our own) holds overlapping patterns
    // This prevents double-firing hooks and ensures claim semantics are strict
    let patterns_for_check = expanded_patterns.clone();
    let acquired = append_if(&claims_path(), &claim, |existing_claims| {
        let now = Utc::now();

        // Build active claims map (latest state per claim ID)
        let mut active: std::collections::HashMap<ulid::Ulid, &FileClaim> =
            std::collections::HashMap::new();
        for c in existing_claims {
            active.insert(c.id, c);
        }

        // Check for ANY overlapping active claim (including our own)
        for c in active.values() {
            // Skip inactive or expired
            if !c.active || c.expires_at < now {
                continue;
            }

            // Check for pattern overlap
            for new_pat in &patterns_for_check {
                for existing_pat in &c.patterns {
                    if claim_pattern::overlap(new_pat, existing_pat) {
                        return false; // Conflict - don't append
                    }
                }
            }
        }

        true // No conflicts - safe to append
    })
    .with_context(|| "Failed to stake claim")?;

    if !acquired {
        // Re-read claims to provide helpful error message
        let claims: Vec<FileClaim> = read_records(&claims_path())?;
        let conflicts = check_conflicts_including_self(&expanded_patterns, &claims);

        let now = Utc::now();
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
                    "sleep {} && rite claim {}",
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
                    format!("rite release {}", options.patterns.join(" ")).dimmed()
                );
            }
        }

        anyhow::bail!("Cannot claim - conflicts with existing claims");
    }

    // Post message to #claims (use absolute patterns for clarity)
    let display_patterns: Vec<String> = expanded_patterns.clone();
    let body = if let Some(msg) = &options.message {
        format!("Claimed {} ({})", display_patterns.join(", "), msg)
    } else {
        format!("Claimed {}", display_patterns.join(", "))
    };

    let claim_msg = Message::new(&agent_name, "claims", &body).with_meta(MessageMeta::Claim {
        patterns: display_patterns.clone(),
        ttl_secs: options.ttl,
    });

    append_record(&channel_path("claims"), &claim_msg)?;
    auto_commit_after_claim(&data_dir(), &display_patterns);

    // Output (use absolute patterns for clarity)
    println!(
        "{} Claimed {} pattern(s) for {}",
        "Success:".green(),
        display_patterns.len(),
        format_duration(options.ttl)
    );
    for pattern in &display_patterns {
        println!("  {}", pattern.cyan());
    }

    Ok(())
}

/// Extend TTL on existing claims matching the given pattern.
fn extend_claims(patterns: &[String], ttl: u64, agent_name: &str) -> Result<()> {
    let all_claims: Vec<FileClaim> = read_records(&claims_path())?;
    let now = Utc::now();

    // Build active claims map
    let mut active: std::collections::HashMap<ulid::Ulid, FileClaim> =
        std::collections::HashMap::new();
    for claim in all_claims {
        active.insert(claim.id, claim);
    }

    let mut extended_count = 0;

    for claim in active.values() {
        // Only extend our own claims
        if claim.agent != agent_name {
            continue;
        }

        // Skip inactive or expired
        if !claim.active || claim.expires_at < now {
            continue;
        }

        // A claim bound to a session attachment is mutated only by
        // `rite sessions detach|renew` with the matching attachment id.
        if let Some(owner) = &claim.owner {
            eprintln!(
                "{} {} is owned by session attachment {}; use rite sessions detach or renew",
                "Skipped:".yellow(),
                claim.patterns.join(", "),
                owner
            );
            continue;
        }

        let matches = claim
            .patterns
            .iter()
            .any(|p| patterns.iter().any(|q| claim_pattern::overlap(p, q)));

        if matches {
            // Create extended claim (new record with same ID but new expiry)
            let extended = claim.extend(ttl);
            append_record(&claims_path(), &extended)?;
            extended_count += 1;

            // Post system message for claim extension
            let display_patterns: Vec<String> =
                claim.patterns.iter().map(|p| display_pattern(p)).collect();
            let body = format!(
                "Claim extended: {} by {} (expires in {})",
                display_patterns.join(", "),
                agent_name,
                format_duration(ttl)
            );
            let msg =
                Message::new(agent_name, "claims", &body).with_meta(MessageMeta::ClaimExtended {
                    patterns: display_patterns,
                    ttl_secs: ttl,
                });
            append_record(&channel_path("claims"), &msg)?;
        }
    }

    if extended_count == 0 {
        println!("No matching claims to extend.");
    } else {
        println!(
            "{} Extended {} claim(s) for {}",
            "Success:".green(),
            extended_count,
            format_duration(ttl)
        );
    }

    Ok(())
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
fn parse_time_spec(s: &str) -> Result<DateTime<Utc>> {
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
                return Ok(Utc::now() - dur);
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
    format: OutputFormat,
    show_all: bool,
    mine_only: bool,
    limit: Option<usize>,
    since: Option<String>,
    agent: Option<&str>,
) -> Result<()> {
    let current_agent = resolve_agent(agent).unwrap_or_default();

    let all_claims: Vec<FileClaim> = read_records(&claims_path())?;

    // Build active claims map (latest state per claim ID)
    let mut active: std::collections::HashMap<ulid::Ulid, FileClaim> =
        std::collections::HashMap::new();
    for claim in all_claims {
        active.insert(claim.id, claim);
    }

    // Parse --since time if provided
    let since_time = if let Some(ref since_str) = since {
        Some(parse_time_spec(since_str)?)
    } else {
        None
    };

    // Filter and sort
    let now = Utc::now();
    let mut claims_list: Vec<_> = active
        .values()
        .filter(|c| {
            if mine_only && c.agent != current_agent {
                return false;
            }
            if !show_all && (!c.active || c.expires_at < now) {
                return false;
            }
            // Filter by --since if provided
            if let Some(since_dt) = since_time
                && c.ts < since_dt
            {
                return false;
            }
            true
        })
        .collect();

    // Sort by creation time (most recent first) when using --since or --limit
    // Otherwise sort by expiration time
    if since.is_some() || limit.is_some() {
        claims_list.sort_by_key(|claim| std::cmp::Reverse(claim.ts));
    } else {
        claims_list.sort_by_key(|claim| claim.expires_at);
    }

    // Apply limit if provided
    if let Some(n) = limit {
        claims_list.truncate(n);
    }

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
                .or_insert_with(|| presence::agent_presence(&c.agent));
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
                let status = if claim.expires_at < now {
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
                let stale_marker = if presence::agent_presence(&claim.agent).is_stale() {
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
                let stale = presence::agent_presence(&claim.agent).is_stale();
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
pub fn release(patterns: Vec<String>, release_all: bool, agent: Option<&str>) -> Result<()> {
    let agent_name = require_agent(agent)?;

    // Expand release patterns to absolute paths
    let expanded_patterns: Vec<String> = patterns.iter().map(|p| expand_pattern(p)).collect();

    let all_claims: Vec<FileClaim> = read_records(&claims_path())?;

    // Build active claims map
    let mut active: std::collections::HashMap<ulid::Ulid, FileClaim> =
        std::collections::HashMap::new();
    for claim in all_claims {
        active.insert(claim.id, claim);
    }

    let now = Utc::now();
    let mut released_count = 0;

    for claim in active.values() {
        // Only release our own claims
        if claim.agent != agent_name {
            continue;
        }

        // Skip inactive or expired
        if !claim.active || claim.expires_at < now {
            continue;
        }

        // A claim bound to a session attachment is mutated only by
        // `rite sessions detach|renew` with the matching attachment id.
        if let Some(owner) = &claim.owner {
            eprintln!(
                "{} {} is owned by session attachment {}; use rite sessions detach or renew",
                "Skipped:".yellow(),
                claim.patterns.join(", "),
                owner
            );
            continue;
        }

        // Check if we should release this one. Matching is exact modulo one
        // trailing `/`, not overlap: a directory is stored with a trailing
        // `/` only once it exists (see `expand_pattern`), so the same claim
        // can be recorded with or without one depending on when it was
        // staked. `release src/` must still not release a claim on
        // `src/a.rs` -- that is an overlap, not the same pattern.
        let should_release = release_all
            || expanded_patterns.is_empty()
            || expanded_patterns.iter().any(|p| {
                claim
                    .patterns
                    .iter()
                    .any(|claimed| same_claim_pattern(claimed, p))
            });

        if should_release {
            let release_record = claim.release();
            append_record(&claims_path(), &release_record)?;
            released_count += 1;

            // Post release message (use absolute patterns for clarity)
            let display_patterns: Vec<String> =
                claim.patterns.iter().map(|p| display_pattern(p)).collect();
            let msg = Message::new(
                &agent_name,
                "claims",
                format!("Released {}", display_patterns.join(", ")),
            )
            .with_meta(MessageMeta::Release {
                patterns: display_patterns,
            });
            append_record(&channel_path("claims"), &msg)?;
        }
    }

    if released_count == 0 {
        println!("No claims to release.");
    } else {
        auto_commit_after_release(&data_dir(), "claims");
        println!(
            "{} Released {} claim(s)",
            "Success:".green(),
            released_count
        );
    }

    Ok(())
}

/// Output from check-claim command.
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
fn unreadable_claims_log(problem: &str, checked_path: &str, format: OutputFormat) -> ! {
    let human = format!(
        "{problem}; cannot confirm {checked_path} is unclaimed. Inspect with `rite doctor`, repair the file, then retry."
    );
    match format {
        OutputFormat::Json => {
            #[derive(Serialize)]
            struct ErrorOutput<'a> {
                path: &'a str,
                safe: Option<bool>,
                error: String,
            }
            let output = ErrorOutput {
                path: checked_path,
                safe: None,
                error: human.clone(),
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
pub fn check_claim(path: String, format: OutputFormat, agent: Option<&str>) -> Result<bool> {
    let current_agent = resolve_agent(agent).unwrap_or_default();
    let now = Utc::now();

    // Expand path to absolute for matching against stored claims
    let expanded_path = expand_valid_pattern(&path)?;

    // Fail closed: an I/O or lock error must not read as "no claims", and a
    // damaged record must not read as "no holder" -- either could hide an
    // active claim this path would otherwise collide with. Both branches
    // below exit directly rather than propagating an `Err`, since `main`'s
    // generic handling of a propagated `Err` would exit `1` -- the same
    // code as [`EXIT_CONFLICT`].
    let all_claims = match read_records_reporting::<FileClaim>(&claims_path()) {
        Ok((records, issues)) if issues.is_empty() => records,
        Ok((_, issues)) => unreadable_claims_log(
            &format!(
                "{} has {} unreadable record(s) and {} damaged field(s)",
                claims_path().display(),
                issues.skipped.len(),
                issues.damaged.len(),
            ),
            &path,
            format,
        ),
        Err(e) => unreadable_claims_log(
            &format!("Failed to read {}: {e:#}", claims_path().display()),
            &path,
            format,
        ),
    };

    // Build active claims map
    let mut active: std::collections::HashMap<ulid::Ulid, FileClaim> =
        std::collections::HashMap::new();
    for claim in all_claims {
        active.insert(claim.id, claim);
    }

    // Find conflicts
    let mut conflicts = Vec::new();
    for claim in active.values() {
        // Skip our own claims
        if claim.agent == current_agent {
            continue;
        }

        // Skip inactive or expired
        if !claim.active || claim.expires_at < now {
            continue;
        }

        // Exactly the test `claims stake` applies, so a check predicts the
        // stake: a directory is not safe while a claim covers anything in it.
        for pattern in &claim.patterns {
            if claim_pattern::overlap(&expanded_path, pattern) {
                conflicts.push(ClaimConflict {
                    agent: claim.agent.clone(),
                    pattern: display_pattern(pattern), // Show relative when possible
                    expires_at: claim.expires_at,
                    expires_in_secs: (claim.expires_at - now).num_seconds(),
                    stale: presence::agent_presence(&claim.agent).is_stale(),
                });
            }
        }
    }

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

/// Check for conflicts including the agent's own claims.
/// Used when we want to fail if ANY claim (including our own) holds the pattern.
fn check_conflicts_including_self(
    new_patterns: &[String],
    claims: &[FileClaim],
) -> Vec<(String, String, chrono::DateTime<Utc>)> {
    let mut conflicts = Vec::new();
    let now = Utc::now();

    // Build active claims map
    let mut active: std::collections::HashMap<ulid::Ulid, &FileClaim> =
        std::collections::HashMap::new();
    for claim in claims {
        active.insert(claim.id, claim);
    }

    for claim in active.values() {
        // Skip inactive or expired
        if !claim.active || claim.expires_at < now {
            continue;
        }

        // Check for overlaps (including our own claims)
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
    fn test_expand_pattern() {
        // Absolute paths pass through unchanged
        assert_eq!(expand_pattern("/home/user/src/**"), "/home/user/src/**");

        // Relative paths get expanded (depends on cwd, so just check it's absolute)
        let expanded = expand_pattern("src/**");
        assert!(
            expanded.starts_with('/'),
            "Should be absolute: {}",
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

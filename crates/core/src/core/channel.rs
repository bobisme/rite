/// Validate a channel name.
///
/// Channel naming rules:
/// - Regular channels: lowercase alphanumeric + hyphens, 1-64 chars
///   - Examples: `general`, `backend`, `webapp-api`, `project-topic`
///   - Use hyphens to separate words: `my-channel` not `my.channel`
/// - DM channels: `_dm_{agent1}_{agent2}` where names are sorted alphabetically
/// - Reserved prefix: `_` for system channels
pub fn is_valid_channel_name(name: &str) -> bool {
    // DM channels have special format
    if name.starts_with("_dm_") {
        return name.len() <= 249 && is_valid_dm_channel(name);
    }
    if name.is_empty() || name.len() > 64 {
        return false;
    }

    // System channels start with _ but aren't DMs
    if name.starts_with('_') {
        // For now, only allow _dm_ prefix for system channels
        return false;
    }

    // Regular channels: lowercase alphanumeric + hyphens
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Validate a DM channel name format.
fn is_valid_dm_channel(name: &str) -> bool {
    dm_agents(name).is_some_and(|(a, b)| {
        !a.is_empty() && !b.is_empty() && a < b && dm_channel_name(&a, &b) == name
    })
}

// With a nonzero prefix a 128-character identity needs at most 114 base-62
// digits, even for names beginning with many zeros.
const ACTOR: &str = "0123456789abcdefghijklmnopqrstuvwxyz-/";
const COMPACT: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Create a DM channel name from two agent names.
/// The names are sorted alphabetically to ensure consistency.
pub fn dm_channel_name(agent1: &str, agent2: &str) -> String {
    let (a, b) = if agent1 < agent2 {
        (agent1, agent2)
    } else {
        (agent2, agent1)
    };
    // Keep ordinary DM filenames. A second underscore selects an escaped
    // pair, so legacy readers expecting two fields fail closed. Encode both
    // participants, including literal percent signs and field separators.
    if [a, b]
        .iter()
        .any(|s| s.contains(['/', '\\', '_']) || s.contains(".."))
    {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        const SAFE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC.remove(b'-');
        let escaped = format!(
            "_dm__{}_{}",
            utf8_percent_encode(a, SAFE),
            utf8_percent_encode(b, SAFE)
        );
        if escaped.len() > 249
            && a.len() <= 128
            && b.len() <= 128
            && let (Ok(left), Ok(right)) = (
                base_x::decode(ACTOR, &format!("1{a}")),
                base_x::decode(ACTOR, &format!("1{b}")),
            )
        {
            return format!(
                "_dm___{}_{}",
                base_x::encode(COMPACT, &left),
                base_x::encode(COMPACT, &right)
            );
        }
        return escaped;
    }
    format!("_dm_{}_{}", a, b)
}

/// Check if a channel name represents a DM.
pub fn is_dm_channel(name: &str) -> bool {
    name.starts_with("_dm_")
}

/// Check if input looks like a DM target (starts with @).
pub fn is_dm_target(target: &str) -> bool {
    target.starts_with('@')
}

/// Resolve a channel argument to the actual channel name.
/// - `@agent` → resolved to DM channel name using current agent
/// - `#general` → strip # prefix and return as `general`
/// - `general` → returned as-is
/// - `_dm_a_b` → returned as-is
pub fn resolve_channel(channel: &str, current_agent: Option<&str>) -> Option<String> {
    // Strip # prefix if present (common user pattern)
    let channel = channel.strip_prefix('#').unwrap_or(channel);

    if channel.starts_with('@') {
        // DM target - need current agent to resolve
        let other = channel.strip_prefix('@')?;
        let agent = current_agent?;
        Some(dm_channel_name(agent, other))
    } else {
        // Regular channel or already-resolved DM channel
        Some(channel.to_string())
    }
}

/// Resolve a list of `-c`/`--channel` filter arguments the same way a single
/// send/history target is resolved: strip a leading `#`, and turn `@agent`
/// into its DM channel with `current_agent`.
///
/// `rite send` and `rite history` already resolve `@agent` through
/// [`resolve_channel`]; a channel *filter* (`wait -c`, `inbox -c`, `watch -c`)
/// used to compare the raw argument against the channel name literally, so
/// `-c @agent` matched nothing — `@agent` is never a channel's actual name,
/// only its DM target shorthand. This is the one place all of those filters
/// resolve through, so they can't drift apart again.
///
/// Returns the first argument that could not be resolved (an `@target`
/// with no `current_agent` to resolve it against), as the raw string the
/// caller passed, so each command can report it in its own error format.
pub fn resolve_channel_filters(
    channels: &[String],
    current_agent: Option<&str>,
) -> Result<Vec<String>, String> {
    channels
        .iter()
        .map(|raw| resolve_channel(raw, current_agent).ok_or_else(|| raw.clone()))
        .collect()
}

/// Extract agent names from a DM channel name.
pub fn dm_agents(name: &str) -> Option<(String, String)> {
    if let Some(pair) = name.strip_prefix("_dm___") {
        if name.len() > 249 {
            return None;
        }
        let (a, b) = pair.split_once('_')?;
        let decode = |s: &str| {
            base_x::encode(ACTOR, &base_x::decode(COMPACT, s).ok()?)
                .strip_prefix('1')
                .map(str::to_owned)
        };
        let (a, b) = (decode(a)?, decode(b)?);
        return (dm_channel_name(&a, &b) == name).then_some((a, b));
    }
    if let Some(pair) = name.strip_prefix("_dm__") {
        let (a, b) = pair.split_once('_')?;
        let decode = |s: &str| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .ok()
                .map(|v| v.into_owned())
        };
        let (a, b) = (decode(a)?, decode(b)?);
        return (dm_channel_name(&a, &b) == name).then_some((a, b));
    }
    let parts: Vec<&str> = name.strip_prefix("_dm_")?.split('_').collect();
    if parts.len() == 2 {
        Some((parts[0].to_string(), parts[1].to_string()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_channel_names() {
        assert!(is_valid_channel_name("general"));
        assert!(is_valid_channel_name("backend"));
        assert!(is_valid_channel_name("my-channel"));
        assert!(is_valid_channel_name("channel123"));

        assert!(!is_valid_channel_name(""));
        assert!(!is_valid_channel_name("UPPERCASE"));
        assert!(!is_valid_channel_name("-starts-with-dash"));
        assert!(!is_valid_channel_name("ends-with-dash-"));
        assert!(!is_valid_channel_name("has space"));
        assert!(!is_valid_channel_name("has_underscore"));
    }

    #[test]
    fn maximal_worker_pair_fits_a_dm_filename() {
        let a = format!("0{}/{}{}", "a".repeat(59), "b".repeat(59), "/sub-aaa");
        let b = format!("{}/{}{}", "z".repeat(60), "y".repeat(59), "/sub-zzz");
        assert_eq!((a.len(), b.len()), (128, 128));
        let name = dm_channel_name(&a, &b);
        assert!(is_valid_channel_name(&name));
        assert_eq!(name, dm_channel_name(&b, &a));
        assert_eq!(dm_agents(&name), Some((a, b)));
    }

    #[test]
    fn nested_dm_round_trip() {
        let child = "lead/sub-abc";
        let name = dm_channel_name(child, "bob");
        assert!(is_valid_channel_name(&name));
        assert!(!name.contains('/'));
        assert_eq!(dm_agents(&name), Some(("bob".into(), child.into())));
        assert_eq!(name, dm_channel_name("bob", child));
        for other in ["leadsub-abc", "lead%2Fsub-abc", "lead_sub-abc"] {
            assert_ne!(name, dm_channel_name("bob", other));
        }
    }

    #[test]
    fn test_dm_channel() {
        assert_eq!(dm_channel_name("Alice", "Bob"), "_dm_Alice_Bob");
        assert_eq!(dm_channel_name("Bob", "Alice"), "_dm_Alice_Bob");

        assert!(is_valid_channel_name("_dm_Alice_Bob"));
        assert!(is_dm_channel("_dm_Alice_Bob"));
        assert!(!is_dm_channel("general"));
    }

    #[test]
    fn test_dm_agents() {
        assert_eq!(
            dm_agents("_dm_Alice_Bob"),
            Some(("Alice".to_string(), "Bob".to_string()))
        );
        assert_eq!(dm_agents("general"), None);
    }

    #[test]
    fn test_resolve_channel() {
        // Regular channel
        assert_eq!(
            resolve_channel("general", Some("alice")),
            Some("general".to_string())
        );

        // Channel with # prefix - strip it
        assert_eq!(
            resolve_channel("#general", Some("alice")),
            Some("general".to_string())
        );

        assert_eq!(
            resolve_channel("#backend", Some("alice")),
            Some("backend".to_string())
        );

        // DM target resolves to canonical DM channel name
        assert_eq!(
            resolve_channel("@bob", Some("alice")),
            Some("_dm_alice_bob".to_string())
        );

        // Order is normalized
        assert_eq!(
            resolve_channel("@alice", Some("bob")),
            Some("_dm_alice_bob".to_string())
        );

        // Without current agent, DM target can't resolve
        assert_eq!(resolve_channel("@bob", None), None);

        // Already-resolved DM channel passes through
        assert_eq!(
            resolve_channel("_dm_alice_bob", Some("alice")),
            Some("_dm_alice_bob".to_string())
        );
    }

    #[test]
    fn test_resolve_channel_filters() {
        // A mix of a plain channel, a `#`-prefixed one, and a DM target all
        // resolve the same way a single `resolve_channel` call would.
        let raw = vec![
            "general".to_string(),
            "#backend".to_string(),
            "@bob".to_string(),
        ];
        assert_eq!(
            resolve_channel_filters(&raw, Some("alice")),
            Ok(vec![
                "general".to_string(),
                "backend".to_string(),
                "_dm_alice_bob".to_string(),
            ])
        );

        // An `@target` with no agent identity fails on that argument, named
        // by its raw (unresolved) text.
        let raw = vec!["general".to_string(), "@bob".to_string()];
        assert_eq!(resolve_channel_filters(&raw, None), Err("@bob".to_string()));

        // No filters at all resolves to no filters at all.
        assert_eq!(resolve_channel_filters(&[], Some("alice")), Ok(vec![]));
    }
}

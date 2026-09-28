mod common;

use common::TestProject;

/// Find the `rite ...` command embedded in a documentation line, if any.
///
/// A line is a candidate in two shapes, both used by `rite tldr` and
/// `rite agentsmd show`:
///   - `rite <args...>` directly (tldr's indented examples), or
///   - `name=$(rite <args...> ...)` (an id captured via command
///     substitution, e.g. `id=$(rite send ... --format json | jq -r .id)`).
///
/// Matching only these two literal prefixes (rather than searching for
/// "rite" anywhere in the line) is what keeps prose lines like "A
/// hook-spawned agent already has RITE_AGENT ..." or "(rite generate-name
/// mints ...)" from being misread as commands: prose never begins, after
/// trimming, with exactly `rite ` or `NAME=$(rite `.
fn command_prefix(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with("rite ") {
        return Some(trimmed);
    }
    let eq = trimmed.find("=$(")?;
    let name = &trimmed[..eq];
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        let rest = &trimmed[eq + 3..];
        if rest.starts_with("rite ") {
            return Some(rest);
        }
    }
    None
}

/// Cut a trailing `# comment`, but only when the `#` is its own token
/// (whitespace on both sides) — never a `#channel` argument, where the `#`
/// is glued to the name that follows it with no space.
fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' {
            let prev_ws = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let next_ws = i + 1 >= bytes.len() || bytes[i + 1].is_ascii_whitespace();
            if prev_ws && next_ws {
                return s[..i].trim_end();
            }
        }
    }
    s
}

/// Every `rite ...` command example embedded in a block of documentation
/// text, one per line, with a trailing `| other-command` pipeline and any
/// `# comment` cut off.
fn extract_rite_commands(doc: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in doc.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(cmd) = command_prefix(trimmed) else {
            continue;
        };
        // Command substitution pipes the id through another program, e.g.
        // `... --format json | jq -r .id)`. Only the `rite` invocation
        // itself is ours to test; cut before the pipe (and, with it, the
        // closing paren of the `$( ... )` wrapper).
        let cmd = match cmd.find('|') {
            Some(idx) => cmd[..idx].trim_end(),
            None => cmd,
        };
        let cmd = strip_inline_comment(cmd);
        out.push(cmd.to_string());
    }
    out
}

/// Replace the doc's fill-in-the-blank placeholders with concrete values a
/// real invocation could use. `<message-id>`/`<id>` become a syntactically
/// valid-looking ULID (clap does not check that it resolves to anything —
/// only `--help` is appended, so parsing is all that is exercised); `<command>`
/// (from "rite <command> --help") becomes a real subcommand name so clap
/// does not reject it as an unknown subcommand. Anything else in angle
/// brackets falls back to a plain string, which is safe for every
/// remaining placeholder in these docs (all untyped String arguments).
fn substitute_placeholders(cmd: &str) -> String {
    let mut s = cmd
        .replace("<message-id>", "01ARZ3NDEKTSV4RRFFQ69G5FAV")
        .replace("<id>", "01ARZ3NDEKTSV4RRFFQ69G5FAV")
        .replace("<command>", "whoami")
        .replace("<channel>", "general")
        .replace("<secs>", "5")
        .replace("<n>", "1");

    while let Some(start) = s.find('<') {
        let Some(rel_end) = s[start..].find('>') else {
            break;
        };
        let end = start + rel_end;
        s.replace_range(start..=end, "placeholder");
    }
    s
}

/// Split a command line into argv tokens, honoring `"..."` as one token
/// (the docs never need escaped quotes inside a quoted string).
fn tokenize(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for c in cmd.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Every `rite ...` command line in `rite tldr` and `rite agentsmd show`
/// must be accepted by clap as written (placeholders substituted).
///
/// This is bn-2h2d's acceptance criterion made mechanical: a future edit
/// that renames or removes a flag/subcommand used in either doc, without
/// updating the doc, fails this test instead of only being caught by a
/// human reading both files side by side.
///
/// Each command is run with `--help` appended and RITE_DATA_DIR pointed at
/// an empty temp store. Clap resolves subcommands and flags, and short-
/// circuits to print help, before the command's own business logic (which
/// would need real data) ever runs — so this checks exactly "does the CLI
/// recognize this invocation", not "does it succeed against real data".
/// clap's own usage-error exit code is 2 (`unrecognized subcommand`,
/// `unexpected argument`); asserting the exit code is not 2 is exactly the
/// bn-2h2d ask: "no exit 2 unrecognized errors".
#[test]
fn every_documented_command_is_accepted_by_clap() {
    let project = TestProject::with_name("tldr-command-audit");

    let tldr_out = project.run_rite(&["tldr", "--format", "text"]);
    tldr_out.assert_success();
    let agentsmd_out = project.run_rite(&["agentsmd", "show", "--format", "text"]);
    agentsmd_out.assert_success();

    let mut commands = extract_rite_commands(&tldr_out.stdout_str());
    commands.extend(extract_rite_commands(&agentsmd_out.stdout_str()));

    assert!(
        commands.len() >= 20,
        "expected many documented examples, found only {}: {commands:?}",
        commands.len()
    );

    let mut failures = Vec::new();
    for original in &commands {
        let substituted = substitute_placeholders(original);
        let mut tokens = tokenize(&substituted);
        if tokens.is_empty() || tokens.remove(0) != "rite" {
            failures.push(format!(
                "{original}\n  -> could not tokenize as a rite command"
            ));
            continue;
        }
        tokens.push("--help".to_string());
        let arg_refs: Vec<&str> = tokens.iter().map(String::as_str).collect();

        let output = project.run_rite(&arg_refs);
        if output.status.code() == Some(2) {
            failures.push(format!(
                "{original}\n  -> ran as: rite {}\n  -> stderr: {}",
                arg_refs.join(" "),
                output.stderr_str()
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "documented commands rejected by clap ({} of {}):\n\n{}",
        failures.len(),
        commands.len(),
        failures.join("\n\n")
    );
}

#[test]
fn test_tldr_prints_quick_reference() {
    let project = TestProject::with_name("tldr");

    let output = project.run_rite(&["tldr"]);

    output.assert_success();
    let stdout = output.stdout_str();
    assert!(stdout.contains("QUICK REFERENCE"));
    assert!(stdout.contains("rite send general"));
    assert!(stdout.contains("rite inbox --mentions"));
    assert!(stdout.contains("rite wait --mentions"));
    assert!(stdout.contains("rite mark-read general"));
}

#[test]
fn test_root_help_includes_quick_reference() {
    let project = TestProject::with_name("help-tldr");

    let output = project.run_rite(&["--help"]);

    output.assert_success();
    let stdout = output.stdout_str();
    assert!(stdout.contains("Commands:"));
    assert!(stdout.contains("tldr"));
    assert!(stdout.contains("QUICK REFERENCE"));
    assert!(stdout.contains("rite send @other-agent"));
}

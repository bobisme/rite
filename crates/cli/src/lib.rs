use anyhow::Result;
use clap::Parser;
use std::io::IsTerminal;
use std::path::Path;

pub mod cli;
use cli::{Cli, Commands, OutputFormat};
use rite_chat_core::{core, env, index, platform, storage, sync};
#[cfg(feature = "telegram")]
use rite_chat_telegram as telegram;
#[cfg(feature = "tui")]
use rite_chat_tui as tui;

/// Exit status for an error a command returns: what `fn main() -> Result`
/// exited with before the error envelope existed.
const EXIT_ERROR: i32 = 1;

pub fn main() {
    let _telemetry = rite_chat_core::telemetry::init();

    // Detect which binary name was used to invoke this program
    let _program_name = std::env::args()
        .next()
        .and_then(|arg0| {
            Path::new(&arg0)
                .file_name()
                .and_then(|name| name.to_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "rite".to_string());

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => usage_error(err),
    };

    // `-q` is a process-wide flag (see `cli::output::QUIET`): set it once,
    // before any command runs, and every command's success report — through
    // `emit` or printed directly, e.g. `cli::sessions` — honours it.
    cli::output::set_quiet(cli.quiet);

    // Resolve effective output format with cascade:
    // 1. --json flag (deprecated, backwards compatibility)
    // 2. --format flag explicitly set
    // 3. FORMAT env var
    // 4. TTY detection: TTY -> Pretty, non-TTY -> Text
    let format = if cli.json {
        OutputFormat::Json
    } else if let Some(fmt) = cli.format {
        // --format was explicitly set
        fmt
    } else if let Ok(env_format) = std::env::var("FORMAT") {
        // FORMAT env var, recognized or not (an unrecognized value falls
        // back to TTY detection, same as no FORMAT at all).
        parse_format_env(&env_format).unwrap_or_else(tty_format)
    } else {
        // TTY auto-detection
        tty_format()
    };

    // A JSONL stream gets no envelope: its stdout is one record per line, and
    // a failed stream emits nothing it cannot vouch for; its exit status and
    // stderr report the failure. (A subcommand's own `--format`, on send,
    // history and inbox, needs no special case: clap sets the global one too.)
    let error_format = if is_stream(&cli.command) {
        OutputFormat::Text
    } else {
        format
    };

    if let Err(err) = run(cli, format) {
        // A command that carries its own exit code (`wait`'s timeout and bad
        // `--reply-to`, an unhealthy `doctor`, a `doctor --repair` that had
        // to refuse a line) keeps it; everything else still exits
        // `EXIT_ERROR`, exactly as before this existed.
        let exit_code = cli::output::exit_code_of(&err, EXIT_ERROR);
        // Those same commands already printed their report in every format,
        // ending in this same nonzero exit rather than a caught error, so
        // the envelope and the generic stderr line would either duplicate
        // stdout (JSON) or claim something went wrong when nothing did.
        if !cli::output::is_rendered(&err) {
            cli::output::print_error(&err, exit_code, error_format);
            eprintln!("Error: {err:?}");
        }
        std::process::exit(exit_code);
    }
}

/// The format a case-insensitive `FORMAT` value names, or `None` for a
/// value this build does not recognize (the cascade then falls back to TTY
/// detection, same as no `FORMAT` at all). `toon` is `Text`: see
/// [`OutputFormat`]'s own `#[value(alias = "toon")]`, which the `--format`
/// flag already honoured before this existed.
fn parse_format_env(value: &str) -> Option<OutputFormat> {
    match value.to_lowercase().as_str() {
        "pretty" => Some(OutputFormat::Pretty),
        "text" | "toon" => Some(OutputFormat::Text),
        "json" => Some(OutputFormat::Json),
        _ => None,
    }
}

/// TTY detection, the cascade's last resort: a terminal gets `Pretty`, a
/// pipe or file gets `Text`.
fn tty_format() -> OutputFormat {
    if std::io::stdout().is_terminal() {
        OutputFormat::Pretty
    } else {
        OutputFormat::Text
    }
}

/// Whether `command` streams records (JSONL under `--format json`).
fn is_stream(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Mcp { .. }
            | Commands::Mentions { .. }
            | Commands::History { follow: true, .. }
            | Commands::Watch { .. }
    )
}

/// Report a command line clap rejected, and exit with clap's status.
/// `--help` and `--version` are not failures and print as usual. When the
/// raw arguments or `FORMAT` ask for JSON, a `usage` error envelope goes to
/// stdout; clap's own message still goes to stderr.
fn usage_error(err: clap::Error) -> ! {
    use clap::error::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        err.exit();
    }
    if json_requested(std::env::args().skip(1)) {
        let code = err.exit_code();
        let rendered = err.render().to_string();
        let message = rendered
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or_default()
            .trim_start_matches("error: ")
            .to_string();
        let envelope = cli::output::CommandError::new(cli::output::ErrorKind::Usage, message);
        cli::output::print_error(&envelope.into(), code, OutputFormat::Json);
    }
    err.exit()
}

/// Whether the command line (or `FORMAT`) asks for JSON, read from the raw
/// arguments because clap could not parse them.
fn json_requested(args: impl Iterator<Item = String>) -> bool {
    // The last flag wins, and any flag beats `FORMAT`, as in the cascade.
    let mut explicit = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--json" {
            explicit = Some(true);
        } else if let Some(value) = arg.strip_prefix("--format=") {
            explicit = Some(value == "json");
        } else if arg == "--format" {
            explicit = Some(args.peek().is_some_and(|v| v == "json"));
        }
    }
    explicit
        .unwrap_or_else(|| std::env::var("FORMAT").is_ok_and(|f| f.eq_ignore_ascii_case("json")))
}

fn run(cli: Cli, format: OutputFormat) -> Result<()> {
    // The clock and paths every Env-aware command decides against, built
    // once. See rite::env.
    let env = &env::Env::from_process();
    if let Commands::Mcp {
        channel,
        codex_thread,
    } = cli.command
    {
        return cli::mcp::run(env, cli.agent, channel, codex_thread);
    }

    // Ensure data directory exists for most commands
    // (init creates it explicitly; generate-name, doctor, and tldr don't require it)
    if !matches!(
        cli.command,
        Commands::GenerateName | Commands::Init | Commands::Doctor { .. } | Commands::Tldr
    ) {
        env.paths.ensure_data_dir()?;

        // Record a presence heartbeat for whoever is running this command.
        // This is how presence is derived (see rite::core::presence): every
        // invocation that resolves an identity counts as a liveness signal,
        // so agents never have to remember to set or clear anything.
        // Best-effort — a heartbeat write failure must not block the actual
        // command.
        if let Some(agent) = env.resolve_agent(cli.agent.as_deref()) {
            let _ = core::presence::record_heartbeat(&env.paths, &agent, env.now());
        }
    }

    match cli.command {
        Commands::Init => cli::init::run(env, format),

        Commands::Doctor { repair: false, .. } => cli::doctor::run(env, format),
        Commands::Doctor {
            repair: true,
            yes,
            logs,
        } => cli::log_repair::run(env, format, yes, &logs),

        Commands::GenerateName => cli::names::run(format),

        Commands::Tldr => cli::tldr::run(format),

        Commands::Whoami {
            suggest_project_suffix,
        } => cli::whoami::run(env, format, cli.agent.as_deref(), suggest_project_suffix),

        Commands::Send {
            target,
            message,
            meta,
            labels,
            attachments,
            reply_to,
            no_hooks,
            id,
            format: local_format,
        } => cli::send::run(
            env,
            cli::send::SendOptions {
                target,
                message,
                meta,
                labels,
                attachments,
                reply_to,
                no_hooks,
                id,
                format: if cli.json {
                    OutputFormat::Json
                } else {
                    local_format.unwrap_or(format)
                },
            },
            cli.agent.as_deref(),
        ),

        Commands::History {
            channel,
            channel_named,
            count,
            follow,
            timeout,
            follow_count,
            since,
            before,
            from,
            labels,
            after_offset,
            after_id,
            thread,
            show_offset,
            show_system,
            format: local_format,
        } => cli::history::run(
            env,
            cli::history::HistoryOptions {
                channel: channel.or(channel_named),
                count,
                follow,
                timeout,
                follow_count,
                since,
                before,
                from,
                labels,
                after_offset,
                after_id,
                thread,
                show_offset,
                show_system,
                // Use local format if provided, otherwise default to Text for history
                format: if cli.json {
                    OutputFormat::Json
                } else {
                    local_format.unwrap_or(format)
                },
                agent: cli.agent.clone(),
            },
        ),

        Commands::Watch { channel, all } => {
            cli::watch::run(env, channel, all, format, cli.agent.as_deref())
        }

        Commands::Channels { command } => {
            use cli::ChannelsCommands;
            // Default to List if no subcommand provided (backward compatibility)
            match command.as_ref().unwrap_or(&ChannelsCommands::List {
                mine: false,
                all: false,
            }) {
                ChannelsCommands::List { mine, all } => {
                    cli::channels::list(env, format, *mine, *all, cli.agent.as_deref())
                }
                ChannelsCommands::Close { channel } => cli::channels::close(env, channel, format),
                ChannelsCommands::Reopen { channel } => cli::channels::reopen(env, channel, format),
                ChannelsCommands::Delete { channel } => cli::channels::delete(env, channel, format),
                ChannelsCommands::Rename { old_name, new_name } => {
                    cli::channels::rename(env, old_name, new_name, format)
                }
            }
        }

        Commands::Agents { active } => cli::agents::run(env, format, active),

        Commands::Search {
            query,
            channel,
            count,
            from,
        } => cli::search::run(
            env,
            cli::search::SearchOptions {
                query,
                channel,
                count,
                from,
                format,
            },
        ),

        Commands::Claims { command } => {
            use cli::ClaimsCommands;
            match command {
                ClaimsCommands::Stake {
                    patterns,
                    ttl,
                    message,
                } => cli::claim::claim(
                    env,
                    cli::claim::ClaimOptions {
                        patterns,
                        ttl,
                        message,
                        extend: None,
                        agent: cli.agent,
                        format,
                    },
                ),
                ClaimsCommands::Refresh { patterns, ttl } => cli::claim::claim(
                    env,
                    cli::claim::ClaimOptions {
                        patterns: vec![],
                        ttl,
                        message: None,
                        extend: Some(patterns),
                        agent: cli.agent,
                        format,
                    },
                ),
                ClaimsCommands::Release { patterns, all } => {
                    cli::claim::release(env, patterns, all, cli.agent.as_deref(), format)
                }
                ClaimsCommands::List {
                    all,
                    mine,
                    limit,
                    since,
                } => cli::claim::claims(env, format, all, mine, limit, since, cli.agent.as_deref()),
                ClaimsCommands::Compact => cli::claim::compact(env, format),
                ClaimsCommands::Check { path } => {
                    let safe = cli::claim::check_claim(env, path, format, cli.agent.as_deref())?;
                    if !safe {
                        std::process::exit(cli::claim::EXIT_CONFLICT);
                    }
                    Ok(())
                }
            }
        }

        #[cfg(feature = "tui")]
        Commands::Ui { channel } => cli::ui::run(env, channel),

        Commands::Gui {
            channel,
            wait,
            gui_args,
        } => cli::gui::run(
            env,
            cli::gui::GuiOptions {
                channel,
                wait,
                gui_args,
            },
            format,
        ),

        Commands::MarkRead {
            channel,
            offset,
            last_id,
        } => cli::mark_read::run(
            env,
            cli::mark_read::MarkReadOptions {
                channel,
                offset,
                last_id,
            },
            cli.agent.as_deref(),
            format,
        ),

        Commands::Inbox {
            channels,
            all,
            count,
            limit_per_channel,
            mark_read,
            mentions,
            count_only,
            format: local_format,
        } => cli::inbox::run(
            env,
            cli::inbox::InboxOptions {
                channels,
                count,
                limit_per_channel,
                mark_read,
                // Use local format if provided, otherwise default to Text for inbox
                format: if cli.json {
                    OutputFormat::Json
                } else {
                    local_format.unwrap_or(format)
                },
                all,
                mentions,
                count_only,
            },
            cli.agent.as_deref(),
        ),

        Commands::Mentions { command } => {
            use cli::MentionsCommands;
            match command {
                MentionsCommands::Follow {
                    no_dms,
                    labels,
                    timeout,
                    count,
                } => cli::mentions::follow(
                    env,
                    cli::mentions::FollowOptions {
                        // DMs stream by default; --no-dms opts out.
                        include_dms: !no_dms,
                        labels,
                        timeout,
                        count,
                        format,
                    },
                    cli.agent.as_deref(),
                ),
            }
        }

        Commands::Status => cli::status::run(env, format, cli.agent.as_deref()),

        Commands::Wait {
            mentions,
            channels,
            labels,
            from,
            reply_to,
            allow_missing_parent,
            timeout,
        } => cli::wait::run(
            env,
            cli::wait::WaitOptions {
                mentions,
                channels,
                labels,
                from,
                reply_to,
                allow_missing_parent,
                timeout,
                format,
            },
            cli.agent.as_deref(),
        ),

        Commands::AgentsMd { command } => match command {
            cli::AgentsMdCommands::Init { file, remove } => {
                cli::agentsmd::run_init(file, remove, format)
            }
            cli::AgentsMdCommands::Show => cli::agentsmd::run_show(format),
        },

        Commands::Subscriptions { command } => {
            use cli::SubscriptionsCommands;
            match command {
                SubscriptionsCommands::Add { channel } => {
                    cli::subscribe::subscribe(env, channel, cli.agent.as_deref(), format)
                }
                SubscriptionsCommands::Remove { channel } => {
                    cli::subscribe::unsubscribe(env, channel, cli.agent.as_deref(), format)
                }
                SubscriptionsCommands::List => {
                    cli::subscribe::list_subscriptions(env, cli.agent.as_deref(), format)
                }
            }
        }

        Commands::Hooks { command } => {
            use cli::HooksCommands;
            match command {
                HooksCommands::Add {
                    channel,
                    claim,
                    mention,
                    cwd,
                    cooldown,
                    command,
                    ttl,
                    release_on_exit,
                    claim_owner,
                    priority,
                    require_flag,
                    description,
                    lease,
                    lease_ttl,
                    max_batch,
                    name,
                    owner,
                } => cli::hooks::add(
                    env,
                    channel,
                    claim,
                    mention,
                    cwd,
                    cooldown,
                    command,
                    ttl,
                    release_on_exit,
                    claim_owner,
                    priority,
                    require_flag,
                    description,
                    lease,
                    lease_ttl,
                    max_batch,
                    name,
                    owner,
                    cli.agent.as_deref(),
                    format,
                ),
                HooksCommands::List { owner } => cli::hooks::list(env, owner.as_deref(), format),
                HooksCommands::Set {
                    hook_id,
                    channel,
                    claim,
                    mention,
                    cwd,
                    cooldown,
                    lease,
                    no_lease,
                    lease_ttl,
                    max_batch,
                    ttl,
                    release_on_exit,
                    claim_owner,
                    priority,
                    require_flag,
                    description,
                    name,
                    owner,
                    command,
                } => cli::hooks::set(
                    env,
                    hook_id,
                    &cli::hooks::HookEdit {
                        channel,
                        claim,
                        mention,
                        cwd,
                        cooldown,
                        command,
                        ttl,
                        release_on_exit,
                        claim_owner,
                        priority,
                        require_flag,
                        description,
                        lease,
                        no_lease,
                        lease_ttl,
                        max_batch,
                        name,
                        owner,
                    },
                    format,
                ),
                HooksCommands::Remove { hook_id } => cli::hooks::remove(env, hook_id, format),
                HooksCommands::Test { hook_id } => cli::hooks::test(env, hook_id, format),
                HooksCommands::Drain {
                    hook_id,
                    dry_run,
                    discard,
                    all,
                } => cli::hooks::drain(env, hook_id, dry_run, discard, all, format),
                HooksCommands::Compact => cli::hooks::compact(env, format),
            }
        }

        Commands::Mcp { .. } => unreachable!("handled before the CLI identity fallback"),
        Commands::Channel {
            labels,
            renew,
            no_attach,
        } => cli::channel::run(
            env,
            cli::channel::ChannelOptions {
                labels,
                renew_secs: cli::statuses::parse_ttl(&renew)?,
                no_attach,
                agent: cli.agent,
            },
        ),

        Commands::Sessions { command } => {
            use cli::SessionsCommands;
            match command {
                SessionsCommands::Reserve {
                    harness,
                    kind,
                    ttl,
                    window,
                    adapter,
                } => cli::sessions::reserve(
                    env,
                    cli::sessions::ReserveOptions {
                        harness,
                        adapter,
                        kind,
                        ttl_secs: cli::statuses::parse_ttl(&ttl)?,
                        window_secs: cli::statuses::parse_ttl(&window)? as i64,
                        agent: cli.agent,
                        format,
                    },
                ),
                SessionsCommands::Attach {
                    harness,
                    attachment,
                    session,
                    kind,
                    ttl,
                    replace,
                    adapter,
                } => cli::sessions::attach(
                    env,
                    cli::sessions::AttachOptions {
                        harness,
                        adapter,
                        session,
                        kind,
                        ttl_secs: cli::statuses::parse_ttl(&ttl)?,
                        replace,
                        attachment,
                        agent: cli.agent,
                        format,
                    },
                ),
                SessionsCommands::Detach {
                    session,
                    attachment,
                } => cli::sessions::detach(env, session, attachment, format),
                SessionsCommands::Renew { attachment, ttl } => {
                    cli::sessions::renew(env, &attachment, cli::statuses::parse_ttl(&ttl)?, format)
                }
                SessionsCommands::List { name, all } => {
                    cli::sessions::list(env, name, all, cli.agent.as_deref(), format)
                }
            }
        }

        Commands::Statuses { command } => {
            use cli::StatusesCommands;
            match command {
                StatusesCommands::Set {
                    message,
                    ttl,
                    if_unset,
                    if_set_at,
                } => cli::statuses::set_conditional(
                    env,
                    &message,
                    &ttl,
                    cli.agent.as_deref(),
                    format,
                    if_unset,
                    if_set_at,
                ),
                StatusesCommands::Clear { if_set_at } => {
                    cli::statuses::clear(env, cli.agent.as_deref(), format, if_set_at)
                }
                StatusesCommands::List => cli::statuses::list(env, format, cli.agent.as_deref()),
                StatusesCommands::Compact => cli::statuses::compact(env, format),
            }
        }

        #[cfg(feature = "telegram")]
        Commands::Telegram => cli::telegram::run(env),

        Commands::PostEffects {
            channel,
            id,
            no_hooks,
        } => cli::post::run_effects(env, &channel, &id, no_hooks),

        Commands::Messages { command } => {
            use cli::MessagesCommands;
            match command {
                MessagesCommands::Get { id } => cli::messages::get(env, &id, format),
                MessagesCommands::Delete { id, yes } => {
                    cli::messages::delete(env, &id, yes, cli.agent.as_deref(), format)
                }
            }
        }

        Commands::Sync { command } => {
            use cli::SyncCommands;
            match command.as_ref() {
                Some(SyncCommands::Init { remote }) => cli::sync::init(env, remote.clone(), format),
                Some(SyncCommands::Push) => cli::sync::push(env, format),
                Some(SyncCommands::Pull) => cli::sync::pull(env, format),
                Some(SyncCommands::Status) => cli::sync::status(env, format),
                Some(SyncCommands::Log { count }) => cli::sync::log(env, *count, format),
                Some(SyncCommands::Check) => cli::sync::check(env, format),
                Some(SyncCommands::Commit { message }) => {
                    cli::sync::commit(env, message.clone(), format)
                }
                None => {
                    // Default: push
                    cli::sync::push(env, format)
                }
            }
        }

        Commands::Index { command } => {
            use cli::IndexCommands;
            match command {
                IndexCommands::Rebuild { if_needed } => cli::index::rebuild(env, if_needed, format),
                IndexCommands::Status => cli::index::status(env, format),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_format_env_recognizes_every_named_value_case_insensitively() {
        for (value, expected) in [
            ("json", OutputFormat::Json),
            ("JSON", OutputFormat::Json),
            ("pretty", OutputFormat::Pretty),
            ("Pretty", OutputFormat::Pretty),
            ("text", OutputFormat::Text),
            ("toon", OutputFormat::Text),
            ("TOON", OutputFormat::Text),
        ] {
            assert_eq!(
                parse_format_env(value),
                Some(expected),
                "FORMAT={value} must resolve"
            );
        }
    }

    #[test]
    fn parse_format_env_falls_through_an_unrecognized_value() {
        assert_eq!(parse_format_env(""), None);
        assert_eq!(parse_format_env("yaml"), None);
        assert_eq!(parse_format_env("jsonl"), None);
    }
}

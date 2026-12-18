use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub mod agents;
pub mod agentsmd;
pub mod channel;
pub mod channels;
pub mod claim;
pub mod doctor;
pub mod gui;
pub mod history;
pub mod hooks;
pub mod inbox;
pub mod index;
pub mod init;
pub mod log_repair;
pub mod mark_read;
pub mod mcp;
pub mod mentions;
pub mod messages;
pub mod names;
pub mod output;
pub use rite_chat_core::post;
pub mod search;
pub mod send;
pub mod sessions;
pub mod status;
pub mod statuses;
pub mod subscribe;
pub mod sync;
#[cfg(feature = "telegram")]
pub mod telegram;
pub mod tldr;
#[cfg(feature = "tui")]
pub mod ui;
pub mod wait;
pub mod watch;
pub mod whoami;

/// Output format for structured data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable colored text
    Pretty,
    /// Concise text for AI agents
    #[value(alias = "toon")]
    Text,
    /// JSON - standard machine-readable format
    Json,
}

#[derive(Parser)]
#[command(
    name = "rite",
    author,
    version,
    about = "Chat-oriented coordination for AI coding agents",
    long_about = None,
    after_help = tldr::QUICK_REFERENCE
)]
pub struct Cli {
    /// Agent identity (default: from RITE_AGENT env var)
    #[arg(short, long, global = true, env = "RITE_AGENT")]
    pub agent: Option<String>,

    /// Suppress non-essential output
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Increase verbosity
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Hidden alias for --format json (agents frequently guess this)
    #[arg(long, global = true, hide = true)]
    pub json: bool,

    /// Output format: pretty (default for TTY), text (default for pipes), or json
    #[arg(long, global = true, value_enum)]
    pub format: Option<OutputFormat>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Initialize the Rite data directory
    Init,

    /// Check environment health and configuration
    Doctor {
        /// Quarantine damaged log lines (torn fragments, junk) into
        /// local/quarantine/ and rewrite each log without them. A dry run
        /// unless --yes is given. Lines that may come from a newer rite are
        /// never removed.
        #[arg(long)]
        repair: bool,

        /// With --repair: apply the repair instead of printing what it would do
        #[arg(long, requires = "repair")]
        yes: bool,

        /// With --repair: only this log, relative to the data directory
        /// (e.g. claims.jsonl, channels/general.jsonl). Repeatable.
        #[arg(long = "log", value_name = "LOG", requires = "repair")]
        logs: Vec<String>,
    },

    /// Generate a random agent name (kebab-case)
    GenerateName,

    /// Display current agent identity
    Whoami {
        /// Suggest agent name as <project>-<suffix>
        #[arg(long)]
        suggest_project_suffix: Option<String>,
    },

    /// Show quick command reference
    Tldr,

    /// Send a message to a channel or agent
    #[command(alias = "post")]
    Send {
        /// Channel name or @agent for DM
        target: String,

        /// Message content
        message: String,

        /// Attach metadata (JSON)
        #[arg(long)]
        meta: Option<String>,

        /// Add label(s) to the message (can be used multiple times)
        #[arg(short = 'L', long = "label", action = clap::ArgAction::Append)]
        labels: Vec<String>,

        /// Attach file(s) (can be used multiple times)
        #[arg(long = "attach", action = clap::ArgAction::Append)]
        attachments: Vec<String>,

        /// Anchor this message as a reply to <ID> (ULID)
        ///
        /// Inside a hook the triggering message is in $RITE_MESSAGE_ID, so a
        /// spawned agent can answer the message that woke it:
        ///   rite send "$RITE_CHANNEL" "on it" --reply-to "$RITE_MESSAGE_ID"
        ///
        /// The anchor does not have to be present locally yet — a parent still
        /// syncing from another machine produces a warning, not an error.
        #[arg(long = "reply-to", value_name = "ID")]
        reply_to: Option<String>,

        /// Don't fire hooks for this message
        #[arg(long)]
        no_hooks: bool,

        /// Use this ULID as the message id instead of minting one. For a
        /// caller that must recognise its own append on the bus without
        /// waiting for the envelope (rite channel); hidden from help.
        #[arg(long = "id", value_name = "ULID", hide = true)]
        id: Option<String>,

        /// Output format (json prints the new message id for scripting)
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// View message history
    #[command(aliases = &["read", "show"])]
    History {
        /// Channel to view (default: general)
        channel: Option<String>,

        /// Channel to view (named alternative to positional)
        #[arg(short = 'c', long = "channel", hide = true)]
        channel_named: Option<String>,

        /// Number of messages (default: 50)
        #[arg(short = 'n', long, alias = "limit", default_value = "50")]
        count: usize,

        /// Follow mode (like tail -f)
        #[arg(short, long)]
        follow: bool,

        /// Exit follow mode after N seconds
        #[arg(long)]
        timeout: Option<u64>,

        /// Exit follow mode after receiving N new messages
        #[arg(long)]
        follow_count: Option<usize>,

        /// Messages after this time
        #[arg(long)]
        since: Option<String>,

        /// Messages before this time
        #[arg(long)]
        before: Option<String>,

        /// Filter by sender
        #[arg(long)]
        from: Option<String>,

        /// Filter by label (can be used multiple times - messages must have ANY of the labels)
        #[arg(short = 'L', long = "label", action = clap::ArgAction::Append)]
        labels: Vec<String>,

        /// Read messages after this byte offset (for incremental reading)
        #[arg(long)]
        after_offset: Option<u64>,

        /// Read messages after this message ID (ULID)
        #[arg(long)]
        after_id: Option<String>,

        /// Show the whole thread containing <ID> (ULID)
        ///
        /// Walks up to the thread root, then returns the root and every reply
        /// under it in creation order. Works with the message id alone: if the
        /// id is not in the named channel, every channel is searched.
        ///
        /// A thread whose root answers a message that has not synced yet is
        /// returned as a fragment and reported as one, never as a whole
        /// conversation.
        #[arg(
            long,
            value_name = "ID",
            conflicts_with_all = ["after_offset", "after_id", "follow"]
        )]
        thread: Option<String>,

        /// Show offset info for next read
        #[arg(long)]
        show_offset: bool,

        /// Include machine bookkeeping — hook firings, agent registrations,
        /// claim expiries. Hidden by default: on a busy channel it is a fifth
        /// to nearly half of every read. `--from system` and `--thread` show
        /// it without this flag.
        #[arg(long)]
        show_system: bool,

        /// Output format (default: text for history)
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Stream new messages in real-time
    Watch {
        /// Channel to watch (default: general)
        #[arg(short, long)]
        channel: Option<String>,

        /// Watch all current and future channels, waiting if the store is empty
        #[arg(long, conflicts_with = "channel")]
        all: bool,
    },

    /// Manage channels
    #[command(aliases = &["list-channels", "ls"])]
    Channels {
        #[command(subcommand)]
        command: Option<ChannelsCommands>,
    },

    /// List agents (derived from message history)
    #[command(alias = "list-agents")]
    Agents {
        /// Only show recently active agents
        #[arg(long)]
        active: bool,
    },

    /// Full-text search messages
    Search {
        /// Search query (supports FTS5 syntax)
        query: String,

        /// Limit to channel
        #[arg(short, long)]
        channel: Option<String>,

        /// Max results (default: 20)
        #[arg(short = 'n', long, default_value = "20")]
        count: usize,

        /// Filter by sender
        #[arg(long)]
        from: Option<String>,
    },

    /// Manage file claims (advisory locks)
    Claims {
        #[command(subcommand)]
        command: ClaimsCommands,
    },

    /// Launch the terminal UI
    #[cfg(feature = "tui")]
    Ui {
        /// Start in this channel
        #[arg(short, long)]
        channel: Option<String>,
    },

    /// Open the rite-ui desktop app (install it with `cargo install rite-ui`)
    #[command(
        after_help = "EXAMPLES:\n    # Open the desktop app on this data directory\n    rite gui\n\n    \
                      # Start in a channel, or in your DM with an agent\n    rite gui -c backend\n    rite gui -c @atlas-lead\n\n    \
                      # Pass options through to rite-ui\n    rite gui -- --dark"
    )]
    Gui {
        /// Start in this channel (`@agent` opens your DM with that agent)
        #[arg(short, long)]
        channel: Option<String>,

        /// Run rite-ui in the foreground and wait for it to exit
        #[arg(long)]
        wait: bool,

        /// Extra options for rite-ui, after `--` (for example `-- --dark`)
        #[arg(last = true)]
        gui_args: Vec<String>,
    },

    /// Mark a channel as read (for incremental reading)
    MarkRead {
        /// Channel to mark as read
        channel: String,

        /// Explicit byte offset (default: current end of file)
        #[arg(long)]
        offset: Option<u64>,

        /// Explicit last message ID
        #[arg(long)]
        last_id: Option<String>,
    },

    /// Show unread messages (uses stored read cursor)
    Inbox {
        /// Specific channel(s) to check (default: DMs only)
        #[arg(short, long, action = clap::ArgAction::Append)]
        channels: Vec<String>,

        /// Check all channels
        #[arg(long)]
        all: bool,

        /// Maximum total messages to show across all channels (default: 10)
        #[arg(short = 'n', long, default_value = "10")]
        count: usize,

        /// Maximum messages to show per channel
        #[arg(long)]
        limit_per_channel: Option<usize>,

        /// Mark as read after displaying
        #[arg(long)]
        mark_read: bool,

        /// Preview newest mentions; --mark-read drains in file order per channel, advancing the shared cursor through each displayed page
        #[arg(long)]
        mentions: bool,

        /// Only count unread messages. For --mentions counts all matches and conflicts with --mark-read
        #[arg(long)]
        count_only: bool,

        /// Output format (default: text for inbox)
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Stream @mentions of this agent across all channels
    Mentions {
        #[command(subcommand)]
        command: MentionsCommands,
    },

    /// Show status overview
    Status,

    /// Wait for a message (blocking, with optional timeout)
    Wait {
        /// Match whole stored mentions (case-insensitive) OR a selected channel. DMs require participation
        #[arg(long)]
        mentions: bool,

        /// Wait for messages in specific channel(s)
        #[arg(short, long, action = clap::ArgAction::Append)]
        channels: Vec<String>,

        /// Require any listed label, including for mention and channel matches (repeatable)
        #[arg(short = 'L', long = "label", action = clap::ArgAction::Append)]
        labels: Vec<String>,

        /// Wait only for messages from this agent
        #[arg(long)]
        from: Option<String>,

        /// Wait for a reply to this message ID (acknowledgment). Narrows the
        /// other filters rather than widening them. Exits 2 when the ID is not
        /// a ULID or this store has never seen it.
        #[arg(long = "reply-to", value_name = "MESSAGE_ID")]
        reply_to: Option<String>,

        /// With --reply-to, wait on a message this store has not seen yet
        /// (it may still be syncing in) instead of exiting 2
        #[arg(long, requires = "reply_to")]
        allow_missing_parent: bool,

        /// Timeout in seconds (0 = no timeout)
        #[arg(short, long, default_value = "0")]
        timeout: u64,
    },

    /// Manage AGENTS.md workflow instructions
    #[command(name = "agentsmd")]
    AgentsMd {
        #[command(subcommand)]
        command: AgentsMdCommands,
    },

    /// Manage channel subscriptions
    Subscriptions {
        #[command(subcommand)]
        command: SubscriptionsCommands,
    },

    /// Manage channel hooks (trigger commands on messages)
    Hooks {
        #[command(subcommand)]
        command: HooksCommands,
    },

    /// Serve Rite tools and message events over MCP (stdio; one identity per process)
    Mcp {
        /// Public channel to read and post to
        #[arg(short, long, default_value = "general")]
        channel: String,
        /// Opt into native Codex queue delivery for this existing thread UUID
        #[arg(long)]
        codex_thread: Option<String>,
    },

    /// Serve this agent's mentions to a Claude Code session as an MCP channel server (stdio)
    Channel {
        /// Only stream messages with this label (repeatable)
        #[arg(short = 'L', long = "label")]
        labels: Vec<String>,

        /// How often to renew the occupancy claim while serving (e.g. "30m")
        #[arg(long, default_value = "30m")]
        renew: String,

        /// Serve without attaching a session or staking agent://<name>
        #[arg(long)]
        no_attach: bool,
    },

    /// Record live harness sessions and their agent:// occupancy claims
    Sessions {
        #[command(subcommand)]
        command: SessionsCommands,
    },

    /// Manage agent statuses (presence + status message)
    Statuses {
        #[command(subcommand)]
        command: StatusesCommands,
    },

    /// Run the Telegram bridge (headless bot)
    #[cfg(feature = "telegram")]
    Telegram,

    /// Message operations
    Messages {
        #[command(subcommand)]
        command: MessagesCommands,
    },

    /// Git-based multi-machine sync
    Sync {
        #[command(subcommand)]
        command: Option<SyncCommands>,
    },

    /// Manage search index
    Index {
        #[command(subcommand)]
        command: IndexCommands,
    },

    /// Apply the hooks, pushes and auto-commit of a message already written.
    /// Internal: `rite ui` hands its sends' effects to this so they finish
    /// after the UI exits.
    #[command(hide = true)]
    PostEffects {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        id: String,
        #[arg(long)]
        no_hooks: bool,
    },
}

const MENTIONS_FOLLOW_HELP: &str = "\
Examples:
  # Machine consumer: one JSON object per line, flushed as it is produced.
  # Mentions from every channel, plus this agent's own DMs.
  rite mentions follow --agent my-agent --format json

  # Mentions only — suppress this agent's DMs
  rite mentions follow --agent my-agent --format json --no-dms

  # Only review traffic
  rite mentions follow --agent my-agent --format json -L review

  # Human view
  rite mentions follow --agent my-agent --format pretty

Agent workflow:
  # One long-lived process replaces one watcher per channel. Read stdout
  # line by line; each line is a complete record:
  #   {\"route\":\"mention\",\"channel\":\"rite\",\"reply_target\":\"rite\",\"message\":{...}}
  # Reply with:  rite send <reply_target> \"...\"";

#[derive(Subcommand)]
pub enum MentionsCommands {
    /// Stream messages mentioning this agent, plus its DMs, across all channels
    ///
    /// Emits one record per matching message and runs until killed. With
    /// `--format json` the stream is JSONL: exactly one JSON object per line,
    /// flushed as it is produced. There is no closing envelope because the
    /// stream has no end — each line is the envelope. `--format text` emits one
    /// two-space-delimited line per record (id, route, channel, agent, body);
    /// `--format pretty` is the human view.
    ///
    /// Every record carries a `route` discriminator saying why it was
    /// forwarded: "mention" (the message's mentions include this agent) or "dm"
    /// (a direct message this agent is a party to). It also carries
    /// `reply_target`, the argument to pass to `rite send`.
    ///
    /// This agent's own DMs are always delivered — a DM is the most direct form
    /// of address there is. Pass --no-dms for a mentions-only stream.
    ///
    /// Channels that already exist are seeded at their current end of file, so
    /// startup does not replay history. Channels created after startup are read
    /// from the beginning, so a channel whose first message is the mention is
    /// not missed.
    ///
    /// Mention matching is case-insensitive. DM privacy is absolute: a mention
    /// never routes a message out of a DM this agent is not a party to. This
    /// agent's own messages are never echoed back.
    #[command(after_help = MENTIONS_FOLLOW_HELP)]
    Follow {
        /// Suppress this agent's own DMs (default: DMs are streamed)
        #[arg(long)]
        no_dms: bool,

        /// Only stream messages with this label (repeatable; matches any)
        #[arg(short = 'L', long = "label", action = clap::ArgAction::Append)]
        labels: Vec<String>,

        /// Stop after N seconds (default: run until killed)
        #[arg(long)]
        timeout: Option<u64>,

        /// Stop after N records (default: uncapped)
        #[arg(short = 'n', long)]
        count: Option<usize>,
    },
}

#[derive(Subcommand)]
pub enum MessagesCommands {
    /// Get a message by ID
    Get {
        /// Message ID (ULID)
        id: String,
    },

    /// Delete a message by ID (appends a tombstone)
    Delete {
        /// Message ID (ULID) to delete
        id: String,

        /// Skip interactive confirmation
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum ChannelsCommands {
    /// List all channels
    List {
        /// Only show channels you've participated in (sent or mentioned)
        #[arg(long)]
        mine: bool,

        /// Show all channels including closed ones
        #[arg(long)]
        all: bool,
    },

    /// Close a channel (hide from listings, preserves history)
    Close {
        /// Channel to close
        channel: String,
    },

    /// Reopen a closed channel
    Reopen {
        /// Channel to reopen
        channel: String,
    },

    /// Delete a channel permanently (admin only)
    Delete {
        /// Channel to delete
        channel: String,
    },

    /// Rename a channel (admin only)
    Rename {
        /// Current channel name
        old_name: String,
        /// New channel name
        new_name: String,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum HooksCommands {
    /// Add a new channel hook
    Add {
        /// Channel that triggers this hook (default: "*" for all non-DM channels)
        #[arg(long)]
        channel: Option<String>,

        /// Claim pattern — acquire this claim when the hook fires (atomic check-and-stake).
        /// For claim-only hooks, the hook fires when the pattern is available.
        /// Can be combined with --mention to acquire a claim when the mention fires.
        #[arg(long)]
        claim: Option<String>,

        /// Agent mention — fire when this agent is @mentioned.
        /// Can be combined with --claim to acquire a claim when the mention fires.
        #[arg(long)]
        mention: Option<String>,

        /// Working directory for the command
        #[arg(long)]
        cwd: PathBuf,

        /// Cooldown between firings (e.g., "30s", "5m", "1h"; default: 30s).
        /// Deprecated: prefer --lease, which cannot double-spawn or silently
        /// drop messages that arrive inside the window. Ignored when --lease is set.
        #[arg(long)]
        cooldown: Option<String>,

        /// Allow one live spawn per (hook, channel), enforced by a claim rather
        /// than a wall clock. Triggers that arrive while a spawn is live are
        /// batched into the next one instead of being dropped.
        #[arg(long)]
        lease: bool,

        /// Seconds a spawn lease may be held before it lapses
        /// (default: the hook's claim TTL, else 3600)
        #[arg(long, requires = "lease")]
        lease_ttl: Option<u64>,

        /// Maximum triggers handed to a single spawn (default: 50)
        #[arg(long, requires = "lease")]
        max_batch: Option<usize>,

        /// Claim TTL in seconds (acquire claim when hook fires, hold for this duration)
        #[arg(long, conflicts_with = "release_on_exit")]
        ttl: Option<u64>,

        /// Release the claim when the spawned command exits
        #[arg(long, conflicts_with = "ttl")]
        release_on_exit: bool,

        /// Agent that should own the claim (default: message sender)
        #[arg(long)]
        claim_owner: Option<String>,

        /// Priority for hook execution (lower runs first, Unix convention; default: 0)
        #[arg(long, default_value = "0")]
        priority: i32,

        /// Only fire this hook if the message contains the specified !flag (e.g., "dev" for !dev)
        #[arg(long)]
        require_flag: Option<String>,

        /// Optional description for identification/deduplication (e.g., "botbox:respond:general")
        #[arg(long)]
        description: Option<String>,

        /// Stable key for this hook, unique per channel.
        ///
        /// Adding again with the same name updates the existing hook instead
        /// of creating a second one, keeping its ID — and therefore its spawn
        /// lease. Fields you do not pass keep their current values, so a
        /// converge cannot silently strip configuration it does not know
        /// about. Use `hooks set --no-lease` to turn a lease off deliberately.
        #[arg(long)]
        name: Option<String>,

        /// Tool that manages this hook (e.g. "edict"), for `hooks list --owner`
        #[arg(long)]
        owner: Option<String>,

        /// Command to execute (place after --)
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },

    /// List all active hooks
    List {
        /// Only show hooks managed by this owner
        #[arg(long)]
        owner: Option<String>,
    },

    /// Change fields on an existing hook, keeping its ID
    ///
    /// Every unspecified field keeps its current value. The hook ID is
    /// preserved, which matters because the ID is the spawn-lease key
    /// (`spawn://<id>/<channel>`) — removing and re-adding a hook orphans the
    /// lease a running spawn holds and lets the replacement spawn alongside it.
    ///
    ///   rite hooks set hk-abc --cwd /home/me/src/project
    ///   rite hooks set hk-abc --lease --lease-ttl 1800
    ///   rite hooks set hk-abc --no-lease
    Set {
        /// Hook ID to update (e.g., "hk-abc")
        hook_id: String,

        /// Channel that triggers this hook
        #[arg(long)]
        channel: Option<String>,

        /// Claim pattern — acquire this claim when the hook fires
        #[arg(long)]
        claim: Option<String>,

        /// Agent mention — fire when this agent is @mentioned
        #[arg(long)]
        mention: Option<String>,

        /// Working directory for the command
        #[arg(long)]
        cwd: Option<PathBuf>,

        /// Cooldown between firings (e.g., "30s", "5m", "1h").
        /// Ignored while the hook holds a lease.
        #[arg(long)]
        cooldown: Option<String>,

        /// Turn the spawn lease on
        #[arg(long, conflicts_with = "no_lease")]
        lease: bool,

        /// Turn the spawn lease off, restoring cooldown behaviour
        #[arg(long, conflicts_with = "lease")]
        no_lease: bool,

        /// Seconds a spawn lease may be held before it lapses.
        /// Implies the hook is leased; no need to repeat --lease.
        #[arg(long, conflicts_with = "no_lease")]
        lease_ttl: Option<u64>,

        /// Maximum triggers handed to a single spawn
        #[arg(long, conflicts_with = "no_lease")]
        max_batch: Option<usize>,

        /// Claim TTL in seconds
        #[arg(long, conflicts_with = "release_on_exit")]
        ttl: Option<u64>,

        /// Release the claim when the spawned command exits
        #[arg(long, conflicts_with = "ttl")]
        release_on_exit: bool,

        /// Agent that should own the claim
        #[arg(long)]
        claim_owner: Option<String>,

        /// Priority for hook execution (lower runs first)
        #[arg(long)]
        priority: Option<i32>,

        /// Only fire this hook if the message contains the specified !flag
        #[arg(long)]
        require_flag: Option<String>,

        /// Description for identification/deduplication
        #[arg(long)]
        description: Option<String>,

        /// Stable key for this hook, unique per channel
        #[arg(long)]
        name: Option<String>,

        /// Tool that manages this hook (e.g. "edict")
        #[arg(long)]
        owner: Option<String>,

        /// Replacement command (place after --). Omit to keep the current one.
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Remove (deactivate) a hook
    Remove {
        /// Hook ID to remove (e.g., "hk-abc")
        hook_id: String,
    },

    /// Dry-run test a hook (evaluate condition without executing)
    Test {
        /// Hook ID to test
        hook_id: String,
    },

    /// Deliver triggers stranded behind a lapsed spawn lease.
    ///
    /// Every rite command that evaluates hooks already does this. Run it by
    /// hand when you do not want to wait for the next message, or to see what
    /// is stranded without waiting at all (`--dry-run`).
    Drain {
        /// Only drain this hook
        #[arg(long)]
        hook_id: Option<String>,

        /// Report what would be drained, spawn nothing
        #[arg(long)]
        dry_run: bool,

        /// Throw the stranded triggers away instead of delivering them.
        ///
        /// For a backlog that is no longer worth acting on — a responder that
        /// was down while its channel stayed busy comes back to a queue it
        /// would replay 50 at a time. The messages themselves are untouched;
        /// they are durable in their channel, and only the wake-up is lost.
        /// Needs `--hook-id` or `--all`, so the blast radius is deliberate.
        #[arg(long)]
        discard: bool,

        /// With `--discard`, act on every hook rather than one
        #[arg(long)]
        all: bool,
    },

    /// Seal hooks.jsonl and hooks_fired.jsonl into hooks.<n>.jsonl and
    /// hooks_fired.<n>.jsonl and keep only the records the hooks still fold
    /// from (automatic past RITE_HOOKS_ROTATE_BYTES, off by default)
    Compact,
}

#[derive(Subcommand)]
pub enum ClaimsCommands {
    /// Claim files for editing (advisory lock)
    Stake {
        /// Glob patterns to claim (relative paths expanded to absolute)
        patterns: Vec<String>,

        /// Time-to-live in seconds (default: 3600)
        #[arg(short, long, default_value = "3600")]
        ttl: u64,

        /// Optional message about the claim
        #[arg(short, long)]
        message: Option<String>,
    },

    /// Extend TTL on existing claims
    Refresh {
        /// Glob patterns to refresh (matches existing claims)
        patterns: Vec<String>,

        /// New time-to-live in seconds (default: 3600)
        #[arg(short, long, default_value = "3600")]
        ttl: u64,
    },

    /// Release file claims
    Release {
        /// Patterns to release (default: all your claims)
        patterns: Vec<String>,

        /// Release all your claims
        #[arg(long)]
        all: bool,
    },

    /// List active file claims
    List {
        /// Include expired claims
        #[arg(long)]
        all: bool,

        /// Only show my claims
        #[arg(long)]
        mine: bool,

        /// Limit output to N most recent claims
        #[arg(short = 'n', long)]
        limit: Option<usize>,

        /// Show claims created after this time (e.g., "2h ago", "2026-01-28")
        #[arg(long)]
        since: Option<String>,
    },

    /// Check if a file is claimed by another agent
    Check {
        /// File path or pattern to check
        path: String,
    },

    /// Seal claims.jsonl into claims.<n>.jsonl and keep only the records
    /// that still decide something (automatic past RITE_CLAIMS_ROTATE_BYTES,
    /// off by default)
    Compact,
}

#[derive(Subcommand)]
pub enum SubscriptionsCommands {
    /// Subscribe to a channel
    Add {
        /// Channel to subscribe to
        channel: String,
    },

    /// Unsubscribe from a channel
    Remove {
        /// Channel to unsubscribe from
        channel: String,
    },

    /// List subscribed channels
    List,
}

#[derive(Subcommand)]
pub enum StatusesCommands {
    /// Set your status message
    Set {
        /// Status message (max 32 characters)
        message: String,

        /// How long the status lasts (e.g., "1h", "30m", "8h"; default: 1h)
        #[arg(short, long, default_value = "1h")]
        ttl: String,

        /// Write only when there is no active status for this agent
        #[arg(long, conflicts_with = "if_set_at")]
        if_unset: bool,

        /// Replace only the update with this exact `statuses set` timestamp
        #[arg(long)]
        if_set_at: Option<chrono::DateTime<chrono::Utc>>,
    },

    /// Clear your status
    Clear {
        /// Only clear the update stamped with this exact `statuses set --format json` timestamp
        #[arg(long)]
        if_set_at: Option<chrono::DateTime<chrono::Utc>>,
    },

    /// List all agent statuses
    List,

    /// Seal statuses.jsonl into statuses.<n>.jsonl and keep only each
    /// agent's latest status that can still be shown (automatic past
    /// RITE_STATUSES_ROTATE_BYTES, off by default)
    Compact,
}

#[derive(Subcommand)]
pub enum SessionsCommands {
    /// Reserve this agent's identity before its harness starts; bind the session id later with attach --attachment
    Reserve {
        /// Harness about to be started: claude, codex, or any other name
        #[arg(long)]
        harness: String,

        /// How text will enter the session: push, stream, or pull
        #[arg(long, default_value = "push")]
        kind: String,

        /// How long the occupancy claim lasts before the bridge must renew it (e.g. "8h", "30m", "3600")
        #[arg(long, default_value = "8h")]
        ttl: String,

        /// How long the reservation may stay unbound before it lapses (e.g. "10m"); must be shorter than --ttl
        #[arg(long, default_value = "10m")]
        window: String,

        /// Name of the push adapter on the sending host (`local/adapters.json` or built-in `codex`); default: the harness name
        #[arg(long)]
        adapter: Option<String>,
    },

    /// Attach this agent to a live harness session and stake agent://<name>. A harness started before this runs can already overlap a responder; launchers that must not overlap use `reserve` before starting the harness, then `attach --attachment`.
    Attach {
        /// Harness hosting the session: claude, codex, or any other name
        #[arg(long, required_unless_present = "attachment")]
        harness: Option<String>,

        /// Bind the session id to a reservation made with `sessions reserve`
        #[arg(long)]
        attachment: Option<String>,

        /// The harness's own session id, verbatim (from its SessionStart hook or rollout)
        #[arg(long)]
        session: String,

        /// How text enters the session: push, stream, or pull
        #[arg(long, default_value = "push")]
        kind: String,

        /// How long the occupancy claim lasts before the bridge must renew it (e.g. "8h", "30m", "3600")
        #[arg(long, default_value = "8h")]
        ttl: String,

        /// Take over from this agent's current attachment (its id), detaching it first
        #[arg(long)]
        replace: Option<String>,

        /// Name of the push adapter on the sending host (`local/adapters.json` or built-in `codex`); default: the harness name
        #[arg(long)]
        adapter: Option<String>,
    },

    /// Detach a session and release the claim it staked. Unknown or already-detached sessions are a no-op.
    Detach {
        /// The harness session id (what a SessionEnd hook knows)
        #[arg(long)]
        session: Option<String>,

        /// The attachment id instead of the session id
        #[arg(long)]
        attachment: Option<String>,
    },

    /// Extend an attachment's occupancy claim; called by the bridge, not by activity hooks
    Renew {
        /// The attachment id
        #[arg(long)]
        attachment: String,

        /// New TTL from now (e.g. "8h", "30m", "3600")
        #[arg(long, default_value = "8h")]
        ttl: String,
    },

    /// List live attachments
    List {
        /// Only this agent's attachments (default: the current agent, or everyone with --all)
        #[arg(long)]
        name: Option<String>,

        /// Every attachment for every agent, including detached ones
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
pub enum AgentsMdCommands {
    /// Generate or update AGENTS.md with Rite workflow instructions
    Init {
        /// Explicit file path (default: auto-detect AGENTS.md, CLAUDE.md, etc.)
        #[arg(long)]
        file: Option<PathBuf>,

        /// Remove Rite instructions instead of adding/updating
        #[arg(long)]
        remove: bool,
    },

    /// Print the Rite section that would be added to AGENTS.md
    Show,
}

#[derive(Subcommand)]
pub enum SyncCommands {
    /// Initialize git repository in data directory
    Init {
        /// Remote URL (e.g., git@github.com:user/rite-data.git)
        #[arg(long)]
        remote: Option<String>,
    },

    /// Push local commits to remote
    Push,

    /// Pull and merge changes from remote
    Pull,

    /// Show git status (uncommitted changes, ahead/behind)
    Status,

    /// Show recent git commits in the data directory
    Log {
        /// Number of commits to show (default: 10)
        #[arg(short = 'n', long, default_value = "10")]
        count: usize,
    },

    /// Check sync repository health
    Check,

    /// Commit all uncommitted changes in the data directory
    Commit {
        /// Commit message (default: "chore: manual commit")
        #[arg(short, long)]
        message: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum IndexCommands {
    /// Rebuild the search index from JSONL files
    Rebuild {
        /// Only rebuild if JSONL files are newer than index
        #[arg(long)]
        if_needed: bool,
    },

    /// Show index status (whether rebuild is needed)
    Status,
}

/// The commands that take main's `Env` must not reach around it. For the
/// modules listed here, production code (as `core::no_clock_in_core` scans
/// it: test modules and comments exempt) never reads the wall clock, never
/// builds its own `Env`, never mints an id, and never resolves identity or
/// a data path from the process environment; it asks `env.now()`,
/// `env.new_id()`, `env.identity` and `env.paths`.
///
/// The list names files, so a newly migrated module is added by hand; one
/// that is dropped from it, or renamed, fails `every_listed_module_exists`.
#[cfg(test)]
mod env_seam_guard {
    use crate::core::no_clock_in_core::production_lines;

    /// Fully on the `Env`.
    const ON_THE_ENV: &[&str] = &[
        "src/cli/agents.rs",
        "src/cli/channel.rs",
        "src/cli/channels.rs",
        "src/cli/claim.rs",
        "src/cli/doctor.rs",
        "src/cli/history.rs",
        "src/cli/hooks.rs",
        "src/cli/inbox.rs",
        "src/cli/index.rs",
        "src/cli/init.rs",
        "src/cli/log_repair.rs",
        "src/cli/mark_read.rs",
        "src/cli/mentions.rs",
        "src/cli/messages.rs",
        "src/cli/search.rs",
        "src/cli/send.rs",
        "src/cli/sessions.rs",
        "src/cli/status.rs",
        "src/cli/statuses.rs",
        "src/cli/subscribe.rs",
        "src/cli/sync.rs",
        "src/cli/telegram.rs",
        "src/cli/wait.rs",
        "src/cli/watch.rs",
        "src/cli/whoami.rs",
        "../core/src/post.rs",
        "../core/src/hooks.rs",
        "../core/src/mentions.rs",
        "../core/src/send.rs",
        "../core/src/sessions.rs",
        "../telegram/src/service.rs",
        "../tui/src/app.rs",
    ];

    /// Below `cli`, but handed `now` by their callers rather than reading
    /// the clock: read-cursor stamps, attachment ages and `stored_at`, and
    /// the sync quarantine directory's timestamp.
    const CLOCK_FREE: &[&str] = &[
        "../core/src/attachments/cache.rs",
        "../core/src/storage/agent_state.rs",
        "../core/src/sync/git.rs",
    ];

    const CLOCK_READS: &[&str] = &["Utc::now(", "Local::now(", "SystemTime::now("];
    const REACHING_AROUND: &[&str] = &[
        "Env::from_process(",
        "Ulid::new(",
        "Identity::from_process(",
        "Paths::from_env(",
        // The variables `Identity` and `Paths` capture, read directly.
        "var(\"USER\")",
        "var(\"RITE_AGENT\")",
        "var(\"AGENT\")",
        "var(AGENT_ENV_VAR)",
        "var(\"RITE_DATA_DIR\")",
        "var(DATA_DIR_ENV_VAR)",
        "var(\"RITE_CACHE_DIR\")",
        "var(CACHE_DIR_ENV_VAR)",
    ];
    /// Free functions that read `RITE_AGENT`/`RITE_DATA_DIR` on each call;
    /// the `env.` (or `env.paths.`) method of the same name is fine.
    const PROCESS_READS: &[&str] = &[
        "resolve_agent(",
        "require_agent(",
        "has_identity(",
        "data_dir()",
        "ensure_data_dir()",
        "channels_dir()",
        "channel_path(",
        "claims_path()",
        "statuses_path()",
        "state_path()",
        "index_path()",
        "hooks_path()",
        "hooks_audit_path()",
        "hook_queue_path()",
        "sessions_path()",
        "adapters_path()",
        "attachments_dir()",
        "cache_dir()",
        "ensure_cache_dir()",
        "telegram_config_path()",
        "fence::exclusive()",
        "fence::shared()",
    ];

    fn offenders(files: &[&str], check: impl Fn(&str) -> bool) -> Vec<String> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut out = Vec::new();
        for file in files {
            let src = std::fs::read_to_string(root.join(file)).unwrap();
            for (n, code) in production_lines(&src) {
                if check(code) {
                    out.push(format!("{file}:{n}: {}", code.trim()));
                }
            }
        }
        out
    }

    /// `name` called as the process-reading free function: bare, or through
    /// its module path, but not as a method (`env.paths.channel_path(`) and
    /// not as the tail of a longer identifier.
    fn process_call(code: &str, name: &str) -> bool {
        code.match_indices(name).any(|(i, _)| {
            let before = &code[..i];
            if ["identity::", "project::", "attachments::", "storage::"]
                .iter()
                .any(|m| before.ends_with(m))
                || name.starts_with("fence::")
            {
                return !before.ends_with('.');
            }
            !matches!(before.chars().next_back(), Some(c) if c == '.' || c == ':' || c == '_' || c.is_alphanumeric())
        })
    }

    #[test]
    fn migrated_modules_take_the_clock_from_the_env() {
        let all: Vec<&str> = ON_THE_ENV.iter().chain(CLOCK_FREE).copied().collect();
        let found = offenders(&all, |code| CLOCK_READS.iter().any(|c| code.contains(c)));
        assert!(
            found.is_empty(),
            "read the clock through env.now():\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn migrated_modules_do_not_reach_around_the_env() {
        let found = offenders(ON_THE_ENV, |code| {
            REACHING_AROUND.iter().any(|c| code.contains(c))
                || PROCESS_READS.iter().any(|name| process_call(code, name))
        });
        assert!(
            found.is_empty(),
            "use the Env main built (env.new_id(), env.resolve_agent(), env.paths, ...):\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn every_listed_module_exists() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for file in ON_THE_ENV.iter().chain(CLOCK_FREE) {
            assert!(root.join(file).is_file(), "{file} is listed but missing");
        }
    }

    #[test]
    fn process_call_tells_a_process_read_from_an_env_one() {
        assert!(process_call("let a = resolve_agent(x);", "resolve_agent("));
        assert!(process_call("identity::require_agent(x)", "require_agent("));
        assert!(process_call("let p = channel_path(&c);", "channel_path("));
        assert!(process_call(
            "crate::core::project::data_dir()",
            "data_dir()"
        ));
        assert!(process_call(
            "let _f = crate::storage::fence::exclusive()?;",
            "fence::exclusive()"
        ));
        assert!(!process_call(
            "let a = env.resolve_agent(x);",
            "resolve_agent("
        ));
        assert!(!process_call("self.env.require_agent(x)", "require_agent("));
        assert!(!process_call("env.paths.channel_path(&c)", "channel_path("));
        assert!(!process_call("env.paths.data_dir()", "data_dir()"));
        assert!(!process_call("fn try_resolve_agent(x)", "resolve_agent("));
        assert!(!process_call("let d = self.data_dir();", "data_dir()"));
    }
}

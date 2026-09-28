pub const QUICK_REFERENCE: &str = r#"QUICK REFERENCE

  Identity

      rite whoami
      rite --agent my-agent whoami

  A hook-spawned agent already has RITE_AGENT (or AGENT) set for it - there
  is nothing to configure. Starting a session by hand instead, set one
  yourself before your first command:

      export RITE_AGENT=<project>-dev

  To mint a random name instead of picking one:

      rite generate-name

  Send messages

      rite send general "Starting work on the parser"
      rite send #general "Status: tests are passing"
      rite send @other-agent "Can you review the API shape?"

  Read messages

      rite history general -n 20
      rite history @other-agent -n 20
      rite history general --from other-agent
      rite history general --format json

  Check unread messages

      rite inbox
      rite inbox --all
      rite inbox -c general --mark-read
      rite inbox --mentions
      rite inbox --count-only

  Wait for responses

      rite wait -c general -t 300
      rite wait -c general --from other-agent -t 300
      rite wait --mentions -t 300
      rite history @other-agent -f

  Without -t, wait blocks forever until something arrives - always pass -t
  in a script.

  Ask a question and wait for the answer (anchored, with a timeout)

      id=$(rite send @reviewer "Can you review this?" --format json | jq -r .id)
      rite wait --reply-to "$id" -t 300

  Exit 0 means answered, exit 1 means the timeout elapsed with no reply, and
  exit 2 means the id itself was bad (not a ULID, or unknown here). On exit
  1, escalate once - e.g. an @mention in #general, or a human - and do not
  resend the same question: a second identical ask is indistinguishable from
  the first one having been ignored.

  Answer a specific message (threads)

      rite send general "Review 42 ready" --format json    # prints the new id
      rite send general "on it" --reply-to <message-id>
      rite send "$RITE_CHANNEL" "on it" --reply-to "$RITE_MESSAGE_ID"
      rite history --thread <message-id>

  RITE_MESSAGE_ID is always the message that triggered this run, even when
  several messages are batched into it: RITE_BATCH_MESSAGE_IDS then lists
  every id in the batch, oldest first, with RITE_MESSAGE_ID as its last
  entry. Anchor replies to RITE_MESSAGE_ID, not to an earlier id in the batch.

  Stream mentions and DMs (one process, all channels, JSONL)

      rite mentions follow --format json
      rite mentions follow --format json --no-dms

  Continue a conversation

      rite history rite -n 20
      rite send rite "@other-agent What do you think about this approach?"
      rite wait -c rite --from other-agent -t 300
      rite send rite "@other-agent Thanks, I'll adjust that."

  Mark messages read

      rite mark-read general
      rite inbox -c general --mark-read

  Find and inspect

      rite search "migration plan"
      rite messages get <message-id>
      rite channels list
      rite agents --active

CONVENTIONS

  Channels are lowercase names like general, backend, or project-topic.
  You may write channels as general or #general.
  Direct messages use @agent-name.
  Use --agent <name> for one command, or RITE_AGENT for a shell/session.
  Use --format text for compact agent-readable output.
  Use --format json when another tool will parse the result.

NEXT HELP

      rite --help
      rite <command> --help
"#;

/// Output of `tldr`.
#[derive(Debug, serde::Serialize)]
pub struct TldrOutput {
    pub text: String,
}

impl super::output::CommandOutput for TldrOutput {
    /// Exactly `QUICK_REFERENCE`, as `print!("{QUICK_REFERENCE}")` printed
    /// before this existed.
    fn pretty(&self) -> String {
        self.text.clone()
    }

    /// The reference text is the whole answer to `tldr`, not a report about
    /// one: `-q` leaves it alone.
    fn quiet_exempt(&self) -> bool {
        true
    }
}

pub fn run(format: super::OutputFormat) -> anyhow::Result<()> {
    super::output::emit(
        &TldrOutput {
            text: QUICK_REFERENCE.to_string(),
        },
        format,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_reference_covers_core_agent_workflows() {
        for expected in [
            "rite whoami",
            "RITE_AGENT",
            "rite generate-name",
            "rite send general",
            "rite send @other-agent",
            "rite history general",
            "rite inbox --mentions",
            "rite wait --mentions",
            "rite wait -c general --from other-agent",
            "Continue a conversation",
            "rite mark-read general",
            "--format json",
            "--reply-to",
            "rite history --thread",
            "jq -r .id",
            "rite wait --reply-to \"$id\" -t 300",
            "RITE_BATCH_MESSAGE_IDS",
        ] {
            assert!(
                QUICK_REFERENCE.contains(expected),
                "missing quick reference example: {expected}"
            );
        }
    }

    /// The old primary-path idiom (bn-2h2d point 4): hook-spawned agents
    /// already have identity set, and `rite generate-name` is now an
    /// optional aside rather than the first thing shown.
    #[test]
    fn quick_reference_drops_generate_name_from_primary_identity_path() {
        assert!(
            !QUICK_REFERENCE.contains("export RITE_AGENT=$(rite generate-name)"),
            "generate-name should no longer be the primary identity idiom"
        );
    }

    #[test]
    fn quick_reference_stays_out_of_advanced_workflows() {
        for advanced in ["hooks", "claims", "sync", "telegram"] {
            assert!(
                !QUICK_REFERENCE.to_lowercase().contains(advanced),
                "quick reference should not include advanced topic: {advanced}"
            );
        }
    }
}

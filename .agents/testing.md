# Testing

Integration tests use **isolated temp directories** to avoid touching real data (`~/.local/share/rite/`).

## Key Mechanism

Set `RITE_DATA_DIR` to a temp directory. All rite commands will use that directory instead of the default location.

## Test Harness (`tests/common/mod.rs`)

- `TestProject::new()` — creates a temp dir, sets up `data/` and `project/` subdirectories
- `project.agent("name")` — returns an `Agent` handle that runs commands with `RITE_DATA_DIR` and `RITE_AGENT` set
- `agent.run(&["send", "general", "hello"])` — runs any rite command in isolation
- `RiteOutput` — wraps stdout/stderr with `.assert_success()`, `.stdout_contains()`, etc.

## Running Tests

```bash
cargo test --all-features          # All tests
cargo test --test multi_agent      # Just multi-agent tests
```

Test files: `tests/sync.rs`, `tests/multi_agent.rs`, `tests/claims.rs`, `tests/labels.rs`, `tests/read_tracking.rs`, `tests/tui.rs`

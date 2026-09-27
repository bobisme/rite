build:
  cargo build --release

test:
  cargo test

install:
  cargo install --locked --path .

# Slower verification tiers: more proptest cases, the deep session-protocol
# model check (tests/session_model.rs), plus Kani harnesses when
# cargo-kani is installed. `just test` stays the fast default.
verify:
  PROPTEST_CASES=${PROPTEST_CASES:-2048} cargo test --release
  cargo test --release --test session_model -- --ignored session_model
  if command -v cargo-kani >/dev/null; then cargo kani; else echo "cargo-kani not installed; skipping Kani harnesses"; fi

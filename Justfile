build:
  cargo build --release

test:
  cargo test

install:
  cargo install --locked --path .

# Slower verification tiers: more proptest cases, plus Kani harnesses when
# cargo-kani is installed. `just test` stays the fast default.
verify:
  PROPTEST_CASES=${PROPTEST_CASES:-2048} cargo test --release
  if command -v cargo-kani >/dev/null; then cargo kani; else echo "cargo-kani not installed; skipping Kani harnesses"; fi

build:
  cargo build --release

test:
  cargo test --workspace

install:
  cargo install --locked --path .

# Slower verification tiers: more proptest cases and the deep Stateright
# session model. `just test` stays the fast default. No Kani harnesses: CBMC
# could not handle the claim-pattern NFA at useful bounds (bn-12ez). If one is
# ever added, run it under a hard memory cap, e.g.
#   systemd-run --user --scope -p MemoryMax=16G -p MemorySwapMax=0 cargo kani
# An uncapped run once reached 50 GB and was OOM-killed along with the terminal.
verify:
  PROPTEST_CASES=${PROPTEST_CASES:-2048} cargo test --workspace --release
  cargo test --release --test session_model -- --ignored session_model

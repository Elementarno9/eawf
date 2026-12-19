# A justfile whose check recipe lacks --locked.

set positional-arguments := true

# Formatting never resolves dependencies, so it needs no --locked.
fmt-check:
    cargo fmt --all --check

# Type-check every target.
check *args:
    cargo check --workspace --all-targets "$@"

# Run the tests.
test *args:
    cargo nextest run --locked "$@"

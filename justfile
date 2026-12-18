# The single source of the workspace recipes: agents, Task criteria and the
# workflows under .github/workflows/ all call these instead of cargo.
# Task criteria name `just test -p <crate>` or `just test-all`; the lint
# recipes are run by agents and the fast lane and are named by no criterion.

set positional-arguments := true
# The Windows runners and the PC run the recipes in Git for Windows bash.
set windows-shell := ["bash", "-cu"]

# Run tests with the arguments given, e.g. `just test -p eawf-model`.
test *args:
    cargo nextest run --locked "$@"

# Run the whole workspace's tests.
test-all:
    cargo nextest run --workspace --locked

# Check formatting without rewriting files.
fmt-check:
    cargo fmt --all --check

# Run clippy over every target of the workspace.
clippy:
    cargo clippy --workspace --all-targets --locked

# Check advisories, licences, duplicate versions and sources.
deny:
    cargo deny --locked check

# Find unused dependencies.
shear:
    cargo shear

# Run every lint recipe.
lint: fmt-check clippy deny shear

# Type-check every target, e.g. `just check --target x86_64-pc-windows-msvc`.
check *args:
    cargo check --locked --workspace --all-targets "$@"

# Build the release binaries for one target triple.
build-release target:
    cargo build --locked --release --bins --target "$1"

# Print the workspace metadata (no dependencies) as JSON.
metadata:
    cargo metadata --locked --no-deps --format-version 1

# Run the release preflight facts for one commit.
release-facts sha:
    cargo xtask release-facts --sha "$1"

# Run cargo-mutants with the arguments given.
mutants *args:
    cargo mutants "$@"

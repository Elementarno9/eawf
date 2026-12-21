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

# Run clippy over every target of the workspace; any warning fails it.
clippy:
    cargo clippy --workspace --all-targets --locked -- -D warnings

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

# Build the release binaries for one target triple, compiled in instance `default`.
build-release target:
    EAWF_BUILD_INSTANCE=default cargo build --locked --release --bins --target "$1"

# Copy the release binaries of one target triple into <out>/<triple>/, e.g. `just dist-binaries x86_64-unknown-linux-gnu out`.
dist-binaries target out:
    mkdir -p "$2/$1"
    if [ "${1%-windows-msvc}" != "$1" ]; then s=.exe; else s=; fi; r="${CARGO_TARGET_DIR:-target}/$1/release"; cp "$r/eawf$s" "$r/eawfd$s" "$r/eawf-hook$s" "$2/$1/"

# Stage the five npm package folders from the release binaries, e.g. `just npm-stage --version 0.1.0-dev.2 --binaries build --out npm`.
npm-stage *args:
    cargo xtask npm-stage "$@"

# Write release-manifest.json over a dist folder.
dist-manifest *args:
    cargo xtask dist-manifest "$@"

# Print the workspace metadata (no dependencies) as JSON.
metadata:
    cargo metadata --locked --no-deps --format-version 1

# Print the crates a change affects, e.g. `just affected --base origin/dev --format nextest`.
# The xtask recipes get --locked from the cargo xtask alias.
affected *args:
    cargo xtask affected "$@"

# Print the nextest filterset that leaves the quarantined tests out.
quarantine:
    cargo xtask quarantine --filter

# Check commit identities and scan for leaks, e.g. `just scan --base <sha> --head <sha>`.
scan *args:
    cargo xtask scan "$@"

# Check the dependency lines of the commit bodies after one base commit.
deps base:
    cargo xtask deps --base "$1"

# Measure the line coverage of the whole workspace's tests into target/lcov.info.
coverage:
    cargo llvm-cov nextest --workspace --locked --lcov --output-path target/lcov.info

# Run the release preflight facts for one commit.
release-facts sha:
    cargo xtask release-facts --sha "$1"

# Run cargo-mutants with the arguments given.
mutants *args:
    cargo mutants "$@"

# Write the doubled store fixture of a 0.7.4 tree into a folder outside any git repository, e.g. `just scale-fixture --from seed --out ../doubled`.
scale-fixture *args:
    cargo run --locked --release -p eawf-testkit --bin scale-fixture -- "$@"

# Import a 0.7 tree as a shadow into the hub home EAWF_HOME names, e.g. `just import-shadow ../doubled`.
import-shadow tree:
    cargo run --locked --release -p eawf-cli --bin eawf -- import --shadow --repo "$1"

# Measure performance checks, e.g. `just perf --check 2`; EAWF_PERF_TREE names a shadow import that hub checks 1, 2, 3, 6 and 7 serve.
perf *args:
    cargo xtask perf "$@"

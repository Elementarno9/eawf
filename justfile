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

# Build the jail relay for the musl target that matches a Linux gnu target, which links it statically; nothing for any other target, where a jail needs no relay.
build-eawf-jail-relay target:
    case "$1" in *-linux-gnu) cargo build --locked --release -p eawf-jail-relay --target "${1%-gnu}-musl" ;; esac

# Build the release binaries for one target triple, compiled in instance `default`, with mxc-sdk unrouted: a Windows build fails unless every mxc-sdk build reports itself ineligible for Required telemetry collection.
build-release target: (build-eawf-jail-relay target)
    EAWF_BUILD_INSTANCE=default MXC_TELEMETRY_COMPONENT_PATH= cargo build --locked --release --bins --target "$1"
    if [ "${1%-windows-msvc}" != "$1" ]; then e=$(cat "${CARGO_TARGET_DIR:-target}/$1"/release/build/mxc-sdk/*/run/stdout | sed -n 's/^cargo::rustc-env=MXC_BUILD_REQUIRED_COLLECTION_ELIGIBLE=//p' | sort -u); [ "$e" = 0 ] || { echo "build-release: mxc-sdk reports MXC_BUILD_REQUIRED_COLLECTION_ELIGIBLE=[$e], expected 0" >&2; exit 1; }; fi

# Copy the release binaries of one target triple and the worker bundle `just worker-build` made into <out>/<triple>/, e.g. `just dist-binaries x86_64-unknown-linux-gnu out`.
dist-binaries target out:
    mkdir -p "$2/$1"
    if [ "${1%-windows-msvc}" != "$1" ]; then s=.exe; else s=; fi; r="${CARGO_TARGET_DIR:-target}/$1/release"; cp "$r/eawf$s" "$r/eawfd$s" "$r/eawf-hook$s" "$2/$1/"
    case "$1" in *-linux-gnu) cp "${CARGO_TARGET_DIR:-target}/${1%-gnu}-musl/release/eawf-jail-relay" "$2/$1/" ;; esac
    mkdir -p "$2/$1/worker-claude" && cp worker/claude/dist/worker-claude.mjs worker/claude/package-lock.json "$2/$1/worker-claude/"

# Run jail row tests one at a time, ignored ones included: every test of the Windows jail row binary (none off Windows) and each test target or name filter given, e.g. `just jail-rows --test linux_jail_escape` or `just jail-rows --target x86_64-pc-windows-msvc`.
jail-rows *args:
    cargo test --locked --workspace --test windows_jail_escape "$@" -- --include-ignored --test-threads=1

# Run every ignored library test of eawf-hub and eawf-jail, one at a time: those that need a working bwrap or the user's systemd. It takes no filter, so a new one runs too.
jail-lib-rows:
    cargo test --locked --package eawf-hub --package eawf-jail --features eawf-jail/jail-off --lib --no-fail-fast -- --ignored --test-threads=1

# Build the Windows jail row test without running it, and the probe and eawfd it starts, as testkit's sibling build does, and copy the three to <out>, so a run with EAWF_TEST_BIN_DIR=<out> builds nothing, e.g. `just jail-test-binary jail-test`.
jail-test-binary out:
    mkdir -p "$1"
    exe=$(cargo test --locked --workspace --test windows_jail_escape --no-run --message-format=json-render-diagnostics | jq -er 'select(.reason == "compiler-artifact" and .target.name == "windows_jail_escape" and .profile.test) | .executable') && cp "$exe" "$1/windows_jail_escape.exe"
    exe=$(cargo build --locked --workspace --examples --profile test --bin eawf-jail-probe --message-format=json-render-diagnostics | jq -er 'select(.reason == "compiler-artifact" and .target.name == "eawf-jail-probe") | .executable') && cp "$exe" "$1/eawf-jail-probe.exe"
    exe=$(cargo build --locked --workspace --examples --profile test --bin eawfd --message-format=json-render-diagnostics | jq -er 'select(.reason == "compiler-artifact" and .target.name == "eawfd") | .executable') && cp "$exe" "$1/eawfd.exe"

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

# Install the Claude worker's locked packages, without the platform packages and with no package script run, and bundle the worker into worker/claude/dist/worker-claude.mjs, with the licence of each package that esbuild's metafile lists in the bundle at its end.
worker-build:
    cd worker/claude && npm ci --omit=optional --ignore-scripts && npm run build -- --metafile=node_modules/worker-claude.meta.json
    cd worker/claude && node -e 'const fs = require("fs"), out = "dist/worker-claude.mjs", meta = JSON.parse(fs.readFileSync("node_modules/worker-claude.meta.json", "utf8")); const dirs = Object.keys(meta.outputs[out].inputs).flatMap((file) => /^(.*node_modules\/(?:@[^/]+\/)?[^/]+)\//.exec(file)?.[1] ?? []); for (const dir of [...new Set(dirs)].sort()) fs.appendFileSync(out, `\n/* ${dir}\n\n${fs.readFileSync(`${dir}/LICENSE`, "utf8").replaceAll("\r\n", "\n").trim()}\n*/\n`);'

# Type-check the Claude worker and run its node tests against a fresh bundle.
worker-test:
    cd worker/claude && npm ci --omit=optional --ignore-scripts && npm run check && npm run build && npm test

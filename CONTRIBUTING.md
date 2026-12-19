# Contributing to Eä

This repository holds the Rust implementation of Eä, an agent-driven development framework, from version 0.1.0 on. It is one Cargo workspace. The project plans its own work with Eä: a Milestone is one release's scope, a Batch is a group of Tasks that lands as one commit, and a Task is one unit of work with its own key, such as `EAWF-1023`.

## Prerequisites

- `rustup`. It installs the Rust toolchain that `rust-toolchain.toml` pins (1.100.1, with `rustfmt` and `clippy`) the first time you build.
- `just`, which runs the recipes in `justfile`, and `cargo-nextest`, which runs the tests.
- `cargo-deny` and `cargo-shear`, for the lint recipes.
- Node.js with npm, for the npm packages and the Claude worker. The workspace builds and tests without it.
- `git`, and `pre-commit` for the hooks in `.pre-commit-config.yaml`: run `pre-commit install` once in your clone.

## Workspace layout

Every crate lives under `crates/`:

- `eawf-cli`: the `eawf` command line: commands, output envelope and completions over a blocking socket client.
- `eawf-config`: the built-in settings catalogue, TOML layers, merge and the guarded-key rule.
- `eawf-git`: runs the `git` program: worktrees, worker commits, cherry-pick, squash, rebind and trailer checks.
- `eawf-hook`: the static hook and status line binary `eawf-hook`, over a blocking socket client.
- `eawf-hub`: the hub daemon `eawfd`: RPC server, per-repository writer, scheduler, worker supervision and budget interlock.
- `eawf-jail`: the jail policy compiler, its bubblewrap, seatbelt and Windows back ends, and the egress proxy.
- `eawf-layout`: every `.ea` path and per-user path, and instance selection; standard library only.
- `eawf-model`: entity types, keys, statuses, transitions, the JSON Schema dump and the `rules.yaml` loader.
- `eawf-platform`: the only crate that calls `windows-sys` and the only crate allowed `unsafe` code.
- `eawf-reflect`: the session index reader and the reflect job.
- `eawf-release`: release preflight, tag, publish and observe, and the release facts.
- `eawf-rules`: rule source, projections, `AGENTS.md` and skill rendering, and prose checks.
- `eawf-store`: append log, group commit, seal and decision files, cache database and importer.
- `eawf-testkit`: a test hub in a temporary home with a throwaway test instance.
- `eawf-ui`: the Ratatui console: every screen and overlay.
- `xtask`: repository tasks, run as `cargo xtask <verb>`.

Most crates are skeletons in 0.1.0-dev.1; the crate list says what each one is for. Dependencies point down: binaries and `eawf-ui` sit over `eawf-store`, `eawf-git`, `eawf-rules`, `eawf-jail` and `eawf-config`, which sit over `eawf-model`, `eawf-platform` and `eawf-layout`. `eawf-cli` and `eawf-ui` never depend on `eawf-hub`, and `eawf-hook` links only the standard library, `serde_json` and `eawf-layout`.

## Commands

| Command | What it runs |
| --- | --- |
| `just test -p <crate>` | the tests of one crate; add a test name filter after it |
| `just test-all` | the tests of the whole workspace |
| `just fmt-check` | the formatting check |
| `just clippy` | clippy over every target, with warnings as errors |
| `just lint` | formatting check, clippy, `cargo deny` and `cargo shear` |
| `cargo xtask <verb>` | repository tasks; `cargo xtask --help` lists the verbs |

The `justfile` is the single source of the recipes; the workflows under `.github/workflows/` call the same recipes, never `cargo` directly. `cargo xtask perf` measures the performance checks; a verb that is not built yet prints `<verb>: not built` and exits 2. `cargo xtask fast`, one entry point for the whole fast lane, comes in a later stage; until then run `just lint` and `just test-all`.

## Commits

- Subject `<type>: <summary>`, with type `feat`, `fix`, `test`, `build`, `ci`, `docs` or `chore`; wrap the body at 72 columns.
- A commit that delivers a planned Batch carries one `Batch: BAT-<NNNN>` trailer and one `Task: <KEY>` trailer per Task it delivers. `ci:` and `chore:` commits outside Milestone and Task branches need no trailer.
- Commit with your GitHub noreply address, which GitHub shows under Settings, Emails, as both author and committer. The `scan` job of `.github/workflows/ci.yaml` refuses any other address, and refuses a personal address, an absolute machine path or a host name in a tracked file.
- Never skip the pre-commit hooks with `--no-verify`; fix what they report.

## How a pull request flows

1. Branch from `dev`, the integration branch; outside contributors branch from `dev` in their fork.
2. Open the pull request into `dev`. The fast lane (`ci-ok`) and the gate lane on Linux, macOS and Windows (`gate-ok`) must pass.
3. Fix review findings with new commits; the range has no merge commits, and a published branch is never rewritten.
4. The reviewed head lands by fast-forwarding `dev` to it.
5. When the landed commit carries a new workspace version, `.github/workflows/release.yaml` prepares a draft GitHub Release from it, and the owner publishes it.

Report a vulnerability as [SECURITY.md](SECURITY.md) describes, never in a public pull request or issue.

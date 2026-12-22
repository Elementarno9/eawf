# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The history of the earlier Python line of eawf is not repeated here; this repository's initial commit 4e78618 holds its last copy (`git show 4e78618:CHANGELOG.md`).

## [0.1.0-dev.4]

In progress. Planned for this pre-release: the worker protocol and the hub's supervision of worker Runs, workers on the Claude Agent SDK and on the Codex app server, the `claude -p` fallback driver, `eawf setup`, and the agent jail with its egress proxy on Linux, macOS and Windows.

## [0.1.0-dev.3]

### Added

- The importer, `eawf import`, which converts a repository managed by the last minor version of the earlier eawf line into this release's store in place, merges the tree of a second clone with `--from`, builds a read-only shadow import with `--shadow`, converts only the configuration files with `--config-only` or the workspace registry with `--registry`, and lists every action without writing anything with `--dry-run`. Each step is journaled, so an interrupted import into a repository resumes; a leak gate runs before the result lands, and the importer stages the result but never commits it.
- The hub daemon `eawfd`, one per user and instance. It serves JSON-RPC over a Unix socket on Linux and macOS and over a named pipe on Windows, keeps the registry of repositories and workspaces, runs one store writer per repository with recovery after a crash, answers entity and projection reads and their subscriptions, and applies the lifecycle mutations of Tracks, Milestones, Batches, Tasks and Runs, PlanRevision submissions, records and evidence, configuration proposals and store upgrades. A mutation retried with the same idempotency key is applied once. The hub exits after 30 minutes without a connection.
- Shadow mode: the hub serves a shadow import from its folder `<hub home>/shadow/<CODE>/` to any command run inside that folder, for reads only. It writes nothing there and refuses every mutating operation.
- Hub supervision: `eawf hub install` writes systemd user units on Linux and a launchd agent on macOS, which start the hub on the first connection, and on Windows a per-user autostart value, after which it starts the hub. `eawf hub run`, `status`, `stop`, `restart`, `logs` and `ping` manage it.
- The `eawf` command line verbs: `init`, `status`, `validate`, the `repo` and `workspace` verbs, create, show, list and edit for Tracks, Milestones, Tasks and Runs, show, list and edit for Batches, show and list for Decisions, actions, releases and questions, `plan submit` with `--check` and `--example`, `plan show` and `plan list`, `record append` and `record evidence`, the `config` verbs, `store upgrade`, `doctor` with its four store checks and the build check of `hub.supervision`, `lint`, `statusline install`, `cc statusline`, `hook run`, `hook health ack`, `schema dump`, `verbs`, `help` and `version`. Under `--json` a verb prints its answer or its refusal as one JSON document; an internal defect prints only its error line on standard error. A verb or flag this build does not run is refused with exit 1 and names the pre-release planned to build it, and a retired verb is refused with its replacement.
- The `eawf-hook` binary: the Claude Code status line, the hook health rows and their acknowledgement, and a guard that denies data-loss commands in a managed repository, including a shell line it cannot judge. Every hook call exits 0.
- Instance routing: `--instance`, `EAWF_INSTANCE` or a binary named `eawf-<instance>` selects the instance, and in a repository another instance owns, `eawf` and `eawf-hook` hand the call to that instance's binary.
- A stale-build hint: when the file at the hub's executable path is no longer the build the hub started from, every `eawf` verb that connects prints `eawf: the hub runs an older build of <path>; run eawf hub restart` on standard error and keeps its own answer and exit, and `eawf doctor` reports `hub.supervision` as a warning.

## [0.1.0-dev.2]

0.1.0-dev.1 was tagged but not published to npm.

### Changed

- Each platform ships one release file, its npm platform tarball, packed straight from the binaries the gate built; npm and both install scripts use it, and the plain `.tar.gz` and `.zip` archives are no longer built.
- The gate pins taiki-e/install-action to v2.91.0.
- The scan tests build their leak and token samples at runtime instead of decoding base64 fixtures.

### Fixed

- The npm publish step hands npm a file path instead of a bare relative name, which npm read as a GitHub repository.
- Gate failures on macOS and Windows: text files check out with LF line endings, canonical Windows paths lose the verbatim prefix, and git-printed repository paths use the native separator.
- eawf-store cuts a store file back after a failed write through a writable handle.

## [0.1.0-dev.1]

### Added

- The Rust workspace, its CI lanes and the release tooling.
- eawf-model: error and exit codes, keys and URNs, status tables, the job, Run, Finding, seal, Decision, question set, PlanRevision body and entity row types, the closed JSON Schema dump with `format.lock`, and the frozen operation index.
- eawf-config: the settings catalogue, the TOML-subset loader, the layer merge with the guarded-key ratchet, and the `list`, `get`, `explain`, `check` and `schema` verbs.
- eawf-layout: per-instance user roots, repository discovery, paths, classification, managed ignore blocks and the layout-literal scan.
- eawf-store: the closed record envelope, hash-chained state and run logs, recovery under the writer lock, store format 2 with `store upgrade`, group commit, the acknowledgement bench and the committed-tier guard.

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The history of the earlier Python line of eawf is not repeated here; this repository's initial commit 4e78618 holds its last copy (`git show 4e78618:CHANGELOG.md`).

## [0.1.0-dev.4]

### Added

- Worker Runs: `eawf run dispatch <TASK>` starts a Task as a new Run that the hub launches in the jail and supervises, `eawf run cancel <RUN>` stops one, and `eawf run report <RUN>` prints the report the worker returned. The hub and each worker speak a closed JSON-lines worker protocol: the worker opens with a hello that names its login, sends one event per step and ends with a typed report. Each Run's provider, model and effort come from the first `routing.routes` selector that matches its activity, role and size, and `routing.fallback` reroutes a Run whose login is unset, paused or uncertified, never onto a login that is not declared.
- The Claude worker on the Claude Agent SDK, the default driver for every Claude login: a Node program shipped with eawf (Node 20 or later) that loads the Agent SDK from the folder `eawf setup` installs, and only when that folder's lockfile is the bundled one byte for byte; otherwise the Run is refused with `worker_sdk_missing` and its route falls back. The session is isolated (auto memory off, the jail's settings, the repository rules appended to the system prompt), every tool call above the always-allowed tier goes to the hub to be judged and is denied when no answer comes within 30 seconds, and the hub's steer, interrupt and cancel reach the running session.
- The Codex worker over `codex app-server`: the hub drives the JSON-RPC session itself from types generated from the pinned app-server schema, with a private `CODEX_HOME` that loads no project docs, memories, hooks or plugins. It answers Codex's approval requests through the hub's judge, declines user input and MCP elicitation, maps steering and interrupt onto the running turn, and records token usage and rate-limit readings.
- Plan B, the `claude -p` driver, chosen with `eawf config set --user providers.claude.driver cli`: Claude workers then run the unmodified Claude Code program with the full headless flag set of Claude Code 2.1.354, a settings file of the Run's own and each permission request judged over the stream. `eawf runtime certify claude-code` probes the `claude` on the hub's `PATH` (its version, its options, the plan login and one turn) and records a pass; the driver refuses with `driver_not_certified` until the installed `claude` has a passing probe.
- `eawf setup`, a checklist that needs no hub, with nine items: this binary and whether its folder is on `PATH`; whether an earlier eawf is installed and found first on `PATH`; `git`; the user configuration file with an operator identity; the Claude and Codex logins, with the one-time question which login pays for Claude workers, answered by the operator only; Node and the Claude worker's Agent SDK folder, installed with `npm ci` from the bundled lockfile and then made read-only; the jail, by its backend probe and escape self-test; the egress proxy, by its self-test; and the hub service, installed by `eawf hub install` and pinged. `--plan` and `--json` print every row with its question, `--answer <item>=<option>` answers one, and the exit status is 1 while an item is missing. Each file setup writes is recorded in the hub home's `setup.json`.
- The agent jail. On Linux each Run runs under bubblewrap (`/usr/bin/bwrap`) in a systemd user scope of its own, with an allow-listed environment, the provider's login file read-only, an empty network namespace and process limits; a dispatch is refused with `jail_unavailable` before any Run starts when bwrap is missing, and on Ubuntu 24.04 the jail row of `eawf setup` prints the AppArmor command that lets bwrap run. On macOS each Run runs under `/usr/bin/sandbox-exec` with a deny-default seatbelt profile of its own, which opens the same folders as on Linux and one loopback port, that of the Run's egress proxy, and refuses writes and hard links to the files that point git at the worktree; a dispatch is refused with `jail_unavailable` when `sandbox-exec` is missing, a Run is refused the same way without the Command Line Tools, and a cancel ends the worker's whole process group. On Windows each Run runs in an MXC (Microsoft Execution Containers) process container of its own, inside a job of 4 GiB and 1,024 processes, which opens the Run's folders, the folders of Node, Git for Windows, PowerShell 7 and the worker's program, and the loopback port of the Run's egress proxy; a dispatch is refused with `jail_unavailable` when a probe container does not start, a Run is refused the same way without Node or Git or when the hub's session has no visible window station, a job Windows does not apply is recorded as `known_limit` while the Run goes on, and a cancel ends the whole container. Each system has its jail escape-row test, whose rows run through the hub's own launch: the Linux and macOS rows on their gate legs, and the Windows rows in a Windows jail lane of the gate. The policy is compiled from the profile (`strict`, `standard` or `trusting`), the Run's activity and its Task, with a digest, and turns the Claude and Codex sandboxes off under it.
- The egress proxy: an HTTP `CONNECT` proxy with one endpoint per Run, which decides each host by its class (the provider's own hosts, the package registries, a shipped list of documentation sites, the hosts `network.allow.run` grants, and any other public host under the profile's research rules) under the Run's activity and profile. Research is capped at 20 registrable domains per job, a numeric host name and a host that resolves to a local, private, link-local or metadata address are refused, an allowed connection is tunnelled without reading its TLS, and a refusal is answered 403 with the header `X-Eawf-Denial`.
- Boundary decisions: one tier 1 rule table, shared by the hook guard and the jail, classes each tool call; a call the table sends to review goes to the tier 2 reviewer, whose verdict is kept for the rest of the Run, and three denials in a row or ten in one Run stop the Run with `reviewer_denial_limit` and open an operator question. This build starts no reviewer Run, so every review is refused and counts toward that limit. Each allow and deny the rule table or the reviewer decides is written as a `sandbox_decision` row with the policy digest; an answer the reviewer cached earlier in the Run writes none, and a Run whose refusal row could not be written cannot seal its report.
- Admission and budgets: the hub starts a Run only when free memory, less a 2,048 MB reserve and a 768 MB reviewer slot, covers its estimate and `hub.max_runs` is not reached, and queues the rest, checking again every 30 seconds and at each Run end and filing an `admission_waiting` notice after 10 minutes. It holds admission while the tokens in flight pass `budget.inflight_tokens`, and cancels every live Run when a usage reading leaves them past it. A rejected rate limit pauses that login until its reset, or for 15 minutes, and reroutes the waiting Runs; an expired Claude login pauses admission and raises the login question. A silent Run is steered once at `stall_seconds` and cancelled at `wall_seconds`.
- Run endings and recovery: each ending gets an exit class; an infrastructure failure is retried once as a new Run that resumes the session, and a Run stopped at a cap gets one salvage turn with tools refused. At boot the hub recovers the Runs left running: it resumes each one that has a provider session, fails the others as `hub_restart` after saving their worktree as a patch, dispatches their Task once more, and files one `hub_restarted` notice per repository.
- The hub commit: after a Run ends COMPLETED, the hub stages exactly the paths its report lists and commits them with one `Batch:` and one `Task:` trailer, once the repository's pre-commit hook has passed inside the Run's jail. In this build no Run knows its Batch, so the paths stay uncommitted and the Run records `commit_unbatched`.
- The login gate: Claude launches follow the login answer `accounts.claude.auth`; the hub refuses `none`, and an `ANTHROPIC_API_KEY` in its own environment under a subscription login, and opens the login question when no answer is set.
- Hub-opened questions and notices: the hub opens question sets, such as the login question, which `eawf question show <QSET>` prints, and files inbox notices, each replaced in place when it is filed again.
- Hub reads of the dispatch queue, the spend ceiling, the standing stalls and a Run's token usage, the last answered from a SQLite cache in the hub filled from the run stream.
- On Windows each folder eawf creates for one user holds an owner-only access list, and `eawf doctor --check modes` reports a wider one, which `--fix` rewrites.

### Changed

- The store stays at format 2 and gains the record kinds of worker Runs, their reports and opened question sets; a store written by 0.1.0-dev.3 reads unchanged.
- A verb or flag this build does not run names 0.1.0-dev.5 or 0.1.0-dev.6 as the release planned to build it. `eawf runtime certify` takes no `--task`, `--actor`, `--min-version` or `--max-version`.
- Under `--json` every failure prints one refusal document, and an import the leak gate refuses exits 2 with `import_leak_refused` in place of an internal defect.
- The shadow load streams its files instead of reading each one whole.
- The hub refuses a socket folder owned by another user, and `eawf hub install` checks the socket folder before it writes anything.

### Fixed

- The hook guard also denies a destructive delete through a volume-GUID path, a hooks-path override passed as `git --config-env`, `env -S` around a commit that skips hooks, the `sudo -D` and `sudo --chdir` wrappers, a protected git call inside a shell function body, and, on a case-insensitive file system, a case variant of a protected path.
- A hook call handed to the instance that owns the repository records one `owner_hook_failed` health row per session when that instance's hook fails.
- `eawf hub install` on Windows starts the hub without its own standard streams, so a caller that reads the output of `eawf` no longer waits on the hub.
- The import hints, the `-w` help text and the `backup` text of `eawf doctor` say what the commands do.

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

# Security and privacy

This page says what Eä records, where it keeps data, how it confines the agents it starts, and how to report a vulnerability. Eä is an agent-driven development framework: a hub (the background program `eawfd`) starts agents as Runs, one Run per Task, and keeps the project state in the repository.

## What 0.1.0-dev.1 does

0.1.0-dev.1 is a foundations pre-release. Its programs print their version and help and do nothing else: they start no hub and no Run, record no telemetry, read no transcript and write no file. The sections below describe the rules every Eä release keeps and the confinement that later pre-releases build; each section says what holds in 0.1.0-dev.1.

## Telemetry

Eä records telemetry on your machine only. It has no export endpoint and sends nothing to its authors. Telemetry records carry identifiers, counts, durations and outcomes, never prompts, responses, tool arguments, command lines or file contents. Run transcripts stay in local files for 30 days. Text leaves your machine only when you ask reflect to fill titles, and when an agent provider you configured receives what a Run sends it.

Reflect is the Eä job that summarises past sessions. In 0.1.0-dev.1 there is no telemetry, no reflect job and no Run, so this build sends nothing anywhere.

## The jail around each Run

From the pre-release that first starts Runs, the hub wraps each Run in a jail: the agent program, its tools, its MCP (Model Context Protocol) servers, its hooks, its subagents and every shell command it starts. Inside the jail the agent sees the system folders, its own worktree (a separate checkout for that Task), a private home folder and a private temporary folder, and nothing else of your files. Its environment is built from an allow-list and is never inherited from yours. Your own Claude Code or Codex session is outside the jail. 0.1.0-dev.1 starts no Run, so it builds no jail.

Linux. The jail is `bwrap` (bubblewrap, from your distribution's package) with an allow-list root, an empty network namespace, its own process-id namespace, no new privileges and control-group limits. A helper inside relays one loopback port to the egress proxy.

macOS. The jail is `sandbox-exec` with a generated profile that denies by default and allows the same folders as on Linux, a loopback-only network rule to the proxy port and limits set by `setrlimit`.

Windows. The jail is a Windows container with read-write, read-only and denied paths, a per-container network filter that allows only the proxy, and a kill handle that also stops the agent's child processes. On Windows a jailed agent can read the screen and your user-level environment variables; [Known limitations](limitations.md) and the section [Windows](install.md#windows) of the install guide list these limits.

### API keys inside the jail

On an API-key login the agent program needs the key, so a command an agent runs can reach it, and what it prints is kept in the Run's own transcript. Claude Code passes `ANTHROPIC_API_KEY` on to every command it starts. Codex passes `OPENAI_API_KEY` to none, but on Linux a command can still read it from the environment of the agent program in `/proc`. The egress proxy limits which hosts a jailed command can send it to. Use a key made for eawf alone, with a spending limit.

On a plan login a Run gets no API key from the hub's environment. A Codex Run gets `OPENAI_ORGANIZATION` and `OPENAI_PROJECT` and no other `OPENAI_*` variable. A Claude Run gets no `ANTHROPIC_AUTH_TOKEN`, which Claude Code would use in place of the plan, and the hub refuses to start one while its environment holds `ANTHROPIC_API_KEY`.

## The egress proxy

A jailed Run reaches the network only through an HTTP `CONNECT` proxy that the hub owns, one per Run. The proxy denies metadata, link-local and private addresses first, then decides each connection by host class: the Run's own agent provider, package registries such as `crates.io` and `registry.npmjs.org` for building and testing, documentation hosts for research and planning, and hosts you grant per repository. The host of your git remote is closed to every Run: the hub fetches and pushes, never the agent. Under the `standard` profile a research Run reaches 20 new domains on its own, and each further one opens only when a reviewer Run allows it; under `strict` other web hosts are closed, and each connection to a package registry needs the reviewer. The hub gives the reviewer the domain and the goal and criteria of the Task, and nothing the Run fetched or said. The reviewer can read the Run's worktree, though, and has a shell in its own jail, so text the Run saved there can reach it. The proxy does not decrypt traffic. 0.1.0-dev.1 has no proxy, because it starts no Run.

Before the hub commits a Run's work it runs the repository's pre-commit hook in a second jail, on Linux only. That jail holds none of your provider logins or keys. Its home folder, temporary folder and tool cache are its own, start empty and are removed with the Run's folder, so a hook sees nothing the worker left in its own; of what the worker wrote, it sees only the worktree and its git folder. The text of every hook your git configuration defines, as `hook.<name>.command`, does reach it, and any hook can read it: keep no token in one. It has a proxy of its own, which opens only the package registries and the hosts in `network.allow.gate`. Under the `strict` profile the registries are closed as well, except those `network.allow.gate` lists. The host of your git remote is closed to it too. A hook that runs longer than 10 minutes is stopped and the commit is refused; `eawf run cancel` stops a hook as well, and the Run ends CANCELLED with no commit. Whenever the hub's git works on a Task's worktree, to make it, to commit from it or to save and reset it after a restart, it runs no program a git configuration names: no filter, file system monitor, hook, external diff, text conversion or signing program, and no git in a repository inside the worktree.

## What is stored where

0.1.0-dev.1 writes none of these places except the first: the install puts the three programs in their folder and, on Windows, adds that folder to your user `Path`. Later builds use the folders below, each named after the instance (`default` for the released build).

| What | Linux | macOS | Windows |
| --- | --- | --- | --- |
| The programs `eawf`, `eawfd`, `eawf-hook` | `~/.local/bin/` | `~/.local/bin/` | `%LOCALAPPDATA%\Programs\eawf\` |
| Your settings | `~/.config/eawf/<instance>/` | `~/.config/eawf/<instance>/` | `%APPDATA%\eawf\<instance>\` |
| Hub home: registry, logs, Run folders | `~/.local/state/eawf/<instance>/` | `~/Library/Application Support/eawf/<instance>/` | `%LOCALAPPDATA%\eawf\<instance>\` |
| Cache | `~/.cache/eawf/<instance>/` | `~/Library/Caches/eawf/<instance>/` | `%LOCALAPPDATA%\eawf\<instance>\cache\` |
| Committed project state | `.ea/config.toml`, `.ea/rules.yaml` and `.ea/state/` in the repository | same | same |
| Local project files | `.ea/local/` in the repository, ignored by git | same | same |

On Linux the `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` variables move the first three folders when you set them. The agent transcripts that Claude Code and Codex keep in their own folders are read, never written.

## Reporting a vulnerability

Report a vulnerability privately as [SECURITY.md](../SECURITY.md) describes: through GitHub private vulnerability reporting, the only channel. Do not open a public issue for it.

# Security and privacy

This page says what Eä records, where it keeps data, how it confines the agents it starts, and how to report a vulnerability. Eä is an agent-driven development framework: a hub (the background program `eawfd`) starts agents as Runs, one Run per Task, and keeps the project state in the repository.

## What 0.1.0-dev.6 does

0.1.0-dev.6 is a pre-release. Its hub starts Claude and Codex workers in a jail on Linux, macOS and Windows. It records no telemetry and has no reflect job yet. [Known limitations](limitations.md) lists where the confinement stops short.

## Telemetry

Eä records telemetry on your machine only. It has no export endpoint and sends nothing to its authors. Telemetry records carry identifiers, counts, durations and outcomes, never prompts, responses, tool arguments, command lines or file contents. Run transcripts stay in local files for 30 days. Text leaves your machine only when you ask reflect to fill titles, and when an agent provider you configured receives what a Run sends it.

Reflect is the Eä job that summarises past sessions. 0.1.0-dev.6 records no telemetry and has no reflect job.

## The jail around each Run

The hub wraps each Run it starts in a jail: the agent program, its tools, its MCP (Model Context Protocol) servers, its hooks, its subagents and every shell command it starts. Inside the jail the agent sees the system folders, its own worktree (a separate checkout for that Task), a private home folder, a private temporary folder and, for reading only and without its `.ea` folder, the main checkout of the repository. It sees nothing else of your files but the tool folders a Run needs and, on a plan login, your Codex login file for a Codex Run. Its environment is built from an allow-list and is never inherited from yours. Your own Claude Code or Codex session is outside the jail.

Linux. The jail is `bwrap` (bubblewrap, from your distribution's package) with an allow-list root, an empty network namespace, its own process-id namespace, no new privileges and control-group limits. A helper inside relays one loopback port to the egress proxy.

macOS. The jail is `sandbox-exec` with a generated profile that denies by default and allows the same folders as on Linux, a loopback-only network rule to the proxy port and limits set by `setrlimit`.

Windows. The jail is a Windows container with read-write, read-only and denied paths, a per-container network filter that allows only the proxy, and a kill handle that also stops the agent's child processes. On Windows a jailed agent can read the screen and your user-level environment variables; [Known limitations](limitations.md) and the section [Windows](install.md#windows) of the install guide list these limits.

### The Claude token inside the jail

eawf stores one secret of yours: the one-year Claude token you save with `eawf setup --claude-token`. It lies as plain text in the file `claude-token` in the hub home, which only your user can open (on Windows also the system account). Any program that runs as you outside the jail can read it, as it can read your own Claude Code login. At each launch of a Claude Run on a plan login the hub reads that file and gives the Run the token in the environment variable `CLAUDE_CODE_OAUTH_TOKEN`, never on a command line. The hub writes the token to no record and no log.

Inside the jail neither that file, also when the hub home lies in your repository's own folder, nor your own Claude folder or macOS keychain can be read, so a Run cannot use up or change the login of your own Claude Code sessions. A Run does see its repository's main checkout, so the hub starts none in a repository whose main checkout is your home folder or a folder above it. The Run does hold the token itself: a command the agent runs, repository code and its tests among them, can read it, and what it prints is kept in the Run's own transcript. The egress proxy limits which hosts it can be sent to: Anthropic's own, the package registries your jail profile opens and the hosts you grant. That narrows the way out and does not close it. A stolen token uses your Claude plan until it expires or you revoke it, so grant few hosts to a repository you do not trust.

No Codex Run, no Run on an API key and no pre-commit hook gets the token, and no Run gets a `CLAUDE_CODE_OAUTH_TOKEN` that is set where the hub starts.

### API keys inside the jail

On an API-key login the agent program needs the key, so a command an agent runs can reach it, and what it prints is kept in the Run's own transcript. Claude Code passes `ANTHROPIC_API_KEY` on to every command it starts. Codex passes `OPENAI_API_KEY` to none, but on Linux a command can still read it from the environment of the agent program in `/proc`. The egress proxy limits which hosts a jailed command can send it to. Use a key made for eawf alone, with a spending limit.

On a plan login a Run gets no API key from the hub's environment. A Codex Run gets `OPENAI_ORGANIZATION` and `OPENAI_PROJECT` and no other `OPENAI_*` variable. A Claude Run gets no `ANTHROPIC_AUTH_TOKEN`, which Claude Code would use in place of the plan, and the hub refuses to start one while its environment holds `ANTHROPIC_API_KEY`.

## The egress proxy

A jailed Run reaches the network only through an HTTP `CONNECT` proxy that the hub owns, one per Run. The proxy denies metadata, link-local and private addresses first, then decides each connection by host class: the Run's own agent provider, package registries such as `crates.io` and `registry.npmjs.org` for building and testing, documentation hosts for research and planning, and hosts you grant per repository. The host of your git remote is closed to every Run: the hub fetches and pushes, never the agent. Under the `standard` profile a research Run reaches 20 new domains on its own, and each further one opens only when a reviewer Run allows it; under `strict` other web hosts are closed, and each connection to a package registry needs the reviewer. The hub gives the reviewer the domain and the goal and criteria of the Task, and nothing the Run fetched or said. The reviewer can read the Run's worktree, though, so text the Run saved there can reach it. A Claude reviewer has only tools that read files and search; a Codex reviewer also has a shell, in a jail of its own. The proxy does not decrypt traffic.

The hub records each request it allows before the request goes through: a tool call it judges, and a connection of any jail. For a connection, the proxy looks up the host's name before the record is written, because a name with only local addresses is recorded as a refusal, so the lookup can happen for a request that is then refused. When the hub cannot write the record it refuses the request, and says so. Such a refusal does not count toward the reviewer's denials that stop a Run.

Before the hub commits a Run's work it runs the repository's pre-commit hook in a second jail, on Linux only. That jail holds none of your provider logins or keys. Its home folder, temporary folder and tool cache are its own, start empty and are removed with the Run's folder, so a hook sees nothing the worker left in its own; of what the worker wrote, it sees only the worktree and its git folder. The text of every hook your git configuration defines, as `hook.<name>.command`, does reach it, and any hook can read it: keep no token in one. It has a proxy of its own, which opens only the package registries and the hosts in `network.allow.gate`. Under the `strict` profile the registries are closed as well, except those `network.allow.gate` lists. The host of your git remote is closed to it too. A hook that runs longer than 10 minutes is stopped and the commit is refused; `eawf run cancel` stops a hook as well, and the Run ends CANCELLED with no commit. Whenever the hub's git works on a Task's worktree, to make it, to commit from it or to save and reset it after a restart, it runs no program a git configuration names: no filter, file system monitor, hook, external diff, text conversion or signing program, and no git in a repository inside the worktree.

After the commit the hub runs the Task's gates, the commands of its plan that prove its criteria, one after another in a jail of the same kind, on Linux only: where there is no jail, no gate starts. Each gate gets a home folder, temporary folder and tool cache that start empty, and none of your provider logins or keys. It can write to the Task's worktree, the worktree's git folder and those folders of its own; it can read your main checkout, but for the rest of its `.ea` folder, and not write to it, and it does not see the hub's own folder. Its network is that of a hook: the package registries and the hosts in `network.allow.gate`, with the `strict` profile and the host of your git remote treated the same way. The hub starts a gate from its list of arguments, with no shell unless the gate names one. A gate that runs longer than 30 minutes is stopped with every process it started and counts as failed, and `eawf run cancel` stops one as well. Before the first gate and after each one the hub sets the worktree back to the commit, except for files that the commit's ignore rules or your `.git/info/exclude` ignore. What a gate prints is kept in `.ea/local/evidence`, in a folder for the Run and in it one for the Task, its first and last 32 KiB, so let no gate print a secret.

When the work of a Task has passed its gates, the hub itself, outside any jail, writes the changed files into your main checkout and moves the Milestone's branch that is checked out there, and its git runs no hook, no filter, no merge driver and no file system monitor while it does so.

## What is stored where

The install puts the programs in their folder and, on Windows, adds that folder to your user `Path`. `<instance>` is `default` for the released build.

| What | Linux | macOS | Windows |
| --- | --- | --- | --- |
| The programs `eawf`, `eawfd`, `eawf-hook`, on Linux also `eawf-jail-relay`, and the folder `worker-claude` | `~/.local/bin/` | `~/.local/bin/` | `%LOCALAPPDATA%\Programs\eawf\` |
| Your settings | `~/.config/eawf/<instance>/` | `~/.config/eawf/<instance>/` | `%APPDATA%\eawf\<instance>\` |
| Hub home: registry, logs, Run folders, the Claude token | `~/.local/state/eawf/<instance>/` | `~/Library/Application Support/eawf/<instance>/` | `%LOCALAPPDATA%\eawf\<instance>\` |
| Cache | `~/.cache/eawf/<instance>/` | `~/Library/Caches/eawf/<instance>/` | `%LOCALAPPDATA%\eawf\<instance>\cache\` |
| Committed project state | `.ea/config.toml`, `.ea/rules.yaml` and `.ea/state/` in the repository | same | same |
| Local project files | `.ea/local/` in the repository, ignored by git | same | same |

On Linux the `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` variables move the first three folders when you set them. The agent transcripts that Claude Code and Codex keep in their own folders are read, never written.

## Reporting a vulnerability

Report a vulnerability privately as [SECURITY.md](../SECURITY.md) describes: through GitHub private vulnerability reporting, the only channel. Do not open a public issue for it.

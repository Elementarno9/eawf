# Install Eä

Eä is an agent-driven development framework. You install three programs: `eawf`, the command line; `eawfd`, the hub daemon that keeps the project state and runs in the background; and `eawf-hook`, the small program that draws the Claude Code status line and that the Claude Code and Codex plugins call once they ship. On Linux you also get `eawf-jail-relay`, a helper that `eawfd` starts inside the jail of a confined Run and that you never run yourself. Beside the programs stands the folder `worker-claude`, the Claude worker: `worker-claude.mjs`, a program `eawfd` starts with Node, and `package-lock.json`, from which `eawf setup` installs the Claude Agent SDK it needs. Keep the folder beside `eawfd`: without it no Run starts on the Agent SDK.

## What 0.1.0-dev.6 does

`eawfd` keeps the registry of your repositories and one store per repository, and runs workers: `eawf run dispatch <TASK>` starts a Run (one agent working on one Task) on a Claude or Codex worker inside the agent jail. `eawf` creates a project with `eawf init`, imports a repository that eawf 0.7.4 manages with `eawf import`, and reads and changes Tracks, Milestones, Batches, Tasks and Runs through the hub. `eawf setup` checks and prepares a machine for worker Runs. `eawf-hook` draws the status line; called as a hook, it also guards a managed repository against data-loss commands, but no plugin installs it as a hook yet.

Worker Runs start on Linux, macOS and Windows. On Linux the jail needs bubblewrap (`/usr/bin/bwrap`). On macOS it is `/usr/bin/sandbox-exec`, which macOS ships, and a Run also needs the Command Line Tools for their `git`: install them with `xcode-select --install`. On Windows it is an MXC (Microsoft Execution Containers) process container, which Windows 11 provides from the builds that [What a Run needs on Windows](#what-a-run-needs-on-windows) lists, and a Run also needs Node and Git for Windows. See [Known limitations](limitations.md) for what is missing.

## Supported platforms

| Platform | npm platform package | Tarball |
| --- | --- | --- |
| Linux x86_64 | `@elementarno/eawf-linux-x64` | `elementarno-eawf-linux-x64-<version>.tgz` |
| Linux arm64 | `@elementarno/eawf-linux-arm64` | `elementarno-eawf-linux-arm64-<version>.tgz` |
| macOS arm64 (Apple silicon) | `@elementarno/eawf-darwin-arm64` | `elementarno-eawf-darwin-arm64-<version>.tgz` |
| Windows x86_64 | `@elementarno/eawf-win32-x64` | `elementarno-eawf-win32-x64-<version>.tgz` |

No other platform is supported, including macOS on Intel. Each platform ships one release file, the tarball of its npm platform package, which holds `eawf`, `eawfd` and `eawf-hook` under `package/bin/` (with `.exe` on Windows) and, on Linux only, `eawf-jail-relay`, and the folder `worker-claude`, the same on every platform. npm and both install scripts install that same file. Each GitHub Release carries these tarballs, the tarball of the `@elementarno/eawf` launcher package, a `SHA256SUMS` file, `release-manifest.json`, `install.sh` and `install.ps1`.

## Channels

| Channel | What it installs | npm dist-tag |
| --- | --- | --- |
| `latest` | the newest stable release, such as `0.1.0` | `latest` |
| `next` | the newest release, pre-release or stable, so it is never older than `latest` | `next` |

Until 0.1.0 is released there is no stable release, so `latest` finds nothing. Install a pre-release by its version, as the script commands below do, or with npm from `next`. Replace `<version>` with the version you want, for example `0.1.0-dev.6`.

## Install paths

Take the install script from the release you install, and give it that version, as the commands below do. Each script knows the files of its own release: one from 0.1.0-dev.3 installs 0.1.0-dev.6 without `worker-claude` and `eawf-jail-relay`, and one from 0.1.0-dev.6 refuses 0.1.0-dev.3, which has no such folder, and installs nothing. A pre-release script run with `--channel next` (`-Channel next` on Windows) takes the newest release, which may be a later one than its own.

### Install script on Linux and macOS

```sh
curl -fsSL https://github.com/Elementarno9/eawf/releases/download/v<version>/install.sh | sh -s -- --version <version>
```

From 0.1.0 on, the stable command is `curl -fsSL https://github.com/Elementarno9/eawf/releases/latest/download/install.sh | sh`.

`install.sh` takes `--channel latest|next` (default `latest`), `--version <semver>` (overrides the channel), `--prefix <dir>` (default `~/.local/bin`) and `--no-setup`. It detects the platform, reads `release-manifest.json` to find the tarball of the platform's npm package, downloads the tarball and `SHA256SUMS`, and checks the tarball's SHA-256 sum before it installs anything. A mismatch stops it with `checksum mismatch for <file>; nothing installed`. When the GitHub command line `gh` is on your `PATH`, it also verifies the build attestation; otherwise it prints `build attestation not checked: gh not found`. It then unpacks the tarball with `tar`, moves `eawf`, `eawfd`, `eawf-hook` and, on Linux, `eawf-jail-relay` from its `package/bin/` into the prefix, with the folder `worker-claude`, which replaces an older one as a whole, and prints `eawf --version`. A tarball that lacks one of these files stops it before it changes an earlier install. When the prefix is not on your `PATH`, it prints the line to add to your shell. Last, it runs `eawf setup` on your terminal, which checks and prepares the machine for worker Runs; without a terminal it prints `next: run eawf setup`. Pass `--no-setup` to skip this step.

### Install script on Windows

In PowerShell:

```powershell
& ([scriptblock]::Create((irm https://github.com/Elementarno9/eawf/releases/download/v<version>/install.ps1))) -Version <version> -NoSetup
```

From 0.1.0 on, the stable command is `& ([scriptblock]::Create((irm https://github.com/Elementarno9/eawf/releases/latest/download/install.ps1))) -Channel latest`.

`install.ps1` takes `-Channel`, `-Version`, `-Prefix` (default `%LOCALAPPDATA%\Programs\eawf`) and `-NoSetup`, and follows the same steps as `install.sh`, checking the sum with `Get-FileHash` and unpacking the tarball with the `tar.exe` Windows ships in `System32`. Without that `tar.exe` it stops and says it needs Windows 10 1803 or later. Read the section [Windows](#windows) before you install.

### npm

```sh
npm install -g @elementarno/eawf@next
```

From 0.1.0 on, `npm install -g @elementarno/eawf` installs the `latest` dist-tag. The package pulls in one optional dependency per platform, which carries that platform's binaries. Versions 0.7.x and earlier of `@elementarno/eawf` are the older Python product, not this one.

### From source

For contributors only. In a checkout of this repository, with the toolchain that [CONTRIBUTING.md](../CONTRIBUTING.md) describes:

```sh
cargo install --locked --path crates/eawf-cli
cargo install --locked --path crates/eawf-hub
cargo install --locked --path crates/eawf-hook
```

These put the programs into `~/.cargo/bin`. Worker Runs need two more parts in the same folder. On Linux, build the relay `eawf-jail-relay` as a static program, for `aarch64-unknown-linux-musl` on arm64:

```sh
rustup target add x86_64-unknown-linux-musl
cargo install --locked --path crates/eawf-jail-relay --target x86_64-unknown-linux-musl
```

For Claude workers, build the bundle, which needs `just`, Node 20 or later and npm, and copy it with its lockfile:

```sh
just worker-build
mkdir -p ~/.cargo/bin/worker-claude
cp worker/claude/dist/worker-claude.mjs worker/claude/package-lock.json ~/.cargo/bin/worker-claude/
```

Then run `eawf setup`, whose `node` item installs the Agent SDK. A source build has no channel and no attestation.

## First setup

The install scripts end with `eawf setup`. After an install with npm or from source, or with `--no-setup`, run it yourself in your own terminal:

```sh
eawf setup
```

It checks the machine for worker Runs, prints one row for each thing they need and asks before it fixes one. It also offers to install the hub service, which [Start the hub](#start-the-hub) describes. One question is yours alone: which login pays for Claude workers.

1. Answer `subscription` for your Claude plan, `api_key` for an API key or `none` for no Claude workers.
2. For `subscription`, make and save a token as [Claude workers on your plan](#claude-workers-on-your-plan) says. For `api_key`, follow [Claude workers on an API key](#claude-workers-on-an-api-key).
3. Run `eawf setup` again and follow the fix each row names, until no row is missing.

### Claude workers on your plan

When you answer the login question of `eawf setup` with `subscription`, your Claude plan, give Eä a token of its own. Run both commands in your own terminal:

```sh
claude setup-token
eawf setup --claude-token
```

The first signs you in and prints a token that lasts one year. The second asks for that token and does not show what you paste. Paste it as one line: when your terminal wrapped the token, take the line breaks out first. Eä refuses a paste of more than one line, so it never saves half a token. It also refuses an API key, an input that is no terminal, and a call from a Claude Code or Codex session.

Eä keeps the token in the file `claude-token` in the hub home, which only your user can open (on Windows also the system account), and never prints it. The `accounts` row of `eawf setup` names the day you saved it and asks for a new one from 335 days on: run the two commands again. To take the token away from Eä, delete the file. A Claude Run on a plan login starts on this token alone, never on your own Claude Code login, so a worker cannot sign you out. A new token is used from the next Run on, with no restart. The hub refuses a Claude Run on a plan login while `ANTHROPIC_API_KEY` is set where the hub starts.

### Claude workers on an API key

Set `ANTHROPIC_API_KEY` where the hub starts, then run `eawf hub restart`: the hub reads the key only when it starts. Without the key a dispatch is refused with `login_missing`, and a waiting Run that moves to this login is cancelled.

### Claude workers on the `claude -p` driver

Claude workers use the Claude Agent SDK by default. To run them on the Claude Code program you installed instead, save a Claude token as above, start the hub and run:

```sh
eawf config set --user providers.claude.driver cli
eawf runtime certify claude-code
```

The second command checks the installed Claude Code. Run it again after each update of Claude Code: until the new version passed, this driver refuses it with `driver_not_certified`.

## Start the hub

Every `eawf` command that reads or changes project state talks to the hub, `eawfd`. After you install, hand the hub to your system's service manager once:

```sh
eawf hub install
```

On Linux it writes the systemd user units `eawf-hub@<instance>.socket` and `eawf-hub@<instance>.service` into `~/.config/systemd/user/` (or `$XDG_CONFIG_HOME/systemd/user/`) and enables and starts the socket unit. On macOS it writes the launchd agent `dev.eawf.hub.<instance>.plist` into `~/Library/LaunchAgents/` and loads it. On both, the service manager starts the hub on the first connection to its socket, and the hub exits after 30 minutes without a connection. On Windows it writes the autostart value `eawf-hub`, or `eawf-hub-<instance>` for any instance but `default`, under `HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run`, which starts the hub at logon, and starts the hub at once; there the hub listens on a named pipe. The units and the autostart value name `eawfd` by its absolute path in the folder of the `eawf` you ran, which the first `eawf hub install` records.

Without the hub, a command that needs it exits 4 with `hub not supervised` and the hint `run eawf hub install`. To run the hub in the foreground instead, run `eawf hub run`. `eawf hub status`, `eawf hub ping` and `eawf hub logs` look at the hub, `eawf hub stop` and `eawf hub restart` stop or restart it, and `eawf status` prints the status of the repository you are in.

### Instances

An instance is one independent installation of Eä with its own hub, folders and service units, so a development build can run beside a released one. `--instance <name>`, the variable `EAWF_INSTANCE` or a binary named `eawf-<name>` selects the instance; otherwise the published binaries run as the instance `default`, so `<instance>` in the unit names above is `default` and their hub home on Linux is `~/.local/state/eawf/default`. Binaries you build from source run as the instance `dev`. Each instance keeps its files in these folders:

| Folder | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Configuration | `~/.config/eawf/<instance>` | `~/.config/eawf/<instance>` | `%APPDATA%\eawf\<instance>` |
| Hub home: the registry, the install record, the Claude token, the hub log and shadow imports | `~/.local/state/eawf/<instance>` | `~/Library/Application Support/eawf/<instance>` | `%LOCALAPPDATA%\eawf\<instance>` |
| Cache | `~/.cache/eawf/<instance>` | `~/Library/Caches/eawf/<instance>` | `cache` in the hub home |
| Hub socket folder | `$XDG_RUNTIME_DIR/eawf/<instance>`, else `run` in the hub home | `~/.eawf-run/<instance>`, or `/tmp/eawf-<key>/<instance>` with a key derived from your home folder when the first path is too long for a socket | none: the hub listens on a named pipe |

On Linux, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` replace `~/.config`, `~/.local/state` and `~/.cache` when they are set.

`eawf init` creates a project in the repository you run it in: it writes the `.ea/` files and the managed blocks of `.gitignore` and `.gitattributes`, registers the repository with the hub and commits the result. `eawf import` converts a repository that eawf 0.7.4 manages and stages the result for you to commit, and `eawf import --shadow` builds a read-only copy of its state under the hub home's `shadow/` folder instead, which you can read by running `eawf` commands inside it.

## Checking a download by hand

The install scripts check the sum for you. To check a tarball you downloaded yourself, fetch it with `SHA256SUMS` from the same release and compare. Shown for Linux x86_64; use your platform's tarball name:

```sh
gh release download v<version> --repo Elementarno9/eawf --pattern elementarno-eawf-linux-x64-<version>.tgz --pattern SHA256SUMS
grep ' elementarno-eawf-linux-x64-<version>.tgz$' SHA256SUMS | sha256sum -c
gh attestation verify elementarno-eawf-linux-x64-<version>.tgz --repo Elementarno9/eawf
```

On macOS use `shasum -a 256 -c` in place of `sha256sum -c`. On Windows compare the output of `Get-FileHash elementarno-eawf-win32-x64-<version>.tgz -Algorithm SHA256` with the tarball's line in `SHA256SUMS`. `gh attestation verify` confirms that the tarball was built by this repository's release workflow.

## Upgrade

Run the install command again with the new version, or run `npm install -g @elementarno/eawf@next` (from 0.1.0 on, `npm update -g @elementarno/eawf`). Install into the same folder as before, then run `eawf hub install` again: it records the new version, stops a running hub after it finishes its work in hand, and has the service manager take the units again, so the next connection starts the new `eawfd`. The hub keeps running the `eawfd` of the folder the first `eawf hub install` recorded; to move it to another folder, delete `instance.json` in the hub home and run `eawf hub install` from the new folder. Your repositories and the hub home keep their state across the upgrade.

When you come from 0.1.0-dev.5 or earlier and your Claude workers use your plan, also run `claude setup-token`, then `eawf setup --claude-token`, in your own terminal. Claude workers on a plan login do not start without this token, see [Claude workers on your plan](#claude-workers-on-your-plan).

## Windows

Hub-launched Runs on Windows are on by default. Eä runs each worker in a Windows container with no administrator step. Know these limits before you use it:

- A worker can read your screen. The container needs the graphical subsystem for PowerShell, Node, git and the agent programs to start.
- A worker can read your user-level environment variables. Keep secrets out of them. `eawf doctor` warns about variable names that look like secrets; it never reads their values.
- Claude workers have no Bash tool and no Monitor tool. They use the PowerShell tool, because Git Bash does not start inside the container. Codex workers have their full tool set.
- Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.
- If Smart App Control is on, Windows blocks the unsigned binaries with no exception, and `install.ps1` stops and tells you.
- `install.ps1` installs into `%LOCALAPPDATA%\Programs\eawf\` and adds that folder to your user `Path`. `eawf setup --uninstall` removes the entry.

### What a Run needs on Windows

- Windows 11 24H2 build 26100.9278, 25H2 build 26200.9278 or 26H2 build 26300.9550, or a later build of the same release, with the latest cumulative update. The hub does not go by the build number: before the first Run it starts one container for each drive the Run works on, and refuses the dispatch with `jail_unavailable` and the failing step when that does not work. The `jail` row of `eawf setup` makes the same check. Keep your repositories and the hub home on the system drive, normally `C:`, when you run Windows 11 25H2. On 25H2 build 26200.10251 on Arm64, the one 25H2 build tested, Windows hid a second drive from jailed programs, so git failed there; the hub refuses the dispatch when its check finds this. 26H2 build 26300.10251 on x64 worked on a second drive. Windows Server 2025 does not have this container.
- Node and Git for Windows in folders on the `PATH` the hub starts with. Without one of them the Run ends FAILED with `jail_unavailable`, which names the missing program. PowerShell 7 is used when its folder is on that `PATH`.
- A hub that runs in your desktop session. The hub that `eawf hub install` starts at logon does; one started from an SSH session or a service is refused.
- For Codex workers, `codex.exe` in a folder on that `PATH`. npm puts only the script `codex.cmd` there, which the container cannot start: the hub refuses it with `driver_not_certified` until you add the folder of the `codex.exe` inside the npm package to `PATH`, or install Codex as a program.
- For Codex workers, Windows Developer Mode, which is off unless you turned it on. The Run reaches the Codex login file through a symbolic link, and Windows lets an ordinary account make one only in Developer Mode. Without it every Codex Run ends FAILED with `run_home_unavailable`. Turn it on in the Windows settings. A Codex Run on an API key needs no such link, but has not been tried against the real API yet; see [Known limitations](limitations.md).

### What 0.1.0-dev.6 does on Windows

0.1.0-dev.6 starts worker Runs on Windows as described above. Two of the commands named there are not in it yet: its `eawf doctor` does not check variable names, and it has no `eawf setup --uninstall`. The hub listens on a named pipe that only your user can open; [Known limitations](limitations.md) lists what this build does not do on Windows yet. To remove the `Path` entry with this build, follow [Uninstall](#uninstall).

## Uninstall

0.1.0-dev.6 has no uninstall command. Remove what it wrote in four steps, for each instance you used; `<instance>` is `default` for the published binaries and `dev` for a source build, unless you selected another (see [Instances](#instances)).

First stop the hub and take it away from the service manager:

- Linux:

  ```sh
  eawf --instance <instance> hub stop
  systemctl --user disable --now eawf-hub@<instance>.socket
  systemctl --user stop eawf-hub@<instance>.service
  rm ~/.config/systemd/user/eawf-hub@<instance>.socket ~/.config/systemd/user/eawf-hub@<instance>.service
  systemctl --user daemon-reload
  ```

- macOS:

  ```sh
  eawf --instance <instance> hub stop
  launchctl bootout gui/$(id -u)/dev.eawf.hub.<instance>
  rm ~/Library/LaunchAgents/dev.eawf.hub.<instance>.plist
  ```

- Windows, in PowerShell, shown for the instance `default`, whose autostart value is `eawf-hub`; for any other instance the value is `eawf-hub-<instance>`:

  ```powershell
  eawf --instance default hub stop
  Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name 'eawf-hub'
  ```

Then delete the instance's folders listed under [Instances](#instances): the configuration folder, the hub home, which holds the registry, your Claude token, the hub log and any shadow import, and the cache folder.

If `eawf setup` installed the Claude worker's Agent SDK, delete its folder too, once you use no instance any more, as all of them share it. Setup made it read-only, so each command below makes it writable first or removes it all the same:

- Linux: `chmod -R u+w ~/.local/share/eawf/sdk && rm -r ~/.local/share/eawf/sdk`, or the same with `$XDG_DATA_HOME` in place of `~/.local/share` when it is set.
- macOS: `chmod -R u+w ~/Library/"Application Support"/eawf/sdk && rm -r ~/Library/"Application Support"/eawf/sdk`.
- Windows, in PowerShell: `Remove-Item -Recurse -Force "$env:LOCALAPPDATA\eawf\sdk"`.

If you ran `eawf statusline install`, remove the `statusLine` entry it wrote from `~/.claude/settings.json`, or from `.claude/settings.local.json` in the repository for `--scope local`. Repositories you ran `eawf init` or `eawf import` in keep their `.ea/` folder and the managed blocks of `.gitignore` and `.gitattributes`; remove them with a commit of your own.

Last, remove the binaries:

- Install script on Linux: `rm -r ~/.local/bin/eawf ~/.local/bin/eawfd ~/.local/bin/eawf-hook ~/.local/bin/eawf-jail-relay ~/.local/bin/worker-claude`, or the same five names under the `--prefix` you chose.
- Install script on macOS: `rm -r ~/.local/bin/eawf ~/.local/bin/eawfd ~/.local/bin/eawf-hook ~/.local/bin/worker-claude`, or the same four names under the `--prefix` you chose.
- Install script on Windows: delete the folder `%LOCALAPPDATA%\Programs\eawf\` (or your `-Prefix`), then remove that folder from your user `Path` under "Edit environment variables for your account".
- npm: `npm uninstall -g @elementarno/eawf`.
- From source: `cargo uninstall eawf-cli eawf-hub eawf-hook`, on Linux also `cargo uninstall eawf-jail-relay`, and `rm -r ~/.cargo/bin/worker-claude`.

A later pre-release adds `eawf setup --uninstall`, which also removes the hub units and the files setup wrote; this section will name it once it exists.

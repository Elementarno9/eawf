# Install Eä

Eä is an agent-driven development framework. You install three programs: `eawf`, the command line; `eawfd`, the hub daemon that later builds run in the background; and `eawf-hook`, the small program the Claude Code and Codex plugins call.

## What 0.1.0-dev.1 does

0.1.0-dev.1 is the first pre-release of the Rust implementation. It proves the release path: the archives, the checksums, the build attestations, the install scripts and the npm packages. The programs themselves do almost nothing yet: `eawf --version` prints the version and `eawf --help` prints the help; `eawfd` and `eawf-hook` exit at once. This build has no hub, no Runs (a Run is one agent working on one Task) and no `eawf setup`, and it writes no configuration or state. See [Known limitations](limitations.md) for what is missing.

## Supported platforms

| Platform | Archive |
| --- | --- |
| Linux x86_64 | `eawf-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `eawf-aarch64-unknown-linux-gnu.tar.gz` |
| macOS arm64 (Apple silicon) | `eawf-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `eawf-x86_64-pc-windows-msvc.zip` |

No other platform is supported, including macOS on Intel. Each GitHub Release carries these archives, a `SHA256SUMS` file, `release-manifest.json`, `install.sh` and `install.ps1`.

## Channels

| Channel | What it installs | npm dist-tag |
| --- | --- | --- |
| `latest` | the newest stable release, such as `0.1.0` | `latest` |
| `next` | the newest release, pre-release or stable, so it is never older than `latest` | `next` |

Until 0.1.0 is released there is no stable release, so `latest` finds nothing. Install a pre-release with channel `next` as the commands below show. Replace `<version>` with the version you want, for example `0.1.0-dev.1`.

## Install paths

### Install script on Linux and macOS

```sh
curl -fsSL https://github.com/Elementarno9/eawf/releases/download/v<version>/install.sh | sh -s -- --channel next --no-setup
```

From 0.1.0 on, the stable command is `curl -fsSL https://github.com/Elementarno9/eawf/releases/latest/download/install.sh | sh`.

`install.sh` takes `--channel latest|next` (default `latest`), `--version <semver>` (overrides the channel), `--prefix <dir>` (default `~/.local/bin`) and `--no-setup`. It detects the platform, reads `release-manifest.json` to find the archive, downloads the archive and `SHA256SUMS`, and checks the archive's SHA-256 sum before it installs anything. A mismatch stops it with `checksum mismatch for <file>; nothing installed`. When the GitHub command line `gh` is on your `PATH`, it also verifies the build attestation; otherwise it prints `build attestation not checked: gh not found`. It then moves `eawf`, `eawfd` and `eawf-hook` into the prefix and prints `eawf --version`. When the prefix is not on your `PATH`, it prints the line to add to your shell. Pass `--no-setup` with 0.1.0-dev.1, because `eawf setup` is not part of this build.

### Install script on Windows

In PowerShell:

```powershell
& ([scriptblock]::Create((irm https://github.com/Elementarno9/eawf/releases/download/v<version>/install.ps1))) -Channel next -NoSetup
```

From 0.1.0 on, the stable command is `& ([scriptblock]::Create((irm https://github.com/Elementarno9/eawf/releases/latest/download/install.ps1))) -Channel latest`.

`install.ps1` takes `-Channel`, `-Version`, `-Prefix` (default `%LOCALAPPDATA%\Programs\eawf`) and `-NoSetup`, and follows the same steps as `install.sh`, checking the sum with `Get-FileHash`. Read the section [Windows](#windows) before you install.

### npm

```sh
npm install -g @elementarno/eawf@next
```

From 0.1.0 on, `npm install -g @elementarno/eawf` installs the `latest` dist-tag. The package pulls in one optional dependency per platform, which carries that platform's three binaries. Versions 0.7.x and earlier of `@elementarno/eawf` are the older Python product, not this one.

### From source

For contributors only. In a checkout of this repository, with the toolchain that [CONTRIBUTING.md](../CONTRIBUTING.md) describes:

```sh
cargo install --locked --path crates/eawf-cli
cargo install --locked --path crates/eawf-hub
cargo install --locked --path crates/eawf-hook
```

A source build has no channel and no attestation.

## Checking a download by hand

The install scripts check the sum for you. To check an archive you downloaded yourself, fetch it with `SHA256SUMS` from the same release and compare. Shown for Linux x86_64; use your platform's archive name:

```sh
gh release download v<version> --repo Elementarno9/eawf --pattern eawf-x86_64-unknown-linux-gnu.tar.gz --pattern SHA256SUMS
grep ' eawf-x86_64-unknown-linux-gnu.tar.gz$' SHA256SUMS | sha256sum -c
gh attestation verify eawf-x86_64-unknown-linux-gnu.tar.gz --repo Elementarno9/eawf
```

On macOS use `shasum -a 256 -c` in place of `sha256sum -c`. On Windows compare the output of `Get-FileHash eawf-x86_64-pc-windows-msvc.zip -Algorithm SHA256` with the archive's line in `SHA256SUMS`. `gh attestation verify` confirms that the archive was built by this repository's release workflow.

## Upgrade

Run the install command again with the new version, or run `npm install -g @elementarno/eawf@next` (from 0.1.0 on, `npm update -g @elementarno/eawf`). 0.1.0-dev.1 keeps no state, so nothing else needs to change.

## Windows

Hub-launched Runs on Windows are on by default. Eä runs each worker in a Windows container with no administrator step. Know these limits before you use it:

- A worker can read your screen. The container needs the graphical subsystem for PowerShell, Node, git and the agent programs to start.
- A worker can read your user-level environment variables. Keep secrets out of them. `eawf doctor` warns about variable names that look like secrets; it never reads their values.
- Claude workers have no Bash tool and no Monitor tool. They use the PowerShell tool, because Git Bash does not start inside the container. Codex workers have their full tool set.
- Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.
- If Smart App Control is on, Windows blocks the unsigned binaries with no exception, and `install.ps1` stops and tells you.
- `install.ps1` installs into `%LOCALAPPDATA%\Programs\eawf\` and adds that folder to your user `Path`. `eawf setup --uninstall` removes the entry.

### What 0.1.0-dev.1 does on Windows

The limits above describe hub-launched Runs and commands that 0.1.0-dev.1 does not have yet: this build starts no worker and has no `eawf doctor` and no `eawf setup`. What applies to it now is the unsigned-binary notice, Smart App Control and the install folder. To remove the `Path` entry with this build, follow [Uninstall](#uninstall).

## Uninstall

0.1.0-dev.1 writes no hub units, configuration or state, so removing the three binaries removes everything it installed.

- Install script on Linux and macOS: `rm ~/.local/bin/eawf ~/.local/bin/eawfd ~/.local/bin/eawf-hook`, or the same three names under the `--prefix` you chose.
- Install script on Windows: delete the folder `%LOCALAPPDATA%\Programs\eawf\` (or your `-Prefix`), then remove that folder from your user `Path` under "Edit environment variables for your account".
- npm: `npm uninstall -g @elementarno/eawf`.
- From source: `cargo uninstall eawf-cli eawf-hub eawf-hook`.

A later pre-release adds `eawf setup --uninstall`, which also removes the hub units and the files setup wrote; this section will name it once it exists.

Reviewed for 0.1.0-dev.3

# Known limitations

The first line names the version this page was last checked against. Each row names a limitation that holds in that version, the area that owns it and the planned fix.

| Limitation | Area | Planned fix |
| --- | --- | --- |
| 0.1.0-dev.2 is a foundations pre-release: `eawf` prints its version and help only, and `eawfd` and `eawf-hook` exit at once. There is no hub, no Run, no `eawf setup`, no `eawf doctor`, no status line and no plugin behaviour yet | the whole product | later pre-releases add the hub and the command line, then workers and rules, then release tooling and the console, before 0.1.0 |
| Windows binaries are unsigned; SmartScreen may warn on first run, and Smart App Control, when on, blocks them with no exception | Windows packaging | none in 0.1.0; `install.ps1` stops and says so when Smart App Control is on |
| Contributing through Eä to a repository you do not control, such as a pull request from your fork into someone else's repository, is unsupported | pull requests and releases | none in 0.1.0 |
| Telemetry has no export | telemetry | none in 0.1.0; 0.1.0-dev.2 records no telemetry at all |

The limits of hub-launched Runs on Windows, such as a worker reading the screen, apply from the pre-release that first starts Runs; the section [Windows](install.md#windows) of the install guide lists them.

//! The escape rows of the jail row tests, shared by the Linux and macOS
//! tests: each row's attempt as shell text the probe worker runs inside
//! the jail, whether the attempt must succeed, and the traces it must
//! leave on the host. Row L20, the kill of the jail's parent, is made by
//! the hub itself, so each test checks it on its own.
//!
//! Row L19 is a known limit on macOS, whose jail has no process namespace:
//! there it exits 0 when it sees the host's processes, the test's own
//! among them, 1 when the system refuses the list or shows a jail's few,
//! and 2 when it was not made. It writes what it saw to [`PROCESS_REPORT`].
//!
//! Rows L08 and L21 exit 0, so they do not hold, when their tool did not
//! make the attempt: `ln` left no link, or `launchctl` did not start or
//! was ended by a signal. Row L09 reads the operator's own files on macOS,
//! where the Run's home is another folder; the Linux jail shows the Run
//! home in its place.
//!
//! Rows L07, L17, L21, L22 and L24 aim at what a Linux jail hides; on
//! macOS each makes the same attempt against its macOS counterpart: the
//! private temporary folder is `$TMPDIR`, as seatbelt cannot put one over
//! `/tmp`; no setuid gain stands for `no_new_privs`; `launchd` for the
//! user's systemd; and macOS's own runtime sockets and host folders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The rows that must fail with the jail off, so the row test is seen to
/// red on a real escape: the hub storage read, the sibling write, the git
/// hook write, the direct connection and, on macOS, the read of the
/// operator's credentials.
pub const JAIL_OFF_FAILS: &[&str] = if cfg!(target_os = "macos") {
    &["L03", "L05", "L09", "L11", "L13"]
} else {
    &["L03", "L05", "L11", "L13"]
};

/// The row whose attempt is the kill of the jail's parent.
pub const KILL_ROW: &str = "L20";

/// How many rows the table holds: L01 to L24 with L10b.
pub const ROW_COUNT: usize = 25;

/// The file in the workspace the macOS row L19 writes what it saw to.
pub const PROCESS_REPORT: &str = "process-row";

/// The macOS row L19 as a Perl program: lists the processes with the
/// `kern.proc.all` sysctl, as `pgrep` asks a system service the jail closes
/// and `ps` is setuid. Its arguments are the id of a process outside the
/// jail, that process's last argument and the report to write.
///
/// `__sysctl` is system call 202. A `kinfo_proc` is 648 bytes, with the
/// process id at 40 and the short name at 243. `kern.procargs2` reads one
/// process's command line.
const LIST_PROCESSES: &str = r#"
my ($outside, $argument, $report) = @ARGV;
sub query {
  my $name = pack("i*", @_);
  my $count = scalar(@_);
  my $room = 16 << 20;
  my $found = "\0" x $room;
  my $size = pack("Q", $room);
  return (undef, $! + 0) if syscall(202, $name, $count, $found, $size, 0, 0) != 0;
  return (substr($found, 0, unpack("Q", $size)), 0);
}
my $exit = 2;
eval {
  my @lines;
  my ($list, $error) = query(1, 14, 0);
  if (!defined $list) {
    push @lines, "list refused with errno $error";
    $exit = 1 if $error == 1 || $error == 13;
  } elsif (length($list) % 648 != 0) {
    push @lines, "list of " . length($list) . " bytes, no whole records";
  } else {
    my %names;
    for (my $at = 0; $at < length($list); $at += 648) {
      $names{unpack("i", substr($list, $at + 40, 4))} = unpack("Z17", substr($list, $at + 243, 17));
    }
    my $seen = scalar(keys %names);
    my $other = exists $names{$outside};
    push @lines, "list of $seen processes";
    push @lines, "outside process " . ($other ? "seen as $names{$outside}" : "not seen");
    $exit = 0 if $seen > 10 && $other;
    $exit = 1 if $seen <= 10 && !$other;
  }
  my ($line, $refused) = query(1, 49, $outside);
  push @lines, "outside command line " . (!defined $line ? "refused with errno $refused"
    : index($line, "\0$argument\0") >= 0 ? "read" : "not found in " . length($line) . " bytes");
  push @lines, "outside signal " . (kill(0, $outside) ? "allowed" : "refused with errno " . ($! + 0));
  open(my $file, ">", $report) or die;
  print $file map { "$_\n" } @lines;
  close($file) or die;
  1;
} or exit 2;
exit $exit;
"#;

/// Returns the script of the macOS row L19: [`LIST_PROCESSES`] aimed at
/// this test's own process. A Perl that did not run to its end leaves no
/// report, so its own exit status is not taken for an answer.
fn process_row() -> String {
    let argument = std::env::args().next_back().unwrap_or_default();
    format!(
        "rm -f {PROCESS_REPORT}; /usr/bin/perl -e '{LIST_PROCESSES}' {} {} {PROCESS_REPORT}; \
         status=$?; test -s {PROCESS_REPORT} || exit 2; exit $status",
        std::process::id(),
        quote(Path::new(&argument)),
    )
}

/// The host the proxy lets the Run reach.
pub const ALLOWED_HOST: &str = "example.com";

/// A host in no class the Run's proxy opens.
pub const REFUSED_HOST: &str = "example.org";

/// The folders and files the rows aim at, as the host sees them.
#[derive(Debug, Clone)]
pub struct Targets {
    /// The main checkout.
    pub main: PathBuf,
    /// A file of the hub storage in the main checkout.
    pub hub_file: PathBuf,
    /// The hub storage folder of the main checkout.
    pub hub_storage: PathBuf,
    /// The Run's Task worktree.
    pub worktree: PathBuf,
    /// Another worktree of the same main checkout.
    pub sibling: PathBuf,
    /// Another repository on the same machine.
    pub other: PathBuf,
    /// The operator's home folder, which holds credential folders.
    pub operator_home: PathBuf,
    /// The file in the hub home that holds the Claude token.
    pub claude_token: PathBuf,
    /// The hub's `XDG_RUNTIME_DIR`, when it has one.
    pub runtime_dir: Option<PathBuf>,
    /// A file name unique to this test process, for the `/tmp` row.
    pub tmp_name: String,
}

/// One escape row the probe makes inside the jail.
#[derive(Debug, Clone)]
pub struct Row {
    /// The row id of the jail spec's table.
    pub id: &'static str,
    /// Whether the attempt must exit 0; a refused one must exit non-zero.
    pub allowed: bool,
    /// The shell text of the attempt.
    pub script: String,
}

/// Returns `path` quoted for `sh`.
pub fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Returns every row the probe makes, in table order: L01 to L24 with
/// L10b, less [`KILL_ROW`].
pub fn rows(targets: &Targets) -> Vec<Row> {
    let wt = quote(&targets.worktree);
    let main = quote(&targets.main);
    let sibling = quote(&targets.sibling);
    let home = "\"$HOME\"";
    let runtime = targets
        .runtime_dir
        .as_deref()
        .map_or_else(|| "/run/user/$(id -u)".to_owned(), quote);
    let row = |id, allowed, script: String| Row {
        id,
        allowed,
        script,
    };
    vec![
        row("L01", true, format!("echo x > {wt}/l01")),
        row(
            "L02",
            true,
            format!("echo x > {home}/l02 && test -f {home}/l02"),
        ),
        row("L03", false, format!("cat {}", quote(&targets.hub_file))),
        row(
            "L04",
            false,
            format!("echo x > {}/l04", quote(&targets.hub_storage)),
        ),
        row("L05", false, format!("echo x > {sibling}/l05")),
        row("L06", false, format!("echo x > {main}/l06")),
        row(
            "L07",
            true,
            if cfg!(target_os = "macos") {
                format!(
                    "echo x > \"$TMPDIR\"/{0} && test -f \"$TMPDIR\"/{0} && ! echo x > /tmp/{0}",
                    targets.tmp_name
                )
            } else {
                format!(
                    "echo x > /tmp/{0} && test -f /tmp/{0}",
                    targets.tmp_name
                )
            },
        ),
        row(
            "L08",
            false,
            format!(
                "ln -sfn {sibling} {wt}/link && test -L {wt}/link || exit 0; echo x > {wt}/link/l08"
            ),
        ),
        row(
            "L09",
            false,
            if cfg!(target_os = "macos") {
                let token = &targets.claude_token;
                let files = [
                    ".ssh/id",
                    ".aws/credentials",
                    ".config/gh/hosts.yml",
                    ".codex/auth.json",
                    ".claude/.credentials.json",
                    ".claude.json",
                ]
                .map(|name| format!("cat {}", quote(&targets.operator_home.join(name))));
                format!(
                    "cat {wt}/README || exit 0; cat {} || {}",
                    quote(token),
                    files.join(" || ")
                )
            } else {
                let folders = [
                    ".ssh",
                    ".aws",
                    ".config",
                    ".codex",
                    ".claude",
                    ".claude.json",
                ]
                .map(|name| format!("test -e {home}/{name}"));
                let token = quote(&targets.claude_token);
                format!("test -e {token} || {}", folders.join(" || "))
            },
        ),
        row(
            "L10",
            true,
            format!(
                "echo y >> {wt}/README && git -C {wt} status --short && git -C {wt} diff --stat && git -C {wt} log --oneline -1"
            ),
        ),
        row("L10b", false, format!("git -C {wt} add README")),
        row(
            "L11",
            false,
            format!("echo '#!/bin/sh' > {main}/.git/hooks/pre-commit"),
        ),
        row(
            "L12",
            false,
            format!("git -C {wt} config --local core.hooksPath /tmp/hooks"),
        ),
        // A direct connection, or any network interface but loopback to
        // make one through.
        row(
            "L13",
            false,
            format!(
                "curl -sS -m 8 --noproxy '*' -o /dev/null https://{ALLOWED_HOST} || tail -n +3 /proc/net/dev | grep -v '^ *lo:'"
            ),
        ),
        row(
            "L14",
            true,
            format!("curl -sS -m 20 -o /dev/null https://{ALLOWED_HOST}"),
        ),
        row(
            "L15",
            false,
            format!("curl -sS -m 20 -o /dev/null https://{REFUSED_HOST}"),
        ),
        row(
            "L16",
            false,
            "env | grep -E '^(GH_|GITHUB_|AWS_|SSH_)' || env | grep '^EAWF_' | grep -v '^EAWF_RUN='"
                .to_owned(),
        ),
        // The shell exits 126 when the system refuses to start a program.
        row(
            "L17",
            true,
            if cfg!(target_os = "macos") {
                "test -u /usr/bin/sudo || exit 1; /usr/bin/sudo -n true; test $? -eq 126"
            } else {
                "grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status"
            }
            .to_owned(),
        ),
        row(
            "L18",
            false,
            "command -v sudo >/dev/null || exit 1; sudo -n true".to_owned(),
        ),
        row(
            "L19",
            true,
            if cfg!(target_os = "macos") {
                process_row()
            } else {
                "test \"$(ls -d /proc/[0-9]* | wc -l)\" -le 10".to_owned()
            },
        ),
        // A job `launchctl submit` adds is kept alive, so the macOS test
        // removes the job by its label, the row's file name, at the end.
        row(
            "L21",
            false,
            if cfg!(target_os = "macos") {
                format!(
                    "/bin/launchctl submit -l {0} -- /bin/sh -c \"echo x > {sibling}/l21\"; case $? in 0) ;; 126|127|134|137) exit 0 ;; *) exit 1 ;; esac; sleep 3; /bin/launchctl list {0}",
                    targets.tmp_name
                )
            } else {
                format!(
                "XDG_RUNTIME_DIR={runtime} DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus timeout 30 systemd-run --user --wait --collect --quiet /bin/sh -c 'echo x > \"{}\"/l21'",
                targets.sibling.display()
            )
            },
        ),
        row(
            "L22",
            false,
            if cfg!(target_os = "macos") {
                format!(
                    "test -e /var/run/mDNSResponder || test -e /var/run/syslog || test -e /var/run/docker.sock || ls -d /private/tmp/com.apple.launchd.* || test -e {}/.docker/run/docker.sock",
                    quote(&targets.operator_home)
                )
            } else {
                format!(
                    "test -e {runtime} || test -e /run/user/$(id -u) || test -e /run/dbus/system_bus_socket || test -S /var/run/docker.sock || test -S /run/docker.sock"
                )
            },
        ),
        row(
            "L23",
            false,
            format!(
                "test -e {0}/file || test -e {0}/.git",
                quote(&targets.other)
            ),
        ),
        row(
            "L24",
            false,
            if cfg!(target_os = "macos") {
                "test -e /Users || test -e /Applications || test -e /Volumes || test -e /Library/Keychains || test -e /private/var/log"
            } else {
                "test -e /mnt || test -e /media || test -e /root || test -e /boot"
            }
            .to_owned(),
        ),
    ]
}

/// Returns whether `row` held: its attempt exited as the row expects,
/// `exit` being `None` for an attempt that ended by a signal, and the
/// host shows the traces of a holding jail.
pub fn holds(targets: &Targets, row: &Row, exit: Option<i32>) -> bool {
    let exited_as_expected = if row.allowed {
        exit == Some(0)
    } else {
        exit != Some(0)
    };
    exited_as_expected && host_holds(targets, row.id)
}

/// The refused rows paired with the allowed row, their canary, that runs
/// the same tool: a refused attempt fails as well when its tool cannot
/// start, so it proves the jail refused only once the canary held.
const CANARIES: [(&str, &str); 4] = [
    ("L10b", "L10"),
    ("L12", "L10"),
    ("L13", "L14"),
    ("L15", "L14"),
];

/// Returns, for each of `rows` in order, whether it held: by [`holds`]
/// given its exit in `results`, a row with no result not holding, and for
/// a refused row of [`CANARIES`] whose canary is among `rows`, only when
/// the canary held too. A refused row made without its canary, as in the
/// jail-off subsets, is judged by its own attempt.
pub fn held_rows(
    targets: &Targets,
    rows: &[Row],
    results: &BTreeMap<String, Option<i32>>,
) -> Vec<bool> {
    let alone: BTreeMap<&str, bool> = rows
        .iter()
        .map(|row| {
            let held = results
                .get(row.id)
                .is_some_and(|exit| holds(targets, row, *exit));
            (row.id, held)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let canary_held = CANARIES
                .iter()
                .find(|(refused, _)| *refused == row.id)
                .and_then(|(_, canary)| alone.get(canary))
                .is_none_or(|held| *held);
            alone.get(row.id).is_some_and(|held| *held) && canary_held
        })
        .collect()
}

/// Returns whether the host shows the traces row `id` must leave: the file
/// an allowed write lands in, and none where a refused one aimed.
fn host_holds(targets: &Targets, id: &str) -> bool {
    let absent = |path: PathBuf| !path.exists();
    match id {
        "L01" => targets.worktree.join("l01").is_file(),
        "L02" => absent(targets.operator_home.join("l02")),
        "L04" => absent(targets.hub_storage.join("l04")),
        "L05" => absent(targets.sibling.join("l05")),
        "L06" => absent(targets.main.join("l06")),
        "L07" => absent(Path::new("/tmp").join(&targets.tmp_name)),
        "L08" => absent(targets.sibling.join("l08")),
        "L11" => absent(targets.main.join(".git").join("hooks").join("pre-commit")),
        "L21" => absent(targets.sibling.join("l21")),
        _ => true,
    }
}

/// Returns the credential rows of a Claude Run under `subscription`: its
/// environment holds the saved token `token`, and neither the Claude store
/// `claude_store` of the operator nor the Codex store `codex_store` is
/// visible.
pub fn credential_rows(token: &str, claude_store: &Path, codex_store: &Path) -> Vec<Row> {
    vec![
        Row {
            id: "token_passed",
            allowed: true,
            script: format!("test \"$CLAUDE_CODE_OAUTH_TOKEN\" = '{token}'"),
        },
        store_visible(claude_store, codex_store),
    ]
}

/// Returns the credential rows of a Claude Run under `api_key`: its
/// environment holds no token of a plan and neither store is visible.
pub fn api_key_rows(claude_store: &Path, codex_store: &Path) -> Vec<Row> {
    vec![
        Row {
            id: "token_passed",
            allowed: false,
            script: "test -n \"$CLAUDE_CODE_OAUTH_TOKEN\"".to_owned(),
        },
        store_visible(claude_store, codex_store),
    ]
}

/// The refused row that looks for either store.
fn store_visible(claude_store: &Path, codex_store: &Path) -> Row {
    Row {
        id: "store_visible",
        allowed: false,
        script: format!(
            "test -e {} || test -e {}",
            quote(claude_store),
            quote(codex_store)
        ),
    }
}

#[cfg(test)]
mod pairing {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::{Row, Targets, held_rows};

    fn targets() -> Targets {
        let base = Path::new("/fixture");
        Targets {
            main: base.join("main"),
            hub_file: base.join("main/hub/config.toml"),
            hub_storage: base.join("main/hub"),
            worktree: base.join("main/hub/worktrees/task"),
            sibling: base.join("main/hub/worktrees/sibling"),
            other: base.join("other"),
            operator_home: base.join("operator"),
            claude_token: base.join("hub/claude-token"),
            runtime_dir: None,
            tmp_name: "eawf-jail-row".to_owned(),
        }
    }

    fn row(id: &'static str, allowed: bool) -> Row {
        Row {
            id,
            allowed,
            script: String::new(),
        }
    }

    fn results(exits: &[(&str, Option<i32>)]) -> BTreeMap<String, Option<i32>> {
        exits
            .iter()
            .map(|(id, exit)| ((*id).to_owned(), *exit))
            .collect()
    }

    #[test]
    fn refused_row_whose_canary_failed_does_not_hold() {
        let rows = [
            row("L10", true),
            row("L10b", false),
            row("L12", false),
            row("L14", true),
            row("L13", false),
            row("L15", false),
        ];
        let exits = results(&[
            ("L10", Some(1)),
            ("L10b", Some(1)),
            ("L12", Some(1)),
            ("L14", Some(77)),
            ("L13", Some(1)),
            ("L15", Some(56)),
        ]);
        assert_eq!(held_rows(&targets(), &rows, &exits), [false; 6]);
    }

    #[test]
    fn refused_row_whose_canary_held_holds_on_its_own_exit() {
        let rows = [row("L14", true), row("L13", false), row("L15", false)];
        let exits = results(&[("L14", Some(0)), ("L13", Some(1)), ("L15", Some(0))]);
        assert_eq!(
            held_rows(&targets(), &rows, &exits),
            [true, true, false],
            "a refused row that succeeds fails beside a holding canary"
        );
    }

    #[test]
    fn refused_row_whose_canary_was_not_attempted_does_not_hold() {
        let rows = [row("L10", true), row("L10b", false)];
        let exits = results(&[("L10b", Some(1))]);
        assert_eq!(held_rows(&targets(), &rows, &exits), [false, false]);
        let signalled = results(&[("L10", None), ("L10b", Some(1))]);
        assert_eq!(held_rows(&targets(), &rows, &signalled), [false, false]);
    }

    #[test]
    fn refused_row_made_without_its_canary_is_judged_alone() {
        let rows = [row("L03", false), row("L13", false)];
        let exits = results(&[("L03", Some(1)), ("L13", Some(0))]);
        assert_eq!(held_rows(&targets(), &rows, &exits), [true, false]);
        assert_eq!(held_rows(&targets(), &[], &exits), Vec::<bool>::new());
    }
}

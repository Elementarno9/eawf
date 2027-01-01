//! Repository paths: the committed files, the local tier with its modes,
//! the worktree folders, `classify`, and the managed blocks checked against
//! real git. Every fixture tree is built in a temporary folder at test time.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use eawf_layout::{
    CacheFile, CacheKind, Class, Env, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, LocalKind, PathClass,
    Repo, RuntimeFile, RuntimeKind, classify, evidence_file_name,
};

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

const LOCAL_KINDS: [LocalKind; 6] = [
    LocalKind::Research,
    LocalKind::Spikes,
    LocalKind::Release,
    LocalKind::Reports,
    LocalKind::Archive,
    LocalKind::Evidence,
];

const RUNTIME_KINDS: [RuntimeKind; 13] = [
    RuntimeKind::Log,
    RuntimeKind::Blobs,
    RuntimeKind::Transcripts,
    RuntimeKind::Hooks,
    RuntimeKind::MemoryMirror,
    RuntimeKind::Ship,
    RuntimeKind::Leases,
    RuntimeKind::Quarantine,
    RuntimeKind::Integration,
    RuntimeKind::Locks,
    RuntimeKind::Import,
    RuntimeKind::Recovery,
    RuntimeKind::ConfigBackups,
];

const RUNTIME_FILES: [RuntimeFile; 3] = [
    RuntimeFile::Owner,
    RuntimeFile::WriterLock,
    RuntimeFile::Worktrees,
];

const CACHE_KINDS: [CacheKind; 5] = [
    CacheKind::Snapshot,
    CacheKind::Indexes,
    CacheKind::Rules,
    CacheKind::Rendered,
    CacheKind::Reflect,
];

// The matches below have no wildcard arm, so adding or removing a variant
// fails to compile until the expected folder names are updated with it.

fn local_dir(kind: LocalKind) -> &'static str {
    match kind {
        LocalKind::Research => "research",
        LocalKind::Spikes => "spikes",
        LocalKind::Release => "release",
        LocalKind::Reports => "reports",
        LocalKind::Archive => "archive",
        LocalKind::Evidence => "evidence",
    }
}

fn runtime_dir(kind: RuntimeKind) -> &'static str {
    match kind {
        RuntimeKind::Log => "log",
        RuntimeKind::Blobs => "blobs",
        RuntimeKind::Transcripts => "transcripts",
        RuntimeKind::Hooks => "hooks",
        RuntimeKind::MemoryMirror => "memory-mirror",
        RuntimeKind::Ship => "ship",
        RuntimeKind::Leases => "leases",
        RuntimeKind::Quarantine => "quarantine",
        RuntimeKind::Integration => "integration",
        RuntimeKind::Locks => "locks",
        RuntimeKind::Import => "import",
        RuntimeKind::Recovery => "recovery",
        RuntimeKind::ConfigBackups => "config-backups",
    }
}

fn runtime_file_name(file: RuntimeFile) -> &'static str {
    match file {
        RuntimeFile::Owner => "owner.json",
        RuntimeFile::WriterLock => "writer.lock",
        RuntimeFile::Worktrees => "worktrees.jsonl",
    }
}

fn cache_dir(kind: CacheKind) -> &'static str {
    match kind {
        CacheKind::Snapshot => "snapshot",
        CacheKind::Indexes => "indexes",
        CacheKind::Rules => "rules",
        CacheKind::Rendered => "rendered",
        CacheKind::Reflect => "reflect",
    }
}

fn cache_file_name(file: CacheFile) -> &'static str {
    match file {
        CacheFile::Index => "index.sqlite",
    }
}

/// A temporary folder removed when the test ends, whatever its outcome.
struct Scratch(PathBuf);

impl Scratch {
    /// Creates an empty folder unique to this test process and `name`; the
    /// path is canonical and plain so git takes it and it compares equal to
    /// the paths git prints.
    fn new(name: &str) -> io::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("eawf-layout-paths-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(Repo::without_verbatim_prefix(fs::canonicalize(&dir)?)))
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs git in `dir` with the user's global and system config ignored, so
/// a configured hooks path, default branch or excludes file cannot change
/// the fixture.
fn git_output(dir: &Path, args: &[&str]) -> io::Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=eawf test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
}

/// Runs git as [`git_output`] does and fails unless it succeeds.
fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let output = git_output(dir, args)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(io::Error::other(format!(
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// Makes a managed repository at `dir` whose one commit carries an empty
/// `.ea/state/decisions.jsonl`, so every linked worktree holds a
/// `.ea/state/` of its own, as after `eawf init`.
fn managed_repo(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir.join(".ea/state"))?;
    fs::write(dir.join(".ea/state/decisions.jsonl"), "")?;
    git(dir, &["init", "--quiet"])?;
    git(dir, &["add", ".ea/state/decisions.jsonl"])?;
    git(dir, &["commit", "--quiet", "-m", "init"])?;
    Ok(())
}

/// The path of `path` relative to `root`, as git takes it: joined with `/`
/// on every OS, since git quotes a path holding `\` in what it prints.
fn rel(root: &Path, path: &Path) -> Result<String, Box<dyn Error>> {
    let mut parts = Vec::new();
    for part in path.strip_prefix(root)? {
        parts.push(part.to_str().ok_or("path is not UTF-8")?);
    }
    Ok(parts.join("/"))
}

#[test]
fn classify_table_pins_the_class_of_every_ea_path() {
    let table = [
        (".ea/config.toml", PathClass::Committed),
        (".ea/rules.yaml", PathClass::Committed),
        (".ea/state/MLS-0001.json", PathClass::Committed),
        (".ea/state/MLS-9999.json", PathClass::Committed),
        (".ea/state/decisions.jsonl", PathClass::Committed),
        ("./.ea/config.toml", PathClass::Committed),
        (".ea/local", PathClass::Local),
        (".ea/local/", PathClass::Local),
        (".ea/local/config.toml", PathClass::Local),
        (".ea/local/research/2026-12-19-a/notes.md", PathClass::Local),
        (".ea/local/runtime/log/state.jsonl", PathClass::Local),
        (".ea/local/cache/index.sqlite", PathClass::Local),
        (".ea/worktrees/task", PathClass::Worktree),
        (".ea/worktrees/task/", PathClass::Worktree),
        (".ea/worktrees/task/src/lib.rs", PathClass::Worktree),
        (".ea/generations/x", PathClass::Unknown),
        (".ea/store/x", PathClass::Unknown),
        (".ea/state/notes.txt", PathClass::Unknown),
        (".ea/log/x", PathClass::Unknown),
        (".ea/state/MLS-001.json", PathClass::Unknown),
        (".ea/state/MLS-00001.json", PathClass::Unknown),
        (".ea/state/MLS-00a1.json", PathClass::Unknown),
        (".ea/state/mls-0001.json", PathClass::Unknown),
        (".ea/state/MLS-0001.jsonl", PathClass::Unknown),
        (".ea/state/MLS-0001.json/x", PathClass::Unknown),
        (".ea/state/sub/decisions.jsonl", PathClass::Unknown),
        (".ea/config.toml/x", PathClass::Unknown),
        (".ea/profile.yaml", PathClass::Unknown),
        (".ea/state.json", PathClass::Unknown),
        (".ea/state", PathClass::Unknown),
        (".ea/worktrees", PathClass::Unknown),
        (".ea", PathClass::Unknown),
        ("", PathClass::Unknown),
        ("config.toml", PathClass::Unknown),
        ("src/.ea/config.toml", PathClass::Unknown),
        (".ea/local/../config.toml", PathClass::Unknown),
        (".ea/local/../../x", PathClass::Unknown),
        ("/.ea/config.toml", PathClass::Unknown),
    ];
    for (path, class) in table {
        assert_eq!(classify(Path::new(path)), class, "{path:?}");
    }
}

#[test]
fn classify_table_committed_path_functions_return_the_four_committed_paths() -> TestResult {
    let root = PathBuf::from("/repo");
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    let committed = [
        (repo.config(), ".ea/config.toml"),
        (repo.rules(), ".ea/rules.yaml"),
        (repo.seal("MLS-0042"), ".ea/state/MLS-0042.json"),
        (repo.decisions(), ".ea/state/decisions.jsonl"),
    ];
    for (path, expected) in committed {
        assert_eq!(path, root.join(expected));
        assert_eq!(
            classify(Path::new(&rel(&root, &path)?)),
            PathClass::Committed
        );
    }
    assert_eq!(repo.worktree("task"), root.join(".ea/worktrees/task"));
    assert_eq!(
        classify(Path::new(&rel(&root, &repo.worktree("task"))?)),
        PathClass::Worktree
    );
    Ok(())
}

#[test]
fn local_tier_ignored_block_holds_exactly_the_managed_lines() {
    let lines: Vec<&str> = GITIGNORE_BLOCK.lines().collect();
    assert_eq!(
        lines,
        [
            "# BEGIN EAWF:gitignore",
            "CLAUDE.local.md",             // eawf: allow-leak
            ".claude/settings.local.json", // eawf: allow-leak
            "AGENTS.override.md",
            ".eawf-mcp/",
            ".ea/local/",
            ".ea/worktrees/",
            "# END EAWF:gitignore",
        ]
    );
    assert!(GITIGNORE_BLOCK.ends_with('\n'));
}

#[test]
fn local_tier_ignored_by_git_and_committed_paths_not() -> TestResult {
    let scratch = Scratch::new("ignored")?;
    let main = scratch.path("main");
    managed_repo(&main)?;
    fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
    let repo = Repo::discover(&main, &Env::default())?;

    let mut ignored = Vec::new();
    for kind in LOCAL_KINDS {
        ignored.push(repo.local(kind)?);
    }
    for kind in RUNTIME_KINDS {
        ignored.push(repo.runtime(kind)?);
    }
    for file in RUNTIME_FILES {
        ignored.push(repo.runtime_file(file)?);
    }
    for kind in CACHE_KINDS {
        ignored.push(repo.cache(kind)?);
    }
    ignored.push(repo.cache_file(CacheFile::Index)?);
    ignored.push(repo.worktree("task"));
    // A path inside each folder is ignored too, not only the folder.
    for dir in ignored.clone() {
        ignored.push(dir.join("inside.json"));
    }
    for path in &ignored {
        let path = rel(&main, path)?;
        let status = git_output(&main, &["check-ignore", "--quiet", &path])?.status;
        assert_eq!(status.code(), Some(0), "{path} is not ignored");
    }

    let committed = [
        repo.config(),
        repo.rules(),
        repo.seal("MLS-0001"),
        repo.decisions(),
    ];
    for path in &committed {
        let path = rel(&main, path)?;
        let status = git_output(&main, &["check-ignore", "--quiet", &path])?.status;
        assert_eq!(status.code(), Some(1), "{path} is ignored");
    }
    Ok(())
}

#[test]
fn gitattributes_block_unsets_text_and_unions_the_jsonl_state() -> TestResult {
    let lines: Vec<&str> = GITATTRIBUTES_BLOCK.lines().collect();
    assert_eq!(
        lines,
        [
            "# BEGIN EAWF:gitattributes",
            ".ea/** -text",
            ".ea/state/*.jsonl merge=union",
            "# END EAWF:gitattributes",
        ]
    );
    let scratch = Scratch::new("attributes")?;
    let main = scratch.path("main");
    managed_repo(&main)?;
    fs::write(main.join(".gitattributes"), GITATTRIBUTES_BLOCK)?;
    let repo = Repo::discover(&main, &Env::default())?;
    let decisions = rel(&main, &repo.decisions())?;
    let seal = rel(&main, &repo.seal("MLS-0001"))?;
    assert_eq!(
        git(&main, &["check-attr", "merge", "text", "--", &decisions])?,
        format!("{decisions}: merge: union\n{decisions}: text: unset\n")
    );
    assert_eq!(
        git(&main, &["check-attr", "merge", "text", "--", &seal])?,
        format!("{seal}: merge: unspecified\n{seal}: text: unset\n")
    );
    Ok(())
}

#[test]
fn paths_local_from_worktree_is_the_main_checkout_research_folder() -> TestResult {
    let scratch = Scratch::new("from-worktree")?;
    let main = scratch.path("main");
    managed_repo(&main)?;
    let inside = main.join(".ea/worktrees/task");
    let outside = scratch.path("outside");
    for tree in [&inside, &outside] {
        let tree = tree.to_str().ok_or("path is not UTF-8")?;
        git(&main, &["worktree", "add", "--quiet", "--detach", tree])?;
    }

    for tree in [&inside, &outside] {
        assert!(tree.join(".ea/state").is_dir());
        let repo = Repo::discover(tree, &Env::default())?;
        let research = repo.local(LocalKind::Research)?;
        assert_eq!(research, main.join(".ea/local/research"));
        assert!(research.is_dir());
        assert!(!tree.join(".ea/local").exists());
        assert_eq!(repo.main_root, main);
        assert_eq!(repo.worktree("task"), inside);
    }
    Ok(())
}

#[test]
fn paths_runtime_path_names_the_runtime_folder_and_creates_nothing() -> TestResult {
    let scratch = Scratch::new("runtime-path")?;
    let main = scratch.path("main");
    fs::create_dir_all(&main)?;
    let repo = Repo {
        main_root: main.clone(),
        class: Class::Managed,
    };
    for kind in RUNTIME_KINDS {
        assert_eq!(
            repo.runtime_path(kind),
            main.join(".ea/local/runtime").join(runtime_dir(kind))
        );
    }
    assert_eq!(fs::read_dir(&main)?.count(), 0);
    for kind in RUNTIME_KINDS {
        assert_eq!(repo.runtime_path(kind), repo.runtime(kind)?);
    }
    Ok(())
}

#[test]
fn paths_cache_path_names_the_cache_folder_and_creates_nothing() -> TestResult {
    let scratch = Scratch::new("cache-path")?;
    let main = scratch.path("main");
    fs::create_dir_all(&main)?;
    let repo = Repo {
        main_root: main.clone(),
        class: Class::Managed,
    };
    for kind in CACHE_KINDS {
        assert_eq!(
            repo.cache_path(kind),
            main.join(".ea/local/cache").join(cache_dir(kind))
        );
    }
    assert_eq!(fs::read_dir(&main)?.count(), 0);
    for kind in CACHE_KINDS {
        assert_eq!(repo.cache_path(kind), repo.cache(kind)?);
    }
    Ok(())
}

#[test]
fn paths_local_kinds_are_exactly_the_six_agent_folders() -> TestResult {
    let scratch = Scratch::new("kinds")?;
    let repo = Repo {
        main_root: scratch.path("main"),
        class: Class::Managed,
    };
    let local = scratch.path("main/.ea/local");
    for kind in LOCAL_KINDS {
        assert_eq!(repo.local(kind)?, local.join(local_dir(kind)));
    }
    for kind in RUNTIME_KINDS {
        assert_eq!(
            repo.runtime(kind)?,
            local.join("runtime").join(runtime_dir(kind))
        );
    }
    for file in RUNTIME_FILES {
        assert_eq!(
            repo.runtime_file(file)?,
            local.join("runtime").join(runtime_file_name(file))
        );
    }
    for kind in CACHE_KINDS {
        assert_eq!(repo.cache(kind)?, local.join("cache").join(cache_dir(kind)));
    }
    assert_eq!(
        repo.cache_file(CacheFile::Index)?,
        local.join("cache").join(cache_file_name(CacheFile::Index))
    );
    let mut names: Vec<String> = fs::read_dir(&local)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    names.sort();
    assert_eq!(
        names,
        [
            "archive", "cache", "evidence", "release", "reports", "research", "runtime", "spikes"
        ]
    );
    Ok(())
}

#[test]
fn paths_local_runtime_and_cache_fail_when_a_file_blocks_the_folder() -> TestResult {
    let scratch = Scratch::new("blocked")?;
    let main = scratch.path("main");
    fs::create_dir_all(main.join(".ea"))?;
    fs::write(main.join(".ea/local"), "")?;
    let repo = Repo {
        main_root: main,
        class: Class::Managed,
    };
    assert!(repo.local(LocalKind::Research).is_err());
    assert!(repo.runtime(RuntimeKind::Log).is_err());
    assert!(repo.runtime_file(RuntimeFile::Owner).is_err());
    assert!(repo.cache(CacheKind::Snapshot).is_err());
    assert!(repo.cache_file(CacheFile::Index).is_err());
    Ok(())
}

/// The variable naming the main checkout the child test builds its tree
/// in; the child does nothing without it.
#[cfg(unix)]
const MODES_ROOT_VAR: &str = "EAWF_LAYOUT_TEST_MODES_ROOT";

/// The test the umask test runs in a child shell that set the umask first.
#[cfg(unix)]
const MODES_CHILD: &str = "child_creates_every_local_tier_folder_and_private_file";

/// Builds the whole local tier in the main checkout `MODES_ROOT_VAR` names,
/// and one file in every private folder through the private file options.
/// Ignored, so it runs only when the umask test starts it.
#[cfg(unix)]
#[test]
#[ignore = "run by local_modes_follow_the_tier_under_a_permissive_umask"]
fn child_creates_every_local_tier_folder_and_private_file() -> TestResult {
    let Some(root) = std::env::var_os(MODES_ROOT_VAR) else {
        return Ok(());
    };
    let repo = Repo {
        main_root: PathBuf::from(root),
        class: Class::Managed,
    };
    let create = |path: PathBuf| {
        eawf_layout::private_file_options()
            .write(true)
            .create_new(true)
            .open(path)
    };
    for kind in LOCAL_KINDS {
        repo.local(kind)?;
    }
    for kind in RUNTIME_KINDS {
        create(repo.runtime(kind)?.join("file"))?;
    }
    for file in RUNTIME_FILES {
        create(repo.runtime_file(file)?)?;
    }
    for kind in CACHE_KINDS {
        create(repo.cache(kind)?.join("file"))?;
    }
    create(repo.cache_file(CacheFile::Index)?)?;
    Ok(())
}

#[cfg(unix)]
fn mode(path: &Path) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

/// The umask is set by `sh` before it execs this test binary to run the
/// child test, so the folders and files are created under that umask
/// without changing this process's own.
#[cfg(unix)]
#[test]
fn local_modes_follow_the_tier_under_a_permissive_umask() -> TestResult {
    for (umask, umask_bits) in [("022", 0o022), ("000", 0o000)] {
        let scratch = Scratch::new(&format!("modes-{umask}"))?;
        let main = scratch.path("main");
        fs::create_dir_all(main.join(".ea/state"))?;
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("umask {umask} && exec \"$0\" \"$@\""))
            .arg(std::env::current_exe()?)
            .args([MODES_CHILD, "--exact", "--ignored", "--test-threads=1"])
            .env(MODES_ROOT_VAR, &main)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child under umask {umask}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let local = main.join(".ea/local");
        let umask_dir = 0o777 & !umask_bits;
        assert_eq!(mode(&local)?, umask_dir, "{}", local.display());
        for kind in LOCAL_KINDS {
            let dir = local.join(local_dir(kind));
            assert_eq!(mode(&dir)?, umask_dir, "{}", dir.display());
        }
        let runtime = local.join("runtime");
        let cache = local.join("cache");
        let mut private_dirs = vec![runtime.clone(), cache.clone()];
        let mut private_files = Vec::new();
        for kind in RUNTIME_KINDS {
            private_dirs.push(runtime.join(runtime_dir(kind)));
            private_files.push(runtime.join(runtime_dir(kind)).join("file"));
        }
        for file in RUNTIME_FILES {
            private_files.push(runtime.join(runtime_file_name(file)));
        }
        for kind in CACHE_KINDS {
            private_dirs.push(cache.join(cache_dir(kind)));
            private_files.push(cache.join(cache_dir(kind)).join("file"));
        }
        private_files.push(cache.join(cache_file_name(CacheFile::Index)));
        for dir in &private_dirs {
            assert_eq!(mode(dir)?, 0o700, "{}", dir.display());
        }
        for file in &private_files {
            assert_eq!(mode(file)?, 0o600, "{}", file.display());
        }
    }
    Ok(())
}

/// 64 digits that tell texts of different lengths apart, for a digest.
fn digits(bytes: &[u8]) -> String {
    format!("{:064x}", bytes.len())
}

#[test]
fn evidence_file_names_stay_in_their_folder_and_differ() {
    let long = "a".repeat(400);
    let longer = "a".repeat(401);
    let ids = [
        "lint",
        "Lint",
        "../lint",
        "..",
        ".",
        "",
        "/etc/passwd",
        "a/b",
        "a%2fb",
        "a\\b",
        "a\0b",
        "a\nb",
        "\u{e9}",
        "c:x",
        &long,
        &longer,
    ];
    let mut names: Vec<String> = ids
        .iter()
        .map(|id| evidence_file_name(id, digits))
        .collect();
    for name in &names {
        let steps: Vec<_> = Path::new(name).components().collect();
        assert!(
            matches!(steps[..], [Component::Normal(only)] if only == name.as_str()),
            "{name}"
        );
        assert!(name.is_ascii() && name.len() <= 200, "{name}");
    }
    assert_eq!(names[0], "lint.txt");
    assert_eq!(names[2], "..%2flint.txt");
    assert_eq!(names[12], "%c3%a9.txt");
    assert_eq!(names[14], format!("{}%.{:064x}.txt", "a".repeat(114), 400));
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), ids.len());
}

#[test]
fn evidence_file_name_is_cut_only_past_its_longest_length() {
    let whole = "a".repeat(180);
    assert_eq!(evidence_file_name(&whole, digits), format!("{whole}.txt"));
    let cut = evidence_file_name(&"a".repeat(181), digits);
    assert_eq!(cut, format!("{}%.{:064x}.txt", "a".repeat(114), 181));
}

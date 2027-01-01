//! The paths of a repository's `.ea/` tree: the committed files, the local
//! tier with its folder and file modes, the worktree folders, and the managed
//! blocks that keep the local tier out of git.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::Repo;

/// The block `eawf init` writes into `.gitignore`, from its begin marker to
/// its end marker, each line ending in a newline.
///
/// One source line per block line, so the two file names that end in
/// `.local` can carry the leak scan's marker: they are not hostnames.
pub const GITIGNORE_BLOCK: &str = concat!(
    "# BEGIN EAWF:gitignore\n",
    "CLAUDE.local.md\n",             // eawf: allow-leak
    ".claude/settings.local.json\n", // eawf: allow-leak
    "AGENTS.override.md\n",
    ".eawf-mcp/\n",
    ".ea/local/\n",
    ".ea/worktrees/\n",
    "# END EAWF:gitignore\n",
);

/// The block `eawf init` writes into `.gitattributes`, from its begin marker
/// to its end marker, each line ending in a newline.
pub const GITATTRIBUTES_BLOCK: &str = "\
# BEGIN EAWF:gitattributes
.ea/** -text
.ea/state/*.jsonl merge=union
# END EAWF:gitattributes
";

/// The mode of every folder created under `runtime/` and `cache/`.
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;

/// The mode of every file created by [`private_file_options`].
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

/// An agent work folder under `.ea/local/`; it keeps the user's umask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalKind {
    /// `research/`: research and mockup job folders.
    Research,
    /// `spikes/`: spike job folders.
    Spikes,
    /// `release/`: the release cache, pipelines, facts and evidence.
    Release,
    /// `reports/`: Run pages and reflect reports.
    Reports,
    /// `archive/`: folders moved aside by tidy.
    Archive,
    /// `evidence/`: what each gate of a Task printed, in
    /// `<Run>/<Task>/<gate>.txt`.
    Evidence,
}

impl LocalKind {
    const fn dir(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Spikes => "spikes",
            Self::Release => "release",
            Self::Reports => "reports",
            Self::Archive => "archive",
            Self::Evidence => "evidence",
        }
    }
}

/// The longest name that tells a gate id in full, well below what a file
/// system takes.
const EVIDENCE_NAME_MAX: usize = 180;

/// Returns the name of the evidence file of the gate `id` in the folder of
/// its Run and Task: one plain file name for any id, and another one for each. What is
/// not a letter, a digit, `-`, `_` or `.` is written as `%` and its two
/// hexadecimal digits, and a long id is cut and ends with its digest.
///
/// `sha256_hex` gives the 64 hexadecimal digits of the SHA-256 of some bytes,
/// which this crate has no function for.
#[must_use]
pub fn evidence_file_name(id: &str, sha256_hex: impl FnOnce(&[u8]) -> String) -> String {
    let mut name = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("%{byte:02x}"));
        }
    }
    if name.len() > EVIDENCE_NAME_MAX {
        // The digest has 64 characters and its mark two.
        name.truncate(EVIDENCE_NAME_MAX - 66);
        name.push_str(&format!("%.{}", sha256_hex(id.as_bytes())));
    }
    name.push_str(".txt");
    name
}

/// A folder under `.ea/local/runtime/`, written by eawf only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeKind {
    /// `log/`: the state and Run logs.
    Log,
    /// `blobs/`: bodies over the log record cap.
    Blobs,
    /// `transcripts/`: scrubbed words of worker Runs.
    Transcripts,
    /// `hooks/`: hook health rows and their acknowledgement.
    Hooks,
    /// `memory-mirror/`: the host memory mirror.
    MemoryMirror,
    /// `ship/`: review findings mapped to fix commits.
    Ship,
    /// `leases/`: live lease records.
    Leases,
    /// `quarantine/`: quarantined records.
    Quarantine,
    /// `integration/`: live integration records.
    Integration,
    /// `locks/`: live lock records.
    Locks,
    /// `import/`: the importer's journal and reports.
    Import,
    /// `recovery/`: patches of worktrees recovery reset.
    Recovery,
    /// `config-backups/`: settings backups.
    ConfigBackups,
}

impl RuntimeKind {
    const fn dir(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Blobs => "blobs",
            Self::Transcripts => "transcripts",
            Self::Hooks => "hooks",
            Self::MemoryMirror => "memory-mirror",
            Self::Ship => "ship",
            Self::Leases => "leases",
            Self::Quarantine => "quarantine",
            Self::Integration => "integration",
            Self::Locks => "locks",
            Self::Import => "import",
            Self::Recovery => "recovery",
            Self::ConfigBackups => "config-backups",
        }
    }
}

/// A file directly in `.ea/local/runtime/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeFile {
    /// `owner.json`: the owning instance.
    Owner,
    /// `writer.lock`: the lock of the owner's writer task.
    WriterLock,
    /// `worktrees.jsonl`: the worktree registry.
    Worktrees,
}

impl RuntimeFile {
    const fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner.json",
            Self::WriterLock => "writer.lock",
            Self::Worktrees => "worktrees.jsonl",
        }
    }
}

/// A folder under `.ea/local/cache/`, written by eawf only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheKind {
    /// `snapshot/`: the no-wait snapshot for hooks and the status line.
    Snapshot,
    /// `indexes/`: viewer indexes.
    Indexes,
    /// `rules/`: rule projections.
    Rules,
    /// `rendered/`: rendered plan and board views.
    Rendered,
    /// `reflect/`: reflect intermediates.
    Reflect,
}

impl CacheKind {
    const fn dir(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Indexes => "indexes",
            Self::Rules => "rules",
            Self::Rendered => "rendered",
            Self::Reflect => "reflect",
        }
    }
}

/// A file directly in `.ea/local/cache/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFile {
    /// `index.sqlite`: the local database.
    Index,
}

impl CacheFile {
    const fn name(self) -> &'static str {
        match self {
            Self::Index => "index.sqlite",
        }
    }
}

impl Repo {
    /// `.ea/`, the folder of every eawf path, relative to the top of the
    /// tree; also the git pathspec of everything under it.
    pub const EA_DIR_REL: &str = ".ea/";

    /// `.ea/config.toml`, the committed repository settings, relative to the
    /// top of the tree.
    pub const CONFIG_REL: &str = ".ea/config.toml";

    /// `.ea/state/`, the folder of the committed seal files, relative to the
    /// top of the tree.
    pub const SEAL_DIR_REL: &str = ".ea/state/";

    /// `.ea/rules.yaml`, the committed rule source, relative to the top of
    /// the tree; eawf 0.7.4 keeps its rule source at the same path.
    pub const RULES_REL: &str = ".ea/rules.yaml";

    /// `.ea/local/`, the local tier, relative to the top of the tree.
    pub const LOCAL_DIR_REL: &str = ".ea/local/";

    /// `.ea/local/config.toml`, the local repository settings, relative to
    /// the top of the tree.
    pub const LOCAL_CONFIG_REL: &str = ".ea/local/config.toml";

    /// `.ea/local/release/`, the release cache, relative to the top of the
    /// tree.
    pub const LOCAL_RELEASE_DIR_REL: &str = ".ea/local/release/";

    /// `.ea/local/research/`, the root of research and mockup job folders,
    /// relative to the top of the tree.
    pub const RESEARCH_DIR_REL: &str = ".ea/local/research/";

    /// `.ea/local/spikes/`, the root of spike job folders, relative to the
    /// top of the tree.
    pub const SPIKES_DIR_REL: &str = ".ea/local/spikes/";

    /// `.ea/local/runtime/`, the private tier written by eawf only, relative
    /// to the top of the tree.
    pub const RUNTIME_DIR_REL: &str = ".ea/local/runtime/";

    /// `.ea/local/runtime/import/`, the importer's journal and reports,
    /// relative to the top of the tree.
    pub const IMPORT_DIR_REL: &str = ".ea/local/runtime/import/";

    /// `.ea/worktrees/`, the folder of Task and scratch worktrees, relative
    /// to the top of the tree.
    pub const WORKTREES_DIR_REL: &str = ".ea/worktrees/";

    // The eawf 0.7.4 tree, as the importer reads and removes it.

    /// `.ea/generations/`, the generations folder of eawf 0.7.4, relative to
    /// the top of the tree.
    pub const GENERATIONS_DIR_REL: &str = ".ea/generations/";

    /// `.ea/config.yaml`, the repository settings of eawf 0.7.4, relative to
    /// the top of the tree.
    pub const LEGACY_CONFIG_REL: &str = ".ea/config.yaml";

    /// `.ea/local/config.yaml`, the local settings of eawf 0.7.4, relative
    /// to the top of the tree.
    pub const LEGACY_LOCAL_CONFIG_REL: &str = ".ea/local/config.yaml";

    /// `.ea/epoch2-opt-in.json`, the epoch 2 opt-in declaration of eawf
    /// 0.7.4, relative to the top of the tree.
    pub const LEGACY_OPT_IN_REL: &str = ".ea/epoch2-opt-in.json";

    /// `.ea/branches/`, the branch overrides of eawf 0.7.4, which no v0.8
    /// configuration layer reads, relative to the top of the tree.
    pub const LEGACY_BRANCHES_DIR_REL: &str = ".ea/branches/";

    /// `.ea/store/`, the event and release stores of eawf 0.7.4, relative to
    /// the top of the tree.
    pub const LEGACY_STORE_DIR_REL: &str = ".ea/store/";

    /// The git pathspecs, relative to the top of the tree, of the committed
    /// eawf 0.7.4 paths an import removes besides the opt-in declaration:
    /// the generations, the release stores, the artifacts, the bench
    /// thresholds, the triage file and a tracked `state.json`.
    pub const LEGACY_REMOVED_PATHSPECS: [&str; 6] = [
        Self::GENERATIONS_DIR_REL,
        ".ea/store/*.jsonl",
        ".ea/artifacts",
        ".ea/bench",
        ".ea/retyped-triage.yaml",
        ".ea/state.json",
    ];

    /// The paths of the eawf 0.7.4 state, relative to the top of the tree; a
    /// path ending in `/` is a folder.
    pub const LEGACY_STATE_PATHS: [&str; 7] = [
        "AGENTS.md",
        Self::LEGACY_CONFIG_REL,
        Self::LEGACY_OPT_IN_REL,
        Self::GENERATIONS_DIR_REL,
        Self::LEGACY_STORE_DIR_REL,
        ".ea/indexes/",
        ".ea/state.json",
    ];

    fn ea(&self) -> PathBuf {
        self.main_root.join(".ea")
    }

    /// Returns `<main_root>/.ea/config.toml`, the committed repository
    /// settings.
    #[must_use]
    pub fn config(&self) -> PathBuf {
        self.ea().join("config.toml")
    }

    /// Returns `<main_root>/.ea/rules.yaml`, the committed rule source.
    #[must_use]
    pub fn rules(&self) -> PathBuf {
        self.ea().join("rules.yaml")
    }

    /// Returns `<main_root>/.ea/state/<key>.json`, the committed seal of one
    /// Milestone.
    ///
    /// `key` is a Milestone key the caller has already validated as
    /// `MLS-<NNNN>`; it is joined unchecked.
    #[must_use]
    pub fn seal(&self, key: &str) -> PathBuf {
        self.ea().join("state").join(format!("{key}.json"))
    }

    /// Returns `<main_root>/.ea/state/decisions.jsonl`, the committed
    /// Decisions.
    #[must_use]
    pub fn decisions(&self) -> PathBuf {
        self.ea().join("state").join("decisions.jsonl")
    }

    /// Returns `<main_root>/.ea/worktrees/<name>`, the folder of one Task or
    /// scratch worktree; nothing is created.
    ///
    /// `name` is a single folder name the caller has already validated.
    #[must_use]
    pub fn worktree(&self, name: &str) -> PathBuf {
        self.ea().join("worktrees").join(name)
    }

    /// Returns `<main_root>/.ea/local/<kind>`, creating each missing folder
    /// with the process umask, so agents' work products keep the user's
    /// usual modes.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be created.
    pub fn local(&self, kind: LocalKind) -> io::Result<PathBuf> {
        let dir = self.local_root().join(kind.dir());
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Returns `<main_root>/.ea/local/runtime/<kind>`, creating each missing
    /// folder from `runtime/` down with mode 0700 on Unix; an existing
    /// folder keeps its mode.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be created.
    pub fn runtime(&self, kind: RuntimeKind) -> io::Result<PathBuf> {
        let dir = self.private_root("runtime")?.join(kind.dir());
        create_private_dirs(&dir)?;
        Ok(dir)
    }

    /// Returns `<main_root>/.ea/local/runtime/<kind>`, the folder
    /// [`Repo::runtime`] names, creating nothing, for a reader that must
    /// leave a tree without the folder unchanged.
    #[must_use]
    pub fn runtime_path(&self, kind: RuntimeKind) -> PathBuf {
        self.local_root().join("runtime").join(kind.dir())
    }

    /// Returns the path of `file` in `<main_root>/.ea/local/runtime/`,
    /// creating that folder as [`Repo::runtime`] does; the file itself is
    /// not created.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be created.
    pub fn runtime_file(&self, file: RuntimeFile) -> io::Result<PathBuf> {
        Ok(self.private_root("runtime")?.join(file.name()))
    }

    /// Returns `<main_root>/.ea/local/cache/<kind>`, creating each missing
    /// folder from `cache/` down with mode 0700 on Unix; an existing folder
    /// keeps its mode.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be created.
    pub fn cache(&self, kind: CacheKind) -> io::Result<PathBuf> {
        let dir = self.private_root("cache")?.join(kind.dir());
        create_private_dirs(&dir)?;
        Ok(dir)
    }

    /// Returns `<main_root>/.ea/local/cache/<kind>`, the folder
    /// [`Repo::cache`] names, creating nothing, for a reader that must
    /// leave a tree without the folder unchanged.
    #[must_use]
    pub fn cache_path(&self, kind: CacheKind) -> PathBuf {
        self.local_root().join("cache").join(kind.dir())
    }

    /// Returns the path of `file` in `<main_root>/.ea/local/cache/`,
    /// creating that folder as [`Repo::cache`] does; the file itself is not
    /// created.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be created.
    pub fn cache_file(&self, file: CacheFile) -> io::Result<PathBuf> {
        Ok(self.private_root("cache")?.join(file.name()))
    }

    fn local_root(&self) -> PathBuf {
        self.ea().join("local")
    }

    /// Creates `.ea/local/` with the umask, as it holds the agent folders
    /// too, then `.ea/local/<tier>/` as a private folder.
    fn private_root(&self, tier: &str) -> io::Result<PathBuf> {
        let local = self.local_root();
        fs::create_dir_all(&local)?;
        let root = local.join(tier);
        create_private_dirs(&root)?;
        Ok(root)
    }
}

/// Creates `dir` and each missing parent with mode 0700 on Unix; a umask
/// only removes bits, so the mode holds under any umask. Elsewhere the
/// platform crate applies a per-user ACL.
fn create_private_dirs(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, PRIVATE_DIR_MODE);
    builder.create(dir)
}

/// Returns open options that create a file with mode 0600 on Unix, for the
/// files of `runtime/` and `cache/`.
///
/// The caller adds the access mode and `create` or `create_new`; the mode
/// applies only to a file these options create, and a umask cannot widen
/// it. Elsewhere the options are the platform defaults.
#[must_use]
pub fn private_file_options() -> OpenOptions {
    #[cfg(unix)]
    {
        let mut options = OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, PRIVATE_FILE_MODE);
        options
    }
    #[cfg(not(unix))]
    OpenOptions::new()
}

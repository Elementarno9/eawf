//! The hub side of a replay: the pre-exchange tree unpacked and checked
//! against its digest, shadow-imported with the importer into a test hub
//! home, and one frame sent to an in-process hub serving that home over
//! the transport the replay names.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, serve};
use eawf_hub::transport::{Listener, PeerIdentity};
use eawf_layout::Instance;
use eawf_store::import::{self, Options, Outcome};
use eawf_store::record::WriterInfo;
use eawf_store::registry::Registry;
use serde_json::{Map, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::corpus::{TreeRow, Trees};
use crate::sha256;

/// The instance every replay hub runs as.
const INSTANCE: &str = "test-parity";

/// How long the replay waits for one answer.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// The transport a replay sends its frames over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// The Unix socket.
    Socket,
    /// The Windows named pipe.
    Pipe,
}

impl Transport {
    /// Reads `EAWF_PARITY_TRANSPORT`: `socket` or `pipe`; the host's own
    /// endpoint when unset, the socket on Unix and the pipe on Windows.
    ///
    /// # Errors
    ///
    /// Returns the value itself when it names no transport.
    pub fn from_env(value: Option<OsString>) -> Result<Self, OsString> {
        match value {
            None if cfg!(windows) => Ok(Self::Pipe),
            None => Ok(Self::Socket),
            Some(value) if value == "socket" => Ok(Self::Socket),
            Some(value) if value == "pipe" => Ok(Self::Pipe),
            Some(other) => Err(other),
        }
    }
}

/// Why a frame could not be replayed.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("unpack {}: {detail}", archive.display())]
    Unpack { archive: PathBuf, detail: String },
    #[error("{} holds a tree with digest {actual}, its row names {expected}", archive.display())]
    TreeDigest {
        archive: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("shadow import of {}: {detail}", archive.display())]
    Import { archive: PathBuf, detail: String },
    #[error("the {transport:?} transport is not available on this host")]
    Unavailable { transport: Transport },
    #[error("the hub: {0}")]
    Io(#[from] io::Error),
}

/// One test hub home, with the shadow import of a tree when the exchange
/// reads one.
pub struct Home {
    _dir: TempDir,
    /// The folder that holds the tree, the hub home and the endpoint.
    root: PathBuf,
    /// The hub home.
    pub home: PathBuf,
    /// The shadow folder the import wrote; `None` without a tree.
    pub shadow: Option<PathBuf>,
}

impl Home {
    /// Makes an empty hub home and, for `tree`, unpacks the archive the row
    /// names, checks its digest and shadow-imports it there.
    ///
    /// # Errors
    ///
    /// Returns [`HubError::Unpack`] when the archive cannot be unpacked,
    /// [`HubError::TreeDigest`] when the unpacked tree's digest differs from
    /// its row, and [`HubError::Import`] when git or the importer fails.
    pub fn new(trees: &Trees, tree: Option<&TreeRow>) -> Result<Self, HubError> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        let home = root.join("hub");
        fs::create_dir_all(&home)?;
        Registry::default()
            .write(&home.join(REGISTRY_FILE))
            .map_err(io::Error::other)?;
        let shadow = match tree {
            None => None,
            Some(row) => Some(shadow_import(&trees.folder, row, &root, &home)?),
        };
        Ok(Self {
            _dir: dir,
            root,
            home,
            shadow,
        })
    }

    /// The context of the replayed record: the shadow as `root`, the hub
    /// home, and the folder that holds both and the endpoint as `base` and
    /// `runtime`, the folders rule N6 replaces.
    pub fn context(&self) -> Value {
        let mut context = Map::new();
        if let Some(shadow) = &self.shadow {
            context.insert("root".to_owned(), display(shadow));
        }
        context.insert("runtime".to_owned(), display(&self.runtime()));
        context.insert("home".to_owned(), display(&self.home));
        context.insert("base".to_owned(), display(&self.root));
        Value::Object(context)
    }

    /// Serves this home with an in-process hub over `transport`, sends
    /// `frame` and its newline on one connection and returns the answer
    /// line, then stops the hub.
    ///
    /// # Errors
    ///
    /// Returns [`HubError::Unavailable`] for a transport the host lacks and
    /// [`HubError::Io`] when the endpoint cannot be bound or reached, or no
    /// answer arrives within the wait.
    pub async fn send(&self, transport: Transport, frame: &str) -> Result<String, HubError> {
        match transport {
            #[cfg(unix)]
            Transport::Socket => {
                use eawf_hub::transport::unix;
                fs::create_dir_all(self.runtime())?;
                let path = self.runtime().join("hub.sock");
                let listener = unix::bind(&path)?;
                let owner = PeerIdentity::Uid(eawf_platform::process::effective_uid());
                exchange(listener, owner, self, unix::connect(&path), frame).await
            }
            #[cfg(windows)]
            Transport::Pipe => {
                let (name, sid) = pipe_endpoint()?;
                let listener = eawf_hub::transport::pipe::bind(&name, &sid)
                    .await
                    .map_err(io::Error::other)?;
                let owner = PeerIdentity::Sid(sid.clone());
                let deadline = std::time::Instant::now() + ANSWER_WAIT;
                let connect = async {
                    eawf_hub::transport::pipe::connect(&name, &sid, deadline)
                        .await
                        .map_err(io::Error::other)
                };
                exchange(listener, owner, self, connect, frame).await
            }
            transport => Err(HubError::Unavailable { transport }),
        }
    }

    /// The folder of the endpoint.
    fn runtime(&self) -> PathBuf {
        self.root.join("rt")
    }
}

/// Serves `listener` as `owner`, connects, sends `frame` and reads one
/// answer line, then stops serving.
async fn exchange<L, S>(
    listener: L,
    owner: PeerIdentity,
    home: &Home,
    connect: impl Future<Output = io::Result<S>>,
    frame: &str,
) -> Result<String, HubError>
where
    L: Listener,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let instance = Instance::parse(INSTANCE).map_err(io::Error::other)?;
    let version = env!("CARGO_PKG_VERSION")
        .parse()
        .map_err(io::Error::other)?;
    let hub = Arc::new(Hub {
        owner,
        dispatch: Dispatch::new(&TABLES),
        repos: Repos::new(Settings::new(WriterInfo {
            version,
            instance: instance.clone(),
        })),
        started_at: SystemTime::now(),
        registry: RegistryTask::load(Identity::running(instance, home.home.clone())),
    });
    let served = tokio::spawn(serve(listener, hub));
    let answer = async {
        let mut stream = BufReader::new(connect.await?);
        let client = stream.get_mut();
        client.write_all(frame.as_bytes()).await?;
        client.write_all(b"\n").await?;
        client.flush().await?;
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        Ok::<_, io::Error>(line.trim_end().to_owned())
    };
    let answer = tokio::time::timeout(ANSWER_WAIT, answer).await;
    served.abort();
    let line = answer.map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))??;
    Ok(line)
}

/// The name and owner SID of a pipe no other replay uses, through the
/// layout's own pipe naming.
#[cfg(windows)]
fn pipe_endpoint() -> io::Result<(String, String)> {
    use std::sync::atomic::{AtomicU32, Ordering};

    use eawf_layout::{Endpoint, Env, System, User};

    static NEXT: AtomicU32 = AtomicU32::new(0);
    let sid = eawf_platform::sid::current_user_sid()?;
    let unique = format!(
        "p{:08x}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let instance = Instance::parse(&unique).map_err(io::Error::other)?;
    let user = User {
        system: System::Windows,
        env: Env::default(),
        home: std::env::temp_dir(),
    };
    match user.roots(&instance).endpoint {
        Endpoint::Pipe(endpoint) => Ok((endpoint.name(&sid), sid)),
        Endpoint::Socket(path) => Err(io::Error::other(format!(
            "the Windows endpoint is a socket: {}",
            path.display()
        ))),
    }
}

/// Unpacks the archive of `row` under `root`, checks the tree's digest,
/// makes it a git repository and shadow-imports it into `home`.
///
/// # Returns
///
/// The shadow folder the import published.
fn shadow_import(
    folder: &Path,
    row: &TreeRow,
    root: &Path,
    home: &Path,
) -> Result<PathBuf, HubError> {
    let archive = folder.join(&row.archive);
    let source = root.join("source");
    fs::create_dir_all(&source)?;
    unpack(&archive, &source)?;
    let actual = tree_digest(&source)?;
    if actual != row.tree_sha256 {
        return Err(HubError::TreeDigest {
            archive,
            expected: row.tree_sha256.clone(),
            actual,
        });
    }
    let failed = |detail: String| HubError::Import {
        archive: archive.clone(),
        detail,
    };
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &["commit", "-q", "-m", "tree"],
    ] {
        git(&source, args).map_err(|error| failed(error.to_string()))?;
    }
    let outcome = import::run(&Options {
        repo: source,
        from: None,
        shadow: true,
        dry_run: false,
        allow_old_clients: true,
        hub_home: home.to_path_buf(),
        instance: Instance::parse(INSTANCE).map_err(io::Error::other)?,
    })
    .map_err(|error| failed(error.to_string()))?;
    if !matches!(outcome, Outcome::Imported(_)) {
        return Err(failed(format!("the import did not run: {outcome:?}")));
    }
    // The import publishes one folder, named after the tree's project code.
    let mut shadows = fs::read_dir(home.join("shadow"))?;
    match (shadows.next(), shadows.next()) {
        (Some(entry), None) => Ok(entry?.path()),
        _ => Err(failed(
            "the import published no single shadow folder".to_owned(),
        )),
    }
}

/// Unpacks the gzipped tar `archive` into `dir` with the system `tar`, fed
/// through standard input so no path reaches it.
fn unpack(archive: &Path, dir: &Path) -> Result<(), HubError> {
    let failed = |detail: String| HubError::Unpack {
        archive: archive.to_path_buf(),
        detail,
    };
    let file = File::open(archive).map_err(|error| failed(error.to_string()))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(dir)
        .stdin(Stdio::from(file))
        .status()
        .map_err(|error| failed(error.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(failed(format!("tar exited with {status}")))
    }
}

/// Runs git in `dir` with no global or system configuration and a fixed
/// identity.
fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let email = ["fixture", "example.invalid"].join("@");
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", &email)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "git {} exited with {status}",
            args.join(" ")
        )))
    }
}

/// The digest of a tree as the recording tools compute it: sha256 over the
/// canonical JSON of the `[path, file digest]` pairs of every regular file,
/// symbolic links followed and broken ones skipped, `.git` and files whose
/// names end in `.lock` left out, sorted by path component.
///
/// # Errors
///
/// Returns the I/O error of a folder that cannot be listed or a file that
/// cannot be read.
pub fn tree_digest(root: &Path) -> io::Result<String> {
    let mut rows: Vec<(Vec<String>, String)> = Vec::new();
    let mut pending = vec![(root.to_path_buf(), Vec::<String>::new())];
    while let Some((folder, parts)) = pending.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let mut child = parts.clone();
            child.push(name.clone());
            if entry.file_type()?.is_dir() {
                if name != ".git" {
                    pending.push((path, child));
                }
            } else if !name.ends_with(".lock")
                && fs::metadata(&path).is_ok_and(|meta| meta.is_file())
            {
                rows.push((child, sha256::digest(&fs::read(&path)?)));
            }
        }
    }
    rows.sort();
    let pairs: Vec<[String; 2]> = rows
        .into_iter()
        .map(|(parts, digest)| [parts.join("/"), digest])
        .collect();
    let canonical = serde_json::to_vec(&pairs).map_err(io::Error::other)?;
    Ok(sha256::digest(&canonical))
}

fn display(path: &Path) -> Value {
    Value::from(path.display().to_string())
}

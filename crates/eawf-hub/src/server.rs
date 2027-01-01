//! The connection loop: accept, check the peer against the hub owner, then
//! answer newline-delimited JSON-RPC frames in order on each connection,
//! and write between answers the notification frames an operation such as
//! a subscription pushes.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
    ReadBuf,
};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::jsonrpc::{self, Failure, RpcError, Success, Version};
use crate::ops::{Call, Dispatch};
use crate::transport::{Listener, PeerIdentity};

/// How long the accept loop pauses after a failed accept, so a lasting
/// fault such as a full descriptor table does not spin a worker thread.
const ACCEPT_RETRY_PAUSE: Duration = Duration::from_millis(50);

/// The longest frame one connection reads, its line end not counted: 0.7.4's
/// cap, which a plan revision carrying hundreds of source atoms needs,
/// while still bounding what one connection buffers. Spec 23 names no
/// limit.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// How many server-pushed frames wait for one connection's writer before
/// the operation pushing them waits in turn.
const PUSH_QUEUE: usize = 64;

tokio::task_local! {
    /// The connection a request arrived on, for an operation that pushes
    /// notification frames after its answer: each item is one rendered
    /// frame without its line end, written in order after the answer.
    /// Unset when [`answer`] runs outside a connection.
    pub static PUSH: mpsc::Sender<String>;
}

/// The state every connection of one hub shares.
#[derive(Debug)]
pub struct Hub {
    /// The user the hub runs as; only connections of this user are served.
    pub owner: PeerIdentity,
    /// The handlers of the operations served.
    pub dispatch: Dispatch,
    /// The repositories recovered on request, with their writers and
    /// entity indexes.
    pub repos: Arc<crate::repo_state::Repos>,
    /// The only writer of the registry, which the `repo` and `workspace`
    /// operations run on.
    pub registry: crate::registry::RegistryTask,
    /// When the hub started serving, which `daemon.status` reports.
    pub started_at: std::time::SystemTime,
    /// The worker Runs the hub launches and supervises.
    pub workers: crate::worker::supervise::Workers,
    /// The admission queue every worker Run passes before its launch.
    pub scheduler: crate::scheduler::queue::Scheduler,
}

/// What [`Hub::new`] builds a hub from: one field per [`Hub`] field.
#[derive(Debug)]
pub struct HubParts {
    /// The user the hub runs as.
    pub owner: PeerIdentity,
    /// The handlers of the operations served.
    pub dispatch: Dispatch,
    /// The repositories recovered on request.
    pub repos: Arc<crate::repo_state::Repos>,
    /// The only writer of the registry.
    pub registry: crate::registry::RegistryTask,
    /// When the hub started serving.
    pub started_at: std::time::SystemTime,
    /// The worker Runs.
    pub workers: crate::worker::supervise::Workers,
    /// The admission queue.
    pub scheduler: crate::scheduler::queue::Scheduler,
}

impl HubParts {
    /// The parts of a hub run by `owner` over `repos` and `registry`, with
    /// every other field at its default: every operation of
    /// [`crate::ops::TABLES`] served, started now, the workers of the
    /// registry's instance, and an empty admission queue reading this machine's
    /// available memory.
    ///
    /// The workers belong to an operator who is signed in nowhere: their home
    /// and settings lie in the hub home, and of the environment they have the
    /// `PATH` alone. A hub for the operator this process runs as states
    /// [`crate::worker::supervise::Workers::host`] itself.
    #[must_use]
    pub fn new(
        owner: PeerIdentity,
        repos: Arc<crate::repo_state::Repos>,
        registry: crate::registry::RegistryTask,
    ) -> Self {
        let identity = registry.identity();
        let nobody = eawf_layout::User {
            system: eawf_layout::System::host(),
            env: [("EAWF_HOME", &identity.hub_home)].into_iter().collect(),
            home: identity.hub_home.join("operator"),
        };
        let env = std::env::var_os("PATH").map(|path| ("PATH".into(), path));
        let env = env.into_iter().collect();
        Self {
            owner,
            dispatch: Dispatch::new(&crate::ops::TABLES),
            workers: crate::worker::supervise::Workers::new(identity, &nobody, env),
            scheduler: crate::scheduler::queue::Scheduler::new(
                eawf_platform::memory::available_bytes,
            ),
            repos,
            registry,
            started_at: std::time::SystemTime::now(),
        }
    }
}

impl Hub {
    /// Builds a hub from `parts`, the one place a [`Hub`] is assembled.
    #[must_use]
    pub fn new(parts: HubParts) -> Self {
        let HubParts {
            owner,
            dispatch,
            repos,
            registry,
            started_at,
            workers,
            scheduler,
        } = parts;
        Self {
            owner,
            dispatch,
            repos,
            registry,
            started_at,
            workers,
            scheduler,
        }
    }
}

/// Serves `listener` until the returned future is dropped: each accepted
/// connection runs on its own task.
pub async fn serve<L: Listener>(mut listener: L, hub: Arc<Hub>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                tokio::spawn(connection(stream, peer, Arc::clone(&hub)));
            }
            Err(error) => {
                tracing::warn!(%error, "accept failed");
                tokio::time::sleep(ACCEPT_RETRY_PAUSE).await;
            }
        }
    }
}

/// Serves `listener` until the hub is idle, then drains every repository
/// so each queued mutation is committed and answered before the hub
/// exits. The hub is idle once no connection has been open and no worker
/// Run has been live for `idle_exit`; a request or a subscription lives
/// on a connection, so either keeps the hub up, and so does a Run the hub
/// supervises, whose ending only the hub writes. Connections accepted
/// before the exit run on, but no new one is accepted during the drain.
pub async fn serve_until_idle<L: Listener>(listener: L, hub: Arc<Hub>, idle_exit: Duration) {
    let activity = Activity::new();
    let counted = Counted {
        listener,
        activity: Arc::clone(&activity),
    };
    let runs = hub.workers.live_runs();
    tokio::select! {
        () = serve(counted, Arc::clone(&hub)) => {}
        () = activity.idle(idle_exit, runs) => {}
    }
    tracing::info!(idle_for = ?idle_exit, "idle: draining before exit");
    hub.repos.drain().await;
}

/// A listener whose connections count in `activity` while they are open.
struct Counted<L> {
    listener: L,
    activity: Arc<Activity>,
}

impl<L: Listener> Listener for Counted<L> {
    type Stream = CountedStream<L::Stream>;

    async fn accept(&mut self) -> io::Result<(Self::Stream, PeerIdentity)> {
        let (stream, peer) = self.listener.accept().await?;
        let visit = self.activity.enter();
        Ok((
            CountedStream {
                stream,
                _visit: visit,
            },
            peer,
        ))
    }
}

/// An accepted stream, counted as an open connection until it drops.
struct CountedStream<S> {
    stream: S,
    _visit: Visit,
}

impl<S: AsyncRead + Unpin> AsyncRead for CountedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CountedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// The open connections of a hub, and when the count last fell to zero.
#[derive(Debug)]
struct Activity(watch::Sender<Live>);

/// One reading of [`Activity`].
#[derive(Debug, Clone, Copy)]
struct Live {
    connections: usize,
    /// When the last connection closed, or the hub started serving.
    quiet_since: Instant,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self(watch::Sender::new(Live {
            connections: 0,
            quiet_since: Instant::now(),
        })))
    }

    /// Counts one more open connection until the returned guard drops.
    fn enter(self: &Arc<Self>) -> Visit {
        self.0.send_modify(|live| live.connections += 1);
        Visit(Arc::clone(self))
    }

    /// Returns once no connection has been open and `runs`, the number of
    /// live worker Runs, has been zero for `window`.
    async fn idle(&self, window: Duration, mut runs: watch::Receiver<usize>) {
        let mut live = self.0.subscribe();
        // When the number of live Runs last changed, or the hub started
        // serving: a Run that just ended starts the window again.
        let mut runs_since = Instant::now();
        loop {
            let now = *live.borrow_and_update();
            let running = *runs.borrow_and_update();
            if now.connections > 0 || running > 0 {
                // Both senders live as long as the hub, so this wait ends
                // only by a change.
                tokio::select! {
                    _ = live.changed() => {}
                    _ = runs.changed() => runs_since = Instant::now(),
                }
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep_until(now.quiet_since.max(runs_since) + window) => {
                    if !live.has_changed().unwrap_or(true) && !runs.has_changed().unwrap_or(true) {
                        return;
                    }
                }
                _ = live.changed() => {}
                _ = runs.changed() => runs_since = Instant::now(),
            }
        }
    }
}

/// One open connection, counted in its hub's [`Activity`] until dropped.
#[derive(Debug)]
struct Visit(Arc<Activity>);

impl Drop for Visit {
    fn drop(&mut self) {
        self.0.0.send_modify(|live| {
            live.connections -= 1;
            if live.connections == 0 {
                live.quiet_since = Instant::now();
            }
        });
    }
}

/// Refuses a peer that is not the hub owner. The Unix socket and the
/// Windows pipe both end here, so the rule is written once.
///
/// # Errors
///
/// Returns [`RpcError::Unauthorized`] naming both identities when they
/// differ.
pub fn authorize(peer: &PeerIdentity, owner: &PeerIdentity) -> Result<(), RpcError> {
    if peer == owner {
        Ok(())
    } else {
        Err(RpcError::Unauthorized {
            peer: peer.clone(),
            owner: owner.clone(),
        })
    }
}

/// Answers the frames of one connection until the client closes it. A peer of another user gets one
/// -32000 answer and the connection closes, and so does a frame longer
/// than [`MAX_FRAME_BYTES`], with -32600.
async fn connection<S>(stream: S, peer: PeerIdentity, hub: Arc<Hub>)
where
    S: tokio::io::AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    if let Err(refusal) = authorize(&peer, &hub.owner) {
        tracing::warn!(%peer, "refused a connection of another user");
        let _ = write_line(&mut write, &render(&Failure::new(None, &refusal))).await;
        return;
    }
    let mut reader = BufReader::new(read);
    let mut frame = Vec::new();
    let (push, mut pushed) = mpsc::channel(PUSH_QUEUE);
    loop {
        // A read cut short by a pushed frame keeps its bytes in `frame`
        // and the next read goes on from there.
        let mut limited = (&mut reader).take(frame_room(&frame));
        tokio::select! {
            read = limited.read_until(b'\n', &mut frame) => {
                match read {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(error) => {
                        tracing::debug!(%error, "connection read failed");
                        return;
                    }
                }
                if overflowed(&frame) {
                    let refusal = RpcError::InvalidRequest(format!(
                        "frame longer than {MAX_FRAME_BYTES} bytes"
                    ));
                    tracing::warn!("refused an oversized frame");
                    let _ = write_line(&mut write, &render(&Failure::new(None, &refusal))).await;
                    return;
                }
                if pending_crlf(&frame) {
                    // The read stopped at its room, one byte short of the
                    // `\n`; the next read takes it.
                    continue;
                }
                // The answer is written before this loop takes a pushed
                // frame, so frames an operation queued follow its answer.
                let answered = PUSH
                    .scope(push.clone(), answer(&hub, trim_line_end(&frame)))
                    .await;
                frame.clear();
                if let Some(answer) = answered
                    && write_line(&mut write, &answer).await.is_err()
                {
                    return;
                }
            }
            Some(line) = pushed.recv() => {
                if write_line(&mut write, &line).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Answers one frame, without its line end. Returns `None` for a
/// notification, which JSON-RPC answers with nothing.
pub async fn answer(hub: &Arc<Hub>, frame: &[u8]) -> Option<String> {
    let request = match jsonrpc::parse(frame) {
        Ok(request) => request,
        Err(failure) => return Some(render(&failure)),
    };
    let method = request.method.clone();
    let id = request.id.clone();
    let call = Call {
        hub: Arc::clone(hub),
        params: request.params_value(),
    };
    let outcome = hub.dispatch.call(&method, call).await;
    let id = id?;
    Some(match outcome {
        Ok(result) => render(&Success {
            jsonrpc: Version::V2,
            id,
            result,
        }),
        Err(error) => render(&Failure::new(id, &error)),
    })
}

/// Renders an answer as one line of JSON. Rendering cannot fail: an answer
/// holds only JSON values, whose maps are keyed by strings.
fn render<T: serde::Serialize>(answer: &T) -> String {
    serde_json::to_string(answer).unwrap_or_default()
}

/// The bytes a read may add to `frame`: up to one past the cap, room for a
/// frame at the cap and its `\n`, and one more when that last byte is the
/// `\r` of a `\r\n`. A frame that fills its room without a `\n` is too
/// long, seen at once rather than after a wait for more bytes.
fn frame_room(frame: &[u8]) -> u64 {
    let room = if pending_crlf(frame) {
        1
    } else {
        (MAX_FRAME_BYTES + 1).saturating_sub(frame.len())
    };
    u64::try_from(room).unwrap_or(u64::MAX)
}

/// Whether `frame` holds a whole frame at the cap followed by a `\r`,
/// which only a `\n` may follow.
fn pending_crlf(frame: &[u8]) -> bool {
    frame.len() == MAX_FRAME_BYTES + 1 && frame.ends_with(b"\r")
}

/// Whether `frame`, as read so far, is longer than [`MAX_FRAME_BYTES`]
/// without its line end.
fn overflowed(frame: &[u8]) -> bool {
    frame.len() > MAX_FRAME_BYTES && !frame.ends_with(b"\n") && !pending_crlf(frame)
}

/// Strips one trailing `\n` or `\r\n`.
fn trim_line_end(frame: &[u8]) -> &[u8] {
    let frame = frame.strip_suffix(b"\n").unwrap_or(frame);
    frame.strip_suffix(b"\r").unwrap_or(frame)
}

/// Writes `line` and a newline, then flushes.
async fn write_line<W: AsyncWrite + Unpin>(write: &mut W, line: &str) -> io::Result<()> {
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;

    use eawf_layout::Instance;
    use eawf_store::record::WriterInfo;
    use serde_json::{Value, json};

    use super::{Hub, HubParts, answer};
    use crate::registry::{Identity, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::transport::PeerIdentity;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_new_serves_ping_with_default_parts() -> Result<(), Box<dyn Error>> {
        let home = tempfile::tempdir()?;
        let instance = Instance::parse("test-server")?;
        let repos = Repos::new(Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        }));
        let registry = RegistryTask::load(Identity::running(instance, home.path().to_path_buf()));
        let hub = Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            repos,
            registry,
        )));
        // Nothing of the user who runs the tests, so no login of theirs.
        let workers = &hub.workers;
        for place in [
            &workers.operator_home,
            &workers.user_config,
            &workers.claude_token,
        ] {
            assert!(place.starts_with(home.path()), "{}", place.display());
        }
        assert!(workers.env.keys().all(|name| name == "PATH"));

        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "daemon.ping", "params": {}});
        let line = answer(&hub, ping.to_string().as_bytes())
            .await
            .ok_or("ping got no answer")?;
        let reply: Value = serde_json::from_str(&line)?;
        assert_eq!(reply["id"], json!(1));
        assert!(reply.get("error").is_none(), "ping refused: {line}");
        assert!(reply["result"].is_object(), "ping answered {line}");
        Ok(())
    }

    /// A listener no client ever reaches, so the hub's only activity is its
    /// Runs.
    #[cfg(target_os = "linux")]
    struct Unreached;

    #[cfg(target_os = "linux")]
    impl crate::transport::Listener for Unreached {
        type Stream = tokio::io::DuplexStream;

        async fn accept(&mut self) -> std::io::Result<(Self::Stream, PeerIdentity)> {
            std::future::pending().await
        }
    }

    // The fake worker's Runs launch with the jail off, on Linux only.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_until_idle_stays_up_while_a_run_is_live_and_exits_idle_exit_after_it_ends()
    -> Result<(), Box<dyn Error>> {
        use std::time::Duration;

        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, scenario};

        let idle_exit = Duration::from_millis(500);
        let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        let served = tokio::spawn(super::serve_until_idle(
            Unreached,
            Arc::clone(&fixture.hub),
            idle_exit,
        ));

        tokio::time::sleep(idle_exit * 4).await;
        assert!(!served.is_finished(), "a live Run keeps the hub serving");

        let cancel = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        let ended = tokio::time::Instant::now();
        tokio::time::sleep(idle_exit / 2).await;
        assert!(
            !served.is_finished(),
            "the hub waits idle_exit after the Run ends"
        );
        tokio::time::timeout(Duration::from_secs(10), served).await??;
        assert!(
            ended.elapsed() >= idle_exit,
            "the hub exits after idle_exit"
        );
        Ok(())
    }
}

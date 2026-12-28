//! Starting a Run's MXC container: the hub's session is decided first, then
//! the container starts with live stdio pipes and goes into a job object
//! holding the Run's memory and process limits.
//!
//! The order and the job plan are plain code over [`Host`], so they build
//! and are tested on every platform; the Windows calls behind it answer
//! through `eawf-platform` and the MXC SDK.

use std::process::{Child, Command};

#[cfg(windows)]
use super::probe::{Exited, MxcProbe};
#[cfg(windows)]
use super::request::UiPolicy;
use super::request::{ContainerRequest, RequestError};
use super::session::{self, WindowStation};
use crate::{Backend, LaunchError};

/// The limits of the job object around one Run's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobPlan {
    /// The memory the container's processes together commit, builds and
    /// tests included: the job's `JobMemoryLimit`.
    pub memory_max_bytes: u64,
    /// The most processes the container runs at once: the job's
    /// `ActiveProcessLimit`.
    pub active_processes: u32,
}

/// The job plan of every Run: 4 GiB and 1,024 processes, the envelope the
/// Linux scope holds a Run to.
pub const JOB_PLAN: JobPlan = JobPlan {
    memory_max_bytes: 4 << 30,
    active_processes: 1024,
};

/// A limit the jail could not put on a started Run. The hub writes it to
/// the Run's log as one `known_limit` row and the Run goes on, so the gap
/// is disclosed rather than failing the Run or passing unseen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownLimit {
    /// The job object with the plan's limits did not apply, so admission
    /// by free memory is the Run's only bound.
    JobLimits {
        /// The limits that do not hold.
        plan: JobPlan,
        /// The operating system's error.
        reason: String,
    },
}

impl KnownLimit {
    /// Returns the text of the Run's `known_limit` row, which starts with
    /// the limit's number in the documentation.
    #[must_use]
    pub fn message(&self) -> String {
        let Self::JobLimits { plan, reason } = self;
        format!(
            "known_limit L-1: the job limits of {} MiB and {} processes did not apply: {reason}; admission by free memory is the Run's only bound",
            plan.memory_max_bytes >> 20,
            plan.active_processes,
        )
    }
}

/// Why no container started. Neither leaves a process or a container.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    /// A path the request names was gone, so the same start with a new
    /// request may work.
    #[error("{0}")]
    PathGone(String),
    /// Any other cause, which a new request does not change.
    #[error("{0}")]
    Refused(String),
}

/// The Windows calls one container start makes. The Windows caller answers
/// through `eawf-platform` and the MXC SDK; a test answers with a stub.
pub trait Host {
    /// A started container's process, with its stdio pipes and its kill.
    type Process;

    /// Reads the hub's own window station.
    fn window_station(&self) -> WindowStation;

    /// Returns whether `path` exists on this host; a path whose state
    /// cannot be read counts as existing.
    fn exists(&self, path: &str) -> bool;

    /// Starts the container `request` describes, with live stdio pipes.
    ///
    /// # Errors
    ///
    /// Returns [`StartError`] with the SDK's error text when no container
    /// starts.
    fn start(&self, request: &ContainerRequest) -> Result<Self::Process, StartError>;

    /// Puts `process` in a new job object holding `plan`'s limits.
    ///
    /// # Errors
    ///
    /// Returns the operating system's error text when the job does not
    /// apply.
    fn contain(&self, process: &Self::Process, plan: &JobPlan) -> Result<(), String>;
}

/// A started container and the limit that does not hold on it, if any.
#[derive(Debug)]
pub struct Started<P> {
    /// The container's process.
    pub process: P,
    /// The job limits that did not apply, for the Run's log.
    pub known_limit: Option<KnownLimit>,
}

/// Starts a Run's container through `host`: the hub's window station is
/// read and decided by [`session::admit`] before any container start, then
/// the request `render` returns is fitted to the host by
/// [`ContainerRequest::on_host`], and the container starts from it and goes
/// into a job holding `plan`.
///
/// `render` lists the host's folders anew at each call. A file may vanish
/// between that listing and the start, so a start that fails on a path that
/// is gone is made once more from a new request, which also denies whatever
/// the first one denied. The first left no process behind.
///
/// Returns the started container. A job that does not apply leaves the
/// container running and is returned as [`KnownLimit::JobLimits`], which
/// the Run's log records.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when the window station refuses
/// the Run, a request does not render or does not fit the host, and then no
/// container starts, or when the SDK starts no container.
pub fn start<H: Host>(
    host: &H,
    render: impl Fn() -> Result<ContainerRequest, RequestError>,
    plan: JobPlan,
) -> Result<Started<H::Process>, LaunchError> {
    session::admit(&host.window_station())?;
    let unavailable = |reason: String| LaunchError::JailUnavailable {
        backend: Backend::Mxc,
        reason,
    };
    let render = || render().map_err(|error| unavailable(error.to_string()));
    let request = render()?;
    let denied = request.filesystem.denied_paths.clone();
    let process = match start_once(host, request) {
        Err(StartError::PathGone(_)) => {
            let mut request = render()?;
            request.deny_also(denied);
            start_once(host, request)
        }
        started => started,
    }
    .map_err(|error| unavailable(error.to_string()))?;
    let known_limit = host
        .contain(&process, &plan)
        .err()
        .map(|reason| KnownLimit::JobLimits { plan, reason });
    Ok(Started {
        process,
        known_limit,
    })
}

/// Fits `request` to `host` and starts its container.
fn start_once<H: Host>(host: &H, request: ContainerRequest) -> Result<H::Process, StartError> {
    let request = request.on_host(|path| host.exists(path)).map_err(|error| {
        let reason = format!("the MXC container request does not fit this host: {error}");
        if matches!(error, RequestError::Missing { .. }) {
            StartError::PathGone(reason)
        } else {
            StartError::Refused(reason)
        }
    })?;
    let reason = |error: String| format!("the MXC container did not start: {error}");
    host.start(&request).map_err(|error| match error {
        StartError::PathGone(error) => StartError::PathGone(reason(error)),
        StartError::Refused(error) => StartError::Refused(reason(error)),
    })
}

/// Starts `command` inside an MXC ProcessContainer.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`]: on Windows naming the fix
/// when the hub's window station is not interactive; otherwise because an
/// MXC container starts from a rendered [`ContainerRequest`] through
/// [`start`], never from a bare command, so no process starts.
pub fn launch(_command: &Command) -> Result<Child, LaunchError> {
    #[cfg(windows)]
    session::admit(&hub_station())?;
    Err(LaunchError::JailUnavailable {
        backend: Backend::Mxc,
        reason: "an MXC container starts from a rendered container request, not from a command"
            .to_owned(),
    })
}

/// Reads the hub's window station through the platform call.
#[cfg(windows)]
fn hub_station() -> WindowStation {
    match eawf_platform::windows::session::window_station_interactive() {
        Ok(true) => WindowStation::Interactive,
        Ok(false) => WindowStation::NotInteractive,
        Err(error) => WindowStation::Unread(error.to_string()),
    }
}

/// The Windows [`Host`]: the platform crate reads the window station and
/// builds the job object, and the MXC SDK starts the container, whose
/// `kill` ends the whole process tree through the SDK's own job.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Mxc;

#[cfg(windows)]
impl Host for Mxc {
    type Process = mxc_sdk::v1::MxcProcess;

    fn window_station(&self) -> WindowStation {
        hub_station()
    }

    fn exists(&self, path: &str) -> bool {
        !matches!(
            std::fs::symlink_metadata(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    }

    fn start(&self, request: &ContainerRequest) -> Result<Self::Process, StartError> {
        let options = mxc_sdk::v1::SpawnOptions {
            telemetry: Some(mxc_sdk::v1::TelemetryConfig {
                enabled: Some(false),
            }),
        };
        let request = sdk::request(request).map_err(StartError::Refused)?;
        mxc_sdk::v1::spawn(request, options).map_err(|error| {
            start_error(
                error.operation.as_deref(),
                error.native_code.as_deref(),
                error.to_string(),
            )
        })
    }

    fn contain(&self, process: &Self::Process, plan: &JobPlan) -> Result<(), String> {
        eawf_platform::windows::job::limit(
            process.id(),
            plan.memory_max_bytes,
            plan.active_processes,
        )
        .map_err(|error| error.to_string())
    }
}

/// Returns the SDK's start failure `text`, whose failed Windows call is
/// `operation` with the status `native_code`.
///
/// Windows looks up every path of a request in the one call that makes the
/// container's security environment, and its status says that a path is gone,
/// not which. The process is made after that call, so none has started. The
/// same status of any other call is about something else, such as the program.
#[cfg(any(windows, test))]
fn start_error(operation: Option<&str>, native_code: Option<&str>, text: String) -> StartError {
    // ERROR_FILE_NOT_FOUND and ERROR_PATH_NOT_FOUND.
    let gone = matches!(native_code, Some("0x80070002" | "0x80070003"));
    if gone && operation == Some("CreateProcessSecurityEnvironment") {
        StartError::PathGone(text)
    } else {
        StartError::Refused(text)
    }
}

/// How long the backend probe's container may run. A first container on a
/// cold machine takes seconds; the program in it ends at once. A dispatch
/// waits for it, and its client waits 30 s for the answer.
#[cfg(windows)]
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(25);

#[cfg(windows)]
impl MxcProbe for Mxc {
    fn build(&self) -> String {
        let mut ver = eawf_layout::process::command("cmd.exe");
        ver.args(["/d", "/c", "ver"]);
        ver.output()
            .ok()
            .and_then(|output| build_of(&String::from_utf8_lossy(&output.stdout)))
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn base_container_api_present(&self) -> bool {
        mxc_sdk::v1::probe(None).is_ok_and(|output| output.probes.base_container_api_present)
    }

    fn system_drive(&self) -> char {
        // The variable starts with the drive, as in `C:\Windows`.
        std::env::var("SYSTEMROOT")
            .ok()
            .and_then(|root| root.chars().next())
            .map_or('C', |drive| drive.to_ascii_uppercase())
    }

    fn run_container(
        &self,
        command_line: &str,
        readonly: &[&str],
        ui: &UiPolicy,
    ) -> Result<Exited, String> {
        use mxc_sdk::v1::WaitResult;

        // Windows programs do not load without it, and it holds no secret.
        let system_root = std::env::var("SYSTEMROOT").map_err(|error| error.to_string())?;
        let readonly: Vec<String> = readonly.iter().map(|path| folder_grant(path)).collect();
        let request = sdk::probe(command_line, &readonly, &system_root, ui)?;
        let options = mxc_sdk::v1::RunOptions {
            telemetry: Some(mxc_sdk::v1::TelemetryConfig {
                enabled: Some(false),
            }),
        };
        let ran = mxc_sdk::v1::run(request, options).map_err(|error| error.to_string())?;
        match ran.outcome {
            WaitResult::Exited(code) => Ok(Exited {
                code,
                stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
            }),
            WaitResult::TimedOut => Err(format!(
                "it did not exit within {} seconds",
                PROBE_WAIT.as_secs()
            )),
        }
    }
}

/// Returns `folder` as a filesystem policy names it: a bare drive such as
/// `C:` names the drive's current folder, so it becomes the drive's root.
#[cfg(any(windows, test))]
fn folder_grant(folder: &str) -> String {
    if folder.ends_with(':') {
        format!("{folder}\\")
    } else {
        folder.to_owned()
    }
}

/// Returns the build number in what `ver` printed, such as
/// `10.0.26100.9278`; the words around it follow the system's language.
#[cfg(any(windows, test))]
fn build_of(ver: &str) -> Option<String> {
    ver.split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|word| word.matches('.').count() >= 2)
        .map(str::to_owned)
}

/// The rendered request in the SDK's types.
#[cfg(windows)]
mod sdk {
    use mxc_sdk::v1::configs::{
        ProcessContainerConfig, ProcessContainerSystemSettings, ProcessContainerUi,
        ProcessContainerUiIsolation,
    };
    use mxc_sdk::v1::policy::{
        ClipboardPolicy, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
        NetworkIngressPolicy, NetworkPolicy, NetworkRuntimeConfig, UiPolicy,
    };

    use super::PROBE_WAIT;
    use crate::windows::request::{self, ContainerRequest};

    /// Returns the backend probe's container: it runs `command_line` under
    /// `ui` in the first folder of `readonly`, its only granted paths, with
    /// no network for at most [`PROBE_WAIT`]. Its environment is
    /// `SYSTEMROOT`, set to
    /// `system_root`, and `LOCALAPPDATA`, which ProcessContainer needs to be
    /// set, to whatever value.
    ///
    /// # Errors
    ///
    /// Returns the field and value when a UI word has no SDK value, or that
    /// `readonly` is empty.
    pub(super) fn probe(
        command_line: &str,
        readonly: &[String],
        system_root: &str,
        ui: &request::UiPolicy,
    ) -> Result<mxc_sdk::v1::ContainerRequest, String> {
        let mut sdk = mxc_sdk::v1::ContainerRequest::new(command_line);
        let folder = readonly
            .first()
            .ok_or("the probe container has no folder")?;
        sdk.working_directory = Some(folder.clone());
        sdk.environment = Some(vec![
            ("SYSTEMROOT".to_owned(), system_root.to_owned()),
            ("LOCALAPPDATA".to_owned(), folder.clone()),
        ]);
        sdk.inherit_default_environment = Some(false);
        sdk.filesystem = Some(FilesystemPolicy {
            readwrite_paths: Vec::new(),
            readonly_paths: readonly.to_vec(),
            denied_paths: Vec::new(),
            clear_policy_on_exit: None,
        });
        sdk.network = Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(NetworkAction::Deny),
            }),
            runtime_config: None,
        });
        sdk.timeout_ms = u32::try_from(PROBE_WAIT.as_millis()).ok();
        set_ui(&mut sdk, ui)?;
        Ok(sdk)
    }

    /// Puts the UI policy `ui` on `sdk`, with the ProcessContainer backend
    /// named outright so no other backend can be picked.
    fn set_ui(
        sdk: &mut mxc_sdk::v1::ContainerRequest,
        ui: &request::UiPolicy,
    ) -> Result<(), String> {
        let mut container_ui = ProcessContainerUi::default();
        container_ui.isolation = isolation(ui.isolation)?;
        container_ui.desktop_system_control = ui.desktop_system_control;
        container_ui.system_settings = system_settings(ui.system_settings)?;
        container_ui.ime = ui.ime;
        let mut config = ProcessContainerConfig::default();
        config.ui = Some(container_ui);
        sdk.ui = Some(UiPolicy {
            disable: ui.disable,
            clipboard: clipboard(ui.clipboard)?,
            allow_input_injection: ui.injection,
        });
        sdk.containment = Containment::ProcessContainer(config);
        Ok(())
    }

    /// Maps `rendered` onto the SDK's request, with the rendered
    /// environment as the whole environment.
    ///
    /// # Errors
    ///
    /// Returns the field and value when a rendered UI or network word has
    /// no SDK value.
    pub(super) fn request(
        rendered: &ContainerRequest,
    ) -> Result<mxc_sdk::v1::ContainerRequest, String> {
        let network = &rendered.network;
        let mut sdk = mxc_sdk::v1::ContainerRequest::new(rendered.process.command_line.clone());
        sdk.working_directory = Some(rendered.process.cwd.clone());
        sdk.environment = Some(
            rendered
                .process
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        );
        sdk.inherit_default_environment = Some(false);
        sdk.filesystem = Some(FilesystemPolicy {
            readwrite_paths: rendered.filesystem.readwrite_paths.clone(),
            readonly_paths: rendered.filesystem.readonly_paths.clone(),
            denied_paths: rendered.filesystem.denied_paths.clone(),
            clear_policy_on_exit: None,
        });
        sdk.network = Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(action("network.egress.default", network.egress.default)?),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(action("network.ingress.default", network.ingress.default)?),
                host_loopback: Some(action(
                    "network.ingress.hostLoopback",
                    network.ingress.host_loopback,
                )?),
            }),
            runtime_config: Some(NetworkRuntimeConfig {
                network_proxy: Some(network.runtime_config.network_proxy.clone()),
            }),
        });
        set_ui(&mut sdk, &rendered.ui)?;
        Ok(sdk)
    }

    fn unmapped(field: &str, value: &str) -> String {
        format!("the rendered {field} {value:?} has no MXC SDK value")
    }

    fn action(field: &str, value: &str) -> Result<NetworkAction, String> {
        match value {
            "allow" => Ok(NetworkAction::Allow),
            "deny" => Ok(NetworkAction::Deny),
            other => Err(unmapped(field, other)),
        }
    }

    fn clipboard(value: &str) -> Result<ClipboardPolicy, String> {
        match value {
            "none" => Ok(ClipboardPolicy::None),
            "read" => Ok(ClipboardPolicy::Read),
            "write" => Ok(ClipboardPolicy::Write),
            "all" => Ok(ClipboardPolicy::All),
            other => Err(unmapped("ui.clipboard", other)),
        }
    }

    fn isolation(value: &str) -> Result<ProcessContainerUiIsolation, String> {
        match value {
            "desktop" => Ok(ProcessContainerUiIsolation::Desktop),
            "handles" => Ok(ProcessContainerUiIsolation::Handles),
            "atoms" => Ok(ProcessContainerUiIsolation::Atoms),
            "container" => Ok(ProcessContainerUiIsolation::Container),
            other => Err(unmapped("ui.isolation", other)),
        }
    }

    fn system_settings(value: &str) -> Result<ProcessContainerSystemSettings, String> {
        match value {
            "none" => Ok(ProcessContainerSystemSettings::None),
            "parameters" => Ok(ProcessContainerSystemSettings::Parameters),
            "display" => Ok(ProcessContainerSystemSettings::Display),
            "all" => Ok(ProcessContainerSystemSettings::All),
            other => Err(unmapped("ui.systemSettings", other)),
        }
    }

    #[cfg(test)]
    mod tests {
        use mxc_sdk::v1::configs::{ProcessContainerSystemSettings, ProcessContainerUiIsolation};
        use mxc_sdk::v1::policy::{ClipboardPolicy, Containment, NetworkAction};

        use super::{probe, request};
        use crate::windows::request::UI_POLICY;
        use crate::windows::spawn::tests::rendered;

        #[test]
        fn windows_backend_probe_container_has_its_folders_no_network_and_a_time_limit()
        -> Result<(), String> {
            let folders = [r"C:\eawf", r"D:\ABC\.git"].map(str::to_owned);
            let sdk = probe("eawfd", &folders, r"C:\Windows", &UI_POLICY)?;
            assert_eq!(sdk.working_directory.as_deref(), Some(r"C:\eawf"));
            let filesystem = sdk.filesystem.ok_or("no filesystem")?;
            assert_eq!(filesystem.readonly_paths, folders);
            assert!(filesystem.readwrite_paths.is_empty());
            let network = sdk.network.ok_or("no network")?;
            let ingress = network.ingress.ok_or("no ingress")?;
            for action in [
                network.egress.and_then(|egress| egress.default),
                ingress.default,
                ingress.host_loopback,
            ] {
                assert_eq!(action, Some(NetworkAction::Deny));
            }
            assert!(network.runtime_config.is_none());
            assert_eq!(sdk.inherit_default_environment, Some(false));
            let names: Vec<String> = sdk
                .environment
                .ok_or("no environment")?
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert_eq!(names, ["SYSTEMROOT", "LOCALAPPDATA"]);
            assert_eq!(sdk.timeout_ms, Some(25_000));
            assert!(matches!(sdk.containment, Containment::ProcessContainer(_)));
            Ok(())
        }

        #[test]
        fn windows_spawn_maps_every_rendered_field_onto_the_sdk_request() -> Result<(), String> {
            let rendered = rendered();
            let sdk = request(&rendered)?;
            assert_eq!(sdk.command, rendered.process.command_line);
            assert_eq!(sdk.working_directory.as_deref(), Some(r"C:\repo"));
            assert_eq!(sdk.inherit_default_environment, Some(false));
            assert_eq!(
                sdk.environment,
                Some(vec![("TEMP".to_owned(), r"C:\tmp".to_owned())])
            );
            let filesystem = sdk.filesystem.ok_or("no filesystem")?;
            assert_eq!(filesystem.readwrite_paths, [r"C:\repo"]);
            let network = sdk.network.ok_or("no network")?;
            assert_eq!(
                network.egress.and_then(|egress| egress.default),
                Some(NetworkAction::Deny)
            );
            let ingress = network.ingress.ok_or("no ingress")?;
            assert_eq!(ingress.default, Some(NetworkAction::Allow));
            assert_eq!(ingress.host_loopback, Some(NetworkAction::Allow));
            assert_eq!(
                network
                    .runtime_config
                    .and_then(|config| config.network_proxy),
                Some("http://127.0.0.1:9".to_owned())
            );
            let ui = sdk.ui.ok_or("no ui")?;
            assert!(!ui.disable);
            assert_eq!(ui.clipboard, ClipboardPolicy::None);
            assert!(!ui.allow_input_injection);
            let Containment::ProcessContainer(config) = sdk.containment else {
                return Err("not ProcessContainer".to_owned());
            };
            let container_ui = config.ui.ok_or("no container ui")?;
            assert_eq!(container_ui.isolation, ProcessContainerUiIsolation::Desktop);
            assert_eq!(
                container_ui.system_settings,
                ProcessContainerSystemSettings::None
            );
            assert!(!container_ui.desktop_system_control);
            assert!(!container_ui.ime);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::{
        Host, JOB_PLAN, JobPlan, KnownLimit, StartError, Started, build_of, folder_grant, start,
        start_error,
    };
    use crate::windows::request::{
        ContainerRequest, Direction, Filesystem, Ingress, Network, Process, RequestError,
        RuntimeConfig, UI_POLICY,
    };
    use crate::windows::session::WindowStation;
    use crate::{Backend, LaunchError};

    /// The process id the stub's container gets.
    const PID: u32 = 4242;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Start(String),
        Contain(u32, JobPlan),
    }

    /// A host answering from fixed values and recording each call after
    /// the station reading.
    struct Stub {
        station: WindowStation,
        missing: Vec<&'static str>,
        start: Result<u32, StartError>,
        /// How often `start` fails on a path that is gone before it answers
        /// `start`.
        gone: Cell<usize>,
        contain: Result<(), String>,
        calls: RefCell<Vec<Call>>,
        started: RefCell<Vec<ContainerRequest>>,
    }

    impl Stub {
        fn new(station: WindowStation) -> Self {
            Self {
                station,
                missing: Vec::new(),
                start: Ok(PID),
                gone: Cell::new(0),
                contain: Ok(()),
                calls: RefCell::new(Vec::new()),
                started: RefCell::new(Vec::new()),
            }
        }
    }

    impl Host for Stub {
        type Process = u32;

        fn window_station(&self) -> WindowStation {
            self.station.clone()
        }

        fn exists(&self, path: &str) -> bool {
            !self.missing.contains(&path)
        }

        fn start(&self, request: &ContainerRequest) -> Result<u32, StartError> {
            self.calls
                .borrow_mut()
                .push(Call::Start(request.process.command_line.clone()));
            self.started.borrow_mut().push(request.clone());
            if let Some(left) = self.gone.get().checked_sub(1) {
                self.gone.set(left);
                return Err(StartError::PathGone("a path is gone".to_owned()));
            }
            self.start.clone()
        }

        fn contain(&self, process: &u32, plan: &JobPlan) -> Result<(), String> {
            self.calls.borrow_mut().push(Call::Contain(*process, *plan));
            self.contain.clone()
        }
    }

    /// A rendered request of one Run.
    pub(super) fn rendered() -> ContainerRequest {
        ContainerRequest {
            process: Process {
                command_line: r"C:\node\node.exe worker.js".to_owned(),
                cwd: r"C:\repo".to_owned(),
                env: BTreeMap::from([("TEMP".to_owned(), r"C:\tmp".to_owned())]),
            },
            filesystem: Filesystem {
                readwrite_paths: vec![r"C:\repo".to_owned()],
                readonly_paths: Vec::new(),
                denied_paths: Vec::new(),
                checkout_entries: Vec::new(),
            },
            network: Network {
                egress: Direction { default: "deny" },
                ingress: Ingress {
                    default: "allow",
                    host_loopback: "allow",
                },
                runtime_config: RuntimeConfig {
                    network_proxy: "http://127.0.0.1:9".to_owned(),
                },
            },
            ui: UI_POLICY,
        }
    }

    fn started(stub: &Stub, plan: JobPlan) -> Result<Started<u32>, String> {
        start(stub, || Ok(rendered()), plan).map_err(|error| error.to_string())
    }

    #[test]
    fn windows_session_refusal_starts_no_container_on_a_non_interactive_station() {
        for station in [
            WindowStation::NotInteractive,
            WindowStation::Unread("Access is denied.".to_owned()),
        ] {
            let stub = Stub::new(station);
            let refused = start(&stub, || Ok(rendered()), JOB_PLAN);
            assert!(
                matches!(
                    &refused,
                    Err(LaunchError::JailUnavailable { backend: Backend::Mxc, reason })
                        if reason.ends_with("start the hub from the operator's logged-in desktop session")
                ),
                "{refused:?}"
            );
            assert!(stub.calls.borrow().is_empty(), "{:?}", stub.calls);
        }
    }

    #[test]
    fn windows_session_refusal_lets_an_interactive_station_start_the_container()
    -> Result<(), String> {
        let stub = Stub::new(WindowStation::Interactive);
        let run = started(&stub, JOB_PLAN)?;
        assert_eq!(run.process, PID);
        assert_eq!(run.known_limit, None);
        assert_eq!(
            *stub.calls.borrow(),
            [
                Call::Start(r"C:\node\node.exe worker.js".to_owned()),
                Call::Contain(PID, JOB_PLAN),
            ]
        );
        Ok(())
    }

    #[test]
    fn windows_job_limits_default_plan_holds_four_gib_and_1024_processes() {
        assert_eq!(
            JOB_PLAN,
            JobPlan {
                memory_max_bytes: 4_294_967_296,
                active_processes: 1024,
            }
        );
    }

    #[test]
    fn windows_job_limits_plan_reaches_the_job_unchanged() -> Result<(), String> {
        for plan in [
            JobPlan {
                memory_max_bytes: 64 << 20,
                active_processes: 1,
            },
            JobPlan {
                memory_max_bytes: u64::MAX,
                active_processes: u32::MAX,
            },
        ] {
            let stub = Stub::new(WindowStation::Interactive);
            started(&stub, plan)?;
            assert_eq!(stub.calls.borrow().last(), Some(&Call::Contain(PID, plan)));
        }
        Ok(())
    }

    #[test]
    fn windows_job_limits_apply_failure_records_one_known_limit_and_keeps_the_run()
    -> Result<(), String> {
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.contain = Err("Access is denied. (os error 5)".to_owned());
        let run = started(&stub, JOB_PLAN)?;
        assert_eq!(run.process, PID);
        assert_eq!(
            run.known_limit,
            Some(KnownLimit::JobLimits {
                plan: JOB_PLAN,
                reason: "Access is denied. (os error 5)".to_owned(),
            })
        );
        assert_eq!(stub.calls.borrow().len(), 2);
        Ok(())
    }

    #[test]
    fn windows_backend_probe_grants_the_root_of_a_drive_its_program_lies_on() {
        assert_eq!(folder_grant("C:"), r"C:\");
        assert_eq!(
            folder_grant(r"C:\Program Files\eawf"),
            r"C:\Program Files\eawf"
        );
    }

    #[test]
    fn windows_backend_probe_reads_the_build_in_any_language() {
        for (ver, build) in [
            (
                "\r\nMicrosoft Windows [Version 10.0.26100.9278]\r\n",
                Some("10.0.26100.9278"),
            ),
            (
                "\nMicrosoft Windows [\u{fffd}\u{fffd} 10.0.26300.9550]",
                Some("10.0.26300.9550"),
            ),
            ("", None),
            ("Windows 11.", None),
        ] {
            assert_eq!(build_of(ver).as_deref(), build, "{ver}");
        }
    }

    #[test]
    fn known_limit_message_names_the_plan_and_the_reason() {
        let limit = KnownLimit::JobLimits {
            plan: JOB_PLAN,
            reason: "denied".to_owned(),
        };
        assert_eq!(
            limit.message(),
            "known_limit L-1: the job limits of 4096 MiB and 1024 processes did not apply: denied; admission by free memory is the Run's only bound"
        );
    }

    #[test]
    fn windows_spawn_starts_the_container_without_the_denied_paths_the_host_lacks()
    -> Result<(), String> {
        let mut request = rendered();
        request.filesystem.denied_paths = vec![
            r"C:\Profiles\ABC\.aws".to_owned(),
            r"C:\Profiles\ABC\.ssh".to_owned(),
        ];
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.missing = vec![r"C:\Profiles\ABC\.aws"];
        start(&stub, || Ok(request.clone()), JOB_PLAN).map_err(|error| error.to_string())?;
        let started = stub.started.borrow();
        let [sent] = started.as_slice() else {
            return Err(format!("{} containers started", started.len()));
        };
        assert_eq!(sent.filesystem.denied_paths, [r"C:\Profiles\ABC\.ssh"]);
        assert_eq!(sent.filesystem.readwrite_paths, [r"C:\repo"]);
        Ok(())
    }

    #[test]
    fn windows_spawn_refuses_a_granted_path_the_host_lacks_before_any_start() {
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.missing = vec![r"C:\repo"];
        let refused = start(&stub, || Ok(rendered()), JOB_PLAN);
        assert!(
            matches!(
                &refused,
                Err(LaunchError::JailUnavailable { backend: Backend::Mxc, reason })
                    if reason == r"the MXC container request does not fit this host: jail path C:\repo does not exist"
            ),
            "{refused:?}"
        );
        assert!(stub.calls.borrow().is_empty(), "{:?}", stub.calls);
    }

    #[test]
    fn windows_job_limits_container_start_failure_refuses_and_applies_no_job() {
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.start = Err(StartError::Refused("UnsupportedContainment".to_owned()));
        let refused = start(&stub, || Ok(rendered()), JOB_PLAN);
        assert!(
            matches!(
                &refused,
                Err(LaunchError::JailUnavailable { backend: Backend::Mxc, reason })
                    if reason == "the MXC container did not start: UnsupportedContainment"
            ),
            "{refused:?}"
        );
        assert_eq!(
            *stub.calls.borrow(),
            [Call::Start(r"C:\node\node.exe worker.js".to_owned())]
        );
    }

    const KEPT: &str = r"C:\main\kept.txt";
    const GONE: &str = r"C:\main\.gone.swp";
    const STATE: &str = r"C:\main\closed\state";
    const LOCAL: &str = r"C:\main\closed\local";

    /// [`rendered`] with the listed entries `entries` and the denied paths
    /// `denied`.
    fn listing(entries: &[&str], denied: &[&str]) -> ContainerRequest {
        let owned = |paths: &[&str]| paths.iter().map(|&path| path.to_owned()).collect();
        let mut request = rendered();
        request.filesystem.readonly_paths = owned(entries);
        request.filesystem.checkout_entries = owned(entries);
        request.filesystem.denied_paths = owned(denied);
        request
    }

    #[test]
    fn windows_request_starts_without_an_entry_that_vanished_after_the_listing()
    -> Result<(), String> {
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.missing = vec![GONE];
        let renders = Cell::new(0);
        start(
            &stub,
            || {
                renders.set(renders.get() + 1);
                Ok(listing(&[KEPT, GONE], &[STATE]))
            },
            JOB_PLAN,
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(renders.get(), 1);
        let started = stub.started.borrow();
        let [sent] = started.as_slice() else {
            return Err(format!("{} starts", started.len()));
        };
        assert_eq!(sent.filesystem.readonly_paths, [KEPT]);
        assert_eq!(sent.filesystem.denied_paths, [STATE]);
        Ok(())
    }

    #[test]
    fn windows_request_is_listed_anew_once_and_keeps_every_denial_when_a_path_was_gone()
    -> Result<(), String> {
        let stub = Stub::new(WindowStation::Interactive);
        stub.gone.set(1);
        // The second listing misses a closed folder that is back by then.
        let listings = RefCell::new(vec![
            listing(&[KEPT], &[LOCAL]),
            listing(&[KEPT, GONE], &[STATE, LOCAL]),
        ]);
        let run = start(
            &stub,
            || Ok(listings.borrow_mut().pop().unwrap_or_else(rendered)),
            JOB_PLAN,
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(run.process, PID);
        assert!(listings.borrow().is_empty());
        let started = stub.started.borrow();
        let [_, second] = started.as_slice() else {
            return Err(format!("{} starts", started.len()));
        };
        assert_eq!(second.filesystem.readonly_paths, [KEPT]);
        assert_eq!(second.filesystem.denied_paths, [LOCAL, STATE]);
        let contained = |call: &&Call| matches!(call, Call::Contain(..));
        assert_eq!(stub.calls.borrow().iter().filter(contained).count(), 1);
        Ok(())
    }

    #[test]
    fn windows_request_start_is_not_tried_a_third_time() {
        let stub = Stub::new(WindowStation::Interactive);
        stub.gone.set(2);
        let refused = start(&stub, || Ok(rendered()), JOB_PLAN);
        assert!(
            matches!(
                &refused,
                Err(LaunchError::JailUnavailable { backend: Backend::Mxc, reason })
                    if reason == "the MXC container did not start: a path is gone"
            ),
            "{refused:?}"
        );
        let start = Call::Start(r"C:\node\node.exe worker.js".to_owned());
        assert_eq!(*stub.calls.borrow(), [start.clone(), start]);
    }

    #[test]
    fn windows_request_with_a_needed_path_gone_is_rendered_twice_and_starts_nothing() {
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.missing = vec![r"C:\repo"];
        let renders = Cell::new(0);
        let refused = start(
            &stub,
            || {
                renders.set(renders.get() + 1);
                Ok(rendered())
            },
            JOB_PLAN,
        );
        assert!(refused.is_err());
        assert_eq!(renders.get(), 2);
        assert!(stub.calls.borrow().is_empty(), "{:?}", stub.calls);
    }

    #[test]
    fn windows_request_that_cannot_be_listed_again_starts_nothing_more() {
        let stub = Stub::new(WindowStation::Interactive);
        stub.gone.set(1);
        let renders = Cell::new(0);
        let refused = start(
            &stub,
            || {
                renders.set(renders.get() + 1);
                if renders.get() == 1 {
                    return Ok(listing(&[KEPT], &[STATE]));
                }
                Err(RequestError::Unlisted {
                    path: r"C:\main\.ea".to_owned(),
                    reason: "denied".to_owned(),
                })
            },
            JOB_PLAN,
        );
        assert!(
            matches!(
                &refused,
                Err(LaunchError::JailUnavailable { backend: Backend::Mxc, reason })
                    if reason == r"jail path C:\main\.ea cannot be listed: denied"
            ),
            "{refused:?}"
        );
        assert_eq!(stub.calls.borrow().len(), 1);
    }

    #[test]
    fn windows_request_start_failure_is_a_gone_path_only_before_the_process_is_made() {
        let environment = Some("CreateProcessSecurityEnvironment");
        for (operation, code, gone) in [
            (environment, Some("0x80070002"), true),
            (environment, Some("0x80070003"), true),
            (environment, Some("0x80070005"), false),
            (environment, None, false),
            (Some("CreateProcessW"), Some("0x80070002"), false),
            (None, Some("0x80070003"), false),
            (None, None, false),
        ] {
            let text = "failed".to_owned();
            let expected = if gone {
                StartError::PathGone(text.clone())
            } else {
                StartError::Refused(text.clone())
            };
            assert_eq!(
                start_error(operation, code, text),
                expected,
                "{operation:?} {code:?}"
            );
        }
    }
}

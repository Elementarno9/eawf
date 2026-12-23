//! Starting a Run's MXC container: the hub's session is decided first, then
//! the container starts with live stdio pipes and goes into a job object
//! holding the Run's memory and process limits.
//!
//! The order and the job plan are plain code over [`Host`], so they build
//! and are tested on every platform; the Windows calls behind it answer
//! through `eawf-platform` and the MXC SDK.

use std::process::{Child, Command};

use super::request::ContainerRequest;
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
    /// Returns the SDK's error text when no container starts.
    fn start(&self, request: &ContainerRequest) -> Result<Self::Process, String>;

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
/// `request` is fitted to the host by [`ContainerRequest::on_host`], and
/// the container starts from it and goes into a job holding `plan`.
///
/// Returns the started container. A job that does not apply leaves the
/// container running and is returned as [`KnownLimit::JobLimits`], which
/// the Run's log records.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when the window station refuses
/// the Run or a path the request grants does not exist, and then no
/// container starts, or when the SDK starts no container.
pub fn start<H: Host>(
    host: &H,
    request: &ContainerRequest,
    plan: JobPlan,
) -> Result<Started<H::Process>, LaunchError> {
    session::admit(&host.window_station())?;
    let request = request
        .clone()
        .on_host(|path| host.exists(path))
        .map_err(|error| LaunchError::JailUnavailable {
            backend: Backend::Mxc,
            reason: format!("the MXC container request does not fit this host: {error}"),
        })?;
    let process = host
        .start(&request)
        .map_err(|error| LaunchError::JailUnavailable {
            backend: Backend::Mxc,
            reason: format!("the MXC container did not start: {error}"),
        })?;
    let known_limit = host
        .contain(&process, &plan)
        .err()
        .map(|reason| KnownLimit::JobLimits { plan, reason });
    Ok(Started {
        process,
        known_limit,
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

    fn start(&self, request: &ContainerRequest) -> Result<Self::Process, String> {
        let options = mxc_sdk::v1::SpawnOptions {
            telemetry: Some(mxc_sdk::v1::TelemetryConfig {
                enabled: Some(false),
            }),
        };
        mxc_sdk::v1::spawn(sdk::request(request)?, options).map_err(|error| error.to_string())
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

    use crate::windows::request::ContainerRequest;

    /// Maps `rendered` onto the SDK's request, with the ProcessContainer
    /// backend named outright so no other backend can be picked, and the
    /// rendered environment as the whole environment.
    ///
    /// # Errors
    ///
    /// Returns the field and value when a rendered UI or network word has
    /// no SDK value.
    pub(super) fn request(
        rendered: &ContainerRequest,
    ) -> Result<mxc_sdk::v1::ContainerRequest, String> {
        let ui = &rendered.ui;
        let mut container_ui = ProcessContainerUi::default();
        container_ui.isolation = isolation(ui.isolation)?;
        container_ui.desktop_system_control = ui.desktop_system_control;
        container_ui.system_settings = system_settings(ui.system_settings)?;
        container_ui.ime = ui.ime;
        let mut config = ProcessContainerConfig::default();
        config.ui = Some(container_ui);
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
        sdk.ui = Some(UiPolicy {
            disable: ui.disable,
            clipboard: clipboard(ui.clipboard)?,
            allow_input_injection: ui.injection,
        });
        sdk.containment = Containment::ProcessContainer(config);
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

        use super::request;
        use crate::windows::spawn::tests::rendered;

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
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::{Host, JOB_PLAN, JobPlan, KnownLimit, Started, start};
    use crate::windows::request::{
        ContainerRequest, Direction, Filesystem, Ingress, Network, Process, RuntimeConfig,
        UI_POLICY,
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
        start: Result<u32, String>,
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

        fn start(&self, request: &ContainerRequest) -> Result<u32, String> {
            self.calls
                .borrow_mut()
                .push(Call::Start(request.process.command_line.clone()));
            self.started.borrow_mut().push(request.clone());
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
        start(stub, &rendered(), plan).map_err(|error| error.to_string())
    }

    #[test]
    fn windows_session_refusal_starts_no_container_on_a_non_interactive_station() {
        for station in [
            WindowStation::NotInteractive,
            WindowStation::Unread("Access is denied.".to_owned()),
        ] {
            let stub = Stub::new(station);
            let refused = start(&stub, &rendered(), JOB_PLAN);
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
    fn windows_spawn_starts_the_container_without_the_denied_paths_the_host_lacks()
    -> Result<(), String> {
        let mut request = rendered();
        request.filesystem.denied_paths = vec![
            r"C:\Profiles\ABC\.aws".to_owned(),
            r"C:\Profiles\ABC\.ssh".to_owned(),
        ];
        let mut stub = Stub::new(WindowStation::Interactive);
        stub.missing = vec![r"C:\Profiles\ABC\.aws"];
        start(&stub, &request, JOB_PLAN).map_err(|error| error.to_string())?;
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
        let refused = start(&stub, &rendered(), JOB_PLAN);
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
        stub.start = Err("UnsupportedContainment".to_owned());
        let refused = start(&stub, &rendered(), JOB_PLAN);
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
}

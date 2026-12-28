//! The closed error-code and exit-status sets, the `DomainError` refusal
//! item, the `--json` output envelopes and the generated reference pages
//! that list both sets.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The hub operation whose guard failures exit `USER_ERROR` instead of the
/// `STATE_CONFLICT` every other operation gives `transition_guard_failed`:
/// its preconditions are facts the operator fixes before asking again.
pub const SHIP_OPEN_OPERATION: &str = "ship.open";

/// The status `eawf` exits with, one name per status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u8", into = "u8")]
pub enum ExitCode {
    /// The command did what it was asked.
    Ok = 0,
    /// Bad arguments or an unknown key.
    UserError = 1,
    /// Input or a file fails its closed schema.
    ValidationError = 2,
    /// The state forbids the command now.
    StateConflict = 3,
    /// The hub or the owning instance cannot be reached.
    DaemonUnreachable = 4,
    /// A defect in eawf.
    InternalError = 5,
    /// Stopped until an operator answers or approves.
    NeedsOperator = 6,
}

/// An exit status number outside the seven of [`ExitCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not an eawf exit status")]
pub struct UnknownExitStatus(pub u8);

impl ExitCode {
    /// Every exit status, in numeric order.
    pub const ALL: [Self; 7] = [
        Self::Ok,
        Self::UserError,
        Self::ValidationError,
        Self::StateConflict,
        Self::DaemonUnreachable,
        Self::InternalError,
        Self::NeedsOperator,
    ];

    /// Returns the numeric status the process exits with.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Returns the upper-case name printed as `exit_name` and in text mode.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::UserError => "USER_ERROR",
            Self::ValidationError => "VALIDATION_ERROR",
            Self::StateConflict => "STATE_CONFLICT",
            Self::DaemonUnreachable => "DAEMON_UNREACHABLE",
            Self::InternalError => "INTERNAL_ERROR",
            Self::NeedsOperator => "NEEDS_OPERATOR",
        }
    }

    /// Returns the one-line meaning shown on the exit-code reference page.
    #[must_use]
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Ok => "done",
            Self::UserError => "bad arguments or unknown key",
            Self::ValidationError => "input or file fails its closed schema",
            Self::StateConflict => {
                "the state forbids it now: stale revision, lock, idempotency conflict"
            }
            Self::DaemonUnreachable => "cannot attach to the hub or to the owning instance",
            Self::InternalError => "a defect in eawf",
            Self::NeedsOperator => "stopped until an operator answers or approves",
        }
    }
}

impl From<ExitCode> for u8 {
    fn from(exit: ExitCode) -> Self {
        exit.code()
    }
}

impl TryFrom<u8> for ExitCode {
    type Error = UnknownExitStatus;

    /// Maps a numeric status back to its exit.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownExitStatus`] for a number above 6.
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|exit| exit.code() == code)
            .ok_or(UnknownExitStatus(code))
    }
}

/// Declares [`ErrorCode`] and its tables from one row per code, so the wire
/// name, the exit and the summary of a code cannot drift apart.
macro_rules! error_codes {
    ($($variant:ident = $wire:literal, $exit:expr, $summary:literal;)*) => {
        /// The closed set of domain refusal codes carried in
        /// `errors[].code`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum ErrorCode {
            $(
                #[doc = $summary]
                #[serde(rename = $wire)]
                $variant,
            )*
        }

        impl ErrorCode {
            /// Every code: first those kept from 0.7.4, then those added
            /// since.
            pub const ALL: [Self; 71] = [$(Self::$variant,)*];

            /// Returns the snake-case name the wire carries.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                }
            }

            /// Returns the exit a refusal with this code gives, or `None`
            /// for a code that never ends a CLI process. Use
            /// [`ErrorCode::exit_for_operation`] when the operation is
            /// known.
            #[must_use]
            pub const fn exit(self) -> Option<ExitCode> {
                match self {
                    $(Self::$variant => $exit,)*
                }
            }

            /// Returns the one-line summary shown on the error reference
            /// page.
            #[must_use]
            pub const fn summary(self) -> &'static str {
                match self {
                    $(Self::$variant => $summary,)*
                }
            }
        }
    };
}

use ExitCode::{
    DaemonUnreachable as E4, InternalError as E5, NeedsOperator as E6, StateConflict as E3,
    UserError as E1, ValidationError as E2,
};

error_codes! {
    SchemaValidationFailed = "schema_validation_failed", Some(E2), "A request or record fails its schema.";
    WorkspaceNotRegistered = "workspace_not_registered", Some(E1), "The workspace is not in the registry.";
    WorkspaceAmbiguous = "workspace_ambiguous", Some(E1), "The workspace flag names two workspaces.";
    ProjectNotMember = "project_not_member", Some(E1), "The project is not a member of the workspace.";
    IdentityNotFound = "identity_not_found", Some(E1), "The key does not exist.";
    IdentityKindMismatch = "identity_kind_mismatch", Some(E1), "The key is of the wrong kind for the operation.";
    RevisionConflict = "revision_conflict", Some(E3), "The expected revision is stale.";
    IdempotencyConflict = "idempotency_conflict", Some(E3), "The idempotency key was used with a different request.";
    IllegalTransition = "illegal_transition", Some(E3), "No lifecycle edge leads to the requested status.";
    TransitionGuardFailed = "transition_guard_failed", Some(E3), "The guard of a lifecycle edge fails.";
    ChildScopeActive = "child_scope_active", Some(E3), "A child scope is still active.";
    ProofStale = "proof_stale", Some(E3), "The proof was made at a revision that has since moved.";
    MergeTruthAmbiguous = "merge_truth_ambiguous", Some(E3), "The landed commit cannot be told apart.";
    ProtectedApprovalRequired = "protected_approval_required", Some(E6), "A mandatory approval is not sealed yet.";
    UsageError = "usage_error", Some(E1), "The command line names an unknown command or flag, misses an argument or gives a value outside a closed set.";
    BundleInvalid = "bundle_invalid", Some(E2), "The import bundle is changed or truncated.";
    BundleRefused = "bundle_refused", Some(E3), "The import bundle belongs to another project or plan, or conflicts with a file.";
    BundleKeyCollision = "bundle_key_collision", Some(E3), "Both machines minted a key the import bundle holds.";
    ExportInsideRepository = "export_inside_repository", Some(E2), "The export path is inside a git working tree.";
    RulingTooLong = "ruling_too_long", Some(E2), "A Decision ruling exceeds 1,000 characters.";
    RulingEmpty = "ruling_empty", Some(E2), "A Decision ruling is empty.";
    StoreFormatNewer = "store_format_newer", Some(E6), "The repository was written in a newer store format.";
    StoreUpgradeRequired = "store_upgrade_required", Some(E6), "The repository store format must be upgraded before a write.";
    TaskKindUnknown = "task_kind_unknown", Some(E2), "A Task kind is outside the closed set.";
    HubUnsupervised = "hub_unsupervised", Some(E4), "No supervisor unit runs the hub.";
    HubUnreachable = "hub_unreachable", Some(E4), "The hub does not answer within 30 seconds.";
    HubProtocolMismatch = "hub_protocol_mismatch", Some(E4), "The hub speaks another protocol major version.";
    OwnerInstanceMissing = "owner_instance_missing", Some(E4), "The instance that owns the repository is not installed.";
    RepoOwnedByInstance = "repo_owned_by_instance", Some(E3), "Another instance owns the repository.";
    HandoverBlocked = "handover_blocked", Some(E3), "Live Runs or open questions block the handover.";
    HandoverFormatUnsupported = "handover_format_unsupported", Some(E6), "The receiving instance reads only an older store format.";
    Busy = "busy", Some(E3), "The writer queue is full.";
    RunAdmissionRefused = "run_admission_refused", Some(E3), "Run admission limits refuse the Run.";
    AuthSourceMismatch = "auth_source_mismatch", Some(E3), "The worker login source differs from the configured one.";
    LoginUnset = "login_unset", Some(E6), "No Claude login source is configured.";
    LoginMissing = "login_missing", Some(E6), "The login a worker needs, a saved Claude token or a Codex login, is missing.";
    DriverNotCertified = "driver_not_certified", Some(E3), "The cli driver is not certified for the installed Claude Code.";
    WorkerSdkMissing = "worker_sdk_missing", Some(E4), "The Claude worker SDK is not installed.";
    JobSkillUnknown = "job_skill_unknown", Some(E1), "The job names no known skill.";
    JobSkillNotLaunchable = "job_skill_not_launchable", Some(E2), "The skill is not a job kind.";
    JobArgsInvalid = "job_args_invalid", Some(E2), "The job arguments fail the skill's schema.";
    JobActionRefused = "job_action_refused", Some(E3), "The job is in a state that refuses the action.";
    OperatorIdentityRefused = "operator_identity_refused", Some(E2), "An agent session names an operator principal.";
    AcceptanceResolverNotOperator = "acceptance_resolver_not_operator", Some(E2), "An acceptance answer is sealed by a principal that is not an operator.";
    QuestionSetCycle = "question_set_cycle", Some(E2), "The question dependencies form a cycle.";
    ImportKeyCollision = "import_key_collision", Some(E5), "The cutover import finds one key in both inputs.";
    LinkedWorktree = "linked_worktree", Some(E2), "The import runs in or reads from a linked worktree.";
    ProtectedBranch = "protected_branch", Some(E2), "The import runs on a protected branch.";
    HubRunning = "hub_running", Some(E4), "A daemon or hub is bound during the import.";
    OldClient = "old_client", Some(E2), "An eawf plugin older than 0.7.4 is installed.";
    GenerationMismatch = "generation_mismatch", Some(E5), "A marker names another generation than the selected one.";
    WriteClaimViolation = "write_claim_violation", Some(E2), "A path is outside the Task's write claims.";
    CommittedWriteRefused = "committed_write_refused", Some(E5), "A committed path under .ea is written without the committed-writer token.";
    ForkContributionUnsupported = "fork_contribution_unsupported", Some(E1), "The login may not push to origin.";
    WindowsJailUnproven = "windows_jail_unproven", Some(E1), "No passing Windows jail check is recorded for the stable release.";
    ApprovalVoid = "approval_void", Some(E3), "The release facts differ from the sealed approval.";
    ConfigLayerRefused = "config_layer_refused", Some(E2), "A configuration value sits in a layer its scope excludes.";
    ConfigKeyRetired = "config_key_retired", Some(E2), "A configuration key is retired.";
    ConfigTomlFeatureRefused = "config_toml_feature_refused", Some(E2), "A configuration file uses a TOML feature outside the supported subset.";
    ReleaseTargetsInvalid = "release_targets_invalid", Some(E2), "The release targets are not admitted by the host or the tag rule.";
    AcceptViaNeedsHost = "accept_via_needs_host", Some(E2), "The acceptance path needs a VCS host but none is configured.";
    GuardedLooseningHeld = "guarded_loosening_held", Some(E6), "A guarded loosening waits for its question.";
    ProjectCodeTaken = "project_code_taken", Some(E3), "The project code is taken.";
    RepoNotRegistered = "repo_not_registered", Some(E1), "The repository is not registered.";
    WorkspaceAlreadyRegistered = "workspace_already_registered", Some(E3), "The workspace key is registered already.";
    CrossWorkspaceMutationForbidden = "cross_workspace_mutation_forbidden", Some(E3), "The member belongs to another workspace or has its own identifiers.";
    JailUnavailable = "jail_unavailable", None, "The worker jail cannot start; the Run is refused and no CLI process exits with it.";
    RulesYamlFeatureRefused = "rules_yaml_feature_refused", Some(E2), "The rules file uses a YAML anchor, alias, merge key or tag.";
    RuleParamRefused = "rule_param_refused", Some(E2), "A rule parameter is not declared by its check.";
    RuleUnaccountable = "rule_unaccountable", Some(E1), "A rule has no check, guard or measured signal.";
    ImportLeakRefused = "import_leak_refused", Some(E2), "The import's leak gate finds personal data in a committed file.";
}

impl ErrorCode {
    /// Returns the exit a refusal with this code gives in the named hub
    /// operation: [`ErrorCode::exit`], except that a guard failure of
    /// [`SHIP_OPEN_OPERATION`] exits `USER_ERROR`.
    #[must_use]
    pub fn exit_for_operation(self, operation: &str) -> Option<ExitCode> {
        if self == Self::TransitionGuardFailed && operation == SHIP_OPEN_OPERATION {
            Some(ExitCode::UserError)
        } else {
            self.exit()
        }
    }
}

/// One refusal item of `errors[]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DomainError {
    /// The refusal code.
    pub code: ErrorCode,
    /// The cause in one sentence.
    pub message: String,
    /// The key or command-line word the refusal is about, if any.
    pub entity_ref: Option<String>,
    /// The name of the guard that refused, if a guard did.
    pub guard: Option<String>,
    /// The next step for the reader; empty when there is none.
    pub remediation: String,
}

/// The `status` value of a success envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OkStatus {
    /// The operation succeeded.
    Ok,
}

/// The `status` value of a refusal envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RefusedStatus {
    /// The operation was refused.
    Refused,
}

/// The `--json` document of a command that succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuccessEnvelope<T> {
    /// Always `ok`.
    pub status: OkStatus,
    /// The command path, such as `milestone show`.
    pub operation: String,
    /// The typed result of the operation.
    pub result: T,
}

/// The `--json` document of a command that was refused. `exit_code` and
/// `exit_name` both come from one [`ExitCode`], so a parsed envelope whose
/// two fields disagree is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RefusalWire", into = "RefusalWire")]
pub struct RefusalEnvelope {
    /// The command path, such as `milestone show`.
    pub operation: String,
    /// The status the process exits with.
    pub exit: ExitCode,
    /// Every refusal.
    pub errors: Vec<DomainError>,
    /// The cause of a failure no code of the closed set names, which
    /// leaves `errors` empty; `None` when `errors` names the cause.
    pub message: Option<String>,
    /// The JSON-RPC request id when the hub answered.
    pub correlation_id: Option<String>,
}

/// The wire form of [`RefusalEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RefusalWire {
    status: RefusedStatus,
    operation: String,
    exit_code: ExitCode,
    exit_name: String,
    errors: Vec<DomainError>,
    message: Option<String>,
    correlation_id: Option<String>,
}

/// A refusal envelope whose `exit_name` is not the name of its `exit_code`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("exit_name {exit_name} is not the name of exit_code {}", exit_code.code())]
pub struct ExitNameMismatch {
    /// The parsed `exit_code`.
    pub exit_code: ExitCode,
    /// The parsed `exit_name`.
    pub exit_name: String,
}

impl TryFrom<RefusalWire> for RefusalEnvelope {
    type Error = ExitNameMismatch;

    fn try_from(wire: RefusalWire) -> Result<Self, Self::Error> {
        if wire.exit_name != wire.exit_code.name() {
            return Err(ExitNameMismatch {
                exit_code: wire.exit_code,
                exit_name: wire.exit_name,
            });
        }
        Ok(Self {
            operation: wire.operation,
            exit: wire.exit_code,
            errors: wire.errors,
            message: wire.message,
            correlation_id: wire.correlation_id,
        })
    }
}

impl From<RefusalEnvelope> for RefusalWire {
    fn from(envelope: RefusalEnvelope) -> Self {
        Self {
            status: RefusedStatus::Refused,
            operation: envelope.operation,
            exit_code: envelope.exit,
            exit_name: envelope.exit.name().to_owned(),
            errors: envelope.errors,
            message: envelope.message,
            correlation_id: envelope.correlation_id,
        }
    }
}

/// Renders a `--json` document: one JSON value with keys sorted at every
/// level and an indent of 2.
///
/// # Errors
///
/// Returns the serializer's error when `value` does not serialize to JSON,
/// such as a map with non-string keys.
pub fn render_json<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    // Going through `Value` sorts the keys: its map is ordered by key.
    let value = serde_json::to_value(value)?;
    serde_json::to_string_pretty(&value)
}

/// The first line of every generated documentation page.
const GENERATED_HEADER: &str = "<!-- generated by cargo xtask docs; do not edit -->";

/// Renders `docs/reference/errors.md`, one row per [`ErrorCode`].
#[must_use]
pub fn render_errors_page() -> String {
    let mut page = format!(
        "{GENERATED_HEADER}\n\n# Error codes\n\nA refused command names one or more of these codes in `errors[].code`. The exit column gives the status `eawf` exits with, and `none` marks a code that never ends a command. See [exit codes](exit-codes.md) for the statuses.\n\n| Code | Exit | Meaning |\n| --- | --- | --- |\n"
    );
    for code in ErrorCode::ALL {
        // Writing to a String cannot fail, so the results below are dropped.
        let mut exit = code.exit().map_or_else(|| "none".to_owned(), exit_cell);
        let ship_open = code.exit_for_operation(SHIP_OPEN_OPERATION);
        if ship_open != code.exit() {
            let special = ship_open.map_or_else(|| "none".to_owned(), exit_cell);
            let _ = write!(exit, "; {special} in `{SHIP_OPEN_OPERATION}`");
        }
        let _ = writeln!(
            page,
            "| `{}` | {exit} | {} |",
            code.as_str(),
            code.summary()
        );
    }
    page
}

/// Renders `docs/reference/exit-codes.md`, one row per [`ExitCode`].
#[must_use]
pub fn render_exit_codes_page() -> String {
    let mut page = format!(
        "{GENERATED_HEADER}\n\n# Exit codes\n\n`eawf` exits with one of these statuses. A refusal prints the status as `exit_code` and `exit_name`. See [error codes](errors.md) for the exit of each refusal code.\n\n| Code | Name | Meaning |\n| --- | --- | --- |\n"
    );
    for exit in ExitCode::ALL {
        let _ = writeln!(
            page,
            "| {} | `{}` | {} |",
            exit.code(),
            exit.name(),
            exit.meaning()
        );
    }
    page
}

fn exit_cell(exit: ExitCode) -> String {
    format!("{} `{}`", exit.code(), exit.name())
}

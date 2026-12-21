//! Converts the 0.7.4 configuration files to the TOML layers of the
//! settings catalogue and reports what became of every key read.
//!
//! The repository file `.ea/config.yaml` becomes `.ea/config.toml`, the
//! local file `.ea/local/config.yaml` becomes `.ea/local/config.toml`, and
//! the 0.7.4 user file is read, never changed, and written as the importing
//! instance's user file. `.ea/rules.yaml` is copied byte for byte. A tree
//! holding `.ea/branches/` is refused, because no layer reads branch
//! overrides.
//!
//! Every key read becomes one row of the report
//! `.ea/local/runtime/import/config-report.json`: applied to its target,
//! reported and not applied, dropped with its reason, or unmapped when the
//! importer's table does not know it. A target file that exists is kept as
//! it is and its source is compared with it, each differing or absent value
//! reported and not applied; a source the report already lists is skipped,
//! so a second run writes nothing and reports no row.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_config::catalogue::{CATALOGUE, Layer, Scope};
use eawf_config::load::{self, LayerInputs, LayerText, LoadError};
use eawf_config::merge::{self, Effective, Setter, Source};
use eawf_config::model::BUILT_IN_PROFILES;
use eawf_layout::{CommittedWriter, Repo, RuntimeKind};
use eawf_model::yaml::{self, YamlError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::legacy::ProjectName;
use super::{bare, native};
use crate::committed;
use crate::error::StoreError;

use Rule::{
    AutoChoose, CoauthorMode, CopyTo, Drop, Governor, PermissionWait, Profiles, Project,
    RuntimePreference, SchemaVersion, ScratchRoot, Stall, Unmapped,
};

/// The first line of every written file: the release asset that holds the
/// schema of this build's configuration.
const SCHEMA_LINE: &str = concat!(
    "#:schema https://github.com/Elementarno9/eawf/releases/download/v",
    env!("CARGO_PKG_VERSION"),
    "/config.schema.json"
);

/// The `schema_version` every written file carries.
const SCHEMA_VERSION: &str = "2.0";

/// The default route a 0.7.4 preference for Codex becomes: the first model
/// of the built-in Codex ladder at the built-in default route's effort.
/// A route is replaced as a whole, so it names all three.
const CODEX_DEFAULT_ROUTE: (&str, &str) = ("gpt-6.1-sol", "high");

/// The lowest stall time, in seconds, a v0.8 provider admits.
const MIN_STALL_SECONDS: i64 = 60;

/// The 0.7.4 default of `local.scratch_root`, under a folder v0.8 never
/// writes.
const LEGACY_SCRATCH_ROOT: &str = "~/.eawf/scratch";

/// The configuration report's file name in the import folder.
pub const REPORT_FILE: &str = "config-report.json";

/// The label of the 0.7.4 user file in the report and in refusals; its
/// path is the user's, so it is not printed.
const USER_SOURCE_LABEL: &str = "config.yaml (user)";

/// The label of the importing instance's user file in refusals.
const USER_TARGET_LABEL: &str = "config.toml (user)";

/// What the importer does with one 0.7.4 key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Copied unchanged to the named key.
    CopyTo(&'static str),
    /// Written as `"2.0"`; the 0.7.4 value is not copied.
    SchemaVersion,
    /// A `project` field, which takes the generation document's value; a
    /// 0.7.4 value that differs is reported.
    Project(ProjectField),
    /// `rules.profiles`: the built-in profiles of the list, with `core`
    /// added when absent; each other id is reported.
    Profiles,
    /// `off` becomes `approvals.forks = "ask"`; any other value would
    /// loosen that guarded key, so it is reported.
    AutoChoose,
    /// The first entry becomes `routing.routes.default` when it names
    /// Codex rather than the built-in Claude; later entries are reported.
    RuntimePreference,
    /// Copied to the named stall key; a value below 60 seconds is
    /// reported.
    Stall(&'static str),
    /// `providers.claude.permission_wait_seconds`; `0`, which v0.8 does
    /// not admit, is reported.
    PermissionWait,
    /// `max_concurrent_runs` becomes `hub.max_runs` and
    /// `max_in_flight_tokens` becomes `budget.inflight_tokens`; the cost
    /// ceiling and the admission mode are dropped.
    Governor,
    /// `vcs.coauthor.mode`; `project` is reported, because the project
    /// identity is dropped.
    CoauthorMode,
    /// `local.scratch_root`; the 0.7.4 default is not copied.
    ScratchRoot,
    /// Reported as unmapped, for the reason given.
    Unmapped(&'static str),
    /// Removed, for the reason given.
    Drop(&'static str),
}

/// The `project` field a 0.7.4 project key maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectField {
    /// `project.code`, from 0.7.4's `project.code`.
    Code,
    /// `project.name`, from 0.7.4's `project.title`.
    Name,
}

impl ProjectField {
    const fn target(self) -> &'static str {
        match self {
            Self::Code => "project.code",
            Self::Name => "project.name",
        }
    }
}

/// One row of the importer's table: a 0.7.4 key and its rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyKey {
    /// The dotted 0.7.4 key.
    pub key: &'static str,
    /// What becomes of its value.
    pub rule: Rule,
}

const fn row(key: &'static str, rule: Rule) -> LegacyKey {
    LegacyKey { key, rule }
}

const DEPRECATED: &str = "deprecated in 0.7.4: no code reads it";
const RETIRED: &str = "retired in 0.7.4: no code reads it";
const VALIDATION_ONLY: &str = "read only by 0.7.4's validation";
const NO_CALLER: &str = "its 0.7.4 reader has no caller";
const MODULE_ONLY: &str = "no caller outside its 0.7.4 module; the gate target is retired";
const SUBJECT_RULE: &str = "the subject form is a parameter of rule eawf.check.commit-message";
const OPENCODE: &str = "opencode is not a v0.8 provider";
const NO_JURY: &str = "the jury is dropped";
const ONE_STORE: &str = "the hub owns one store engine";
const ADAPTERS_FALLBACK: &str = "the fallback of runtime.preference, which has its own row";
const RUNTIME_PROFILES: &str =
    "its built-in values are worker constants; the model lists and wall times are provider keys";
const PROFILES_BUILT_IN: &str = "every rule profile is built in, so no overlay body is pinned";
const MEASURED_CAPS: &str = "prompt caps are measured runtime facts, not settings";
const ONE_INTERLOCK: &str = "budget notices are the hub's one budget interlock";
const FIXED_LIFECYCLE: &str = "fixed by the local tier's retention and the worktree lifecycle";
const HUB_WRITER: &str = "the hub is always the writer and stays up while work exists";
const COMMIT_RULES: &str = "one commit per Batch and Task trailers are rules, not settings";
const FIXED_TRAILERS: &str =
    "the worker knows its provider and each provider's trailer identity is fixed";
const NO_WAIVERS: &str = "no waivers: an unmet criterion is answered by accepting with follow-ups";
const NO_RETYPED: &str = "the retyped triage file is removed";
const NO_TOASTS: &str = "the console has no toast surface";
const SURVEY_DEPTH: &str = "it set the 0.7.4 survey budget; rounds are research.default_rounds";
const ROUTES_SHAPE: &str = "its profile-binding routes have no v0.8 meaning";

/// The 243 keys eawf 0.7.4 knows, each with exactly one rule: the 75
/// catalogue leaves of `leaf_catalog.py`, the 10 deprecated keys outside
/// that catalogue and the 158 retired keys.
pub const LEGACY_KEYS: [LegacyKey; 243] = [
    // The catalogue leaves.
    row("schema_version", SchemaVersion),
    row("profiles.enabled", Profiles),
    row("profiles.trusted", Drop(PROFILES_BUILT_IN)),
    row("runtime.adapters", Drop(ADAPTERS_FALLBACK)),
    row("runtime.preference", RuntimePreference),
    row("runtime.auto_certify", CopyTo("hub.auto_certify")),
    row("runtime.profiles", Drop(RUNTIME_PROFILES)),
    row("runtime.routes", Unmapped(ROUTES_SHAPE)),
    row("runtime.models.claude", CopyTo("providers.claude.models")),
    row("runtime.models.codex", CopyTo("providers.codex.models")),
    row("runtime.models.opencode", Drop(OPENCODE)),
    row(
        "runtime.claude.stall_interval_s",
        Stall("providers.claude.stall_seconds"),
    ),
    row("runtime.claude.permission_wait_s", PermissionWait),
    row(
        "runtime.codex.stall_interval_s",
        Stall("providers.codex.stall_seconds"),
    ),
    row("runtime.opencode.stall_interval_s", Drop(OPENCODE)),
    row("runtime.transcript.retention_days", Drop(FIXED_LIFECYCLE)),
    row("runtime.adapter_catalog.claude.enabled", Drop(DEPRECATED)),
    row(
        "runtime.adapter_catalog.claude.plugin_install",
        Drop(DEPRECATED),
    ),
    row(
        "runtime.adapter_catalog.claude.skills_path",
        Drop(DEPRECATED),
    ),
    row(
        "runtime.adapter_catalog.claude.agents_path",
        Drop(DEPRECATED),
    ),
    row("runtime.adapter_catalog.codex.enabled", Drop(DEPRECATED)),
    row("runtime.adapter_catalog.codex.status", Drop(DEPRECATED)),
    row("runtime.adapter_catalog.opencode.enabled", Drop(DEPRECATED)),
    row("runtime.adapter_catalog.opencode.status", Drop(DEPRECATED)),
    row("operator.principal", CopyTo("operator.principal")),
    row("ui.theme", CopyTo("console.theme")),
    row("ui.glyphs", CopyTo("console.glyphs")),
    row("ui.toasts", Drop(NO_TOASTS)),
    row("statusline.theme", CopyTo("statusline.theme")),
    row("statusline.glyphs", CopyTo("statusline.glyphs")),
    row("statusline.ink", CopyTo("statusline.ink")),
    row("statusline.bar_width", CopyTo("statusline.bar_width")),
    row("telemetry.enabled", CopyTo("telemetry.enabled")),
    row("telemetry.db_kind", Drop(ONE_STORE)),
    row(
        "reflect.pricing.overrides",
        CopyTo("reflect.pricing.overrides"),
    ),
    row("reflect.headline", CopyTo("reflect.headline")),
    row("agents.extra_tools", CopyTo("agents.extra_tools")),
    row("economics.prompt_budget", Drop(MEASURED_CAPS)),
    row("economics.governor", Governor),
    row("economics.notice_policy", Drop(ONE_INTERLOCK)),
    row("research.default_depth", Drop(SURVEY_DEPTH)),
    row("research.agent_count", CopyTo("research.agent_count")),
    row("verify.odr_blocking", Drop(MODULE_ONLY)),
    row("verify.waiver_mode", Drop(NO_WAIVERS)),
    row("verify.retyped_rule_threshold", Drop(NO_RETYPED)),
    row("verify.jury_max_brier", Drop(NO_JURY)),
    row("verify.jury_max_co_error", Drop(NO_JURY)),
    row("verify.juror_wall_clock_seconds", Drop(NO_JURY)),
    row("preferences.auto_choose", AutoChoose),
    row("estimation.eu_minutes", Drop(VALIDATION_ONLY)),
    row("estimation.eu_basis", Drop(VALIDATION_ONLY)),
    row("audit.fix_safe", Drop(DEPRECATED)),
    row("ship.require_audit_pass", Drop(DEPRECATED)),
    row("ship.require_memory_review", Drop(DEPRECATED)),
    row("flow.budget.enforce", Drop(NO_CALLER)),
    row("flow.budget.multiplier", Drop(NO_CALLER)),
    row("vcs.checkpoint_requires_commit", Drop(MODULE_ONLY)),
    row("vcs.integration_commit_unit", Drop(COMMIT_RULES)),
    row("vcs.task_reference", Drop(COMMIT_RULES)),
    row("vcs.conventions.subject_style", Drop(SUBJECT_RULE)),
    row("vcs.coauthor.mode", CoauthorMode),
    row("vcs.coauthor.default_runtime", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.project.name", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.project.email", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.trailers.claude.name", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.trailers.claude.email", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.trailers.codex.name", Drop(FIXED_TRAILERS)),
    row("vcs.coauthor.trailers.codex.email", Drop(FIXED_TRAILERS)),
    row(
        "vcs.coauthor.require_trailer",
        CopyTo("vcs.coauthor.require_trailer"),
    ),
    row("daemon.proxy_enabled", Drop(HUB_WRITER)),
    row("daemon.idle_timeout_seconds", Drop(HUB_WRITER)),
    row("daemon.session_handle_ttl_seconds", Drop(DEPRECATED)),
    row("local.scratch_root", ScratchRoot),
    row("local.size_warn_mb", Drop(FIXED_LIFECYCLE)),
    row("worktrees.remove_when_clean", Drop(FIXED_LIFECYCLE)),
    // The deprecated keys outside the catalogue.
    row("flow.auto_accept.audit", Drop(DEPRECATED)),
    row("flow.auto_accept.polish", Drop(DEPRECATED)),
    row("flow.auto_accept.prep", Drop(DEPRECATED)),
    row("flow.auto_accept.research", Drop(DEPRECATED)),
    row("flow.auto_accept.review", Drop(DEPRECATED)),
    row("flow.auto_accept.ship", Drop(DEPRECATED)),
    row("polish.auto_apply_safe", Drop(DEPRECATED)),
    row("polish.deletion_policy", Drop(DEPRECATED)),
    row("vcs.auto_push", Drop(DEPRECATED)),
    row("vcs.pr_open", Drop(DEPRECATED)),
    // The retired keys.
    row("acceptance.commands.build", Drop(RETIRED)),
    row("acceptance.commands.lint", Drop(RETIRED)),
    row("acceptance.commands.tests", Drop(RETIRED)),
    row("acceptance.commands.typecheck", Drop(RETIRED)),
    row("acceptance.lint", Drop(RETIRED)),
    row("acceptance.required_before_ship", Drop(RETIRED)),
    row("acceptance.tests", Drop(RETIRED)),
    row("acceptance.typecheck", Drop(RETIRED)),
    row("audit.default_checks", Drop(RETIRED)),
    row("audit.default_level", Drop(RETIRED)),
    row("audit.flaky_retry_count", Drop(RETIRED)),
    row("cli.canonical_command", Drop(RETIRED)),
    row("cli.install_aliases", Drop(RETIRED)),
    row("cli.omit_ea_alias", Drop(RETIRED)),
    row("cli.preferred_command", Drop(RETIRED)),
    row("commands.inventory_policy", Drop(RETIRED)),
    row("config.layers_visible", Drop(RETIRED)),
    row("dispatch.role_tier_token_cap", Drop(RETIRED)),
    row("dispatch.routing", Drop(RETIRED)),
    row("dispatch.session_handle_ttl_seconds", Drop(RETIRED)),
    row("dispatch.session_policy_default", Drop(RETIRED)),
    row("docs.categories", Drop(RETIRED)),
    row("docs.generated_default_dir", Drop(RETIRED)),
    row("docs.generation_policy", Drop(RETIRED)),
    row("estimation.buckets", Drop(RETIRED)),
    row("estimation.calibration_profile", Drop(RETIRED)),
    row("estimation.display.eu_quantum", Drop(RETIRED)),
    row("estimation.display.show_category", Drop(RETIRED)),
    row("estimation.display.show_expected_time", Drop(RETIRED)),
    row("estimation.display.show_pessimistic_time", Drop(RETIRED)),
    row("estimation.display.show_raw_eu", Drop(RETIRED)),
    row(
        "estimation.display.time_quantum_over_2h_minutes",
        Drop(RETIRED),
    ),
    row(
        "estimation.display.time_quantum_under_2h_minutes",
        Drop(RETIRED),
    ),
    row("estimation.enabled", Drop(RETIRED)),
    row("estimation.idle_policy", Drop(RETIRED)),
    row("estimation.realtime_recalibration", Drop(RETIRED)),
    row("flow.advance_after.audit", Drop(RETIRED)),
    row("flow.advance_after.polish", Drop(RETIRED)),
    row("flow.advance_after.prep", Drop(RETIRED)),
    row("flow.advance_after.research", Drop(RETIRED)),
    row("flow.max_repair_cycles", Drop(RETIRED)),
    row("hooks.ask_on_fail", Drop(RETIRED)),
    row("hooks.enabled", Drop(RETIRED)),
    row("hooks.fail_closed", Drop(RETIRED)),
    row("hooks.fail_open", Drop(RETIRED)),
    row("hooks.policy", Drop(RETIRED)),
    row("hooks.timeout_seconds", Drop(RETIRED)),
    row("language.fast_extras", Drop(RETIRED)),
    row("language.runtime", Drop(RETIRED)),
    row("mcp.default_policy", Drop(RETIRED)),
    row("mcp.enabled", Drop(RETIRED)),
    row("mcp.env_ref_syntax", Drop(RETIRED)),
    row("mcp.manage_only_owner", Drop(RETIRED)),
    row("mcp.servers", Drop(RETIRED)),
    row("memory.auto_promote", Drop(RETIRED)),
    row("memory.max_injected_tokens", Drop(RETIRED)),
    row("memory.prune", Drop(RETIRED)),
    row("memory.review_on_polish", Drop(RETIRED)),
    row("memory.review_on_ship", Drop(RETIRED)),
    row("memory.stores", Drop(RETIRED)),
    row("planning.approval", Drop(RETIRED)),
    row("planning.auto_plan", Drop(RETIRED)),
    row("planning.max_parallel_waves", Drop(RETIRED)),
    row("planning.require_research_for_unknowns", Drop(RETIRED)),
    row("polish.include_agent_memory", Drop(RETIRED)),
    row("polish.include_memory", Drop(RETIRED)),
    row("preferences.scope_size", Drop(RETIRED)),
    row("preferences.solution_bias", Drop(RETIRED)),
    row("prep.auto_resume", Drop(RETIRED)),
    row("profiles.catalog", Drop(RETIRED)),
    row("profiles.certified", Drop(RETIRED)),
    row("profiles.conflict_resolution", Drop(RETIRED)),
    row("profiles.safety_policy", Drop(RETIRED)),
    row("project.code", Project(ProjectField::Code)),
    row("project.default_subproject", Drop(RETIRED)),
    row("project.default_track", Drop(RETIRED)),
    row("project.domains", Drop(RETIRED)),
    row("project.goals", Drop(RETIRED)),
    row("project.slug", Drop(RETIRED)),
    row("project.success_metrics", Drop(RETIRED)),
    row("project.title", Project(ProjectField::Name)),
    row("prose.block_on_lint", Drop(RETIRED)),
    row("prose.clarity_judge", Drop(RETIRED)),
    row("prose.level", Drop(RETIRED)),
    row("research.auto_save", Drop(RETIRED)),
    row("research.default_sources", Drop(RETIRED)),
    row("research.folder", Drop(RETIRED)),
    row("review.default_level", Drop(RETIRED)),
    row("review.post_default", Drop(RETIRED)),
    row("review.require_checks_before_approve", Drop(RETIRED)),
    row("review.template", Drop(RETIRED)),
    row("runtime.default", Drop(RETIRED)),
    row("runtime.fallback.max_backoff_seconds", Drop(RETIRED)),
    row("runtime.fallback.on_errors", Drop(RETIRED)),
    row("runtime.fallback.retry_policy", Drop(RETIRED)),
    row("runtime.slash_commands", Drop(RETIRED)),
    row("security.allow_destructive", Drop(RETIRED)),
    row("security.env_ref_syntax", Drop(RETIRED)),
    row("security.permission_mode", Drop(RETIRED)),
    row("security.secret_scan", Drop(RETIRED)),
    row("security.secrets_policy", Drop(RETIRED)),
    row("security.store_scan_before_checkpoint", Drop(RETIRED)),
    row("security.store_scan_on_finding", Drop(RETIRED)),
    row("ship.gauntlet", Drop(RETIRED)),
    row("ship.use_vcs_policy", Drop(RETIRED)),
    row("state_schema.id_padding", Drop(RETIRED)),
    row("state_schema.strictness", Drop(RETIRED)),
    row("statusline.color_mode", Drop(RETIRED)),
    row("statusline.glyph_mode", Drop(RETIRED)),
    row("statusline.modules_available", Drop(RETIRED)),
    row("statusline.modules_default", Drop(RETIRED)),
    row("statusline.rows", Drop(RETIRED)),
    row("storage.artifacts_dir", Drop(RETIRED)),
    row("storage.commit_jsonl", Drop(RETIRED)),
    row("storage.content_addressed_blobs", Drop(RETIRED)),
    row("storage.generated_index", Drop(RETIRED)),
    row("storage.lock_strategy", Drop(RETIRED)),
    row("storage.max_inline_chars", Drop(RETIRED)),
    row("storage.rendered_dir", Drop(RETIRED)),
    row("storage.state_path", Drop(RETIRED)),
    row("storage.stores_dir", Drop(RETIRED)),
    row("telemetry.aggregate_window", Drop(RETIRED)),
    row("telemetry.export.endpoint", Drop(RETIRED)),
    row("telemetry.export.format", Drop(RETIRED)),
    row("telemetry.window_default", Drop(RETIRED)),
    row("tui.eu_view.density", Drop(RETIRED)),
    row("tui.eu_view.fields", Drop(RETIRED)),
    row("ui.bare_command", Drop(RETIRED)),
    row("ui.color", Drop(RETIRED)),
    row("ui.dashboard_panes", Drop(RETIRED)),
    row("ui.refresh_ms", Drop(RETIRED)),
    row("ui.tour_completed", Drop(RETIRED)),
    row("vcs.auto_commit", Drop(RETIRED)),
    row("vcs.branch_pattern", Drop(RETIRED)),
    row("vcs.commit_template", Drop(RETIRED)),
    row("vcs.conventions.release.agent_driven", Drop(RETIRED)),
    row("vcs.conventions.release.cadence", Drop(RETIRED)),
    row("vcs.conventions.wave_trailer", Drop(RETIRED)),
    row("vcs.delete_branch_after_merge", Drop(RETIRED)),
    row("vcs.force_push", Drop(RETIRED)),
    row("vcs.pr_merge_method", Drop(RETIRED)),
    row("vcs.pr_template", Drop(RETIRED)),
    row("vcs.protected_branches", Drop(RETIRED)),
    row("vcs.require_ci_green", Drop(RETIRED)),
    row("vcs.require_review_before_merge", Drop(RETIRED)),
    row("vcs.squash_allowed", Drop(RETIRED)),
    row("verify.require_iter_audit_accepted", Drop(RETIRED)),
    row("workspace.code", Drop(RETIRED)),
    row("workspace.enabled", Drop(RETIRED)),
    row("workspace.repos", Drop(RETIRED)),
    row("workspace.state_path", Drop(RETIRED)),
    row("worktrees.enabled", Drop(RETIRED)),
    row("worktrees.merge_mode", Drop(RETIRED)),
    row("worktrees.preserve_on_conflict", Drop(RETIRED)),
    row("worktrees.root", Drop(RETIRED)),
    row("worktrees.use_for_parallel_writers", Drop(RETIRED)),
    row("worktrees.use_for_readonly_research", Drop(RETIRED)),
    row("worktrees.use_for_risky_changes", Drop(RETIRED)),
];

/// What became of one key read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Written to its target.
    Applied,
    /// Not written, for the reason given.
    Reported,
    /// Removed, for the reason given.
    Dropped,
    /// Not in the importer's table, so not written.
    Unmapped,
}

/// One row of the configuration report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportRow {
    /// The 0.7.4 file the key was read from.
    pub file: String,
    /// The dotted 0.7.4 key; a field of `economics.governor` is named by
    /// its own path.
    pub key: String,
    /// The v0.8 key the value maps to; `None` when it maps to none.
    pub target: Option<String>,
    /// What became of the value.
    pub action: Action,
    /// Why it was not applied as read; `None` for a plain copy.
    pub reason: Option<String>,
}

/// One configuration import: where the 0.7.4 files are read and where the
/// TOML files and the report are written.
#[derive(Debug, Clone, Copy)]
pub struct ConfigImport<'a> {
    /// The main checkout of the 0.7.4 tree, opened read-only; it may be the
    /// output repository's own.
    pub source: &'a Path,
    /// The repository the TOML files, the rule source and the report are
    /// written into.
    pub output: &'a Repo,
    /// The 0.7.4 user file; a file that does not exist is not converted.
    pub user_source: &'a Path,
    /// The importing instance's user file.
    pub user_output: &'a Path,
    /// The generation document's project, which the repository file takes.
    pub project: &'a ProjectName,
    /// The token that lets the import write the committed files.
    pub writer: &'a CommittedWriter,
}

/// Why a configuration import stopped. Nothing is written when it does.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The source tree holds branch overrides, which no layer reads.
    #[error(
        "{dir} is not imported, because no configuration layer reads branch overrides; move these files out of the tree first: [{}]",
        files.join(", "),
        dir = Repo::LEGACY_BRANCHES_DIR_REL
    )]
    BranchOverrides {
        /// Each file under `.ea/branches/`, relative to the source tree
        /// with `/` separators, in path order.
        files: Vec<String>,
    },
    /// A 0.7.4 file is not YAML in the subset, or holds no mapping.
    #[error(transparent)]
    Yaml(#[from] YamlError),
    /// A converted file does not load, because a value read does not fit
    /// its v0.8 key.
    #[error(transparent)]
    Load(#[from] LoadError),
    /// A file or folder could not be read.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
    /// A file could not be written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The three configuration files and how each is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Repository,
    Local,
    User,
}

impl FileKind {
    const fn layer(self) -> Layer {
        match self {
            Self::Repository => Layer::Repository,
            Self::Local => Layer::Local,
            Self::User => Layer::User,
        }
    }

    const fn source_label(self) -> &'static str {
        match self {
            Self::Repository => Repo::LEGACY_CONFIG_REL,
            Self::Local => Repo::LEGACY_LOCAL_CONFIG_REL,
            Self::User => USER_SOURCE_LABEL,
        }
    }

    /// Whether a value from `source` was written by a file of this kind;
    /// a user file also writes its `projects.<CODE>` table.
    const fn wrote(self, source: &Source) -> bool {
        matches!(
            (self, source),
            (Self::Repository, Source::Repository(_))
                | (Self::Local, Source::Local(_))
                | (Self::User, Source::User(_) | Source::Project(_))
        )
    }

    const fn target_label(self) -> &'static str {
        match self {
            Self::Repository => Repo::CONFIG_REL,
            Self::Local => Repo::LOCAL_CONFIG_REL,
            Self::User => USER_TARGET_LABEL,
        }
    }
}

/// Where a converted file is written.
enum Destination {
    /// A path relative to the output repository's main checkout.
    Repository(PathBuf),
    /// The importing instance's user file.
    User(PathBuf),
}

/// A converted file waiting to be written.
struct Converted {
    kind: FileKind,
    destination: Destination,
    text: String,
}

/// Converts the configuration files of `job.source` and copies its rule
/// source, writing nothing unless every converted file loads.
///
/// Each of `.ea/config.yaml`, `.ea/local/config.yaml` and the user file is
/// converted when it exists and its target does not. When its target
/// exists, the target is kept byte for byte and the file is compared with
/// it, as a cutover merge compares the repository file: every key has a
/// row, a converted value the kept file lacks or holds otherwise reported
/// and not applied. A file the existing report already lists was imported
/// by an earlier run, which a rerun repeats with no row. `.ea/rules.yaml`
/// is copied byte for byte when its target does not exist. When any file
/// is converted or compared, the report is written to
/// `.ea/local/runtime/import/config-report.json` of the output repository,
/// keeping the earlier rows of the files this run did not read.
///
/// Returns the report rows, in file order: the repository file, the local
/// file, then the user file. A run that converts and compares nothing
/// returns none.
///
/// # Errors
///
/// [`ConfigError::BranchOverrides`] when the source tree holds
/// `.ea/branches/`, [`ConfigError::Yaml`] for a source that is not YAML in
/// the subset or holds no mapping, [`ConfigError::Load`] for a converted
/// or kept file eawf-config refuses, [`ConfigError::Io`] for a source, a
/// kept file or the existing report that cannot be read, and
/// [`ConfigError::Store`] for a file that cannot be written.
pub fn import_config(job: &ConfigImport<'_>) -> Result<Vec<ReportRow>, ConfigError> {
    refuse_branch_overrides(job.source)?;
    let files = [
        (
            FileKind::Repository,
            job.source.join(native(Repo::LEGACY_CONFIG_REL)),
            Destination::Repository(native(Repo::CONFIG_REL)),
        ),
        (
            FileKind::Local,
            job.source.join(native(Repo::LEGACY_LOCAL_CONFIG_REL)),
            Destination::Repository(native(Repo::LOCAL_CONFIG_REL)),
        ),
        (
            FileKind::User,
            job.user_source.to_path_buf(),
            Destination::User(job.user_output.to_path_buf()),
        ),
    ];

    let earlier = read_report(job.output)?;
    let mut rows = Vec::new();
    let mut read = Vec::new();
    let mut converted = Vec::new();
    for (kind, source, destination) in files {
        let Some(text) = read_if_present(&source)? else {
            continue;
        };
        let kept = match &destination {
            Destination::Repository(rel) => read_if_present(&job.output.main_root.join(rel))?,
            Destination::User(path) => read_if_present(path)?,
        };
        match kept {
            None => {
                let (text, mut file_rows) = convert(kind, job.project, &text)?;
                rows.append(&mut file_rows);
                converted.push(Converted {
                    kind,
                    destination,
                    text,
                });
            }
            Some(_) if earlier.iter().any(|row| row.file == kind.source_label()) => continue,
            Some(kept) => rows.append(&mut kept_rows(kind, job.project, &text, &kept)?),
        }
        read.push(kind.source_label());
    }
    check_loads(&converted)?;

    for file in &converted {
        match &file.destination {
            Destination::Repository(rel) => {
                committed::write_file(job.output, rel, file.text.as_bytes(), Some(job.writer))?;
            }
            Destination::User(path) => write_user_file(path, &file.text)?,
        }
    }
    copy_rules(job)?;
    if !read.is_empty() {
        let mut report: Vec<ReportRow> = earlier
            .into_iter()
            .filter(|row| !read.contains(&row.file.as_str()))
            .collect();
        report.extend(rows.iter().cloned());
        write_report(job.output, &report)?;
    }
    Ok(rows)
}

/// Compares the 0.7.4 repository file of `source` with the output
/// repository's existing `.ea/config.toml`, which is kept byte for byte.
///
/// The 0.7.4 file is converted in memory. Every converted key whose value
/// differs from the kept file's, or is absent from it, is reported and not
/// applied; a key whose value the kept file already holds has no row; the
/// dropped, reported and unmapped rows of the conversion are kept as they
/// are. The rows are written to `.ea/local/runtime/import/config-report.json`
/// of the output repository. Nothing else is read or written: the local
/// and user files and `.ea/rules.yaml` stay as they are.
///
/// Returns the report rows in file order; none, and no report, when the
/// source has no `.ea/config.yaml`.
///
/// # Errors
///
/// [`ConfigError::Yaml`] for a source that is not YAML in the subset or
/// holds no mapping, [`ConfigError::Load`] when the kept file or the
/// converted one does not load, [`ConfigError::Io`] when a file cannot be
/// read, and [`ConfigError::Store`] when the report cannot be written.
pub fn merge_config(
    source: &Path,
    output: &Repo,
    project: &ProjectName,
) -> Result<Vec<ReportRow>, ConfigError> {
    let Some(legacy) = read_if_present(&source.join(native(Repo::LEGACY_CONFIG_REL)))? else {
        return Ok(Vec::new());
    };
    let config = output.config();
    let kept = fs::read_to_string(&config).map_err(|source| ConfigError::Io {
        path: config.clone(),
        source,
    })?;
    let rows = kept_rows(FileKind::Repository, project, &legacy, &kept)?;
    write_report(output, &rows)?;
    Ok(rows)
}

/// Converts the 0.7.4 file `legacy` of `kind` in memory and compares it
/// with `kept`, the text of its existing target: every converted key whose
/// value differs from the kept file's, or is absent from it, is reported
/// and not applied; a key whose value the kept file already holds has no
/// row; the dropped, reported and unmapped rows of the conversion stay.
fn kept_rows(
    kind: FileKind,
    project: &ProjectName,
    legacy: &str,
    kept: &str,
) -> Result<Vec<ReportRow>, ConfigError> {
    let (converted, rows) = convert(kind, project, legacy)?;
    let kept = effective(kind, kind.target_label(), kept)?;
    let converted_label = format!("converted {}", kind.source_label());
    let converted = effective(kind, &converted_label, &converted)?;
    Ok(rows
        .into_iter()
        .filter_map(|row| merged_row(row, kind, &kept, &converted))
        .collect())
}

/// The configuration report, relative to the main checkout.
pub(crate) fn report_rel() -> PathBuf {
    native(Repo::IMPORT_DIR_REL).join(REPORT_FILE)
}

/// The rows of `.ea/local/runtime/import/config-report.json` of `output`;
/// none when no import wrote it.
fn read_report(output: &Repo) -> Result<Vec<ReportRow>, ConfigError> {
    let path = output.main_root.join(report_rel());
    let Some(text) = read_if_present(&path)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&text).map_err(|error| ConfigError::Io {
        path,
        source: io::Error::from(error),
    })
}

/// Converts the text of one 0.7.4 file; returns the TOML text and the rows.
fn convert(
    kind: FileKind,
    project: &ProjectName,
    text: &str,
) -> Result<(String, Vec<ReportRow>), YamlError> {
    let mapping: Map<String, Value> = yaml::from_str(kind.source_label(), text)?;
    let mut conversion = Conversion::new(kind, project);
    let mut found = Vec::new();
    walk(&mapping, "", &mut found);
    for (key, value) in found {
        conversion.key(&key, value);
    }
    Ok((render(&conversion.tree), conversion.rows))
}

/// Resolves one layer file of `kind` alone, so each key shows the value
/// that file wrote.
fn effective(kind: FileKind, file: &str, text: &str) -> Result<Effective, LoadError> {
    let layer = Some(LayerText { file, text });
    let inputs = match kind {
        FileKind::Repository => LayerInputs {
            repository: layer,
            ..LayerInputs::default()
        },
        FileKind::Local => LayerInputs {
            local: layer,
            ..LayerInputs::default()
        },
        FileKind::User => LayerInputs {
            user: layer,
            ..LayerInputs::default()
        },
    };
    let layers = load::layers(&CATALOGUE, &inputs)?;
    Ok(merge::resolve(&CATALOGUE, &layers, &BTreeMap::new()))
}

/// Returns the row of a merge: an applied row becomes a reported one when
/// the kept file's value differs, and has no row when it is the same.
fn merged_row(
    row: ReportRow,
    kind: FileKind,
    kept: &Effective,
    converted: &Effective,
) -> Option<ReportRow> {
    let (Action::Applied, Some(target)) = (row.action, row.target.as_deref()) else {
        return Some(row);
    };
    let kept_value = written(kept, target, kind);
    let converted_value = written(converted, target, kind);
    // The files differ in positions, so only the values are compared.
    if kept_value.as_ref().map(|setter| &setter.value)
        == converted_value.as_ref().map(|setter| &setter.value)
    {
        return None;
    }
    let reason = if kept_value.is_some() {
        "differs from"
    } else {
        "absent from"
    };
    Some(ReportRow {
        action: Action::Reported,
        reason: Some(format!("{reason} {}, which is kept", kind.target_label())),
        ..row
    })
}

/// Returns the value the file of `kind` wrote for `target`: a key, or one
/// entry of a map key such as `routing.routes.default`. A guarded value the
/// ratchet held is still the value the file wrote.
fn written(effective: &Effective, target: &str, kind: FileKind) -> Option<Setter> {
    let resolved = effective.settings.get(target).or_else(|| {
        let (key, entry) = target.rsplit_once('.')?;
        effective.settings.get(key)?.entries.get(entry)
    })?;
    if let Some(value) = &resolved.value
        && kind.wrote(&resolved.winner)
    {
        return Some(Setter {
            source: resolved.winner.clone(),
            value: value.clone(),
        });
    }
    resolved
        .ratchet
        .iter()
        .map(|step| &step.setter)
        .chain(&resolved.overridden)
        .find(|setter| kind.wrote(&setter.source))
        .cloned()
}

fn read_if_present(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Refuses a source tree that holds `.ea/branches/`, listing every file
/// under it.
fn refuse_branch_overrides(source: &Path) -> Result<(), ConfigError> {
    let branches = source.join(native(Repo::LEGACY_BRANCHES_DIR_REL));
    if !branches.exists() {
        return Ok(());
    }
    let mut files = Vec::new();
    list_files(&branches, bare(Repo::LEGACY_BRANCHES_DIR_REL), &mut files)?;
    files.sort();
    Err(ConfigError::BranchOverrides { files })
}

fn list_files(dir: &Path, label: &str, files: &mut Vec<String>) -> Result<(), ConfigError> {
    let io_error = |source| ConfigError::Io {
        path: dir.to_path_buf(),
        source,
    };
    for entry in fs::read_dir(dir).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = format!("{label}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().map_err(io_error)?.is_dir() {
            list_files(&entry.path(), &name, files)?;
        } else {
            files.push(name);
        }
    }
    Ok(())
}

/// Collects each key of `mapping` the importer's table names, descending
/// through the tables on the way to one; any other key is collected where
/// the walk leaves the table, to be reported unmapped.
fn walk<'v>(mapping: &'v Map<String, Value>, prefix: &str, found: &mut Vec<(String, &'v Value)>) {
    for (name, value) in mapping {
        let key = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let below = format!("{key}.");
        let on_the_way = !LEGACY_KEYS.iter().any(|legacy| legacy.key == key)
            && LEGACY_KEYS
                .iter()
                .any(|legacy| legacy.key.starts_with(&below));
        match value.as_object() {
            Some(inner) if on_the_way => walk(inner, &key, found),
            Some(_) | None => found.push((key, value)),
        }
    }
}

/// A TOML table of the file being written.
type Table = BTreeMap<String, Node>;

/// A TOML table entry: a rendered value, or a table below it.
enum Node {
    Value(String),
    Table(Table),
}

/// The conversion of one file: the tree it writes and the rows it reports.
struct Conversion<'a> {
    kind: FileKind,
    project: &'a ProjectName,
    tree: Table,
    rows: Vec<ReportRow>,
}

impl<'a> Conversion<'a> {
    fn new(kind: FileKind, project: &'a ProjectName) -> Self {
        let mut tree = Table::new();
        tree.insert(
            "schema_version".to_owned(),
            Node::Value(quoted(SCHEMA_VERSION)),
        );
        if kind == FileKind::Repository {
            let fields = Table::from([
                ("code".to_owned(), Node::Value(quoted(&project.code))),
                ("name".to_owned(), Node::Value(quoted(&project.name))),
            ]);
            tree.insert("project".to_owned(), Node::Table(fields));
        }
        Self {
            kind,
            project,
            tree,
            rows: Vec::new(),
        }
    }

    fn report(&mut self, key: &str, target: Option<&str>, action: Action, reason: Option<String>) {
        self.rows.push(ReportRow {
            file: self.kind.source_label().to_owned(),
            key: key.to_owned(),
            target: target.map(str::to_owned),
            action,
            reason,
        });
    }

    /// Converts the value of one key by its rule in the importer's table.
    fn key(&mut self, key: &str, value: &Value) {
        let Some(legacy) = LEGACY_KEYS.iter().find(|legacy| legacy.key == key) else {
            let reason = Some("not a 0.7.4 configuration key".to_owned());
            return self.report(key, None, Action::Unmapped, reason);
        };
        match legacy.rule {
            Drop(reason) => self.report(key, None, Action::Dropped, Some(reason.to_owned())),
            Unmapped(reason) => self.report(key, None, Action::Unmapped, Some(reason.to_owned())),
            CopyTo(target) => self.apply(key, target, value, None),
            SchemaVersion => {
                let reason =
                    format!("written as \"{SCHEMA_VERSION}\"; the 0.7.4 value is not copied");
                self.report(key, Some("schema_version"), Action::Applied, Some(reason));
            }
            Project(field) => self.project_field(key, field, value),
            Profiles => self.profiles(key, value),
            AutoChoose => {
                if value == "off" {
                    self.apply(key, "approvals.forks", &Value::from("ask"), None);
                } else {
                    let reason = format!(
                        "{value} would loosen the guarded key approvals.forks; only off converts"
                    );
                    self.report(key, Some("approvals.forks"), Action::Reported, Some(reason));
                }
            }
            RuntimePreference => self.runtime_preference(key, value),
            Stall(target) => match value.as_i64() {
                Some(seconds) if seconds < MIN_STALL_SECONDS => {
                    let reason = format!("{seconds} is below the minimum of {MIN_STALL_SECONDS}");
                    self.report(key, Some(target), Action::Reported, Some(reason));
                }
                _ => self.apply(key, target, value, None),
            },
            PermissionWait => {
                let target = "providers.claude.permission_wait_seconds";
                if value.as_i64() == Some(0) {
                    let reason = "0 is not admitted: the wait is 1 to 120 seconds".to_owned();
                    self.report(key, Some(target), Action::Reported, Some(reason));
                } else {
                    self.apply(key, target, value, None);
                }
            }
            Governor => self.governor(key, value),
            CoauthorMode => {
                if value == "project" {
                    let reason = "the project identity is dropped".to_owned();
                    self.report(
                        key,
                        Some("vcs.coauthor.mode"),
                        Action::Reported,
                        Some(reason),
                    );
                } else {
                    self.apply(key, "vcs.coauthor.mode", value, None);
                }
            }
            ScratchRoot => {
                let target = "local.scratch_root";
                if self.refusal(target).is_none() && value == LEGACY_SCRATCH_ROOT {
                    let reason = "the 0.7.4 default is not copied: v0.8 never writes ~/.eawf/";
                    self.report(key, Some(target), Action::Dropped, Some(reason.to_owned()));
                } else {
                    self.apply(key, target, value, None);
                }
            }
        }
    }

    /// Returns why this file may not hold `target`, or `None` when it may.
    fn refusal(&self, target: &str) -> Option<String> {
        let setting = CATALOGUE
            .settings
            .iter()
            .find(|setting| is_key(setting.key, target))?;
        (!setting.layers.contains(&self.kind.layer())).then(|| {
            format!(
                "{target} may not be set in {} (scope {})",
                self.kind.target_label(),
                scope_name(setting.scope)
            )
        })
    }

    /// Writes `value` to `target` when this file may hold it and the value
    /// has a form in the TOML subset; reports it otherwise.
    fn apply(&mut self, key: &str, target: &str, value: &Value, reason: Option<String>) {
        if let Some(refused) = self.refusal(target) {
            return self.report(key, Some(target), Action::Reported, Some(refused));
        }
        if value.is_null() {
            let reason = Some("no value is set".to_owned());
            return self.report(key, Some(target), Action::Dropped, reason);
        }
        let Some(node) = node(value) else {
            let reason = Some("the value has no form in the TOML subset".to_owned());
            return self.report(key, Some(target), Action::Reported, reason);
        };
        let path: Vec<&str> = target.split('.').collect();
        insert(&mut self.tree, &path, node);
        self.report(key, Some(target), Action::Applied, reason);
    }

    /// Keeps the built-in profiles of a 0.7.4 list, adds `core` when
    /// absent, and reports each other id.
    fn profiles(&mut self, key: &str, value: &Value) {
        let target = "rules.profiles";
        let Some(ids) = value.as_array() else {
            return self.apply(key, target, value, None);
        };
        let built_in = |id: &Value| {
            id.as_str()
                .is_some_and(|id| BUILT_IN_PROFILES.contains(&id))
        };
        let (mut kept, others): (Vec<Value>, Vec<Value>) = ids.iter().cloned().partition(built_in);
        if !kept.iter().any(|id| id == "core") {
            kept.insert(0, Value::from("core"));
        }
        self.apply(key, target, &Value::Array(kept), None);
        for id in others {
            let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
            let reason = format!("not a built-in profile in 0.1.0: {id}");
            self.report(key, Some(target), Action::Reported, Some(reason));
        }
    }

    fn project_field(&mut self, key: &str, field: ProjectField, value: &Value) {
        let target = field.target();
        if let Some(refused) = self.refusal(target) {
            return self.report(key, Some(target), Action::Reported, Some(refused));
        }
        let document = match field {
            ProjectField::Code => &self.project.code,
            ProjectField::Name => &self.project.name,
        };
        if value.as_str() == Some(document.as_str()) {
            self.report(key, Some(target), Action::Applied, None);
        } else {
            let reason = format!(
                "{value} differs from the generation document's {document:?}, which is written"
            );
            self.report(key, Some(target), Action::Reported, Some(reason));
        }
    }

    fn runtime_preference(&mut self, key: &str, value: &Value) {
        let target = "routing.routes.default";
        let Some(entries) = value.as_array() else {
            let reason = format!("{value} is not a list of runtimes");
            return self.report(key, Some(target), Action::Reported, Some(reason));
        };
        let later: Vec<String> = entries.iter().skip(1).map(Value::to_string).collect();
        let later = (!later.is_empty())
            .then(|| format!("later entries are not converted: {}", later.join(", ")));
        match entries.first().and_then(Value::as_str) {
            Some("codex") => {
                let (model, effort) = CODEX_DEFAULT_ROUTE;
                let route = json!({ "provider": "codex", "model": model, "effort": effort });
                self.apply(key, target, &route, later);
            }
            Some("claude-code") => {
                let reason = ["the first entry is the built-in default provider".to_owned()]
                    .into_iter()
                    .chain(later)
                    .collect::<Vec<_>>()
                    .join("; ");
                self.report(key, None, Action::Dropped, Some(reason));
            }
            _ => {
                let first = entries.first().map_or_else(String::new, Value::to_string);
                let reason = [format!("the first entry {first} names no v0.8 provider")]
                    .into_iter()
                    .chain(later)
                    .collect::<Vec<_>>()
                    .join("; ");
                self.report(key, Some(target), Action::Reported, Some(reason));
            }
        }
    }

    fn governor(&mut self, key: &str, value: &Value) {
        let Some(fields) = value.as_object() else {
            let reason = format!("{value} is not a mapping");
            return self.report(key, None, Action::Reported, Some(reason));
        };
        for (field, value) in fields {
            let key = format!("{key}.{field}");
            match field.as_str() {
                "max_concurrent_runs" => self.apply(&key, "hub.max_runs", value, None),
                "max_in_flight_tokens" => self.apply(&key, "budget.inflight_tokens", value, None),
                "max_in_flight_cost_microusd" => {
                    let reason = "the budget interlock counts tokens, not cost".to_owned();
                    self.report(&key, None, Action::Dropped, Some(reason));
                }
                "admission" => {
                    let reason = "Run admission is the hub's and has no setting".to_owned();
                    self.report(&key, None, Action::Dropped, Some(reason));
                }
                _ => {
                    let reason = "not a field of economics.governor".to_owned();
                    self.report(&key, None, Action::Unmapped, Some(reason));
                }
            }
        }
    }
}

/// Whether `key` is the catalogue key `pattern`, whose `<p>` segment
/// stands for each provider.
fn is_key(pattern: &str, key: &str) -> bool {
    pattern.split('.').count() == key.split('.').count()
        && pattern
            .split('.')
            .zip(key.split('.'))
            .all(|(p, k)| p == k || (p == "<p>" && matches!(k, "claude" | "codex")))
}

const fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Repo => "repo",
        Scope::User => "user",
        Scope::Personal => "personal",
        Scope::Guarded => "guarded",
    }
}

/// Returns the TOML form of `value`: a table for a mapping, a rendered
/// value otherwise. `None` for a null, and for a list that holds anything
/// but plain values, which the subset writes only as an array of tables.
fn node(value: &Value) -> Option<Node> {
    match value {
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| Some((name.clone(), node(value)?)))
            .collect::<Option<Table>>()
            .map(Node::Table),
        Value::Array(items) => items
            .iter()
            .map(plain)
            .collect::<Option<Vec<_>>>()
            .map(|items| Node::Value(format!("[{}]", items.join(", ")))),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            plain(value).map(Node::Value)
        }
    }
}

/// Renders a string, number or boolean; `None` for anything else.
fn plain(value: &Value) -> Option<String> {
    match value {
        Value::Bool(flag) => Some(flag.to_string()),
        // A float keeps its decimal point, so it stays a float in TOML.
        Value::Number(number) => Some(number.as_i64().map_or_else(
            || {
                number
                    .as_f64()
                    .map_or_else(|| number.to_string(), |f| format!("{f:?}"))
            },
            |integer| integer.to_string(),
        )),
        Value::String(text) => Some(quoted(text)),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// A TOML basic string.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A key bare when TOML allows it, quoted otherwise.
fn key_text(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare { key.to_owned() } else { quoted(key) }
}

fn insert(table: &mut Table, path: &[&str], node: Node) {
    match path {
        [] => {}
        [last] => {
            table.insert((*last).to_owned(), node);
        }
        [first, rest @ ..] => {
            let entry = table
                .entry((*first).to_owned())
                .or_insert_with(|| Node::Table(Table::new()));
            if let Node::Table(inner) = entry {
                insert(inner, rest, node);
            }
        }
    }
}

/// Renders a file: the schema line, the root values, then each table that
/// holds a value or is empty under its own header, in key order.
fn render(tree: &Table) -> String {
    let mut out = format!("{SCHEMA_LINE}\n");
    render_table(&mut out, "", tree);
    out
}

fn render_table(out: &mut String, path: &str, table: &Table) {
    for (name, node) in table {
        if let Node::Value(value) = node {
            out.push_str(&format!("{} = {value}\n", key_text(name)));
        }
    }
    for (name, node) in table {
        if let Node::Table(inner) = node {
            let inner_path = if path.is_empty() {
                key_text(name)
            } else {
                format!("{path}.{}", key_text(name))
            };
            if inner.is_empty() || inner.values().any(|node| matches!(node, Node::Value(_))) {
                out.push_str(&format!("\n[{inner_path}]\n"));
            }
            render_table(out, &inner_path, inner);
        }
    }
}

/// Loads every converted file through eawf-config, as the hub will.
fn check_loads(converted: &[Converted]) -> Result<(), LoadError> {
    let text = |kind: FileKind| {
        converted
            .iter()
            .find(|file| file.kind == kind)
            .map(|file| LayerText {
                file: kind.target_label(),
                text: &file.text,
            })
    };
    load::layers(
        &CATALOGUE,
        &LayerInputs {
            user: text(FileKind::User),
            repository: text(FileKind::Repository),
            local: text(FileKind::Local),
        },
    )?;
    Ok(())
}

fn write_user_file(path: &Path, text: &str) -> Result<(), ConfigError> {
    let io_error = |source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    fs::write(path, text).map_err(io_error)
}

/// Copies `.ea/rules.yaml` byte for byte when the output has none.
fn copy_rules(job: &ConfigImport<'_>) -> Result<(), ConfigError> {
    let rel = native(Repo::RULES_REL);
    if job.output.rules().exists() {
        return Ok(());
    }
    let source = job.source.join(&rel);
    match fs::read(&source) {
        Ok(bytes) => Ok(committed::write_file(
            job.output,
            &rel,
            &bytes,
            Some(job.writer),
        )?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source_error) => Err(ConfigError::Io {
            path: source,
            source: source_error,
        }),
    }
}

fn write_report(output: &Repo, rows: &[ReportRow]) -> Result<(), ConfigError> {
    // Creates the import folder as a private one before the write.
    output
        .runtime(RuntimeKind::Import)
        .map_err(|source| ConfigError::Io {
            path: output.main_root.join(native(Repo::RUNTIME_DIR_REL)),
            source,
        })?;
    let rel = report_rel();
    // Serializing these rows cannot fail: every field is a string, an
    // optional string or a unit variant.
    let mut bytes = serde_json::to_vec_pretty(rows).unwrap_or_default();
    bytes.push(b'\n');
    Ok(committed::write_file(output, &rel, &bytes, None)?)
}

//! The app-server types the hub reads, generated from the pinned Codex
//! schema.
//!
//! `cargo xtask codex-types` writes this file from the codex 0.179.0 schema
//! under `crates/eawf-hub/data/codex/0.179.0/`; change the manifest in
//! `crates/xtask/src/codex_types.rs`, not this file. A field the hub reads
//! has a Rust type, every other field the schema declares is kept as a raw
//! JSON value, and a field the schema does not declare is refused.

use serde::{Deserialize, Serialize};

/// The method names of the requests and notifications the hub speaks.
pub mod method {
    /// `initialize`, a request the hub sends: params [`InitializeParams`](super::InitializeParams), result [`InitializeResponse`](super::InitializeResponse).
    pub const INITIALIZE: &str = "initialize";

    /// `initialized`, a notification the hub sends: params kept raw.
    pub const INITIALIZED: &str = "initialized";

    /// `account/read`, a request the hub sends: params [`GetAccountParams`](super::GetAccountParams), result [`GetAccountResponse`](super::GetAccountResponse).
    pub const ACCOUNT_READ: &str = "account/read";

    /// `model/list`, a request the hub sends: params [`ModelListParams`](super::ModelListParams), result [`ModelListResponse`](super::ModelListResponse).
    pub const MODEL_LIST: &str = "model/list";

    /// `thread/start`, a request the hub sends: params [`ThreadStartParams`](super::ThreadStartParams), result [`ThreadStartResponse`](super::ThreadStartResponse).
    pub const THREAD_START: &str = "thread/start";

    /// `turn/start`, a request the hub sends: params [`TurnStartParams`](super::TurnStartParams), result [`TurnStartResponse`](super::TurnStartResponse).
    pub const TURN_START: &str = "turn/start";

    /// `turn/steer`, a request the hub sends: params [`TurnSteerParams`](super::TurnSteerParams), result [`TurnSteerResponse`](super::TurnSteerResponse).
    pub const TURN_STEER: &str = "turn/steer";

    /// `turn/interrupt`, a request the hub sends: params [`TurnInterruptParams`](super::TurnInterruptParams), result [`TurnInterruptResponse`](super::TurnInterruptResponse).
    pub const TURN_INTERRUPT: &str = "turn/interrupt";

    /// `turn/completed`, a notification Codex sends: params [`TurnCompletedNotification`](super::TurnCompletedNotification).
    pub const TURN_COMPLETED: &str = "turn/completed";

    /// `item/completed`, a notification Codex sends: params [`ItemCompletedNotification`](super::ItemCompletedNotification).
    pub const ITEM_COMPLETED: &str = "item/completed";

    /// `error`, a notification Codex sends: params [`ErrorNotification`](super::ErrorNotification).
    pub const ERROR: &str = "error";

    /// `thread/tokenUsage/updated`, a notification Codex sends: params [`ThreadTokenUsageUpdatedNotification`](super::ThreadTokenUsageUpdatedNotification).
    pub const THREAD_TOKEN_USAGE_UPDATED: &str = "thread/tokenUsage/updated";

    /// `account/rateLimits/updated`, a notification Codex sends: params [`AccountRateLimitsUpdatedNotification`](super::AccountRateLimitsUpdatedNotification).
    pub const ACCOUNT_RATE_LIMITS_UPDATED: &str = "account/rateLimits/updated";

    /// `item/commandExecution/requestApproval`, a request Codex sends: params [`CommandExecutionRequestApprovalParams`](super::CommandExecutionRequestApprovalParams), result [`CommandExecutionRequestApprovalResponse`](super::CommandExecutionRequestApprovalResponse).
    pub const COMMAND_EXECUTION_REQUEST_APPROVAL: &str = "item/commandExecution/requestApproval";

    /// `item/fileChange/requestApproval`, a request Codex sends: params [`FileChangeRequestApprovalParams`](super::FileChangeRequestApprovalParams), result [`FileChangeRequestApprovalResponse`](super::FileChangeRequestApprovalResponse).
    pub const FILE_CHANGE_REQUEST_APPROVAL: &str = "item/fileChange/requestApproval";

    /// `item/permissions/requestApproval`, a request Codex sends: params [`PermissionsRequestApprovalParams`](super::PermissionsRequestApprovalParams), result [`PermissionsRequestApprovalResponse`](super::PermissionsRequestApprovalResponse).
    pub const PERMISSIONS_REQUEST_APPROVAL: &str = "item/permissions/requestApproval";

    /// `item/tool/call`, a request Codex sends: params kept raw.
    pub const TOOL_CALL: &str = "item/tool/call";

    /// `item/tool/requestUserInput`, a request Codex sends: params kept raw.
    pub const TOOL_REQUEST_USER_INPUT: &str = "item/tool/requestUserInput";

    /// `mcpServer/elicitation/request`, a request Codex sends: params kept raw, result [`McpServerElicitationRequestResponse`](super::McpServerElicitationRequestResponse).
    pub const MCP_SERVER_ELICITATION_REQUEST: &str = "mcpServer/elicitation/request";
}

/// A line Codex writes: a request, a notification, or the answer to a
/// request the hub sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Request(JSONRPCRequest),
    Notification(ServerNotification),
    Response(JSONRPCResponse),
    Error(JSONRPCError),
}

/// A request that expects a response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JSONRPCRequest {
    pub id: RequestId,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,

    /// Optional W3C Trace Context for distributed tracing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<serde_json::Value>,
}

/// A notification which does not expect a response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JSONRPCNotification {
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

/// A successful (non-error) response to a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JSONRPCResponse {
    pub id: RequestId,
    pub result: serde_json::Value,
}

/// A response to a request that indicates an error occurred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JSONRPCError {
    pub error: JSONRPCErrorError,
    pub id: RequestId,
}

/// `JSONRPCErrorError` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JSONRPCErrorError {
    pub code: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    pub message: String,
}

/// `RequestId` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    Integer(i64),
}

/// Notification sent from the server to the client.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerNotification {
    /// Unix timestamp (in milliseconds) when app-server emitted this notification.
    #[serde(rename = "emittedAtMs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitted_at_ms: Option<i64>,
    pub method: String,
    pub params: serde_json::Value,
}

/// `InitializeParams` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<InitializeCapabilities>,
    #[serde(rename = "clientInfo")]
    pub client_info: ClientInfo,
}

/// `ClientInfo` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub version: String,
}

/// Client-declared capabilities negotiated during initialize.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeCapabilities {
    /// Opt into receiving experimental API methods and fields.
    #[serde(rename = "experimentalApi")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_api: Option<bool>,

    /// Use explicit gateway OAuth login instead of automatic browser authorization. Applies to this app-server's gateway runtime; later connections cannot undo it.
    #[serde(rename = "explicitGatewayOauth")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_gateway_oauth: Option<serde_json::Value>,

    /// MCP extension settings declared by the app-server client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<serde_json::Value>,

    /// Legacy opt-in for the `openai/form` MCP extension.
    ///
    /// New clients should declare `openai/form` in [`Self::extensions`].
    #[serde(rename = "mcpServerOpenaiFormElicitation")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_openai_form_elicitation: Option<serde_json::Value>,

    /// Exact notification method names that should be suppressed for this connection (for example `thread/started`).
    #[serde(rename = "optOutNotificationMethods")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opt_out_notification_methods: Option<Vec<String>>,

    /// Opt into `attestation/generate` requests for upstream `x-oai-attestation`.
    #[serde(rename = "requestAttestation")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_attestation: Option<serde_json::Value>,

    /// Present `humanCommand` approvals to a person and return only a one-time decision. Requires `experimentalApi`. Pending requests can be replayed to compatible clients.
    #[serde(rename = "requiredHumanApproval")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_human_approval: Option<serde_json::Value>,
}

/// `InitializeResponse` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeResponse {
    /// Absolute path to the server's $CODEX_HOME directory.
    #[serde(rename = "codexHome")]
    pub codex_home: serde_json::Value,

    /// Platform family for the running app-server target, for example `"unix"` or `"windows"`.
    #[serde(rename = "platformFamily")]
    pub platform_family: serde_json::Value,

    /// Operating system for the running app-server target, for example `"macos"`, `"linux"`, or `"windows"`.
    #[serde(rename = "platformOs")]
    pub platform_os: serde_json::Value,
    #[serde(rename = "userAgent")]
    pub user_agent: String,
}

/// `GetAccountParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetAccountParams {
    /// When `true`, requests a proactive token refresh before returning.
    ///
    /// In managed auth mode this triggers the normal refresh-token flow. In external auth mode this flag is ignored. Clients should refresh tokens themselves and call `account/login/start` with `chatgptAuthTokens`.
    #[serde(rename = "refreshToken")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<bool>,
}

/// `GetAccountResponse` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetAccountResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<Account>,
    #[serde(rename = "requiresOpenaiAuth")]
    pub requires_openai_auth: bool,

    /// ChatGPT user ID belonging to this account response, when available.
    #[serde(rename = "userId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<serde_json::Value>,
    #[serde(rename = "workspaceRouting")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_routing: Option<serde_json::Value>,
}

/// `Account` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Account {
    #[serde(rename = "apiKey")]
    ApiKey(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "chatgpt")]
    Chatgpt(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "amazonBedrock")]
    AmazonBedrock(serde_json::Map<String, serde_json::Value>),

    /// Google Cloud Vertex AI with externally managed credentials.
    #[serde(rename = "gcp")]
    Gcp(serde_json::Map<String, serde_json::Value>),
}

/// `ModelListParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListParams {
    /// Opaque pagination cursor returned by a previous call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,

    /// When true, include models that are hidden from the default picker list.
    #[serde(rename = "includeHidden")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_hidden: Option<bool>,

    /// Optional page size; defaults to a reasonable server-side value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,

    /// List models for this configured provider instead of the app-server default.
    #[serde(rename = "modelProvider")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<serde_json::Value>,
}

/// `ModelListResponse` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListResponse {
    pub data: Vec<Model>,

    /// Opaque cursor to pass to the next call to continue after the last item. If None, there are no more items to return.
    #[serde(rename = "nextCursor")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `Model` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// Deprecated: use `serviceTiers` instead.
    #[serde(rename = "additionalSpeedTiers")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_speed_tiers: Option<serde_json::Value>,
    #[serde(rename = "availabilityNux")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_nux: Option<serde_json::Value>,

    /// Null when the catalog does not provide access-program metadata.
    #[serde(rename = "availableAccessPrograms")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_access_programs: Option<serde_json::Value>,
    #[serde(rename = "defaultReasoningEffort")]
    pub default_reasoning_effort: ReasoningEffort,

    /// Catalog default service tier id for this model, when one is configured.
    #[serde(rename = "defaultServiceTier")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_service_tier: Option<serde_json::Value>,
    pub description: serde_json::Value,
    #[serde(rename = "displayName")]
    pub display_name: serde_json::Value,
    pub hidden: bool,
    pub id: String,
    #[serde(rename = "inputModalities")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<serde_json::Value>,
    #[serde(rename = "isDefault")]
    pub is_default: bool,
    pub model: String,
    #[serde(rename = "modelSpecialty")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_specialty: Option<serde_json::Value>,

    /// Multi-agent runtime declared by this model, when available.
    #[serde(rename = "multiAgentVersion")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_version: Option<serde_json::Value>,
    #[serde(rename = "serviceTiers")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tiers: Option<serde_json::Value>,
    #[serde(rename = "supportedReasoningEfforts")]
    pub supported_reasoning_efforts: Vec<ReasoningEffortOption>,

    /// @deprecated Always false; models no longer support personality selection.
    #[serde(rename = "supportsPersonality")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_personality: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<serde_json::Value>,
    #[serde(rename = "upgradeInfo")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_info: Option<serde_json::Value>,
}

/// `ReasoningEffortOption` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningEffortOption {
    pub description: String,
    #[serde(rename = "reasoningEffort")]
    pub reasoning_effort: ReasoningEffort,
}

/// A non-empty reasoning effort value advertised by the model.
pub type ReasoningEffort = String;

/// `ThreadStartParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadStartParams {
    /// Allow a provider with an authoritative static model catalog to replace an unavailable requested model with its default.
    #[serde(rename = "allowProviderModelFallback")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_provider_model_fallback: Option<serde_json::Value>,
    #[serde(rename = "approvalPolicy")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<AskForApproval>,

    /// Override where approval requests are routed for review on this thread and subsequent turns.
    #[serde(rename = "approvalsReviewer")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<serde_json::Value>,
    #[serde(rename = "baseInstructions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,

    /// Initial Daybreak choice for this persistent thread. Omitted or null leaves it unset. This does not select a turn's `cyberAccessProgram` or grant access. Not supported for ephemeral threads.
    #[serde(rename = "daybreakEnabled")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daybreak_enabled: Option<serde_json::Value>,

    /// False opts this new root out of Daybreak propagation unless managed policy requires it. Omitted, null, or true uses the configured enrollment rule.
    #[serde(rename = "daybreakProgramPropagationEnrolled")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daybreak_program_propagation_enrolled: Option<serde_json::Value>,
    #[serde(rename = "developerInstructions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
    #[serde(rename = "dynamicTools")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_tools: Option<serde_json::Value>,

    /// Optional sticky environments for this thread.
    ///
    /// Omitted selects the default environment when environment access is enabled. Empty disables environment access for turns that do not provide a turn override. Only a sole selection is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environments: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,

    /// If true, opt into emitting raw Responses API items on the event stream. This is for internal use only (e.g. Codex Cloud).
    #[serde(rename = "experimentalRawEvents")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_raw_events: Option<serde_json::Value>,

    /// Persisted thread history contract to use for this new thread.
    #[serde(rename = "historyMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_mode: Option<serde_json::Value>,

    /// Start a fresh ephemeral thread without inherited instructions, MCP or built-in tools.
    #[serde(rename = "isolatedDynamicTools")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_dynamic_tools: Option<serde_json::Value>,

    /// Test-only experimental field used to validate experimental gating and schema filtering behavior in a stable way.
    #[serde(rename = "mockExperimentalField")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_experimental_field: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "modelProvider")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<serde_json::Value>,

    /// @deprecated Ignored. Use Ultra reasoning effort for proactive multi-agent behavior.
    #[serde(rename = "multiAgentMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_mode: Option<serde_json::Value>,

    /// Named profile id for this thread. Cannot be combined with `sandbox`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<serde_json::Value>,

    /// @deprecated `friendly` and `pragmatic` no longer select a style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personality: Option<serde_json::Value>,

    /// Optional project identity for this new thread. Durable threads persist the assignment; ephemeral threads expose it only in live responses.
    #[serde(rename = "projectId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<serde_json::Value>,

    /// Replace the thread's runtime workspace roots. Paths must be absolute.
    #[serde(rename = "runtimeWorkspaceRoots")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_workspace_roots: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,

    /// Capability roots selected for this thread by the hosting platform.
    #[serde(rename = "selectedCapabilityRoots")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_capability_roots: Option<serde_json::Value>,
    #[serde(rename = "serviceName")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<serde_json::Value>,
    #[serde(rename = "serviceTier")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<serde_json::Value>,
    #[serde(rename = "sessionStartSource")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_start_source: Option<serde_json::Value>,

    /// Optional client-supplied analytics source classification for this thread.
    #[serde(rename = "threadSource")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_source: Option<serde_json::Value>,

    /// Select MCP with true or native web search with false. If Apps is unavailable or managed settings require standalone search, Core uses native routing, including its existing hosted fallback. Omit to use existing routing.
    #[serde(rename = "useSearchMcp")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_search_mcp: Option<serde_json::Value>,
}

/// `AskForApproval` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AskForApproval {
    #[serde(rename = "untrusted")]
    Untrusted,
    #[serde(rename = "on-request")]
    OnRequest,
    #[serde(rename = "never")]
    Never,
    #[serde(rename = "granular")]
    Granular(serde_json::Value),
}

/// `SandboxMode` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxMode {
    #[serde(rename = "read-only")]
    ReadOnly,
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    #[serde(rename = "danger-full-access")]
    DangerFullAccess,
}

/// `ThreadStartResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadStartResponse {
    /// Named or implicit built-in profile that produced the active permissions, when known.
    #[serde(rename = "activePermissionProfile")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_permission_profile: Option<serde_json::Value>,
    #[serde(rename = "approvalPolicy")]
    pub approval_policy: serde_json::Value,

    /// Reviewer currently used for approval requests on this thread.
    #[serde(rename = "approvalsReviewer")]
    pub approvals_reviewer: serde_json::Value,
    pub cwd: serde_json::Value,

    /// Saved list of disabled plugin IDs. Does not yet filter plugin capabilities.
    #[serde(rename = "disabledPluginIds")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_plugin_ids: Option<serde_json::Value>,

    /// Environment-native paths to instruction source files currently loaded for this thread.
    #[serde(rename = "instructionSources")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction_sources: Option<serde_json::Value>,

    /// True only when the host applied the requested dynamic-only startup policy.
    #[serde(rename = "isolatedDynamicTools")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_dynamic_tools: Option<serde_json::Value>,
    pub model: String,
    #[serde(rename = "modelProvider")]
    pub model_provider: serde_json::Value,

    /// @deprecated Always `explicitRequestOnly`. Use `reasoningEffort` for Ultra behavior.
    #[serde(rename = "multiAgentMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_mode: Option<serde_json::Value>,
    #[serde(rename = "reasoningEffort")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,

    /// Thread-scoped runtime workspace roots used to materialize `:workspace_roots`.
    #[serde(rename = "runtimeWorkspaceRoots")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_workspace_roots: Option<serde_json::Value>,

    /// Legacy sandbox policy retained for compatibility. Experimental clients should prefer `activePermissionProfile` for profile provenance.
    pub sandbox: serde_json::Value,
    #[serde(rename = "serviceTier")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<serde_json::Value>,
    pub thread: Thread,
}

/// `Thread` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thread {
    /// Optional random unique nickname assigned to an AgentControl-spawned sub-agent.
    #[serde(rename = "agentNickname")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_nickname: Option<serde_json::Value>,

    /// Optional role (agent_role) assigned to an AgentControl-spawned sub-agent.
    #[serde(rename = "agentRole")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_role: Option<serde_json::Value>,

    /// Parent that owns this persisted attached thread, independent of fork or spawn lineage.
    #[serde(rename = "attachedToThreadId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attached_to_thread_id: Option<serde_json::Value>,

    /// Whether the app server accepts direct turn input for this loaded thread. `None` means the capability is unavailable, such as for an unloaded stored thread.
    #[serde(rename = "canAcceptDirectInput")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_accept_direct_input: Option<serde_json::Value>,

    /// Version of the CLI that created the thread.
    #[serde(rename = "cliVersion")]
    pub cli_version: String,

    /// Unix timestamp (in seconds) when the thread was created.
    #[serde(rename = "createdAt")]
    pub created_at: serde_json::Value,

    /// Working directory captured for the thread.
    pub cwd: serde_json::Value,

    /// Saved Daybreak choice, independent of turn execution. Null if unset.
    #[serde(rename = "daybreakEnabled")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daybreak_enabled: Option<serde_json::Value>,

    /// Whether the live thread joined the Daybreak propagation experiment at startup. Null when only stored metadata is available. Older servers can omit this field.
    #[serde(rename = "daybreakProgramPropagationEnrolled")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daybreak_program_propagation_enrolled: Option<serde_json::Value>,

    /// Current environments for a loaded thread. Only a sole selection is the default. `null` means the thread is not loaded or the server does not expose its selection. An empty list means no environments are selected. This does not report connection status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environments: Option<serde_json::Value>,

    /// Whether the thread is ephemeral and should not be materialized on disk.
    pub ephemeral: serde_json::Value,

    /// Optional implementation-specific thread data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,

    /// Source thread id when this thread was created by forking another thread.
    #[serde(rename = "forkedFromId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from_id: Option<serde_json::Value>,

    /// Optional Git metadata captured when the thread was created.
    #[serde(rename = "gitInfo")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_info: Option<serde_json::Value>,

    /// Persisted thread history contract selected when this thread was created.
    #[serde(rename = "historyMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_mode: Option<serde_json::Value>,

    /// Identifier for this thread. Codex-generated thread IDs are UUIDv7.
    pub id: String,

    /// Current configured model when loaded, otherwise the latest persisted model. Null when unavailable. This is not per-turn execution telemetry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// Model provider used for this thread (for example, 'openai').
    #[serde(rename = "modelProvider")]
    pub model_provider: serde_json::Value,

    /// Optional user-facing thread title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<serde_json::Value>,

    /// Originator recorded when the thread was created, independent of its current client or executor. Null when the recorded originator is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub originator: Option<serde_json::Value>,

    /// The ID of the parent thread. This will only be set if this thread is a subagent.
    #[serde(rename = "parentThreadId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<serde_json::Value>,

    /// [UNSTABLE] Path to the thread on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<serde_json::Value>,

    /// Usually the first user message in the thread, if available.
    pub preview: serde_json::Value,

    /// Canonical project assignment owned by app-server, if any.
    #[serde(rename = "projectId")]
    pub project_id: serde_json::Value,

    /// Current configured reasoning effort when loaded, otherwise the latest persisted effort. Null when unset or unavailable. This is not per-turn execution telemetry.
    #[serde(rename = "reasoningEffort")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,

    /// Unix timestamp (in seconds) used for thread recency ordering.
    #[serde(rename = "recencyAt")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recency_at: Option<serde_json::Value>,

    /// The independently persisted section selected for this thread, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<serde_json::Value>,

    /// Unix timestamp in seconds when the thread entered its current section.
    #[serde(rename = "sectionEnteredAt")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_entered_at: Option<serde_json::Value>,

    /// Session id shared by threads that belong to the same session tree.
    #[serde(rename = "sessionId")]
    pub session_id: serde_json::Value,

    /// Origin of the thread (CLI, VSCode, codex exec, codex app-server, etc.).
    pub source: serde_json::Value,

    /// Current runtime status for the thread.
    pub status: serde_json::Value,

    /// Optional analytics source classification for this thread.
    #[serde(rename = "threadSource")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_source: Option<serde_json::Value>,

    /// Only populated on `thread/resume`, `thread/fork`, and `thread/read` (when `includeTurns` is true) responses. For all other responses and notifications returning a Thread, the turns field will be an empty list.
    pub turns: serde_json::Value,

    /// Unix timestamp (in seconds) when the thread was last updated.
    #[serde(rename = "updatedAt")]
    pub updated_at: serde_json::Value,
}

/// `TurnStartParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnStartParams {
    /// Client-provided context fragments keyed by an opaque source identifier. Omit this field or pass `null` to keep the current set. Pass a map to replace the set when the input is delivered, or `{}` to clear it. Clearing the set leaves previously recorded messages in the conversation history.
    #[serde(rename = "additionalContext")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<serde_json::Value>,

    /// Override the approval policy for this turn and subsequent turns.
    #[serde(rename = "approvalPolicy")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<AskForApproval>,

    /// Override where approval requests are routed for review on this turn and subsequent turns.
    #[serde(rename = "approvalsReviewer")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<serde_json::Value>,
    #[serde(rename = "clientUserMessageId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_user_message_id: Option<serde_json::Value>,

    /// EXPERIMENTAL - Set a pre-set collaboration mode. Takes precedence over model, reasoning_effort, and developer instructions if set.
    ///
    /// For `collaboration_mode.settings.developer_instructions`, `null` means "use the built-in instructions for the selected mode".
    #[serde(rename = "collaborationMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collaboration_mode: Option<serde_json::Value>,

    /// Override the working directory for this turn and subsequent turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,

    /// EXPERIMENTAL - Request an authorized cyber program for this turn. Omission preserves automatic behavior. This does not grant access.
    #[serde(rename = "cyberAccessProgram")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cyber_access_program: Option<serde_json::Value>,

    /// Replace this thread's disabled plugin IDs. Omitted/null preserves the list; [] clears it.
    #[serde(rename = "disabledPluginIds")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_plugin_ids: Option<serde_json::Value>,

    /// Override the reasoning effort for this turn and subsequent turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,

    /// Optional environments for this turn and subsequent turns.
    ///
    /// Omitted uses the thread sticky environments. Empty disables environment access for this turn. Only a sole selection is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environments: Option<serde_json::Value>,
    pub input: Vec<UserInput>,

    /// Override the model for this turn and subsequent turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// @deprecated Ignored. Use `effort: "ultra"` for proactive multi-agent behavior.
    #[serde(rename = "multiAgentMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_mode: Option<serde_json::Value>,

    /// Optional JSON Schema used to constrain the final assistant message for this turn.
    #[serde(rename = "outputSchema")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,

    /// ID of the turn that caused this new turn to start.
    ///
    /// Set this when starting work on behalf of another turn, such as delegated work in a different thread. Leave unset for work started directly by the user. Ignored when this request adds input to an active turn.
    #[serde(rename = "parentTurnId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<serde_json::Value>,

    /// Select a named permissions profile id for this turn and subsequent turns. Cannot be combined with `sandboxPolicy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<serde_json::Value>,

    /// @deprecated `friendly` and `pragmatic` no longer select a style. Changing this does not rewrite the thread's existing instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personality: Option<serde_json::Value>,

    /// Optional metadata to enrich Codex's ResponsesAPI turn metadata. Replaces unprotected client-provided entries when supplied; an empty map clears them.
    ///
    /// Ordinary entries are flattened into the JSON string sent as `client_metadata["x-codex-turn-metadata"]` on Responses API HTTP and WebSocket requests. Reserved keys such as `session_id`, `thread_id`, `turn_id`, and `window_id` cannot be overridden.
    ///
    /// `ws_request_header_oai_client_session` supplies client-session attribution when this request starts a turn. Core forwards it as a top-level `client_metadata` entry on eligible Responses API WebSocket requests. If both metadata maps supply the key, the patch value wins.
    #[serde(rename = "responsesapiClientMetadata")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub responsesapi_client_metadata: Option<serde_json::Value>,

    /// Merge entries into the ResponsesAPI turn metadata without removing existing entries. Applied after `responsesapiClientMetadata` if both are provided. The same reserved-key rules and turn-start session attribution exception apply.
    #[serde(rename = "responsesapiClientMetadataPatch")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub responsesapi_client_metadata_patch: Option<serde_json::Value>,

    /// ID of the first turn in the chain of work that led to this new turn.
    ///
    /// When setting `parentTurnId`, set this to the parent turn's `rootTurnId` when known. This keeps descendant work attributed to the original turn. If omitted, the new turn becomes its own root. Ignored when this request adds input to an active turn.
    #[serde(rename = "rootTurnId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_turn_id: Option<serde_json::Value>,

    /// Replace the thread's runtime workspace roots for this turn and subsequent turns. Paths must be absolute.
    #[serde(rename = "runtimeWorkspaceRoots")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_workspace_roots: Option<serde_json::Value>,

    /// Override the sandbox policy for this turn and subsequent turns.
    #[serde(rename = "sandboxPolicy")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<SandboxPolicy>,

    /// Override the service tier for this turn and subsequent turns.
    #[serde(rename = "serviceTier")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<serde_json::Value>,

    /// Override the service tier only when this request starts a new turn. Use "default" for standard speed. Omitted or null inherits the thread's tier. Does not change the thread's tier or a turn being steered.
    #[serde(rename = "serviceTierForTurn")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier_for_turn: Option<serde_json::Value>,

    /// Override the reasoning summary for this turn and subsequent turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<serde_json::Value>,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "toolOutput")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<serde_json::Value>,

    /// Optional source classification for the caller that starts this turn. Ignored when this request steers an already-active turn.
    #[serde(rename = "turnTrigger")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_trigger: Option<serde_json::Value>,
}

/// `UserInput` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum UserInput {
    #[serde(rename = "text")]
    Text(Box<TextUserInput>),
    #[serde(rename = "image")]
    Image(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "localImage")]
    LocalImage(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "audio")]
    Audio(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "localAudio")]
    LocalAudio(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "skill")]
    Skill(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "mention")]
    Mention(serde_json::Map<String, serde_json::Value>),
}

/// `TextUserInput` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextUserInput {
    pub text: String,

    /// UI-defined spans within `text` used to render or persist special elements.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_elements: Option<serde_json::Value>,
}

/// `SandboxPolicy` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SandboxPolicy {
    #[serde(rename = "dangerFullAccess")]
    DangerFullAccess(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "readOnly")]
    ReadOnly(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "externalSandbox")]
    ExternalSandbox(Box<ExternalSandboxSandboxPolicy>),
    #[serde(rename = "workspaceWrite")]
    WorkspaceWrite(serde_json::Map<String, serde_json::Value>),
}

/// `ExternalSandboxSandboxPolicy` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalSandboxSandboxPolicy {
    #[serde(rename = "networkAccess")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_access: Option<NetworkAccess>,
}

/// `NetworkAccess` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkAccess {
    #[serde(rename = "restricted")]
    Restricted,
    #[serde(rename = "enabled")]
    Enabled,
}

/// `TurnStartResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnStartResponse {
    pub turn: Turn,
}

/// `Turn` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    /// Opaque identifier supplied by the caller when starting this turn, if any.
    #[serde(rename = "clientTurnId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_turn_id: Option<serde_json::Value>,

    /// Unix timestamp (in seconds) when the turn completed.
    #[serde(rename = "completedAt")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<serde_json::Value>,

    /// Duration between turn start and completion in milliseconds, if known.
    #[serde(rename = "durationMs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<serde_json::Value>,

    /// Error associated with a failed or interrupted turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<TurnError>,

    /// Identifier for this turn. Codex-generated turn IDs are UUIDv7.
    pub id: String,

    /// Thread items currently included in this turn payload.
    pub items: serde_json::Value,

    /// Describes how much of `items` has been loaded for this turn.
    #[serde(rename = "itemsView")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items_view: Option<serde_json::Value>,

    /// ID of the first turn in the chain of work that led to this turn. Pass this as `rootTurnId` when starting work on behalf of this turn. May be null in older history or a `review/start` response.
    #[serde(rename = "rootTurnId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_turn_id: Option<serde_json::Value>,

    /// Unix timestamp (in seconds) when the turn started.
    #[serde(rename = "startedAt")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<serde_json::Value>,
    pub status: TurnStatus,
}

/// `TurnStatus` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnStatus {
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "interrupted")]
    Interrupted,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "inProgress")]
    InProgress,
}

/// `TurnError` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnError {
    #[serde(rename = "additionalDetails")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_details: Option<String>,
    #[serde(rename = "codexErrorInfo")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_error_info: Option<serde_json::Value>,
    pub message: String,

    /// Optional public explanation and continuation instruction for a misalignment block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub misalignment: Option<serde_json::Value>,
}

/// `TurnSteerParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSteerParams {
    /// Client-provided context fragments keyed by an opaque source identifier. Omit this field or pass `null` to keep the current set. Pass a map to replace the set when the input is delivered, or `{}` to clear it. Clearing the set leaves previously recorded messages in the conversation history.
    #[serde(rename = "additionalContext")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<serde_json::Value>,
    #[serde(rename = "clientUserMessageId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_user_message_id: Option<serde_json::Value>,

    /// Required active turn id precondition. The request fails when it does not match the currently active turn.
    #[serde(rename = "expectedTurnId")]
    pub expected_turn_id: String,
    pub input: Vec<UserInput>,

    /// Optional metadata to enrich Codex's ResponsesAPI turn metadata. Replaces unprotected client-provided entries when supplied; an empty map clears them.
    ///
    /// Entries are flattened into the JSON string sent as `client_metadata["x-codex-turn-metadata"]` on ResponsesAPI HTTP and websocket requests.
    ///
    /// They are not sent as top-level ResponsesAPI `client_metadata` keys, and reserved keys such as `session_id`, `thread_id`, `turn_id`, and `window_id` cannot be overridden.
    #[serde(rename = "responsesapiClientMetadata")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub responsesapi_client_metadata: Option<serde_json::Value>,

    /// Merge entries into the ResponsesAPI turn metadata without removing existing entries. Applied after `responsesapiClientMetadata` if both are provided; reserved keys remain protected.
    #[serde(rename = "responsesapiClientMetadataPatch")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub responsesapi_client_metadata_patch: Option<serde_json::Value>,
    #[serde(rename = "threadId")]
    pub thread_id: String,
}

/// `TurnSteerResponse` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSteerResponse {
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `TurnInterruptParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnInterruptParams {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `TurnInterruptResponse` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnInterruptResponse {}

/// `TurnCompletedNotification` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCompletedNotification {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub turn: Turn,
}

/// `ItemCompletedNotification` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemCompletedNotification {
    /// Unix timestamp (in milliseconds) when this item lifecycle completed.
    #[serde(rename = "completedAtMs")]
    pub completed_at_ms: serde_json::Value,

    /// Native content tokens for the completed assistant message, including a sampled footer. Null when unavailable. Completion telemetry is not part of the stored thread item.
    #[serde(rename = "contentTokenCount")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_token_count: Option<serde_json::Value>,
    pub item: ThreadItem,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// A thread item and its recorded lifecycle times. The payload stays flat on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ThreadItem {
    #[serde(rename = "userMessage")]
    UserMessage(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "hookPrompt")]
    HookPrompt(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "agentMessage")]
    AgentMessage(Box<AgentMessageThreadItem>),
    #[serde(rename = "functionCallOutput")]
    FunctionCallOutput(serde_json::Map<String, serde_json::Value>),

    /// EXPERIMENTAL - proposed plan item content. The completed plan item is authoritative and may not match the concatenation of `PlanDelta` text.
    #[serde(rename = "plan")]
    Plan(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "reasoning")]
    Reasoning(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "commandExecution")]
    CommandExecution(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "fileChange")]
    FileChange(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "mcpToolCall")]
    McpToolCall(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "dynamicToolCall")]
    DynamicToolCall(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "collabAgentToolCall")]
    CollabAgentToolCall(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "subAgentActivity")]
    SubAgentActivity(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "webSearch")]
    WebSearch(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "imageView")]
    ImageView(serde_json::Map<String, serde_json::Value>),

    /// Display item emitted by the interruptible `clock.sleep` tool.
    #[serde(rename = "sleep")]
    Sleep(serde_json::Map<String, serde_json::Value>),

    /// Either inline generated-image data or its durable attachment-store identity.
    ///
    /// `File` must remain first so rollouts written during the migration, which contain both an empty `result` and a `fileId`, retain the file reference when deserialized.
    #[serde(rename = "imageGeneration")]
    ImageGeneration(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "enteredReviewMode")]
    EnteredReviewMode(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "exitedReviewMode")]
    ExitedReviewMode(serde_json::Map<String, serde_json::Value>),
    #[serde(rename = "contextCompaction")]
    ContextCompaction(serde_json::Map<String, serde_json::Value>),
}

/// `AgentMessageThreadItem` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMessageThreadItem {
    /// Unix timestamp in milliseconds when the item completed, if recorded.
    #[serde(rename = "completedAtMs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<serde_json::Value>,
    pub id: String,
    #[serde(rename = "memoryCitation")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_citation: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moderation: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<MessagePhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<serde_json::Value>,

    /// Unix timestamp in milliseconds when the item started, if recorded.
    #[serde(rename = "startedAtMs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<serde_json::Value>,
    pub text: String,
}

/// Classifies assistant text as commentary, a partial answer, or a terminal answer.
///
/// Providers do not emit this consistently, so callers must treat `None` as "phase unknown" and keep compatibility behavior for legacy models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessagePhase {
    /// Mid-turn assistant text (for example preamble/progress narration).
    ///
    /// Additional tool calls or assistant output may follow before turn completion.
    #[serde(rename = "commentary")]
    Commentary,

    /// Stable answer text that may be followed by more assistant output or tools.
    #[serde(rename = "partial_answer")]
    PartialAnswer,

    /// The assistant's declared terminal answer text for the current turn.
    #[serde(rename = "final_answer")]
    FinalAnswer,
}

/// `ErrorNotification` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorNotification {
    pub error: TurnError,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
    #[serde(rename = "willRetry")]
    pub will_retry: bool,
}

/// `ThreadTokenUsageUpdatedNotification` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTokenUsageUpdatedNotification {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "tokenUsage")]
    pub token_usage: ThreadTokenUsage,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `ThreadTokenUsage` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTokenUsage {
    pub last: TokenUsageBreakdown,
    #[serde(rename = "modelContextWindow")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_context_window: Option<i64>,
    pub total: TokenUsageBreakdown,
}

/// `TokenUsageBreakdown` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenUsageBreakdown {
    #[serde(rename = "cacheWriteInputTokens")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<i64>,
    #[serde(rename = "cachedInputTokens")]
    pub cached_input_tokens: i64,
    #[serde(rename = "inputTokens")]
    pub input_tokens: i64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: i64,
    #[serde(rename = "reasoningOutputTokens")]
    pub reasoning_output_tokens: i64,
    #[serde(rename = "totalTokens")]
    pub total_tokens: i64,
}

/// Sparse rolling rate-limit update.
///
/// Clients should merge available values into the most recent `account/rateLimits/read` response or refetch that snapshot. Nullable account metadata may be unavailable in a rolling update and does not clear a previously observed value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRateLimitsUpdatedNotification {
    #[serde(rename = "rateLimits")]
    pub rate_limits: RateLimitSnapshot,
}

/// `RateLimitSnapshot` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<serde_json::Value>,
    #[serde(rename = "individualLimit")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub individual_limit: Option<serde_json::Value>,
    #[serde(rename = "limitId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(rename = "limitName")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_name: Option<serde_json::Value>,

    /// Normal model whose display name and reasoning options describe this quota alias.
    #[serde(rename = "normalModelSlug")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal_model_slug: Option<serde_json::Value>,
    #[serde(rename = "planType")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<RateLimitWindow>,
    #[serde(rename = "rateLimitReachedType")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<RateLimitReachedType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<RateLimitWindow>,

    /// Backend-reported spend-control state. `None` is unavailable, not a sparse-update recovery.
    #[serde(rename = "spendControlReached")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend_control_reached: Option<serde_json::Value>,
}

/// `RateLimitWindow` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitWindow {
    #[serde(rename = "resetsAt")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    #[serde(rename = "usedPercent")]
    pub used_percent: i32,
    #[serde(rename = "windowDurationMins")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<i64>,
}

/// `RateLimitReachedType` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateLimitReachedType {
    #[serde(rename = "rate_limit_reached")]
    RateLimitReached,
    #[serde(rename = "workspace_owner_credits_depleted")]
    WorkspaceOwnerCreditsDepleted,
    #[serde(rename = "workspace_member_credits_depleted")]
    WorkspaceMemberCreditsDepleted,
    #[serde(rename = "workspace_owner_usage_limit_reached")]
    WorkspaceOwnerUsageLimitReached,
    #[serde(rename = "workspace_member_usage_limit_reached")]
    WorkspaceMemberUsageLimitReached,
}

/// `CommandExecutionRequestApprovalParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandExecutionRequestApprovalParams {
    /// Optional additional permissions requested for this command.
    #[serde(rename = "additionalPermissions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_permissions: Option<serde_json::Value>,

    /// Unique identifier for this specific approval callback.
    ///
    /// A regular initial command approval uses null. A sandbox retry keeps the same `itemId` and gets its own opaque `approvalId`.
    ///
    /// For zsh-exec-bridge subcommand approvals, multiple callbacks can belong to one parent `itemId`, so `approvalId` is a distinct opaque callback id (a UUID) used to disambiguate routing. Stdin approvals also use a distinct callback id; inspect `kind` to distinguish them.
    #[serde(rename = "approvalId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<serde_json::Value>,

    /// Ordered list of decisions the client may present for this prompt.
    #[serde(rename = "availableDecisions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_decisions: Option<serde_json::Value>,

    /// The command to be executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    /// Best-effort parsed command actions for friendly display.
    #[serde(rename = "commandActions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_actions: Option<serde_json::Value>,

    /// The command's working directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<LegacyAppPathString>,

    /// Environment in which the command will run.
    #[serde(rename = "environmentId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<serde_json::Value>,
    #[serde(rename = "itemId")]
    pub item_id: String,

    /// Kind of action under review. Defaults to `command` for older servers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<serde_json::Value>,

    /// Optional context for a managed-network approval prompt.
    #[serde(rename = "networkApprovalContext")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_approval_context: Option<serde_json::Value>,

    /// Optional proposed execpolicy amendment to allow similar commands without prompting.
    #[serde(rename = "proposedExecpolicyAmendment")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_execpolicy_amendment: Option<serde_json::Value>,

    /// Optional proposed network policy amendments (allow/deny host) for future requests.
    #[serde(rename = "proposedNetworkPolicyAmendments")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_network_policy_amendments: Option<serde_json::Value>,

    /// Optional explanatory reason (e.g. request for network access).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Unix timestamp (in milliseconds) when this approval request started.
    #[serde(rename = "startedAtMs")]
    pub started_at_ms: serde_json::Value,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `LegacyAppPathString` in the app-server schema.
pub type LegacyAppPathString = String;

/// `CommandExecutionRequestApprovalResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandExecutionRequestApprovalResponse {
    pub decision: CommandExecutionApprovalDecision,
}

/// `CommandExecutionApprovalDecision` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CommandExecutionApprovalDecision {
    /// User approved the command.
    #[serde(rename = "accept")]
    Accept,

    /// User approved the command and future prompts in the same session-scoped approval cache should run without prompting.
    #[serde(rename = "acceptForSession")]
    AcceptForSession,

    /// User approved the command, and wants to apply the proposed execpolicy amendment so future matching commands can run without prompting.
    #[serde(rename = "acceptWithExecpolicyAmendment")]
    AcceptWithExecpolicyAmendment(serde_json::Value),

    /// User chose a persistent network policy rule (allow/deny) for this host.
    #[serde(rename = "applyNetworkPolicyAmendment")]
    ApplyNetworkPolicyAmendment(serde_json::Value),

    /// User denied the command. The agent will continue the turn.
    #[serde(rename = "decline")]
    Decline,

    /// User denied the command. The turn will also be immediately interrupted.
    #[serde(rename = "cancel")]
    Cancel,
}

/// `FileChangeRequestApprovalParams` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileChangeRequestApprovalParams {
    /// [UNSTABLE] When set, the agent is asking the user to allow writes under this root for the remainder of the session (unclear if this is honored today).
    #[serde(rename = "grantRoot")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_root: Option<String>,
    #[serde(rename = "itemId")]
    pub item_id: String,

    /// Optional explanatory reason (e.g. request for extra write access).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Unix timestamp (in milliseconds) when this approval request started.
    #[serde(rename = "startedAtMs")]
    pub started_at_ms: serde_json::Value,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `FileChangeRequestApprovalResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileChangeRequestApprovalResponse {
    pub decision: FileChangeApprovalDecision,
}

/// `FileChangeApprovalDecision` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileChangeApprovalDecision {
    /// User approved the file changes.
    #[serde(rename = "accept")]
    Accept,

    /// User approved the file changes and future changes to the same files should run without prompting.
    #[serde(rename = "acceptForSession")]
    AcceptForSession,

    /// User denied the file changes. The agent will continue the turn.
    #[serde(rename = "decline")]
    Decline,

    /// User denied the file changes. The turn will also be immediately interrupted.
    #[serde(rename = "cancel")]
    Cancel,
}

/// `PermissionsRequestApprovalParams` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsRequestApprovalParams {
    pub cwd: LegacyAppPathString,
    #[serde(rename = "environmentId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<serde_json::Value>,
    #[serde(rename = "itemId")]
    pub item_id: String,
    pub permissions: RequestPermissionProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Unix timestamp (in milliseconds) when this approval request started.
    #[serde(rename = "startedAtMs")]
    pub started_at_ms: serde_json::Value,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
}

/// `RequestPermissionProfile` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestPermissionProfile {
    #[serde(rename = "fileSystem")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_system: Option<AdditionalFileSystemPermissions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<AdditionalNetworkPermissions>,
}

/// `AdditionalFileSystemPermissions` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdditionalFileSystemPermissions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<serde_json::Value>,
    #[serde(rename = "globScanMaxDepth")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glob_scan_max_depth: Option<serde_json::Value>,

    /// This will be removed in favor of `entries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<Vec<LegacyAppPathString>>,

    /// This will be removed in favor of `entries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write: Option<Vec<LegacyAppPathString>>,
}

/// `AdditionalNetworkPermissions` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdditionalNetworkPermissions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// `PermissionsRequestApprovalResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsRequestApprovalResponse {
    pub permissions: GrantedPermissionProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<PermissionGrantScope>,

    /// Review every subsequent command in this turn before normal sandboxed execution.
    #[serde(rename = "strictAutoReview")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_auto_review: Option<serde_json::Value>,
}

/// `GrantedPermissionProfile` in the app-server schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantedPermissionProfile {
    #[serde(rename = "fileSystem")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_system: Option<AdditionalFileSystemPermissions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<AdditionalNetworkPermissions>,
}

/// `PermissionGrantScope` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionGrantScope {
    #[serde(rename = "turn")]
    Turn,
    #[serde(rename = "session")]
    Session,
}

/// `McpServerElicitationRequestResponse` in the app-server schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerElicitationRequestResponse {
    /// Optional client metadata for form-mode action handling.
    #[serde(rename = "_meta")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    pub action: McpServerElicitationAction,

    /// Structured user input for accepted elicitations, mirroring RMCP `CreateElicitationResult`.
    ///
    /// This is nullable because decline/cancel responses have no content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
}

/// `McpServerElicitationAction` in the app-server schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpServerElicitationAction {
    #[serde(rename = "accept")]
    Accept,
    #[serde(rename = "decline")]
    Decline,
    #[serde(rename = "cancel")]
    Cancel,
}

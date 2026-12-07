//! Application actor and its command/state boundary.
mod accounts;
mod actor;
mod connectivity;
mod delays;
pub mod diagnostics;
mod diagnostics_actions;
mod final_rules;
mod handle;
mod handlers;
pub mod live;
mod log_actions;
pub mod logs;
mod loopback;
mod messages;
mod nodes;
mod overlay;
mod overrides;
mod pipeline;
mod profile_actions;
mod profile_switch;
mod profile_view;
mod profiles;
pub mod recovery;
mod reload;
mod runtime;
mod script_actions;
mod script_draft;
mod script_refresh;
mod script_status;
mod session;
pub mod settings;
pub mod state;
mod supervise;
pub mod sysproxy;
mod tun;
mod updates;

use crate::cores::mihomo::binary::CoreBinary;
use crate::domain::{
    error::AppError,
    model::{AccountId, AccountStatus, ProfileId, RevisionId},
};
use crate::platform::windows::secret::SecretStore;
use crate::storage::{layout::Layout, meta::SettingsFile};
pub use handle::{CoreHandle, spawn};
pub use messages::Command;
use messages::Internal;
pub use overrides::OverrideKind;
use runtime::Running;
pub use state::status_text;
use state::{AppStateView, Notice};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{Semaphore, mpsc, watch};

/// DESIGN.md §2: avoids 7890/7897 and ziyoumao's 17890.
pub const DEFAULT_MIXED_PORT: u16 = 17896;

struct AppCore {
    layout: Layout,
    state_tx: watch::Sender<Arc<AppStateView>>,
    view: AppStateView,
    view_dirty: bool,
    binary: Option<CoreBinary>,
    profiles: profiles::Profiles,
    running: Option<Running>,
    generation: u64,
    /// Only the newest requested profile may commit after its preflight.
    profile_switch_request: u64,
    profile_switch: Option<profile_switch::PendingSwitch>,
    /// A start or switch worker can still own a core after a disconnect request.
    start_in_flight: bool,
    queued_profile_removals: HashSet<ProfileId>,
    delay_tests: delays::DelayTests,
    connectivity_request: u64,
    connectivity_task: Option<tokio::task::JoinHandle<()>>,
    settings: SettingsFile,
    /// An ownership read failed before we could enable the system proxy.
    sysproxy_check_pending: bool,
    owned_proxy_port: Option<u16>,
    after_proxy_restore: supervise::AfterProxyRestore,
    settings_load_error: Option<AppError>,
    /// Pending UI geometry save, deferred until resizing settles.
    ui_geometry_save_at: Option<tokio::time::Instant>,
    /// Consecutive supervised restarts since the core last ran stably (§5.2).
    restart_attempts: u32,
    connection_source: &'static str,
    connected_since: Option<std::time::Instant>,
    /// Commands that need a verified core, held until verification finishes.
    deferred: Vec<Command>,
    secrets: SecretStore,
    /// Profiles with a download/check in flight.
    updating: HashSet<ProfileId>,
    fetch_permits: Arc<Semaphore>,
    /// Candidate that arrived during startup or a hot reload (§6.5).
    queued_reload: Option<(ProfileId, RevisionId)>,
    accounts: accounts::Accounts,
    /// Status before a running session check, restored on inconclusive errors.
    validating_prev: HashMap<AccountId, AccountStatus>,
    /// The startup account check has not run yet (iteration 2 §10).
    startup_accounts_pending: bool,
    live: live::LiveStreams,
    operation_logs: crate::storage::operation_logs::OperationLogs,
    connection_logs: logs::ConnectionHistory,
    log_query: logs::LogQuery,
    update_operations: HashMap<ProfileId, String>,
    /// `overrides/hosts.txt` as saved (iteration 2 §2).
    hosts: crate::overrides::hosts::Hosts,
    /// `overrides/rules.yaml` as saved (iteration 2 §3).
    rules: crate::overrides::rules::Rules,
    /// `overrides/scripts.json` as saved: the global ordered override-script
    /// list (routing-override-subscriptions.md §6.1).
    scripts: crate::overrides::scripts::ScriptsFile,
    /// Uncommitted list edits and downloaded additions; never used by the runtime.
    scripts_draft: script_draft::ScriptDraft,
    /// Unknown script order blocks composition; URL migration failures keep a known order.
    scripts_load_error: Option<AppError>,
    /// Zero while the script index cannot be written.
    scripts_revision: i32,
    /// While one preview is running, retain only the latest requested inputs.
    final_rules_running: bool,
    final_rules_requested: Option<script_status::ScriptCheck>,
    /// Script ids with a download/refresh in flight.
    scripts_fetching: HashMap<crate::overrides::scripts::ScriptId, script_refresh::RefreshOrigin>,
    script_refresh: script_refresh::RefreshQueue,
    /// Last checked combination and its outcome for each profile in this session.
    script_checks: HashMap<ProfileId, script_status::ScriptCheckResult>,
    running_script_error: Option<(script_status::ScriptCheck, AppError)>,
    /// Latest subscription candidate that failed to apply for each profile.
    rejected_revisions: HashMap<ProfileId, (RevisionId, String)>,
    offline_check_request: u64,
    offline_candidate_check: Option<ProfileId>,
    /// Overlay and script key of the last failed reload; not retried until either changes.
    failed_overlay: Option<(
        crate::cores::mihomo::compose::UserOverlay,
        Vec<(String, String)>,
    )>,
    /// Overlay the rules page just checked with `-t`; spares the reload a second check.
    checked_overlay: Option<(
        u64,
        script_status::ScriptCheck,
        crate::cores::mihomo::compose::Composed,
    )>,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: Option<mpsc::UnboundedReceiver<Internal>>,
}

fn error_notice(e: &AppError) -> Notice {
    Notice::from_error(e)
}

fn info_notice(text: impl Into<String>) -> Notice {
    Notice::info(text)
}

/// Format bytes as GiB with one decimal place.
fn format_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

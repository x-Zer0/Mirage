//! Commands from the UI and completions from background tasks.
use super::runtime::Running;
use super::{diagnostics, pipeline, runtime, updates};
use crate::cores::mihomo::{binary::CoreBinary, controller::ProxyGroupView};
use crate::domain::error::AppError;
use crate::domain::model::{AccountId, ProfileId, RevisionId, RoutingMode};
use crate::domain::redact::{Password, SecretString};

#[derive(Debug)]
pub enum Command {
    QueryLogs(super::logs::LogQuery),
    ClearConnectionLogs,
    PickAndImport,
    /// From `--import <path>`; queued until the core binary is verified.
    ImportLocalFile(std::path::PathBuf),
    SelectProfile(String),
    RemoveProfile(String),
    /// Name may be empty (then content-disposition or the host is used).
    AddRemoteProfile {
        name: String,
        url: SecretString,
    },
    UpdateProfile(String),
    UpdateAll,
    /// ziyoumao login; the password is zeroed after the request (§6.1).
    ProviderLogin {
        provider_id: String,
        email: String,
        password: Password,
    },
    RevalidateAccount(AccountId),
    RevealAccount {
        id: AccountId,
        visible: bool,
    },
    /// Read-only import of the original client's config (ZIYOUMAO.md §9).
    ImportLegacyProvider(String),
    /// Diagnostics: bootstrap + host checks without a token.
    ProbeProviderHosts,
    Connect,
    Disconnect,
    SelectNode {
        group: String,
        node: String,
    },
    TestGroupDelay(String),
    SetSystemProxy(bool),
    RetrySystemProxyRestore,
    SetTun(bool),
    ManageService(bool),
    CheckConnectivity,
    DismissNotice,
    /// Error bar retry button: re-sends the failed operation (§17.3).
    RetryNotice,
    SetRoutingMode(RoutingMode),
    SetThemeMode(crate::storage::meta::ThemeMode),
    SaveSettings(super::settings::SettingsInput),
    /// Opens the UWP loopback dialog: reads the AppContainer list.
    ListLoopback,
    /// SID and wanted exemption of every listed app.
    SaveLoopback(Vec<(String, bool)>),
    /// Rules page "保存": full text (YAML or hosts format).
    SaveOverride {
        kind: super::overrides::OverrideKind,
        text: String,
    },
    SetUiGeometry(crate::storage::meta::UiGeometry),
    /// Interval (hours, 0 = manual) and egress index for one profile.
    SetUpdatePolicy {
        id: String,
        interval_hours: u32,
        egress: usize,
    },
    /// Copies a URL subscription's link to the clipboard on user request.
    CopyProfileUrl(String),
    UpdateGeodata,
    // --- Override-script commands (routing-override-subscriptions.md) ---
    /// Reserve a draft row and download its script.
    AddScript {
        name: String,
        url: SecretString,
        /// 0 = manual refresh only.
        interval_hours: u32,
    },
    /// Commit the actor's ordered draft and apply it to the current configuration.
    SaveScripts,
    ResetScripts,
    ToggleScript(String, bool),
    MoveScript(String, i32),
    /// Re-download one script's body, keeping its position and enabled state.
    RefreshScript(String),
    /// Remove a script from the draft; persistence waits for SaveScripts.
    DeleteScript(String),
    /// "查看最终规则": compose the active revision with scripts and return the
    /// final rules list as a notification text.  Fire-and-forget UI action.
    ViewFinalRules,
    /// Traffic redraws follow visibility; connection collection stays active.
    WindowVisible(bool),
    CloseHintShown,
    /// Writes the diagnostics bundle to a user-chosen file (§18).
    ExportDiagnostics,
    /// Installs the receiver of visible-window traffic samples.
    SetLiveSink(std::sync::Arc<dyn super::live::LiveSink>),
    /// Logoff/shutdown: clean up now and acknowledge when done (§11.5).
    SessionEnding(std::sync::mpsc::Sender<()>),
    /// Normal exit is confirmed only after restoring the proxy and stopping the core.
    Quit(tokio::sync::oneshot::Sender<bool>),
}

pub(super) enum Internal {
    TunProgress(
        u64,
        Option<&'static str>,
        tokio::sync::oneshot::Sender<bool>,
    ),
    Connections(u64, Vec<super::logs::ConnectionLog>),
    LogStreamStatus(u64, String),
    NodeSelected {
        generation: u64,
        group: String,
        node: String,
        result: Result<(), AppError>,
    },
    ServiceManaged {
        generation: u64,
        install: bool,
        enable: bool,
        result: Result<(), AppError>,
    },
    CoreVerified(Result<CoreBinary, AppError>),
    Imported(String, Result<pipeline::ImportOutcome, AppError>),
    Started(
        u64,
        super::script_status::ScriptCheck,
        Option<AppError>,
        Box<Result<Running, AppError>>,
    ),
    ProfileSwitchChecked(u64, Box<Result<runtime::PreparedStart, AppError>>),
    ProfileSwitchStarted(Box<super::profile_switch::SwitchStarted>),
    ProfileSwitchRestored(u64, Box<Result<Running, AppError>>),
    CoreExited {
        generation: u64,
        detail: String,
    },
    Groups(u64, u64, Result<Vec<ProxyGroupView>, AppError>),
    Stopped(u64, bool),
    RemovalCleanup(Result<(), AppError>),
    NodeDelay(u64, u64, super::delays::DelayEvent),
    RestartDue(u64),
    /// Startup account refresh fallback when no connection finished first.
    StartupAccountsDue,
    Connectivity(u64, u64, Result<u32, AppError>),
    RemoteAdded(Box<updates::AddedRemote>),
    /// `bool`: started by the user (notices) rather than the schedule.
    Updated(Box<pipeline::UpdateOutcome>, bool),
    Reloaded {
        generation: u64,
        operation_id: String,
        profile_id: ProfileId,
        revision: RevisionId,
        checked: super::script_status::ScriptCheck,
        outcome: runtime::ReloadOutcome,
    },
    LoopbackListed(Result<Vec<crate::platform::windows::loopback::AppContainer>, AppError>),
    LoopbackSaved(Result<usize, AppError>),
    OverrideChecked {
        kind: super::overrides::OverrideKind,
        text: String,
        checked: super::script_status::ScriptCheck,
        generation: Option<u64>,
        result: super::overrides::CheckResult,
    },
    OverlayApplied {
        generation: u64,
        attempted: super::script_status::ScriptCheck,
        previous: crate::cores::mihomo::compose::UserOverlay,
        /// Key the core ran before the attempt; restored when the attempt fails.
        previous_scripts_key: Vec<(String, String)>,
        outcome: runtime::OverlayOutcome,
    },
    LoggedIn {
        provider_id: String,
        result: Box<Result<crate::providers::LoggedIn, AppError>>,
    },
    ProviderProfileAdded {
        account_id: AccountId,
        result: Box<Result<pipeline::RemoteAdded, AppError>>,
    },
    AccountRefreshed {
        account_id: AccountId,
        result: Result<crate::providers::Refreshed, AppError>,
        /// Started by the user (notices) rather than a background check.
        manual: bool,
    },
    HostsProbed(Result<crate::providers::ziyoumao::bootstrap::Discovery, AppError>),
    CoreMode(u64, Option<RoutingMode>, Result<bool, AppError>),
    GeoUpdated(Result<(), AppError>),
    /// Diagnostics bundle written (or the user cancelled the save dialog).
    DiagnosticsExported(Result<Option<diagnostics::Bundle>, AppError>),
    // --- Override-script completions ---
    ScriptsChecked(
        u64,
        super::script_status::ScriptCheck,
        Option<RevisionId>,
        Result<(), AppError>,
    ),
    RefreshChecked(Box<super::script_refresh::RefreshChecked>),
    RefreshApplied(Box<super::script_refresh::RefreshApplied>),
    ScriptAdded(
        crate::overrides::scripts::ScriptId,
        Result<String, AppError>,
    ),
    ScriptDownloaded {
        id: crate::overrides::scripts::ScriptId,
        result: Result<(crate::overrides::scripts::ScriptEntry, String), AppError>,
    },
    FinalRulesReady(
        super::script_status::ScriptCheck,
        super::final_rules::PreviewResult,
    ),
}

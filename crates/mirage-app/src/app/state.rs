//! Snapshot published to the UI (DESIGN.md §6.5 `Event::State`).

use crate::cores::mihomo::controller::ProxyGroupView;
use crate::domain::model::{AccountStatus, EgressPolicy, ProviderAccount, RoutingMode};
use crate::platform::windows::service::{self, Preparation};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RuntimeStatus {
    #[default]
    Stopped,
    Starting,
    Running,
    /// Running; a new revision is being hot-applied (§5.2).
    Reloading,
    /// Unexpected exit; a supervised restart is pending (§5.2).
    Restarting,
    Stopping,
    Failed(String),
}

impl RuntimeStatus {
    /// The core is up and serving the mixed port.
    pub fn is_up(&self) -> bool {
        matches!(self, Self::Running | Self::Reloading)
    }
}

/// Reachability through the local core, independent of the core state (§5.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Connectivity {
    #[default]
    Unknown,
    Checking,
    Reachable(u32),
    Unreachable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileView {
    pub id: String,
    pub name: String,
    pub source: String,
    pub account_id: String,
    pub detail: String,
    pub updated: String,
    pub selected: bool,
    pub remote: bool,
    pub updating: bool,
    /// "已用 1.2 GiB / 100 GiB · 到期 2026-12-01"; empty when unknown.
    pub usage: String,
    /// Last fetch failure ("更新失败（仍使用 … 的版本）：…"); empty when fine.
    pub fetch_error: String,
    /// The subscription URL can be copied (plain URL profiles only).
    pub has_url: bool,
    /// 0 = manual only.
    pub interval_hours: u32,
    /// Index into [`EgressPolicy::ALL`].
    pub egress: usize,
    /// Composer adjustments of the active revision (§9.5).
    pub policy_notes: Vec<String>,
}

/// Provider account details shown in its profile drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub id: String,
    pub name: String,
    pub provider_name: String,
    pub status: String,
    /// 0 neutral, 1 ok, 2 error.
    pub status_level: i32,
    pub busy: bool,
    pub plan: String,
    pub usage: String,
    pub expires: String,
    pub profile_id: String,
}

impl AccountView {
    pub fn from_account(a: &ProviderAccount) -> Self {
        let (status, status_level) = match &a.status {
            AccountStatus::LoggedOut => ("未登录".to_owned(), 0),
            AccountStatus::LoggingIn => ("正在登录…".to_owned(), 0),
            AccountStatus::Validating => ("正在验证会话…".to_owned(), 0),
            AccountStatus::Valid => (String::new(), 1),
            AccountStatus::ReauthRequired => ("登录已失效，请重新登录".to_owned(), 2),
            AccountStatus::NeedsUserAction(t) => (t.clone(), 2),
            AccountStatus::NetworkUnavailable(t) => (format!("暂时无法连接服务：{t}"), 2),
        };
        let snap = a.snapshot.clone().unwrap_or_default();
        let usage = match (snap.used_bytes, snap.total_bytes) {
            (None, None) => String::new(),
            (used, total) => format!(
                "已用 {} / {}",
                used.map_or_else(|| "未提供".into(), super::format_gib),
                total.map_or_else(|| "未提供".into(), super::format_gib)
            ),
        };
        let expires = snap
            .expires_at
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_else(|| "未提供".into());
        let mut plan = snap.plan_name.unwrap_or_default();
        if snap.banned == Some(true) {
            plan.push_str("（账号已被停用）");
        }
        Self {
            id: a.id.clone(),
            name: a.display_name.clone(),
            provider_name: crate::providers::account_name(&a.provider_id).into(),
            status,
            status_level,
            busy: a.status == AccountStatus::Validating,
            plan,
            usage,
            expires: format!("到期 {expires}"),
            profile_id: a.profile_id.clone().unwrap_or_default(),
        }
    }
}

/// What the error bar's retry button re-sends (§17.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retry {
    Connect,
    EnableTun,
    SwitchProfile(String),
    RestoreSystemProxy,
    UpdateProfile(String),
    RevalidateAccount(String),
}

/// One user-facing message. Info notices are shown as a toast that fades out;
/// errors stay in the error bar until dismissed or replaced (§17.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Increases with every notice, so the UI can tell a repeat from a new one.
    pub seq: u64,
    pub error: bool,
    /// Step that failed, in user terms ("订阅下载"); empty when unknown.
    pub stage: String,
    pub text: String,
    pub retry: Option<Retry>,
    pub service_settings: bool,
    /// Also raise a tray notification (for events the user must see even
    /// with the window hidden, §11.4).
    pub notify: bool,
}

static NOTICE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Notice {
    fn make(error: bool, stage: String, text: String) -> Self {
        Self {
            seq: NOTICE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            error,
            stage,
            text,
            retry: None,
            service_settings: false,
            notify: false,
        }
    }

    pub fn info(text: impl Into<String>) -> Self {
        Self::make(false, String::new(), text.into())
    }

    /// Error notice from already-composed, redacted text.
    pub fn error(text: String) -> Self {
        tracing::warn!(%text, "operation failed");
        Self::make(true, String::new(), text)
    }

    pub fn from_error(e: &crate::domain::error::AppError) -> Self {
        tracing::warn!(error = %e, "operation failed");
        let mut notice = Self::make(true, stage_label(e.stage).into(), e.user_message());
        if e.service_settings {
            notice.service_settings = true;
            notice.notify = true;
            notice
                .text
                .push_str("。请在「设置 → 内核 → TUN 辅助服务」中点击「安装 / 更新」。");
        }
        notice
    }

    pub fn with_context(mut self, context: &str) -> Self {
        self.text = format!("{context}：{}", self.text);
        self
    }

    pub fn with_retry(mut self, retry: Retry) -> Self {
        self.retry = Some(retry);
        self
    }

    pub fn with_stage(mut self, stage: &str) -> Self {
        self.stage = stage.into();
        self
    }

    pub fn notifying(mut self) -> Self {
        self.notify = true;
        self
    }
}

/// Maps an internal error stage to the step name shown in the error bar;
/// module names never reach the UI (§17.3).
pub fn stage_label(stage: &str) -> &'static str {
    match stage {
        "app.runtime" | "mihomo.process" => "内核启动",
        "mihomo.binary" => "内核校验",
        "mihomo.check" | "mihomo.compose" | "subscriptions.detect" => "配置校验",
        "mihomo.controller" => "内核控制",
        "subscriptions.fetch" | "net" => "订阅下载",
        "ziyoumao.subscription" => "自由猫订阅解密",
        "subscriptions.import" => "导入文件",
        "subscriptions.revisions" | "storage.journal" | "app.profiles" => "保存数据",
        "ziyoumao" | "app.accounts" => "自由猫账号",
        "app.sysproxy" => "系统代理",
        "app.supervise" => "内核监督",
        "app.connectivity" => "连通检测",
        "app.updates" => "订阅更新",
        "platform.secret" => "凭据存储",
        "app.settings" => "设置",
        super::tun::SETUP => "TUN 辅助服务",
        "scripts" | "scripts.engine" | "scripts.chain" => "覆写脚本",
        _ => "",
    }
}

/// Settings as shown on the settings page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsView {
    pub theme_mode: crate::storage::meta::ThemeMode,
    pub mixed_port: u16,
    pub bypass: String,
    pub default_user_agent: String,
    pub provider_egress: EgressPolicy,
    pub allow_lan: bool,
    pub auto_connect: bool,
    pub close_to_tray: bool,
    pub close_hint_shown: bool,
    /// Start with Windows (§11.6); reflects the saved preference.
    pub autostart: bool,
    pub connection_log_limit: usize,
    pub operation_log_days: usize,
    pub ipv6: crate::domain::model::Ipv6Mode,
    pub unified_delay: bool,
    /// Bumped when the saved values replace the page's working copy (a
    /// save, which may normalize the input, or a restore after a failure).
    pub revision: u64,
}

/// UWP loopback dialog (iteration 2 §6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoopbackView {
    pub loading: bool,
    pub saving: bool,
    /// Bumped on every successful read, so the dialog resets its selection.
    pub revision: u64,
    pub apps: std::sync::Arc<Vec<crate::platform::windows::loopback::AppContainer>>,
}

/// One tab of the rules page: extra rules or hosts (iteration 2 §2, §3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverrideView {
    pub enabled: bool,
    /// Saved text; the page edits a copy until "保存".
    pub text: String,
    pub count: usize,
    /// Line errors of the last save attempt or of a hand-edited file.
    pub errors: Vec<String>,
    /// Skipped rules etc. from the last kernel check.
    pub notes: Vec<String>,
    /// Kernel check of a save in flight.
    pub saving: bool,
}

/// Override-script list state pushed to the rules page's third tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRowState {
    pub id: String,
    pub priority: i32,
    pub name: String,
    /// Host part of the URL; never the full URL.
    pub url_host: String,
    pub interval_hours: u32,
    pub enabled: bool,
    /// "已应用" / "已停用" / "正在刷新…" / "失败：<reason>" etc.
    pub status: String,
    /// 0 neutral, 1 ok, 2 error.
    pub status_level: i32,
    pub fetching: bool,
    /// False for downloaded additions that have not been committed yet.
    pub saved: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptsView {
    pub rows: Vec<ScriptRowState>,
    pub status: String,
    pub candidate_error: String,
    /// Save+apply in flight.
    pub saving: bool,
    pub dirty: bool,
    pub downloading: bool,
    pub retry: bool,
    /// Zero on the initial snapshot and when the saved index could not be loaded.
    pub revision: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinalRulesPreview {
    /// Bumped for each successful request, even when the rules are unchanged.
    pub revision: u64,
    pub text: std::sync::Arc<str>,
}

/// Bytes per second from `/traffic` (§6.5 `Event::Traffic`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrafficSample {
    pub up: u64,
    pub down: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppStateView {
    pub logs: std::sync::Arc<super::logs::LogsPage>,
    pub core_version: String,
    pub core_ready: bool,
    pub runtime: RuntimeStatus,
    pub connected_seconds: u32,
    pub mixed_port: u16,
    /// User intent: point the system proxy at the core while connected.
    pub system_proxy_wanted: bool,
    /// The system proxy currently points at the core (journal says so).
    pub system_proxy_active: bool,
    pub system_proxy_restore_failed: bool,
    pub tun_wanted: bool,
    pub tun_active: bool,
    pub service_installed: bool,
    pub service_preparation: Option<Preparation>,
    pub service_busy: bool,
    pub service_progress: Option<&'static str>,
    pub connectivity: Connectivity,
    /// Effective mode: the user's choice, else what the running core reports.
    pub routing_mode: Option<RoutingMode>,
    pub profiles: Vec<ProfileView>,
    pub selected_profile: String,
    pub groups: Vec<ProxyGroupView>,
    pub groups_revision: u64,
    pub testing_group: Option<String>,
    pub testing_completed: usize,
    pub testing_total: usize,
    pub busy_tasks: HashSet<String>,
    /// Set by handlers; moved into `error` or `toast` before publishing.
    pub notice: Option<Notice>,
    /// Error bar: stays until dismissed, retried or replaced by another error.
    pub error: Option<Notice>,
    /// Latest info message; the UI shows it briefly.
    pub toast: Option<Notice>,
    /// Shown only as a system (tray) notification, even with the window
    /// visible: startup account refresh failures.
    pub system_notice: Option<Notice>,
    pub policy_notes: Vec<String>,
    pub check_lines: Vec<String>,
    pub accounts: Vec<AccountView>,
    /// Temporary disclosure, excluded from normal account models and debug output.
    pub revealed_account: Option<(String, crate::domain::redact::SecretString)>,
    pub login_busy: bool,
    /// Successful login counter survives UI snapshot throttling.
    pub login_success: u64,
    /// Last login failure, shown under the login form.
    pub login_message: Option<String>,
    pub probing_hosts: bool,
    /// Diagnostics: ziyoumao host discovery result lines.
    pub provider_hosts: Vec<String>,
    pub settings: SettingsView,
    pub rules: OverrideView,
    pub hosts: OverrideView,
    pub scripts: ScriptsView,
    pub final_rules: FinalRulesPreview,
    pub loopback: LoopbackView,
    pub geo_updating: bool,
    /// A diagnostics bundle is being collected or saved (§18).
    pub exporting: bool,
}

impl AppStateView {
    pub(super) fn refresh_service_status(&mut self) {
        match service::preparation() {
            Ok(state) => {
                self.service_preparation = Some(state);
                self.service_installed = state != Preparation::Missing;
            }
            Err(error) => {
                tracing::warn!(%error, "could not read TUN service status");
                self.service_preparation = None;
                self.service_installed = service::installed();
            }
        }
    }
}

pub fn status_text(status: &RuntimeStatus) -> String {
    match status {
        RuntimeStatus::Stopped => "未连接".into(),
        RuntimeStatus::Starting => "正在连接…".into(),
        RuntimeStatus::Running => "已连接".into(),
        RuntimeStatus::Reloading => "已连接 · 正在应用新配置…".into(),
        RuntimeStatus::Restarting => "内核异常退出，正在重启…".into(),
        RuntimeStatus::Stopping => "正在断开…".into(),
        RuntimeStatus::Failed(reason) => format!("连接失败：{reason}"),
    }
}

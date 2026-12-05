//! Starting and stopping the core for a profile (DESIGN.md §5.2, §16.2).

use super::pipeline;
use crate::cores::mihomo::binary::CoreBinary;
use crate::cores::mihomo::check;
use crate::cores::mihomo::compose::{self, Composed, ManagedOverlay, UserOverlay};
use crate::cores::mihomo::controller::{Controller, GLOBAL_GROUP};
use crate::cores::mihomo::launcher::Process;
use crate::cores::mihomo::process::{self, CoreCommand};
use crate::cores::mihomo::service::{ServiceClient, ServiceProcess};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{Profile, ProfileId, RevisionId, RoutingMode, new_id};
use crate::overrides::scripts::ScriptEntry;
use crate::platform::windows::{process as win_process, tun as win_tun};
use crate::storage::journal::{self, CoreJournal};
use crate::storage::layout::Layout;
use crate::storage::{atomic, meta};
use crate::subscriptions::{detect, revisions};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const STAGE: &str = "app.runtime";
pub const CORE_LOG_LEVEL: &str = "warning";
/// Only used for `-t` during import; the check does not bind it.
pub const PLACEHOLDER_CONTROLLER: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9));
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL: Duration = Duration::from_millis(200);
const STOP_GRACE: Duration = Duration::from_secs(4);

pub struct Running {
    pub(super) mode_sync: super::settings::ModeSync,
    pub(super) pending_exit: Option<String>,
    pub generation: u64,
    pub profile_id: ProfileId,
    pub revision: RevisionId,
    pub process: Process,
    pub controller: Controller,
    pub controller_addr: SocketAddr,
    /// Controller secret; memory only (the run config holds it under a private ACL).
    pub secret: String,
    pub mixed_port: u16,
    pub allow_lan: bool,
    pub log_file: PathBuf,
    pub check_lines: Vec<String>,
    pub policy_notes: Vec<String>,
    /// User overlay the running config was composed with.
    pub user: UserOverlay,
    /// `(id, sha)` of the scripts that actually executed, in execution order.
    pub scripts_key: Vec<(String, String)>,
    pub started_at: Instant,
}

/// Everything required to launch an already checked YAML, or restart the exact
/// configuration that was running before a failed switch.
pub struct PreparedStart {
    profile_id: ProfileId,
    revision: RevisionId,
    mixed_port: u16,
    allow_lan: bool,
    tun: bool,
    controller_addr: SocketAddr,
    secret: String,
    user: UserOverlay,
    scripts_key: Vec<(String, String)>,
    yaml: String,
    check_lines: Vec<String>,
    policy_notes: Vec<String>,
}

pub async fn prepare_start(mut req: pipeline::OverlayCheck) -> AppResult<PreparedStart> {
    let controller_addr = free_loopback_addr()?;
    req.controller = Some((controller_addr, random_secret()?));
    let prepared = pipeline::check_overlay(&req).await?;
    Ok(PreparedStart {
        profile_id: req.profile.id,
        revision: req.revision,
        mixed_port: req.mixed_port,
        allow_lan: req.allow_lan,
        tun: req.tun,
        controller_addr,
        secret: req.controller.expect("set above").1,
        user: req.user,
        scripts_key: prepared.scripts_key,
        yaml: prepared.composed.yaml,
        check_lines: prepared.report.lines,
        policy_notes: prepared.composed.policy_notes,
    })
}

pub fn snapshot_start(layout: &Layout, running: &Running) -> AppResult<PreparedStart> {
    let yaml =
        std::fs::read_to_string(layout.run_config()).map_err(|e| AppError::storage(STAGE, e))?;
    Ok(previous_start(running, yaml))
}

pub fn previous_start(running: &Running, yaml: String) -> PreparedStart {
    PreparedStart {
        profile_id: running.profile_id.clone(),
        revision: running.revision.clone(),
        mixed_port: running.mixed_port,
        allow_lan: running.allow_lan,
        tun: running.process.service().is_some(),
        controller_addr: running.controller_addr,
        secret: running.secret.clone(),
        user: running.user.clone(),
        scripts_key: running.scripts_key.clone(),
        yaml,
        check_lines: running.check_lines.clone(),
        policy_notes: running.policy_notes.clone(),
    }
}

pub async fn start_prepared(
    layout: &Layout,
    binary: &CoreBinary,
    generation: u64,
    req: PreparedStart,
) -> AppResult<Running> {
    if !req.tun
        && layout.recovery.join("tun.json").exists()
        && crate::platform::windows::service::installed()
    {
        crate::cores::mihomo::service::cleanup().await?;
        journal::remove(&layout.recovery.join("tun.json"));
    }
    ensure_port_free(req.mixed_port, req.allow_lan)?;
    let controller_addr = req.controller_addr;
    let run_config = layout.run_config();
    atomic::write(&run_config, req.yaml.as_bytes()).map_err(|e| AppError::storage(STAGE, e))?;

    // §18: the core log uses the same bounded rolling scheme as the app log;
    // this is the stem, and the writer stamps the dated file names itself.
    let log_file = if req.tun {
        mirage_ipc::known_folder::service_data()
            .map_err(|e| AppError::storage(STAGE, e))?
            .join("tun-home")
            .join("logs")
            .join("core.log")
    } else {
        layout.core_log_stem()
    };
    let controller = Controller::new(controller_addr, &req.secret)?;
    let process = match launch(layout, binary, &req, &log_file).await {
        Ok(process) => process,
        Err(error) => {
            remove_run_config(layout);
            return Err(error);
        }
    };
    tracing::info!(pid = process.pid(), %controller_addr, "core spawned");
    if let Err(e) = wait_ready(&process, &controller, req.mixed_port, &log_file).await {
        if process.terminate(STOP_GRACE).await {
            journal::remove(&layout.recovery.join("tun.json"));
        }
        journal::remove(&journal::core_path(layout));
        remove_run_config(layout);
        return Err(e);
    }
    restore_selection(layout, &req.profile_id, &controller).await;
    Ok(Running {
        mode_sync: super::settings::ModeSync::Idle,
        pending_exit: None,
        generation,
        profile_id: req.profile_id,
        revision: req.revision,
        process,
        controller,
        controller_addr,
        secret: req.secret,
        mixed_port: req.mixed_port,
        allow_lan: req.allow_lan,
        log_file,
        check_lines: req.check_lines,
        policy_notes: req.policy_notes,
        user: req.user,
        scripts_key: req.scripts_key,
        started_at: Instant::now(),
    })
}

async fn launch(
    layout: &Layout,
    binary: &CoreBinary,
    req: &PreparedStart,
    log_file: &std::path::Path,
) -> AppResult<Process> {
    if req.tun {
        let path = layout.recovery.join("tun.json");
        match ServiceProcess::start(
            req.yaml.clone(),
            req.profile_id.clone(),
            req.controller_addr.port(),
            req.secret.clone(),
            req.allow_lan,
            &path,
        )
        .await
        {
            Ok(process) => return Ok(Process::Service(process)),
            Err(e) => {
                // Wait for the service to finish disposing any partial start.
                if path.exists() && crate::cores::mihomo::service::cleanup().await.is_ok() {
                    journal::remove(&path);
                }
                return Err(e);
            }
        }
    }
    let process = process::spawn(CoreCommand {
        exe: binary.exe.clone(),
        home_dir: layout.core_home.clone(),
        config_file: layout.run_config(),
        controller: req.controller_addr,
        secret: req.secret.clone(),
        log_file: log_file.to_path_buf(),
    })?;
    record_core(layout, process.pid);
    Ok(Process::Direct(process))
}
pub struct ReloadRequest {
    pub layout: Layout,
    pub binary: CoreBinary,
    pub profile: Profile,
    pub controller: Controller,
    pub controller_addr: SocketAddr,
    pub secret: String,
    pub mixed_port: u16,
    pub allow_lan: bool,
    pub mode: Option<RoutingMode>,
    pub tun: bool,
    pub user: UserOverlay,
    pub candidate: RevisionId,
    pub service: Option<ServiceClient>,
    /// Global ordered override-script list snapshot at reload time.
    pub scripts: Vec<ScriptEntry>,
}

pub enum ReloadOutcome {
    Applied {
        user: UserOverlay,
        /// A plain revision can stay active without an incompatible manual overlay.
        skipped_overlay: Option<String>,
    },
    /// The final candidate failed before changing the running core.
    Rejected(AppError),
    /// Candidate rejected; the core runs last_good again.
    RolledBack(String),
    /// Neither candidate nor last_good could be hot-applied; restart the core.
    NeedsRestart {
        reason: String,
        previous_yaml: String,
    },
}

pub enum OverlayOutcome {
    Applied {
        previous_yaml: String,
    },
    /// Composition, validation or rollback preparation failed; the core was not touched.
    Rejected(AppError),
    /// The new overlay failed to apply; the core runs the previous one again.
    RolledBack(String),
    NeedsRestart {
        reason: String,
        previous_yaml: String,
    },
}

/// Hot reload only the YAML that passed the check, falling back to the saved run YAML.
pub async fn reapply(req: ReloadRequest, checked: Option<Composed>) -> OverlayOutcome {
    let composed = match checked {
        Some(composed) => composed,
        None => {
            let composed = match compose_revision(&req, &req.candidate, &req.user) {
                Ok(composed) => composed,
                Err(e) => return OverlayOutcome::Rejected(e),
            };
            if let Err(e) = check::check(&req.binary, &req.layout, &new_id(), &composed.yaml).await
            {
                return OverlayOutcome::Rejected(e);
            }
            composed
        }
    };
    let previous = match snapshot_run_config(&req) {
        Ok(previous) => previous,
        Err(e) => return OverlayOutcome::Rejected(e),
    };
    let reason = match apply_composed(&req, &composed).await {
        Ok(()) => {
            return OverlayOutcome::Applied {
                previous_yaml: previous.yaml,
            };
        }
        Err(e) => {
            tracing::warn!(error = %e, "overlay reload failed, rolling back");
            e.user_message()
        }
    };
    match apply_composed(&req, &previous).await {
        Ok(()) => OverlayOutcome::RolledBack(reason),
        Err(e) => {
            tracing::error!(error = %e, "overlay rollback failed");
            OverlayOutcome::NeedsRestart {
                reason,
                previous_yaml: previous.yaml,
            }
        }
    }
}

/// Capture the exact previous composition before replacing the runtime file.
/// Old script bodies may already have been refreshed or removed from the cache.
fn snapshot_run_config(req: &ReloadRequest) -> AppResult<Composed> {
    let yaml = std::fs::read_to_string(req.layout.run_config())
        .map_err(|e| AppError::storage(STAGE, e))?;
    let summary = compose::summarize(&compose::parse(&yaml)?);
    Ok(Composed {
        yaml,
        summary,
        policy_notes: Vec::new(),
        user_notes: Vec::new(),
    })
}

/// Hot-applies a checked revision to the running core, rolling back to
/// last_good on failure (§8 steps 7–9, §16.4).
pub async fn reload(req: ReloadRequest) -> ReloadOutcome {
    if req.scripts.iter().any(|entry| entry.enabled) {
        let user = req.user.clone();
        return match reapply(req, None).await {
            OverlayOutcome::Applied { .. } => ReloadOutcome::Applied {
                user,
                skipped_overlay: None,
            },
            OverlayOutcome::Rejected(error) => ReloadOutcome::Rejected(error),
            OverlayOutcome::RolledBack(reason) => ReloadOutcome::RolledBack(reason),
            OverlayOutcome::NeedsRestart {
                reason,
                previous_yaml,
            } => ReloadOutcome::NeedsRestart {
                reason,
                previous_yaml,
            },
        };
    }
    let previous = match snapshot_run_config(&req) {
        Ok(previous) => previous,
        Err(error) => return ReloadOutcome::Rejected(error),
    };
    let applied = apply_revision(&req, &req.candidate, &req.user).await;
    let reason = match applied {
        Ok(()) => {
            return ReloadOutcome::Applied {
                user: req.user,
                skipped_overlay: None,
            };
        }
        Err(e) => {
            tracing::warn!(error = %e, "hot reload failed, rolling back");
            e.user_message()
        }
    };
    // Tell an overlay conflict apart from a broken revision before blaming
    // the revision (iteration 2 §1.1).
    if req.user != UserOverlay::default() {
        match apply_revision(&req, &req.candidate, &UserOverlay::default()).await {
            Ok(()) => {
                return ReloadOutcome::Applied {
                    user: req.user,
                    skipped_overlay: Some(reason),
                };
            }
            Err(e) => tracing::warn!(error = %e, "hot reload without overlay failed"),
        }
    }
    match apply_composed(&req, &previous).await {
        Ok(()) => ReloadOutcome::RolledBack(reason),
        Err(e) => {
            tracing::error!(error = %e, "rollback reload failed");
            ReloadOutcome::NeedsRestart {
                reason,
                previous_yaml: previous.yaml,
            }
        }
    }
}

fn compose_revision(
    req: &ReloadRequest,
    rev: &RevisionId,
    user: &UserOverlay,
) -> AppResult<Composed> {
    let raw = revisions::read_raw(&req.layout, &req.profile, rev)?;
    let scripted = pipeline::build_scripted(&req.layout, &req.scripts, &raw)?;
    let detected = detect::detect(&raw)?;
    let overlay = ManagedOverlay {
        mixed_port: req.mixed_port,
        allow_lan: req.allow_lan,
        controller: req.controller_addr,
        secret: &req.secret,
        log_level: CORE_LOG_LEVEL,
        profile_id: &req.profile.id,
        mode: req.mode,
        tun: req.tun,
        user,
    };
    if scripted.has_scripts() {
        compose::compose_with_scripts(&detected.text, &scripted, &overlay)
    } else {
        compose::compose(&detected.text, &overlay)
    }
}

async fn apply_revision(
    req: &ReloadRequest,
    rev: &RevisionId,
    user: &UserOverlay,
) -> AppResult<()> {
    apply_composed(req, &compose_revision(req, rev, user)?).await
}

/// run/config.yaml → `PUT /configs` → `/proxies` readable → selection.
async fn apply_composed(req: &ReloadRequest, composed: &Composed) -> AppResult<()> {
    let run_config = req.layout.run_config();
    atomic::write(&run_config, composed.yaml.as_bytes())
        .map_err(|e| AppError::storage(STAGE, e))?;
    if let Some(service) = &req.service {
        service.reload(composed.yaml.clone()).await?;
    } else {
        req.controller.reload(&run_config).await?;
    }
    let groups = req.controller.groups().await?;
    let declared = groups.iter().filter(|g| g.name != GLOBAL_GROUP).count();
    if declared == 0 && composed.summary.groups > 0 {
        return Err(AppError::new(
            AppErrorKind::CoreNotReady,
            STAGE,
            "重载后读不到代理组",
        ));
    }
    restore_selection(&req.layout, &req.profile.id, &req.controller).await;
    Ok(())
}

/// Closes connections, terminates the owned process and removes the run config.
pub async fn stop(running: Running, layout: &Layout) {
    let close = running.controller.close_all_connections();
    if tokio::time::timeout(Duration::from_secs(2), close)
        .await
        .is_err()
    {
        tracing::debug!("close connections timed out");
    }
    if running.process.terminate(STOP_GRACE).await {
        journal::remove(&layout.recovery.join("tun.json"));
    }
    forget_exited(layout);
    tracing::info!("core stopped");
}

/// Cleanup after the core process is gone (stopped or crashed).
pub fn forget_exited(layout: &Layout) {
    journal::remove(&journal::core_path(layout));
    remove_run_config(layout);
}

/// Journals PID + creation time + image so a crash of Mirage itself can be
/// cleaned up on next start (§10.4). The Job Object normally makes this moot.
fn record_core(layout: &Layout, pid: u32) {
    let Some(identity) = win_process::identity(pid) else {
        tracing::warn!(pid, "core identity not readable; not journaled");
        return;
    };
    let mut entry = CoreJournal {
        pid,
        created: identity.created,
        image: identity.image,
    };
    if let Err(e) = journal::save_core(layout, &mut entry) {
        tracing::warn!(error = %e, "core journal not written");
    }
}

pub fn remove_run_config(layout: &Layout) {
    match std::fs::remove_file(layout.run_config()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "run config not removed"),
    }
}

async fn wait_ready(
    process: &Process,
    controller: &Controller,
    mixed_port: u16,
    log_file: &std::path::Path,
) -> AppResult<()> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        if process.has_exited() {
            return Err(AppError::new(
                AppErrorKind::CoreExited,
                STAGE,
                process::log_tail(log_file, 3),
            ));
        }
        let core_ready = controller.version().await.is_ok() && port_accepts(mixed_port).await;
        if core_ready && (matches!(process, Process::Direct(_)) || tun_ready(controller).await) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            if core_ready && matches!(process, Process::Service(_)) {
                return Err(AppError::new(
                    AppErrorKind::TunDeviceNotReady,
                    STAGE,
                    "等待 15 秒后仍不可用",
                ));
            }
            return Err(AppError::new(
                AppErrorKind::CoreNotReady,
                STAGE,
                "内核 15 秒内未就绪",
            ));
        }
        tokio::time::sleep(READY_POLL).await;
    }
}

async fn tun_ready(controller: &Controller) -> bool {
    let Ok(Some(device)) = controller.tun_device().await else {
        return false;
    };
    tokio::task::spawn_blocking(move || win_tun::is_ready(&device))
        .await
        .unwrap_or(false)
}

async fn port_accepts(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(addr))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// Re-applies remembered choices to Selector groups; vanished nodes are skipped (§10.6).
async fn restore_selection(layout: &Layout, profile_id: &ProfileId, controller: &Controller) {
    let saved: meta::SelectionFile = match meta::load(&layout.selection_file(profile_id), STAGE) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "selection not loaded");
            return;
        }
    };
    if saved.groups.is_empty() {
        return;
    }
    let Ok(groups) = controller.groups().await else {
        return;
    };
    for group in groups.iter().filter(|g| g.selectable) {
        let Some(node) = saved.groups.get(&group.name) else {
            continue;
        };
        if group.now != *node
            && group.nodes.iter().any(|n| &n.name == node)
            && let Err(e) = controller.select(&group.name, node).await
        {
            tracing::warn!(error = %e, "restore selection failed");
        }
    }
}

fn ensure_port_free(port: u16, allow_lan: bool) -> AppResult<()> {
    let address = if allow_lan {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    TcpListener::bind((address, port)).map(drop).map_err(|_| {
        // §11.8: name the process holding the port, so the user can act.
        let owner = crate::platform::windows::conflict::port_owner(port);
        let hint = match owner {
            Some(name) => format!("，占用进程：{name}"),
            None => String::new(),
        };
        AppError::new(
            AppErrorKind::PortInUse,
            STAGE,
            format!("{address}:{port} 已被其他程序占用{hint}；可在设置中修改代理端口"),
        )
    })
}

fn free_loopback_addr() -> AppResult<SocketAddr> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|e| AppError::new(AppErrorKind::PortInUse, STAGE, e.to_string()))?;
    listener
        .local_addr()
        .map_err(|e| AppError::internal(STAGE, e))
}

/// 32 random bytes, hex encoded; lives only in memory and the private run config.
pub fn random_secret() -> AppResult<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| AppError::internal(STAGE, e))?;
    Ok(hex::encode(bytes))
}

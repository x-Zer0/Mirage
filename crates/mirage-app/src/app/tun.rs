//! Prepare the privileged service before applying a TUN request.
use super::state::{Retry, RuntimeStatus};
use super::{AppCore, Internal, error_notice, info_notice};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::platform::windows::service::{self, Preparation};
use std::path::PathBuf;
use tokio::sync::{Mutex, mpsc, oneshot};

pub(super) const SETUP: &str = "app.tun.setup";
// A superseded connect may still be waiting on UAC when the next one starts.
static MAINTENANCE: Mutex<()> = Mutex::const_new(());

pub(super) fn setup_failed(error: &AppError) -> bool {
    error.stage == SETUP || error.kind == AppErrorKind::ServiceIncompatible
}

pub(super) struct TunSetup {
    generation: u64,
    tx: mpsc::UnboundedSender<Internal>,
}

impl TunSetup {
    /// Ask the actor before continuing a potentially long-running connection attempt.
    async fn progress(&self, label: Option<&'static str>) -> AppResult<()> {
        let (reply, answer) = oneshot::channel();
        let _ = self
            .tx
            .send(Internal::TunProgress(self.generation, label, reply));
        if answer.await.unwrap_or(false) {
            Ok(())
        } else {
            Err(AppError::new(
                AppErrorKind::Cancelled,
                SETUP,
                "连接请求已结束",
            ))
        }
    }

    pub(super) async fn ensure(&self, source: &std::path::Path) -> AppResult<()> {
        let _guard = MAINTENANCE.lock().await;
        let state = preparation().await?;
        let label = match state {
            Preparation::Ready => return self.progress(None).await,
            Preparation::Rebind => {
                return Err(setup_error(state.label()).with_service_settings());
            }
            Preparation::Missing => "正在安装 TUN 辅助服务，等待管理员授权…",
            Preparation::Legacy => "正在升级旧版 TUN 辅助服务，等待管理员授权…",
            Preparation::Update => "正在更新 TUN 辅助服务…",
        };
        self.progress(Some(label)).await?;
        let result = if state == Preparation::Update {
            crate::cores::mihomo::service::update()
                .await
                .map_err(at_setup)
        } else {
            install_and_check(source.to_owned()).await.map_err(|e| {
                if state == Preparation::Legacy {
                    e.append("。旧版 TUN 辅助服务升级未完成")
                        .with_service_settings()
                } else {
                    e
                }
            })
        };
        self.progress(None).await?;
        result
    }
}

async fn preparation() -> AppResult<Preparation> {
    let registered = tokio::task::spawn_blocking(service::preparation)
        .await
        .map_err(setup_error)?
        .map_err(setup_error)?;
    match registered {
        Preparation::Ready => crate::cores::mihomo::service::inspect().await,
        Preparation::Update => crate::cores::mihomo::service::inspect()
            .await
            .map_err(at_setup),
        _ => Ok(registered),
    }
}

fn at_setup(mut error: AppError) -> AppError {
    error.stage = SETUP;
    error
}

fn setup_error(e: impl std::fmt::Display) -> AppError {
    AppError::new(AppErrorKind::ServiceUnavailable, SETUP, e.to_string())
}

async fn manage(install: bool, source: PathBuf) -> AppResult<()> {
    tokio::task::spawn_blocking(move || service::manage(install, &source))
        .await
        .map_err(setup_error)?
        .map_err(|e| {
            if e.raw_os_error() == Some(1223) {
                AppError::new(AppErrorKind::Cancelled, SETUP, "已取消 Windows 管理员授权")
            } else {
                setup_error(e)
            }
        })
}

async fn install_and_check(source: PathBuf) -> AppResult<()> {
    manage(true, source).await?;
    crate::cores::mihomo::service::check()
        .await
        .map_err(at_setup)?;
    let state = preparation().await.map_err(at_setup)?;
    if !matches!(state, Preparation::Ready) {
        return Err(setup_error("安装后服务仍未就绪"));
    }
    Ok(())
}

impl AppCore {
    pub(super) fn tun_setup(&self) -> TunSetup {
        TunSetup {
            generation: self.generation,
            tx: self.internal_tx.clone(),
        }
    }

    pub(super) fn update_tun_state(&mut self, active: bool) {
        if self.view.tun_active != active {
            self.record_operation(
                "TUN",
                "",
                "系统",
                "成功",
                if active { "已开启" } else { "已关闭" },
            );
        }
        self.view.tun_active = active;
    }

    pub(super) fn set_tun(&mut self, on: bool) {
        if self.tun_busy() || on == self.view.tun_wanted {
            return;
        }
        if on {
            self.manage_service(true, true);
        } else {
            self.apply_tun(false);
        }
    }

    fn tun_busy(&self) -> bool {
        self.view.service_busy
            || matches!(
                self.view.runtime,
                RuntimeStatus::Starting
                    | RuntimeStatus::Stopping
                    | RuntimeStatus::Reloading
                    | RuntimeStatus::Restarting
            )
    }

    fn apply_tun(&mut self, on: bool) {
        if self.running.is_some() && !self.release_for_restart() {
            return;
        }
        self.view.tun_wanted = on;
        self.refresh_scripts_view();
        self.settings.tun_enabled = on;
        if let Err(e) = self.save_settings_file() {
            tracing::warn!(error = %e, "save TUN preference failed");
        }
        self.record_operation(
            "修改 TUN 设置",
            "",
            "手动",
            "成功",
            if on {
                "已启用，连接时应用"
            } else {
                "已停用"
            },
        );
        if let Some(previous) = self.running.take() {
            self.view.groups.clear();
            self.connection_source = "修改 TUN";
            self.start_after(Some(previous));
        } else {
            self.view.notice = Some(info_notice(if on {
                "连接后开启 TUN"
            } else {
                "TUN 已关闭"
            }));
        }
    }

    pub(super) fn manage_service(&mut self, install: bool, enable: bool) {
        if self.tun_busy() || self.view.tun_active {
            return;
        }
        self.view.service_busy = true;
        self.view_dirty = true;
        self.view.error = None;
        self.view.service_progress = Some(if enable {
            "正在检查 TUN 辅助服务…"
        } else {
            "正在处理 TUN 辅助服务…"
        });
        let generation = self.generation;
        let source = self.layout.bundled_core.clone();
        let setup = self.tun_setup();
        self.spawn(async move {
            let result = if enable {
                setup.ensure(&source).await
            } else {
                let (title, description) = if install {
                    (
                        "安装 / 更新 TUN 辅助服务",
                        "确认后将通过 Windows 管理员授权，把辅助服务绑定到当前用户和 Mirage 目录。",
                    )
                } else {
                    (
                        "卸载 TUN 辅助服务",
                        "此操作需要 Windows 管理员授权，主界面继续以普通用户运行。",
                    )
                };
                let answer = rfd::AsyncMessageDialog::new()
                    .set_title(title)
                    .set_description(description)
                    .set_buttons(rfd::MessageButtons::OkCancel)
                    .show()
                    .await;
                if matches!(answer, rfd::MessageDialogResult::Ok) {
                    let _guard = MAINTENANCE.lock().await;
                    if install {
                        install_and_check(source).await
                    } else {
                        manage(false, source).await
                    }
                } else {
                    Err(AppError::new(AppErrorKind::Cancelled, SETUP, ""))
                }
            };
            Internal::ServiceManaged {
                generation,
                install,
                enable,
                result,
            }
        });
    }

    pub(super) fn on_service_managed(
        &mut self,
        generation: u64,
        install: bool,
        enable: bool,
        result: AppResult<()>,
    ) {
        self.view.service_busy = false;
        self.view_dirty = true;
        self.view.service_progress = None;
        self.view.refresh_service_status();
        if enable && generation != self.generation {
            return;
        }
        let action = if install {
            "安装 / 更新服务"
        } else {
            "卸载服务"
        };
        match result {
            Ok(()) if enable => self.apply_tun(true),
            Ok(()) => {
                self.record_operation(action, "TUN 辅助服务", "手动", "成功", "操作完成");
                if !install {
                    self.view.tun_wanted = false;
                    self.settings.tun_enabled = false;
                    if let Err(e) = self.save_settings_file() {
                        tracing::warn!(error = %e, "save TUN preference failed");
                    }
                    self.refresh_scripts_view();
                }
                let summary = match (install, &self.view.runtime) {
                    (false, _) => "TUN 辅助服务已卸载",
                    (true, RuntimeStatus::Failed(_)) if self.view.tun_wanted => {
                        "TUN 辅助服务已就绪，可以重新连接"
                    }
                    _ => "TUN 辅助服务已就绪",
                };
                self.view.notice = Some(info_notice(summary));
            }
            Err(e) if !enable && e.kind == AppErrorKind::Cancelled => {}
            Err(e) => {
                self.record_operation(action, "TUN 辅助服务", "手动", "未完成", &e.user_message());
                let notice = error_notice(&e);
                self.view.notice = Some(if enable {
                    notice.with_retry(Retry::EnableTun)
                } else {
                    notice
                });
            }
        }
    }
}

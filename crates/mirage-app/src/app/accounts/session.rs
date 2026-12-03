//! Background account refresh and startup session validation.
use crate::app::state::{Notice, Retry};
use crate::app::{AppCore, Internal, error_notice, info_notice};
use crate::domain::error::{AppErrorKind, AppResult};
use crate::domain::model::{AccountId, AccountStatus};
use crate::providers::{self, Refreshed, account_provider};
use std::time::Duration;

/// Startup check without an auto-connect: lets Wi-Fi and the network settle.
const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(30);
/// Upper bound when waiting for the auto-connect to finish.
const STARTUP_CHECK_FALLBACK: Duration = Duration::from_secs(60);

impl AppCore {
    pub(in crate::app) fn revalidate_account(&mut self, id: &str, manual: bool) {
        if self.view.login_busy || self.account_removal_pending(id) {
            return;
        }
        let Some(account) = self.accounts.get(id).cloned() else {
            return;
        };
        if account.status == AccountStatus::Validating {
            return;
        }
        let session = match self.load_session(&account) {
            Ok(s) => s,
            Err(e) => {
                if manual {
                    // L6: distinguish storage failure from missing session
                    if e.kind == AppErrorKind::Storage {
                        self.view.notice = Some(error_notice(&e));
                    } else {
                        self.view.notice = Some(info_notice("该账号没有已保存的会话，请重新登录"));
                    }
                } else {
                    self.view.system_notice = Some(Notice::error(format!(
                        "{}账号信息刷新失败：{}",
                        providers::account_name(&account.provider_id),
                        e.user_message()
                    )));
                    self.view_dirty = true;
                }
                return;
            }
        };
        let provider = match account_provider(&account.provider_id) {
            Ok(p) => p,
            Err(e) => {
                self.view.notice = Some(error_notice(&e));
                return;
            }
        };
        let previous = account.status.clone();
        if let Some(a) = self.accounts.get_mut(id) {
            a.status = AccountStatus::Validating;
        }
        self.validating_prev.insert(id.to_owned(), previous);
        let layout = self.layout.clone();
        let egress = self.provider_egress();
        let id = id.to_owned();
        self.spawn(async move {
            let result = provider
                .refresh(&layout, &account.trusted_hosts, session.expose(), egress)
                .await;
            Internal::AccountRefreshed {
                account_id: id,
                result,
                manual,
            }
        });
        self.refresh_accounts_view();
    }

    /// Applies a session check (§6.4): only an auth failure needs a new
    /// login; network trouble keeps the token and is shown as unavailable.
    pub(in crate::app) fn on_account_refreshed(
        &mut self,
        id: AccountId,
        result: AppResult<Refreshed>,
        manual: bool,
    ) {
        let previous = self.validating_prev.remove(&id);
        if self.account_removal_pending(&id) {
            return;
        }
        let Some(account) = self.accounts.get_mut(&id) else {
            return;
        };
        let mut new_url = None;
        let mut identity = None;
        match result {
            Ok(r) => {
                account.status = AccountStatus::Valid;
                account.snapshot = Some(r.snapshot);
                identity = r.identity;
                new_url = Some(r.subscribe_url);
                if manual {
                    self.view.notice = Some(info_notice("账号信息已刷新"));
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, account = %id, "account check failed");
                account.status = match e.kind {
                    AppErrorKind::AuthInvalid => AccountStatus::ReauthRequired,
                    _ if providers::is_unreachable(&e) => {
                        AccountStatus::NetworkUnavailable(e.user_message())
                    }
                    _ => previous
                        .filter(|p| *p != AccountStatus::Validating)
                        .unwrap_or(AccountStatus::Valid),
                };
                let stage = format!("{}账号", providers::account_name(&account.provider_id));
                if manual || e.kind == AppErrorKind::AuthInvalid {
                    let notice = Notice::error(e.user_message()).with_stage(&stage);
                    self.view.notice = Some(if e.kind == AppErrorKind::AuthInvalid {
                        // The startup check raises its own system notification.
                        if manual { notice.notifying() } else { notice }
                    } else {
                        notice.with_retry(Retry::RevalidateAccount(id.clone()))
                    });
                }
                if !manual {
                    self.view.system_notice = Some(Notice::error(format!(
                        "{stage}信息刷新失败：{}",
                        e.user_message()
                    )));
                }
            }
        }
        let url_key = account.subscribe_secret.clone();
        if let Some(identity) = identity
            && let Err(e) = self.store_account_identity(&id, &identity)
        {
            self.view.notice = Some(error_notice(&e));
        }
        self.save_accounts();
        if let (Some(url), Some(key)) = (new_url, url_key) {
            self.store_subscribe_url(&key, &url);
        }
        self.sync_account_usage(&id);
        self.refresh_accounts_view();
    }

    /// Iteration 2 §10: at autostart the network is often not up yet, so the
    /// startup check runs once the auto-connect finishes (or fails), or after
    /// a delay when nothing connects; whichever comes first.
    pub(in crate::app) fn schedule_startup_accounts(&mut self, auto_connect: bool) {
        self.startup_accounts_pending = true;
        let delay = if auto_connect {
            STARTUP_CHECK_FALLBACK
        } else {
            STARTUP_CHECK_DELAY
        };
        self.spawn(async move {
            tokio::time::sleep(delay).await;
            Internal::StartupAccountsDue
        });
    }

    pub(in crate::app) fn startup_accounts_due(&mut self) {
        if std::mem::take(&mut self.startup_accounts_pending) {
            self.validate_accounts_on_start();
        }
    }

    /// Background "刷新信息" of every account with a saved session (§16.1,
    /// §6.4); a failure raises a system notification (iteration 2 §10).
    fn validate_accounts_on_start(&mut self) {
        let ids: Vec<AccountId> = self
            .accounts
            .all()
            .iter()
            .filter(|a| a.session_secret.is_some())
            .map(|a| a.id.clone())
            .collect();
        for id in ids {
            self.revalidate_account(&id, false);
        }
    }
}

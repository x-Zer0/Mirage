//! Recovery journal (DESIGN.md §11.3, §11.5): small files in `recovery/`
//! written before a system change, so a crash can be undone on next start.

use super::meta;
use crate::domain::error::AppResult;
use crate::platform::windows::process::ProcessIdentity;
use crate::platform::windows::sysproxy::ProxySettings;
use crate::storage::layout::Layout;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const STAGE: &str = "storage.journal";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SysProxyState {
    /// Journal written, WinINet not (yet) confirmed written.
    #[default]
    Pending,
    Applied,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SysProxyJournal {
    pub state: SysProxyState,
    pub original: ProxySettings,
    pub applied: ProxySettings,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreJournal {
    pub pid: u32,
    pub created: u64,
    pub image: String,
}

#[derive(Serialize, Deserialize)]
struct TunJournal {
    // Older clients wrote an empty object, so ownership is unknown.
    #[serde(default)]
    profile_id: String,
}

impl CoreJournal {
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity {
            created: self.created,
            image: self.image.clone(),
        }
    }
}

pub fn sysproxy_path(layout: &Layout) -> PathBuf {
    layout.recovery.join("sysproxy.json")
}

pub fn core_path(layout: &Layout) -> PathBuf {
    layout.recovery.join("core.json")
}

pub fn tun_path(layout: &Layout) -> PathBuf {
    layout.recovery.join("tun.json")
}

pub fn save_tun(path: &Path, profile: &str) -> AppResult<()> {
    meta::save(
        path,
        &TunJournal {
            profile_id: profile.to_owned(),
        },
        STAGE,
    )
}

pub fn tun_may_own(layout: &Layout, profile: &str) -> bool {
    match meta::load_optional::<TunJournal>(&tun_path(layout), STAGE) {
        Ok(None) => false,
        Ok(Some(record)) => record.profile_id.is_empty() || record.profile_id == profile,
        Err(_) => true,
    }
}

/// `None` when no journal exists.
pub fn load_sysproxy(layout: &Layout) -> AppResult<Option<SysProxyJournal>> {
    meta::load_optional(&sysproxy_path(layout), STAGE)
}

pub fn save_sysproxy(layout: &Layout, journal: &SysProxyJournal) -> AppResult<()> {
    meta::save(&sysproxy_path(layout), journal, STAGE)
}

pub fn remove_sysproxy(layout: &Layout) -> AppResult<()> {
    remove_checked(&sysproxy_path(layout))
}

pub fn remove_checked(path: &Path) -> AppResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(crate::domain::error::AppError::storage(STAGE, e)),
    }
}

pub fn load_core(layout: &Layout) -> AppResult<Option<CoreJournal>> {
    meta::load_optional(&core_path(layout), STAGE)
}

pub fn save_core(layout: &Layout, journal: &mut CoreJournal) -> AppResult<()> {
    meta::save(&core_path(layout), journal, STAGE)
}

pub fn remove(path: &Path) {
    if let Err(e) = remove_checked(path) {
        tracing::warn!(error = %e, file = %path.display(), "journal not removed");
    }
}

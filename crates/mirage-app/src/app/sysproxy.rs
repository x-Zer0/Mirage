//! System proxy transaction (DESIGN.md §11.3). The journal is written before
//! WinINet is touched, so a crash at any point can be undone on next start,
//! and a restore never overwrites settings someone else changed afterwards.

use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::platform::windows::sysproxy::{self, FLAG_DIRECT, FLAG_PROXY, ProxySettings};
use crate::storage::journal::{self, SysProxyJournal, SysProxyState};
use crate::storage::layout::Layout;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

const STAGE: &str = "app.sysproxy";
pub const DEFAULT_BYPASS: &str = "<local>;localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;\
172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;\
172.29.*;172.30.*;172.31.*;192.168.*";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restore {
    /// Our setting was still in place and the original was written back.
    Restored,
    /// Someone changed the setting after us; it was left alone.
    KeptExternal,
    /// No journal, or our setting was never written.
    Nothing,
}

impl Restore {
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::KeptExternal => Some("系统代理已被其他程序修改，未还原"),
            _ => None,
        }
    }
}

pub fn applied_settings(mixed_port: u16, bypass: &str) -> ProxySettings {
    ProxySettings {
        flags: FLAG_DIRECT | FLAG_PROXY,
        server: Some(server_for(mixed_port)),
        bypass: (!bypass.is_empty()).then(|| bypass.to_owned()),
        autoconfig_url: None,
    }
}

fn server_for(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// Points the system proxy at the local core (steps 1–6 of §11.3).
pub fn enable(layout: &Layout, mixed_port: u16, bypass: &str) -> AppResult<()> {
    if !port_accepts(mixed_port) {
        return Err(AppError::new(
            AppErrorKind::CoreNotReady,
            STAGE,
            format!("本地端口 {mixed_port} 无法连接，未开启系统代理"),
        ));
    }
    // Never replace the only copy of a previous transaction's original settings.
    restore(layout)?;
    if journal::load_sysproxy(layout)
        .map_err(|e| e.append("；无法读取原系统代理恢复记录，未重新接管"))?
        .is_some()
    {
        return Err(sysproxy_error(
            "原系统代理恢复记录仍被占用或无效，未重新接管".into(),
        ));
    }
    let mut original = read_settings()?;
    if has_endpoint(&original, mixed_port) {
        remove_or_replace_endpoints(&mut original, mixed_port, None);
    }
    let mut journal = SysProxyJournal {
        state: SysProxyState::Pending,
        original,
        applied: applied_settings(mixed_port, bypass),
    };
    journal::save_sysproxy(layout, &journal)?;
    write_and_confirm(&journal.applied)?;
    journal.state = SysProxyState::Applied;
    if let Err(error) = journal::save_sysproxy(layout, &journal) {
        // Pending carries the same original and applied values and is recoverable.
        tracing::warn!(%error, "system proxy confirmed; keeping pending recovery journal");
    }
    tracing::info!(port = mixed_port, "system proxy applied");
    Ok(())
}

/// Undoes [`enable`] if our setting is still the current one (close flow of §11.3).
/// Also used by startup recovery for a journal left by a crash.
pub fn restore(layout: &Layout) -> AppResult<Restore> {
    restore_from_port(layout, None)
}

pub fn restore_from_port(layout: &Layout, known_port: Option<u16>) -> AppResult<Restore> {
    let transaction = journal::load_sysproxy(layout).and_then(|record| {
        record
            .map(|j| journal_port(&j).map(|port| (j, port)))
            .transpose()
    });
    let (journal, port) = match transaction {
        Ok(Some(record)) => record,
        Ok(None) => {
            if let Some(port) = known_port {
                require_unused(&read_settings()?, port)?;
            }
            return Ok(Restore::Nothing);
        }
        Err(error) => {
            let current = read_settings()?;
            if current.proxy_enabled()
                && known_port.map_or_else(
                    || !all_servers_remote(&current),
                    |p| has_endpoint(&current, p),
                )
            {
                return Err(error.append("；请在 Windows 中关闭或更改系统代理后重试"));
            }
            tracing::warn!(%error, "proxy no longer in use; keeping unreadable recovery journal");
            return Ok(Restore::KeptExternal);
        }
    };
    let current = read_settings()?;
    let (outcome, confirmed) = if has_endpoint(&current, port) {
        let target = restore_target(&journal, &current, port);
        (Restore::Restored, write_and_confirm(&target)?)
    } else {
        let outcome =
            if journal.state == SysProxyState::Pending && current.same_route(&journal.original) {
                Restore::Nothing
            } else {
                Restore::KeptExternal
            };
        (outcome, current)
    };
    if let Some(known_port) = known_port {
        require_unused(&confirmed, known_port)?;
    }
    if let Err(error) = journal::remove_sysproxy(layout) {
        // The confirmed route is safe. A later enable must still clear this record.
        tracing::warn!(%error, "system proxy released; journal removal deferred");
    }
    tracing::info!(?outcome, "system proxy restore");
    Ok(outcome)
}

fn require_unused(settings: &ProxySettings, port: u16) -> AppResult<()> {
    if settings.proxy_enabled() && has_endpoint(settings, port) {
        return Err(sysproxy_error(format!(
            "未找到该端口的有效恢复记录，Windows 系统代理仍指向本地端口 {port}。请在 Windows 中关闭或更改代理后重试"
        )));
    }
    Ok(())
}

/// A protocol can still use the core after an external PAC or bypass edit.
pub fn still_ours(layout: &Layout) -> AppResult<bool> {
    owns_port(layout, None)
}

pub fn still_ours_at(layout: &Layout, port: u16) -> AppResult<bool> {
    owns_port(layout, Some(port))
}

fn owns_port(layout: &Layout, expected: Option<u16>) -> AppResult<bool> {
    let Some(journal) = journal::load_sysproxy(layout)? else {
        return Ok(false);
    };
    let port = journal_port(&journal)?;
    if expected.is_some_and(|p| p != port) {
        return Ok(false);
    }
    let current = read_settings()?;
    Ok(current.proxy_enabled() && has_endpoint(&current, port))
}

fn journal_port(journal: &SysProxyJournal) -> AppResult<u16> {
    journal
        .applied
        .server
        .as_deref()
        .and_then(local_port)
        .ok_or_else(|| sysproxy_error("系统代理恢复记录中的本地端口无效".into()))
}

fn read_settings() -> AppResult<ProxySettings> {
    sysproxy::read().map_err(|e| sysproxy_error(e.to_string()))
}

fn write_and_confirm(target: &ProxySettings) -> AppResult<ProxySettings> {
    sysproxy::write(target).map_err(|e| sysproxy_error(e.to_string()))?;
    let actual = read_settings()?;
    if !actual.same_route(target) {
        return Err(sysproxy_error(
            "Windows 系统代理回读不一致，已保留恢复记录".into(),
        ));
    }
    Ok(actual)
}

fn restore_target(journal: &SysProxyJournal, current: &ProxySettings, port: u16) -> ProxySettings {
    let mut target = journal.original.clone();
    // Earlier versions kept an inactive localhost server in the original snapshot.
    if has_endpoint(&target, port) {
        remove_or_replace_endpoints(&mut target, port, None);
    }
    // Respect a user who disabled manual proxying or redirected individual protocols.
    if servers(current)
        .any(|(protocol, address)| !protocol.is_empty() || local_port(address) != Some(port))
    {
        target.server.clone_from(&current.server);
        target.flags = (target.flags & !FLAG_PROXY) | (current.flags & FLAG_PROXY);
        remove_or_replace_endpoints(&mut target, port, Some(&journal.original));
    }
    if !current.proxy_enabled() {
        target.flags = (target.flags & !FLAG_PROXY) | FLAG_DIRECT;
    }
    // Keep independent edits such as enabling a new PAC while manual proxying was active.
    let changed_flags = (current.flags ^ journal.applied.flags) & !(FLAG_PROXY | FLAG_DIRECT);
    target.flags = (target.flags & !changed_flags) | (current.flags & changed_flags);
    if current.pac_enabled() || current.autoconfig_url != journal.applied.autoconfig_url {
        target.autoconfig_url.clone_from(&current.autoconfig_url);
    }
    target.bypass = merged_bypass(&journal.original, &journal.applied, current);
    target
}

fn servers(settings: &ProxySettings) -> impl Iterator<Item = (&str, &str)> {
    settings
        .server
        .as_deref()
        .unwrap_or_default()
        .split(|c: char| c == ';' || c.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| part.split_once('=').unwrap_or(("", part)))
}

fn proxy_url(address: &str) -> Option<reqwest::Url> {
    if address.contains("://") {
        reqwest::Url::parse(address)
    } else {
        reqwest::Url::parse(&format!("http://{address}"))
    }
    .ok()
}

// An unreadable journal cannot identify a port. Only release a manual proxy
// when every entry is recognizably non-loopback.
fn all_servers_remote(settings: &ProxySettings) -> bool {
    let mut entries = servers(settings).peekable();
    entries.peek().is_some()
        && entries.all(|(_, address)| {
            let Some(url) = proxy_url(address) else {
                return false;
            };
            let Some(host) = url.host_str() else {
                return false;
            };
            let host = host.trim_end_matches('.');
            if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
                let ip = ip.to_canonical();
                return !ip.is_loopback() && !ip.is_unspecified();
            }
            !host.is_empty()
                && !host
                    .rsplit('.')
                    .next()
                    .is_some_and(|label| label.eq_ignore_ascii_case("localhost"))
        })
}

fn local_port(address: &str) -> Option<u16> {
    let url = proxy_url(address)?;
    let host = url.host_str()?.trim_end_matches('.');
    let mapped = host
        .trim_matches(['[', ']'])
        .parse::<std::net::Ipv6Addr>()
        .ok()
        .and_then(|ip| ip.to_ipv4_mapped());
    if host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || mapped == Some(Ipv4Addr::LOCALHOST)
    {
        return url.port_or_known_default();
    }
    None
}

fn has_endpoint(settings: &ProxySettings, port: u16) -> bool {
    servers(settings).any(|(_, address)| local_port(address) == Some(port))
}

fn remove_or_replace_endpoints(
    target: &mut ProxySettings,
    port: u16,
    original: Option<&ProxySettings>,
) {
    let mut kept = Vec::new();
    for (protocol, address) in servers(target) {
        let address = if local_port(address) == Some(port) {
            let Some(old) = original.filter(|s| s.proxy_enabled()) else {
                continue;
            };
            let replacement = servers(old)
                .find(|(key, _)| key.eq_ignore_ascii_case(protocol))
                .or_else(|| servers(old).find(|(key, _)| key.is_empty()));
            let Some((_, value)) = replacement else {
                continue;
            };
            if local_port(value) == Some(port) {
                continue;
            }
            value
        } else {
            address
        };
        kept.push(if protocol.is_empty() {
            address.to_owned()
        } else {
            format!("{protocol}={address}")
        });
    }
    target.server = (!kept.is_empty()).then(|| kept.join(";"));
    if target.server.is_none() {
        target.flags = (target.flags & !FLAG_PROXY) | FLAG_DIRECT;
    }
}

fn merged_bypass(
    original: &ProxySettings,
    applied: &ProxySettings,
    current: &ProxySettings,
) -> Option<String> {
    if applied.bypass == current.bypass {
        return original.bypass.clone();
    }
    let entries = |s: &ProxySettings| -> Vec<String> {
        s.bypass
            .as_deref()
            .unwrap_or_default()
            .split(';')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let has = |list: &[String], item: &str| list.iter().any(|s| s.eq_ignore_ascii_case(item));
    let applied = entries(applied);
    let current = entries(current);
    let mut merged = entries(original);
    merged.retain(|item| !has(&applied, item) || has(&current, item));
    for item in current {
        if !has(&applied, &item) && !has(&merged, &item) {
            merged.push(item);
        }
    }
    (!merged.is_empty()).then(|| merged.join(";"))
}

fn port_accepts(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
}

fn sysproxy_error(detail: String) -> AppError {
    AppError::new(AppErrorKind::SysProxyConflict, STAGE, detail)
}

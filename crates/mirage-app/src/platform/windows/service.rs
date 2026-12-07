//! SCM registration, client ownership and the explicit UAC maintenance path.
use super::{
    autostart,
    registry::{self, Root},
    token,
};
use std::{io, path::Path};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HLOCAL, LocalFree},
        Security::{Authorization::ConvertStringSidToSidW, PSID},
        System::{
            Services::*,
            Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
        },
        UI::{
            Shell::{
                SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::PCWSTR,
};

pub use mirage_ipc::service::NAME;
use mirage_ipc::service::{EXE_NAME, REGISTRY_KEY};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn installed() -> bool {
    registered().unwrap_or(false)
}

pub fn registered() -> io::Result<bool> {
    match with_service(SERVICE_QUERY_STATUS, |_| Ok(())) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(1060) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn start() -> io::Result<()> {
    with_service(SERVICE_START | SERVICE_QUERY_STATUS, |service| {
        // SAFETY: SCM service handle owned by with_service.
        match unsafe { StartServiceW(service, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code().0 as u32 & 0xffff == 1056 => Ok(()),
            Err(e) => Err(io::Error::other(e)),
        }
    })
}

/// Authenticate the pipe peer against SCM, which owns the service registration.
/// A normal user can query service status but cannot open a SYSTEM process.
pub fn verify_process(pid: u32) -> io::Result<()> {
    with_service(SERVICE_QUERY_STATUS, |service| {
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0;
        // SAFETY: the writable buffer has the size and alignment of the requested
        // status structure; the service handle remains owned by with_service.
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(
                (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                size_of::<SERVICE_STATUS_PROCESS>(),
            )
        };
        // SAFETY: buffer is valid and service has SERVICE_QUERY_STATUS access.
        unsafe { QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(buffer), &mut needed) }
            .map_err(io::Error::other)?;
        if status.dwCurrentState == SERVICE_START_PENDING {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "辅助服务正在启动",
            ));
        }
        if status.dwCurrentState != SERVICE_RUNNING
            || status.dwServiceType != SERVICE_WIN32_OWN_PROCESS
            || pid == 0
            || status.dwProcessId != pid
        {
            return Err(io::Error::other("命名管道不属于正在运行的 Mirage 辅助服务"));
        }
        Ok(())
    })
}

fn with_service<T>(access: u32, f: impl FnOnce(SC_HANDLE) -> io::Result<T>) -> io::Result<T> {
    // SAFETY: each SCM handle is closed exactly once.
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(io::Error::other)?;
        let service = OpenServiceW(scm, PCWSTR(wide(NAME).as_ptr()), access);
        let _ = CloseServiceHandle(scm);
        let service = service.map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
        let result = f(service);
        let _ = CloseServiceHandle(service);
        result
    }
}

pub fn manage(install: bool, core_source: &Path) -> io::Result<()> {
    let client = std::env::current_exe()?;
    let helper = client.with_file_name(EXE_NAME);
    if !helper.is_file() {
        return Err(io::Error::other(
            "缺少同目录的 mirage-svc.exe，请使用完整安装包",
        ));
    }
    let args = if install {
        format!(
            "install --client \"{}\" --user-sid {} --core-source \"{}\"",
            client.display(),
            token::current_user_sid()?,
            core_source.display()
        )
    } else {
        "uninstall".to_owned()
    };
    elevate(&helper, &args)
}

fn elevate(helper: &Path, args: &str) -> io::Result<()> {
    if run_elevated(helper, args)? != 0 {
        return Err(io::Error::other(
            "服务操作失败，请检查安装包完整性和管理员权限",
        ));
    }
    Ok(())
}

/// Runs `exe args` through UAC and waits for its exit code. A declined
/// prompt is `ERROR_CANCELLED` (1223).
pub fn run_elevated(exe: &Path, args: &str) -> io::Result<u32> {
    let exe = wide(&exe.to_string_lossy());
    let args = wide(args);
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: buffers live through ShellExecute; returned process handle is closed.
    unsafe {
        ShellExecuteExW(&mut info)
            .map_err(|e| io::Error::from_raw_os_error((e.code().0 as u32 & 0xffff) as i32))?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        let result = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        result.map_err(io::Error::other)?;
        Ok(code)
    }
}

/// An installed service belongs to one user and one application path.
fn matches_client() -> io::Result<bool> {
    let client = registry::read_string(Root::LocalMachine, REGISTRY_KEY, "ClientExe")?;
    let current = std::fs::canonicalize(std::env::current_exe()?)?;
    Ok(
        client.is_some_and(|p| p.eq_ignore_ascii_case(&current.to_string_lossy()))
            && matches_user()?,
    )
}

fn matches_user() -> io::Result<bool> {
    let sid = registry::read_string(Root::LocalMachine, REGISTRY_KEY, "UserSid")?
        .ok_or_else(|| io::Error::other("缺少已注册 TUN 服务的用户 SID"))?;
    if sid == token::current_user_sid()? {
        return Ok(true);
    }
    let mut parsed = PSID::default();
    // SAFETY: conversion allocates the SID and transfers ownership to us.
    unsafe {
        ConvertStringSidToSidW(PCWSTR(wide(&sid).as_ptr()), &mut parsed)
            .map_err(io::Error::other)?;
        let _ = LocalFree(Some(HLOCAL(parsed.0)));
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Preparation {
    Ready,
    Missing,
    Legacy,
    Update,
    Rebind,
}

impl Preparation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "已安装",
            Self::Missing => "未安装",
            Self::Legacy => "旧版服务需更新一次，更新时需要管理员授权",
            Self::Update => "有可用更新，连接 TUN 时会自动更新",
            Self::Rebind => "服务绑定到其他用户或 Mirage 目录，确认归属后可重新绑定",
        }
    }
}

/// Only the registered owner may initiate an unattended update.
pub fn preparation() -> io::Result<Preparation> {
    match registered() {
        Ok(false) => return Ok(Preparation::Missing),
        Ok(true) => {}
        // The service DACL grants QUERY_STATUS only to its owner and admins.
        // Confirm existence and a different recorded owner before offering rebind.
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                && matches!(with_service(0, |_| matches_user()), Ok(false)) =>
        {
            return Ok(Preparation::Rebind);
        }
        Err(e) => return Err(e),
    }
    if !matches_client()? {
        return Ok(Preparation::Rebind);
    }
    let Some(revision) =
        registry::read_string(Root::LocalMachine, REGISTRY_KEY, "ComponentRevision")?
    else {
        return Ok(Preparation::Legacy);
    };
    let revision = revision
        .parse::<u32>()
        .map_err(|_| io::Error::other("已安装的 TUN 组件版本记录无效"))?;
    Ok(if revision < mirage_ipc::update::COMPONENT_VERSION {
        Preparation::Update
    } else {
        Preparation::Ready
    })
}

pub fn update_failure() -> io::Result<Option<String>> {
    Ok(
        registry::read_string(Root::LocalMachine, REGISTRY_KEY, "LastUpdateError")?
            .filter(|message| !message.is_empty()),
    )
}

/// Called before Inno removes files. Cancellation/failure aborts uninstallation.
pub fn prepare_uninstall() -> io::Result<()> {
    if installed() && matches_client()? {
        manage(false, Path::new(""))?;
    }
    if autostart::is_current() {
        autostart::disable()?;
    }
    Ok(())
}

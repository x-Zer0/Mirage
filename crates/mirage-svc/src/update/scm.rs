use crate::{identity, install::SERVICE_NAME};
use std::path::Path;
use windows::{Win32::System::Services::*, core::PCWSTR};

fn with_service<T>(
    access: u32,
    action: impl FnOnce(SC_HANDLE) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    // SAFETY: Both SCM handles are owned here and closed on every path.
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)?;
        let service = OpenServiceW(scm, PCWSTR(identity::wide(SERVICE_NAME).as_ptr()), access);
        let _ = CloseServiceHandle(scm);
        let service = service?;
        let result = action(service);
        let _ = CloseServiceHandle(service);
        result
    }
}

pub(super) fn select(exe: &Path) -> windows::core::Result<()> {
    let image = identity::wide(&format!("\"{}\"", exe.display()));
    with_service(SERVICE_CHANGE_CONFIG, |service| unsafe {
        ChangeServiceConfigW(
            service,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            SERVICE_START_TYPE(SERVICE_NO_CHANGE),
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            PCWSTR(image.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    })
}

pub(super) fn image() -> windows::core::Result<Option<String>> {
    // QueryServiceConfigW caps its structure and trailing strings at 8 KiB.
    let path = with_service(SERVICE_QUERY_CONFIG, |service| unsafe {
        let mut buf = [0usize; 8192 / size_of::<usize>()];
        let config = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        QueryServiceConfigW(service, Some(config), 8192, &mut 0)?;
        Ok(String::from_utf16_lossy(
            (*config).lpBinaryPathName.as_wide(),
        ))
    });
    match path {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.code() == windows::core::HRESULT::from_win32(1060) => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn state() -> windows::core::Result<SERVICE_STATUS_CURRENT_STATE> {
    with_service(SERVICE_QUERY_STATUS, |service| {
        let mut status = SERVICE_STATUS::default();
        unsafe { QueryServiceStatus(service, &mut status) }?;
        Ok(status.dwCurrentState)
    })
}

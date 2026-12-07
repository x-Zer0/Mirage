//! App-controlled native window colors; unsupported DWM attributes are optional.
use super::registry::{self, Root};
use std::cell::Cell;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};

thread_local! {
    static TITLEBAR: Cell<Option<(isize, bool)>> = const { Cell::new(None) };
    static APPLYING: Cell<bool> = const { Cell::new(false) };
}

pub fn system_dark() -> bool {
    registry::read_dword(
        Root::CurrentUser,
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .ok()
    .flatten()
        == Some(0)
}

fn use_system_caption_colors() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes to the sized structure during this call.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(std::ptr::addr_of_mut!(contrast).cast()),
            Default::default(),
        )
    };
    result.is_err() || contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

/// Keeps the native caption controls while overriding the system accent color.
/// Windows 10 supports light/dark captions; explicit colors require Windows 11.
pub fn apply_titlebar(hwnd: HWND, dark: bool) {
    TITLEBAR.with(|state| state.set(Some((hwnd.0 as isize, dark))));
    if APPLYING.with(|applying| applying.replace(true)) {
        return;
    }
    let system_colors = use_system_caption_colors();
    let enabled = u32::from(dark && !system_colors);
    if !set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, enabled) {
        // Windows 10 1809–1903 used the earlier dark-caption attribute number.
        set_attribute(hwnd, DWMWINDOWATTRIBUTE(19), enabled);
    }
    let (caption, text, border) = if dark {
        (0x18181E, 0xE4E3EA, 0x34343F)
    } else {
        (0xF4F5F7, 0x1F2328, 0xE3E6EA)
    };
    for (attribute, rgb) in [
        (DWMWA_CAPTION_COLOR, caption),
        (DWMWA_TEXT_COLOR, text),
        (DWMWA_BORDER_COLOR, border),
    ] {
        // COLORREF stores bytes as 0x00BBGGRR. Older Windows ignore these.
        let color = if system_colors {
            DWMWA_COLOR_DEFAULT
        } else {
            colorref(rgb)
        };
        set_attribute(hwnd, attribute, color);
    }
    APPLYING.with(|applying| applying.set(false));
}

/// Restore app colors after Windows/winit have handled a theme or accent change.
pub(super) fn reapply_titlebar(hwnd: HWND) {
    if let Some((saved_hwnd, dark)) = TITLEBAR.with(Cell::get)
        && saved_hwnd == hwnd.0 as isize
    {
        apply_titlebar(hwnd, dark);
    }
}

pub(super) fn forget_titlebar(hwnd: HWND) {
    TITLEBAR.with(|state| {
        if state
            .get()
            .is_some_and(|(saved_hwnd, _)| saved_hwnd == hwnd.0 as isize)
        {
            state.set(None);
        }
    });
}

fn colorref(rgb: u32) -> u32 {
    ((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF)
}

fn set_attribute(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: u32) -> bool {
    // SAFETY: the caller supplies a live HWND; BOOL and COLORREF are 32-bit
    // values, and the pointer remains valid for this synchronous DWM call.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            std::ptr::addr_of!(value).cast(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok()
}

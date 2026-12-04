//! Applies the saved appearance independently of network settings.
use super::{MainWindow, Theme};
use crate::platform::windows::appearance;
use crate::storage::meta::ThemeMode;
use slint::ComponentHandle;

pub(super) fn apply(window: &MainWindow, mode: ThemeMode) {
    let index = mode.index() as i32;
    if window.get_settings_theme_mode() == index {
        return;
    }
    let dark = match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => appearance::system_dark(),
    };
    window.set_settings_theme_mode(index);
    window.global::<Theme>().set_dark(dark);
    super::window::apply_titlebar(window);
    super::window::refresh(window);
}

pub(super) fn sync_system(window: &MainWindow) {
    if window.get_settings_theme_mode() == ThemeMode::System.index() as i32 {
        window.global::<Theme>().set_dark(appearance::system_dark());
        super::window::refresh(window);
    }
    // Windows may have reapplied its own caption preference before this event.
    super::window::apply_titlebar(window);
}

//! The actor owns the script draft so background refreshes cannot overwrite edits.

use super::{Command, MainWindow, ScriptRow, send};
use crate::app::state::ScriptRowState;
use crate::domain::redact::SecretString;
use slint::{Model, ModelRc, VecModel};
use std::rc::Rc;
use tokio::sync::mpsc;

thread_local! {
    static ROWS: Rc<VecModel<ScriptRow>> = Rc::new(VecModel::default());
}

pub fn wire(window: &MainWindow, commands: &mpsc::Sender<Command>) {
    window.set_script_rows(ROWS.with(|r| ModelRc::from(r.clone())));
    let c = commands.clone();
    window.on_toggle_script(move |id, enabled| {
        send(&c, Command::ToggleScript(id.to_string(), enabled));
    });
    let c = commands.clone();
    window.on_move_script(move |id, delta| {
        send(&c, Command::MoveScript(id.to_string(), delta));
    });
    let c = commands.clone();
    window.on_refresh_script(move |id| {
        send(&c, Command::RefreshScript(id.to_string()));
    });
    let c = commands.clone();
    window.on_delete_script(move |id| {
        send(&c, Command::DeleteScript(id.to_string()));
    });
    let c = commands.clone();
    window.on_save_scripts(move || send(&c, Command::SaveScripts));
    let c = commands.clone();
    window.on_reset_scripts(move || send(&c, Command::ResetScripts));
    let c = commands.clone();
    window.on_add_script_submit(move |name, url, interval_hours| {
        send(
            &c,
            Command::AddScript {
                name: name.to_string(),
                url: SecretString::new(url.as_str()),
                interval_hours: u32::try_from(interval_hours).unwrap_or(0),
            },
        );
    });
    let c = commands.clone();
    window.on_view_final_rules(move || send(&c, Command::ViewFinalRules));
}

pub fn sync(rows: &[ScriptRowState]) {
    let updated: Vec<_> = rows
        .iter()
        .map(|s| ScriptRow {
            id: s.id.as_str().into(),
            priority: s.priority,
            enabled: s.enabled,
            name: s.name.as_str().into(),
            url_host: s.url_host.as_str().into(),
            refresh_interval: match s.interval_hours {
                0 => "手动刷新".into(),
                hours => format!("每 {hours} 小时刷新").into(),
            },
            status: s.status.as_str().into(),
            status_level: s.status_level,
            fetching: s.fetching,
            saved: s.saved,
        })
        .collect();
    ROWS.with(|model| {
        if model.row_count() != updated.len()
            || model
                .iter()
                .zip(&updated)
                .any(|(old, new)| old.id != new.id)
        {
            model.set_vec(updated);
            return;
        }
        for (i, row) in updated.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&row) {
                model.set_row_data(i, row);
            }
        }
    });
}

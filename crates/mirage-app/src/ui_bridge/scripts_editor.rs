//! Slint bridge for the override-script tab (routing-override-subscriptions.md §8).
//!
//! The working copy lives in a thread-local `VecModel<ScriptRow>`.  Toggle,
//! move, and delete modify the local model immediately; "保存并应用" collects
//! the full ordered list and sends `Command::SaveScripts` to the app actor.

use super::{Command, MainWindow, ScriptRow, send};
use crate::app::state::ScriptRowState;
use crate::overrides::scripts::ScriptUiEntry;
use slint::{Model, ModelRc, VecModel};
use std::rc::Rc;
use tokio::sync::mpsc;

thread_local! {
    static ROWS: Rc<VecModel<ScriptRow>> = Rc::new(VecModel::default());
}

pub fn wire(window: &MainWindow, commands: &mpsc::Sender<Command>) {
    window.set_script_rows(ROWS.with(|r| ModelRc::from(r.clone())));

    // Toggle — update local model immediately; save commits to disk.
    window.on_toggle_script(|id, enabled| {
        let id = id.to_string();
        ROWS.with(|rows| {
            for i in 0..rows.row_count() {
                if let Some(mut row) = rows.row_data(i)
                    && row.id == id.as_str()
                {
                    row.enabled = enabled;
                    rows.set_row_data(i, row);
                    break;
                }
            }
        });
    });

    // Move up (-1) or down (+1).
    window.on_move_script(|id, delta| {
        let id = id.to_string();
        ROWS.with(|rows| {
            let Some(from) = (0..rows.row_count())
                .find(|&i| rows.row_data(i).is_some_and(|r| r.id == id.as_str()))
            else {
                return;
            };
            let to = match delta {
                d if d < 0 && from > 0 => from - 1,
                d if d > 0 && from + 1 < rows.row_count() => from + 1,
                _ => return,
            };
            let row = rows.remove(from);
            rows.insert(to, row);
            // Re-number priorities.
            for i in 0..rows.row_count() {
                if let Some(mut r) = rows.row_data(i) {
                    r.priority = i32::try_from(i + 1).unwrap_or(i32::MAX);
                    rows.set_row_data(i, r);
                }
            }
        });
    });

    // Refresh delegates immediately to the actor.
    let c = commands.clone();
    window.on_refresh_script(move |id| {
        send(&c, Command::RefreshScript(id.to_string()));
    });

    // Delete removes from local model and immediately sends to actor.
    let c = commands.clone();
    window.on_delete_script(move |id| {
        let id_str = id.to_string();
        ROWS.with(|rows| {
            if let Some(i) = (0..rows.row_count())
                .find(|&i| rows.row_data(i).is_some_and(|r| r.id == id_str.as_str()))
            {
                rows.remove(i);
            }
        });
        send(&c, Command::DeleteScript(id_str));
    });

    // "保存并应用": collect working copy and send.
    let c = commands.clone();
    window.on_save_scripts(move || {
        let entries = collect_entries();
        send(&c, Command::SaveScripts { entries });
    });

    let c = commands.clone();
    window.on_add_script_submit(move |name, url, interval_hours| {
        send(
            &c,
            Command::AddScript {
                name: name.to_string(),
                url: url.to_string(),
                interval_hours: u32::try_from(interval_hours).unwrap_or(0),
            },
        );
    });

    let c = commands.clone();
    window.on_view_final_rules(move || {
        send(&c, Command::ViewFinalRules);
    });
}

/// Replace the working model from the saved state pushed by models.rs.
/// Called whenever the saved script list changes (revision bump).
pub fn reset(w: &MainWindow, rows: &[ScriptRowState]) {
    ROWS.with(|model| {
        model.set_vec(
            rows.iter()
                .map(|s| ScriptRow {
                    id: s.id.as_str().into(),
                    priority: s.priority,
                    enabled: s.enabled,
                    name: s.name.as_str().into(),
                    url_host: s.url_host.as_str().into(),
                    status: s.status.as_str().into(),
                    status_level: s.status_level,
                    fetching: s.fetching,
                })
                .collect::<Vec<_>>(),
        );
        w.set_script_rows(ModelRc::from(model.clone()));
    });
}

/// Collect the current working copy as a `Vec<ScriptUiEntry>` for saving.
/// Only id/name/enabled/order are collected: the URL and download state
/// live in the store and are looked up by id during the merge.
fn collect_entries() -> Vec<ScriptUiEntry> {
    ROWS.with(|rows| {
        (0..rows.row_count())
            .filter_map(|i| rows.row_data(i))
            .map(|r| ScriptUiEntry {
                id: r.id.to_string(),
                name: r.name.to_string(),
                enabled: r.enabled,
                interval_hours: 0,
            })
            .collect()
    })
}

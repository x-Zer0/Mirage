//! Unsaved script-list edits, separate from the saved runtime configuration.

use crate::overrides::scripts::{ScriptEntry, ScriptUiEntry, ScriptsFile};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct ScriptDraft {
    entries: Option<Vec<ScriptUiEntry>>,
    additions: HashMap<String, ScriptEntry>,
    pub downloads: HashSet<String>,
}

impl ScriptDraft {
    /// Saved entries supply current download metadata without reviving deletions.
    pub(super) fn rows(&self, saved: &ScriptsFile) -> Vec<ScriptEntry> {
        let Some(entries) = &self.entries else {
            return saved.scripts.clone();
        };
        entries
            .iter()
            .filter_map(|entry| {
                let mut row = saved
                    .scripts
                    .iter()
                    .find(|saved| saved.id == entry.id)
                    .or_else(|| self.additions.get(&entry.id))?
                    .clone();
                row.enabled = entry.enabled;
                Some(row)
            })
            .collect()
    }

    pub(super) fn dirty(&self, saved: &ScriptsFile) -> bool {
        self.entries.as_ref().is_some_and(|entries| {
            entries.len() != saved.scripts.len()
                || entries
                    .iter()
                    .zip(&saved.scripts)
                    .any(|(draft, saved)| draft.id != saved.id || draft.enabled != saved.enabled)
        })
    }

    pub(super) fn add(&mut self, saved: &ScriptsFile, entry: ScriptEntry) {
        let id = entry.id.clone();
        let entries = self.edit(saved);
        entries.retain(|row| row.id != id);
        entries.insert(
            0,
            ScriptUiEntry {
                id: id.clone(),
                enabled: entry.enabled,
            },
        );
        self.additions.insert(id, entry);
    }

    pub(super) fn toggle(&mut self, saved: &ScriptsFile, id: &str, enabled: bool) {
        if let Some(entry) = self.edit(saved).iter_mut().find(|entry| entry.id == id) {
            entry.enabled = enabled;
        }
    }

    pub(super) fn move_entry(&mut self, saved: &ScriptsFile, id: &str, delta: i32) {
        let entries = self.edit(saved);
        let Some(from) = entries.iter().position(|entry| entry.id == id) else {
            return;
        };
        let to = match delta {
            d if d < 0 && from > 0 => from - 1,
            d if d > 0 && from + 1 < entries.len() => from + 1,
            _ => return,
        };
        entries.swap(from, to);
    }

    pub(super) fn delete(&mut self, saved: &ScriptsFile, id: &str) {
        self.edit(saved).retain(|entry| entry.id != id);
        self.additions.remove(id);
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    fn edit(&mut self, saved: &ScriptsFile) -> &mut Vec<ScriptUiEntry> {
        self.entries.get_or_insert_with(|| {
            saved
                .scripts
                .iter()
                .map(|entry| ScriptUiEntry {
                    id: entry.id.clone(),
                    enabled: entry.enabled,
                })
                .collect()
        })
    }
}

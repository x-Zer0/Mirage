//! Runtime errors belong to a script ID and the configuration that failed.
use super::AppCore;
use crate::domain::error::AppError;
use crate::domain::model::{ProfileId, RevisionId};
use crate::overrides::scripts;

pub(super) struct ScriptRuntimeError {
    profile_id: ProfileId,
    revision: Option<RevisionId>,
    scripts_key: Vec<(String, String)>,
    message: String,
}

pub(super) struct ScriptCheck {
    pub profile_id: ProfileId,
    pub revision: Option<RevisionId>,
    pub scripts_key: Vec<(String, String)>,
}

impl AppCore {
    pub(super) fn script_check(&self, profile_id: &str) -> ScriptCheck {
        ScriptCheck {
            profile_id: profile_id.to_owned(),
            revision: self
                .profiles
                .get(profile_id)
                .and_then(|p| p.active_revision.clone()),
            scripts_key: scripts::execution_key(&self.scripts),
        }
    }

    pub(super) fn finish_script_check(&mut self, checked: &ScriptCheck, error: Option<&AppError>) {
        let current = self.script_check(&checked.profile_id);
        if current.revision != checked.revision || current.scripts_key != checked.scripts_key {
            return;
        }
        if let Some(error) = error {
            self.record_script_error(&checked.profile_id, error);
        } else {
            self.clear_script_errors(&checked.profile_id);
        }
    }

    pub(super) fn record_script_error(&mut self, profile_id: &str, error: &AppError) {
        self.store_script_error(profile_id, error, error.user_message());
    }

    pub(super) fn record_script_candidate_error(
        &mut self,
        profile_id: &str,
        revision: &str,
        error: &AppError,
    ) {
        let message = format!("候选版本 {revision} 未应用：{}", error.user_message());
        self.store_script_error(profile_id, error, message);
    }

    fn store_script_error(&mut self, profile_id: &str, error: &AppError, message: String) {
        self.clear_script_errors(profile_id);
        let Some(id) = &error.script_id else {
            return;
        };
        self.script_errors.insert(
            id.clone(),
            ScriptRuntimeError {
                profile_id: profile_id.to_owned(),
                revision: self
                    .profiles
                    .get(profile_id)
                    .and_then(|p| p.active_revision.clone()),
                scripts_key: scripts::execution_key(&self.scripts),
                message,
            },
        );
        self.refresh_scripts_view();
    }

    pub(super) fn clear_script_errors(&mut self, profile_id: &str) {
        self.script_errors
            .retain(|_, error| error.profile_id != profile_id);
        self.refresh_scripts_view();
    }

    pub(super) fn script_runtime_error(
        &self,
        id: &str,
        scripts_key: &[(String, String)],
    ) -> Option<String> {
        let error = self.script_errors.get(id)?;
        let profile = self.profiles.get(&error.profile_id)?;
        if error.scripts_key != scripts_key || error.revision != profile.active_revision {
            return None;
        }
        Some(format!("失败（{}）：{}", profile.name, error.message))
    }
}

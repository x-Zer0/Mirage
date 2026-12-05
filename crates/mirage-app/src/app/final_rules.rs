//! Read-only preview of the final, composed top-level rules.
use super::script_status::ScriptCheck;
use super::{AppCore, Internal, Notice, error_notice, pipeline};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::RoutingMode;
use crate::overrides::rules;
use serde::Deserialize;

const MAX_PREVIEW_CHARS: usize = 100_000;

#[derive(Deserialize)]
struct ConfigRules {
    mode: Option<String>,
    rules: Vec<String>,
}

impl AppCore {
    pub(super) fn view_final_rules(&mut self) {
        self.final_rules_request += 1;
        if !self.require_script_index() || self.require_binary().is_none() {
            return;
        }
        let Some(check) = self.overlay_check(self.user_overlay()) else {
            self.view.notice = Some(Notice::error("请选择具有可用版本的配置后再预览".into()));
            return;
        };
        let request = self.final_rules_request;
        let checked = self.override_check_key(&check);
        self.spawn(async move {
            let result = pipeline::check_overlay(&check).await.and_then(|prepared| {
                format(
                    &prepared.composed.yaml,
                    &check.profile.name,
                    &check.revision,
                )
            });
            Internal::FinalRulesReady(request, checked, result)
        });
    }

    pub(super) fn on_final_rules_ready(
        &mut self,
        request: u64,
        checked: ScriptCheck,
        result: AppResult<String>,
    ) {
        if request != self.final_rules_request
            || self
                .overlay_check(self.user_overlay())
                .is_none_or(|current| self.override_check_key(&current) != checked)
        {
            return;
        }
        self.finish_script_check(&checked, result.as_ref().err());
        match result {
            Ok(text) => {
                self.view.final_rules.revision = request;
                self.view.final_rules.text = text.into();
                self.view_dirty = true;
            }
            Err(error) => {
                let name = self.profile_log_name(&checked.profile_id);
                self.view.notice =
                    Some(error_notice(&error).with_stage(&format!("预览「{name}」")));
            }
        }
    }
}

fn format(yaml: &str, profile: &str, revision: &str) -> AppResult<String> {
    let config: ConfigRules = serde_yaml_ng::from_str(yaml).map_err(|e| {
        AppError::new(
            AppErrorKind::ConfigCheckFailed,
            "mihomo.compose",
            format!("无法读取最终规则列表：{e}"),
        )
    })?;
    // Mihomo defaults to rule mode when the composed YAML omits the field.
    let mode = config
        .mode
        .as_deref()
        .map_or(Some(RoutingMode::Rule), RoutingMode::parse);
    let mut text = format!(
        "配置：{profile}\n修订：{revision}\n路由模式：{}\n",
        mode.map_or("未知", RoutingMode::label)
    );
    if matches!(mode, Some(RoutingMode::Global | RoutingMode::Direct)) {
        text.push_str("当前模式不按业务规则选择出口，脚本生成的节点、策略组和 DNS 仍可能生效。\n");
    }
    text.push_str(&format!("共 {} 条规则\n", config.rules.len()));
    let mut matches = config.rules.iter().enumerate().filter_map(|(i, rule)| {
        let fields = rules::split(rule);
        is_match(&fields).then(|| (i + 1, target(&fields).to_owned()))
    });
    if let Some((position, target)) = matches.next() {
        text.push_str(&format!(
            "首个 MATCH 兜底：第 {position} 条 → {target}（共 {} 条 MATCH）\n",
            1 + matches.count()
        ));
    } else {
        text.push_str("没有 MATCH 兜底规则\n");
    }
    text.push_str("\n序号 · 目标策略 · 规则\n");
    let mut character_count = text.chars().count();
    for (i, rule) in config.rules.iter().enumerate() {
        let fields = rules::split(rule);
        let marker = if is_match(&fields) {
            " [MATCH 兜底]"
        } else {
            ""
        };
        let line = format!("{}. → {}{marker}\n   {rule}\n", i + 1, target(&fields));
        character_count += line.chars().count();
        text.push_str(&line);
        // Avoid formatting the rest of a large table once the display is full.
        if character_count > MAX_PREVIEW_CHARS {
            break;
        }
    }
    let mut chars = text.chars();
    let mut preview: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.push_str("\n…（预览超过 100,000 字符，后续规则已省略）");
    }
    Ok(preview)
}

fn is_match(fields: &[&str]) -> bool {
    fields
        .first()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("MATCH"))
}

fn target<'a>(fields: &[&'a str]) -> &'a str {
    fields
        .get(if is_match(fields) { 1 } else { 2 })
        .copied()
        .unwrap_or("无法识别，参见规则原文")
}

//! Read-only preview of the final, composed top-level rules.
use super::script_status::ScriptCheck;
use super::{AppCore, Internal, Notice, error_notice, pipeline};
use crate::cores::mihomo::compose::Composed;
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{ConfigSummary, RoutingMode};
use crate::overrides::rules;
use serde::Deserialize;
use std::collections::BTreeMap;

const MAX_PREVIEW_CHARS: usize = 100_000;

// The outer result belongs to validation; rendering can fail independently.
pub(super) type PreviewResult = AppResult<AppResult<String>>;

#[derive(Deserialize)]
struct ConfigRules {
    mode: Option<String>,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(rename = "rule-providers")]
    rule_providers: Option<BTreeMap<String, RuleProvider>>,
}

#[derive(Deserialize)]
struct RuleProvider {
    behavior: Option<String>,
}

impl AppCore {
    pub(super) fn view_final_rules(&mut self) {
        self.final_rules_requested = None;
        if !self.require_script_index() || self.require_binary().is_none() {
            return;
        }
        let Some(check) = self.overlay_check(self.user_overlay()) else {
            self.view.notice = Some(Notice::error("请选择具有可用版本的配置后再预览".into()));
            return;
        };
        let checked = self.override_check_key(&check);
        self.queue_final_rules(check, checked);
    }

    fn queue_final_rules(&mut self, check: pipeline::OverlayCheck, checked: ScriptCheck) {
        self.final_rules_requested = Some(checked.clone());
        if self.final_rules_running {
            return;
        }
        self.final_rules_running = true;
        self.spawn(async move {
            let result = match pipeline::check_overlay(&check).await {
                Ok(prepared) => Ok(crate::scripts::on_worker(move || {
                    format(&prepared.composed, &check.profile.name, &check.revision)
                })
                .await),
                Err(error) => Err(error),
            };
            Internal::FinalRulesReady(checked, result)
        });
    }

    pub(super) fn on_final_rules_ready(&mut self, checked: ScriptCheck, result: PreviewResult) {
        self.final_rules_running = false;
        let Some(wanted) = self.final_rules_requested.take() else {
            return;
        };
        let Some(current) = self.overlay_check(self.user_overlay()) else {
            return;
        };
        if self.override_check_key(&current) != wanted {
            return;
        }
        if checked != wanted {
            self.queue_final_rules(current, wanted);
            return;
        }
        self.finish_script_check(&checked, result.as_ref().err());
        match result.flatten() {
            Ok(text) => {
                self.view.final_rules.revision += 1;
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

fn format(composed: &Composed, profile: &str, revision: &str) -> AppResult<String> {
    let config: ConfigRules = serde_yaml_ng::from_str(&composed.yaml).map_err(|e| {
        AppError::new(
            AppErrorKind::UnsupportedFormat,
            "rules.preview",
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
    text.push_str(&format!("共 {} 条顶层规则\n", config.rules.len()));
    text.push_str(&provider_summary(&composed.summary, &config));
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

fn provider_summary(summary: &ConfigSummary, config: &ConfigRules) -> String {
    let (mut domain, mut ipcidr, mut classical, mut other) = (0, 0, 0, 0);
    for provider in config.rule_providers.iter().flat_map(BTreeMap::values) {
        match provider.behavior.as_deref() {
            Some("domain") => domain += 1,
            Some("ipcidr") => ipcidr += 1,
            Some("classical") => classical += 1,
            _ => other += 1,
        }
    }
    let mut text = format!(
        "节点 provider：{} 个\n规则 provider：{} 个（domain {domain}、ipcidr {ipcidr}、classical {classical}",
        summary.proxy_providers, summary.rule_providers,
    );
    if other != 0 {
        text.push_str(&format!("、其他 {other}"));
    }
    text.push_str("）\n");
    text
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

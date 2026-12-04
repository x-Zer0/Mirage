//! Read-only preview of the final, composed top-level rules.
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::overrides::rules;
use serde::Deserialize;

const MAX_PREVIEW_CHARS: usize = 100_000;

#[derive(Deserialize)]
struct ConfigRules {
    rules: Vec<String>,
}

pub(super) fn format(yaml: &str) -> AppResult<String> {
    let config: ConfigRules = serde_yaml_ng::from_str(yaml).map_err(|e| {
        AppError::new(
            AppErrorKind::ConfigCheckFailed,
            "mihomo.compose",
            format!("无法读取最终规则列表：{e}"),
        )
    })?;
    let mut text = format!("共 {} 条规则\n", config.rules.len());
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

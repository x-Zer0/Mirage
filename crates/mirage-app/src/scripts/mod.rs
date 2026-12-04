//! JavaScript override-script engine (routing-override-subscriptions.md §6.2).
//!
//! Each script runs in a fresh QuickJS context: no `console`, no `print`,
//! no `fetch`, no file or host API.  Only the structured config crosses the
//! boundary.  Memory, stack, and wall-clock time are limited; exceptions are
//! captured, redacted, and reported per script.

mod compose_chain;
mod value;

pub use compose_chain::{ChainInput, run_chain};

use crate::domain::redact::redact_text;
use rquickjs::{Context, Function, Runtime, Value as JsValue};
use std::io::{self, Write};
use std::time::{Duration, Instant};

const MEMORY_LIMIT: usize = 32 * 1024 * 1024;
const STACK_LIMIT: usize = 512 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(5);
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Error from running one script; the message is already redacted.
#[derive(Debug)]
pub struct ScriptError {
    pub script: String,
    pub script_id: Option<String>,
    pub stage: &'static str,
    pub message: String,
}

impl ScriptError {
    fn new(script: &str, stage: &'static str, message: impl AsRef<str>) -> Self {
        Self {
            script: script.to_owned(),
            script_id: None,
            stage,
            message: redact_text(message.as_ref()).into_owned(),
        }
    }

    /// One line for the UI error bar.
    pub fn user_message(&self) -> String {
        format!("脚本「{}」{}：{}", self.script, self.stage, self.message)
    }
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}] script {}: {}",
            self.stage, self.script, self.message
        )
    }
}

/// Runs one script's `main(config)` over the config YAML and returns the
/// script's returned object serialized back to YAML.
///
/// `script_name` is the display name for error attribution.  `source` is the
/// cached JS body; `config_yaml` the previous stage's YAML text.
pub fn run_script(
    source: &str,
    script_name: &str,
    config_yaml: &str,
) -> Result<String, ScriptError> {
    let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(config_yaml)
        .map_err(|e| ScriptError::new(script_name, "输入配置解析失败", e.to_string()))?;

    let rt = Runtime::new()
        .map_err(|e| ScriptError::new(script_name, "JS 运行时初始化失败", e.to_string()))?;
    rt.set_memory_limit(MEMORY_LIMIT);
    rt.set_max_stack_size(STACK_LIMIT);
    // Wall-clock interrupt: returns true (interrupt) past the deadline.
    let deadline = Instant::now() + TIME_LIMIT;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));

    let ctx = Context::full(&rt)
        .map_err(|e| ScriptError::new(script_name, "JS 上下文创建失败", e.to_string()))?;

    ctx.with(|ctx| {
        let config_js = value::yaml_to_js(&ctx, &config)
            .map_err(|e| ScriptError::new(script_name, "配置转换失败", e.to_string()))?;

        // Evaluate the script body.  Its side effect defines `main`.
        ctx.eval::<JsValue, _>(source)
            .map_err(|e| ScriptError::new(script_name, "脚本执行失败", js_error_text(&e)))?;

        let main: Function = ctx
            .globals()
            .get("main")
            .map_err(|e| ScriptError::new(script_name, "缺少 main 函数", js_error_text(&e)))?;

        let returned: JsValue = main
            .call((config_js,))
            .map_err(|e| ScriptError::new(script_name, "main() 调用失败", js_error_text(&e)))?;

        // The return value must be a plain object.
        if !returned.is_object() {
            return Err(ScriptError::new(
                script_name,
                "返回值无效",
                "main() 必须返回一个配置对象",
            ));
        }

        let out = value::js_to_yaml(returned, deadline)
            .map_err(|reason| ScriptError::new(script_name, "输出转换失败", reason))?;
        validate_output(&out, script_name)?;
        serialize_output(&out, script_name, deadline)
    })
}

struct OutputWriter {
    bytes: Vec<u8>,
    deadline: Instant,
}

impl Write for OutputWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.flush()?;
        if data.len() > MAX_OUTPUT_BYTES - self.bytes.len() {
            return Err(io::Error::other("脚本输出超过 4 MiB"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "脚本输出序列化超时",
            ));
        }
        Ok(())
    }
}

fn serialize_output(
    out: &serde_yaml_ng::Value,
    script: &str,
    deadline: Instant,
) -> Result<String, ScriptError> {
    let mut writer = OutputWriter {
        bytes: Vec::new(),
        deadline,
    };
    serde_yaml_ng::to_writer(&mut writer, out)
        .and_then(|()| writer.flush().map_err(serde::ser::Error::custom))
        .map_err(|e| ScriptError::new(script, "输出序列化失败", e.to_string()))?;
    String::from_utf8(writer.bytes)
        .map_err(|_| ScriptError::new(script, "输出序列化失败", "输出不是 UTF-8"))
}

/// Rust-side pre-validation before the config reaches `mihomo -t`
/// (§6.2 "脚本输出预校验"): top level is a mapping, `proxies` exists and is a
/// sequence (may be empty; null is rejected), `rules` exists.
fn validate_output(out: &serde_yaml_ng::Value, script: &str) -> Result<(), ScriptError> {
    let bad = |what: &str| Err(ScriptError::new(script, "输出校验失败", what));
    let Some(map) = out.as_mapping() else {
        return bad("顶层不是映射对象");
    };
    match map.get(serde_yaml_ng::Value::from("proxies")) {
        Some(serde_yaml_ng::Value::Sequence(_)) => {}
        Some(serde_yaml_ng::Value::Null) | None => {
            // A config may rely on proxy-providers instead of inline proxies,
            // but the design requires `proxies` to exist as a list.
            return bad("缺少 proxies 列表（可为空，但不能缺失或为 null）");
        }
        Some(_) => return bad("proxies 不是列表"),
    }
    match map.get(serde_yaml_ng::Value::from("rules")) {
        Some(serde_yaml_ng::Value::Sequence(_)) => {}
        _ => return bad("缺少 rules 列表"),
    }
    Ok(())
}

/// Turn a QuickJS error into short, redacted text.  Exception messages may
/// embed serialized config values, so `redact_text` is applied in
/// `ScriptError::new` and again here for stack fragments.
fn js_error_text(e: &rquickjs::Error) -> String {
    let text = match e {
        rquickjs::Error::Exception => "脚本抛出异常".to_owned(),
        other => other.to_string(),
    };
    redact_text(&text).into_owned()
}

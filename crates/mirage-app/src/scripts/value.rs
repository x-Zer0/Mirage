//! Conversion between `serde_yaml_ng::Value` and `rquickjs::Value`.
//!
//! Only structured data (Null, Bool, Number, String, Sequence, Mapping)
//! passes the sandbox boundary — symbols, functions, and modules never do.

use rquickjs::{Array, Ctx, Object, Type, Value as JsValue};
use serde_yaml_ng::Value as Yaml;
use std::time::Instant;

const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 128 * 1024;
const READ_ERROR: &str = "无法读取脚本返回的配置值";

/// Convert a YAML value to a QuickJS value.
/// Numbers are always promoted to f64 to stay lossless across the boundary.
pub fn yaml_to_js<'js>(ctx: &Ctx<'js>, yaml: &Yaml) -> rquickjs::Result<JsValue<'js>> {
    match yaml {
        Yaml::Null => Ok(JsValue::new_null(ctx.clone())),
        Yaml::Bool(b) => Ok(JsValue::new_bool(ctx.clone(), *b)),
        Yaml::Number(n) => {
            let f = n
                .as_f64()
                .unwrap_or_else(|| n.as_i64().map(|i| i as f64).unwrap_or(f64::NAN));
            Ok(JsValue::new_float(ctx.clone(), f))
        }
        Yaml::String(s) => Ok(rquickjs::String::from_str(ctx.clone(), s)?.into()),
        Yaml::Sequence(seq) => {
            let arr = Array::new(ctx.clone())?;
            for (i, item) in seq.iter().enumerate() {
                arr.set(i, yaml_to_js(ctx, item)?)?;
            }
            Ok(arr.into_value())
        }
        Yaml::Mapping(map) => {
            let obj = Object::new(ctx.clone())?;
            for (k, v) in map.iter() {
                // YAML mapping keys may be non-strings; coerce to string for JS.
                let key = match k {
                    Yaml::String(s) => s.clone(),
                    Yaml::Bool(b) => b.to_string(),
                    Yaml::Number(n) => n.to_string(),
                    _ => continue, // skip unrepresentable keys
                };
                obj.set(key.as_str(), yaml_to_js(ctx, v)?)?;
            }
            Ok(obj.into_value())
        }
        // Tagged values: strip tag and recurse on the inner value.
        Yaml::Tagged(tagged) => yaml_to_js(ctx, &tagged.value),
    }
}

type OutputResult<T> = Result<T, &'static str>;

pub fn js_to_yaml(value: JsValue<'_>, deadline: Instant) -> OutputResult<Yaml> {
    OutputBudget {
        deadline,
        nodes_left: MAX_NODES - 1, // The root already occupies one node.
        bytes_left: super::MAX_OUTPUT_BYTES,
        path: Vec::new(),
    }
    .convert(value)
}

struct OutputBudget<'js> {
    deadline: Instant,
    nodes_left: usize,
    bytes_left: usize,
    path: Vec<JsValue<'js>>,
}

impl<'js> OutputBudget<'js> {
    fn convert(&mut self, value: JsValue<'js>) -> OutputResult<Yaml> {
        if Instant::now() >= self.deadline {
            return Err("脚本输出转换超时");
        }
        match value.type_of() {
            Type::Bool => Ok(Yaml::Bool(value.as_bool().ok_or(READ_ERROR)?)),
            Type::Int => Ok(Yaml::from(value.as_int().ok_or(READ_ERROR)?)),
            Type::Float => {
                let f = value.as_float().ok_or(READ_ERROR)?;
                Ok(if !f.is_finite() {
                    Yaml::Null
                } else if f.fract() == 0.0 && f.abs() < i64::MAX as f64 {
                    Yaml::from(f as i64)
                } else {
                    Yaml::from(f)
                })
            }
            Type::String => self.string(value.into_string().ok_or(READ_ERROR)?),
            Type::Array | Type::Object => {
                if self.path.len() >= MAX_DEPTH {
                    return Err("脚本输出嵌套过深");
                }
                if self.path.contains(&value) {
                    return Err("脚本输出含循环引用");
                }
                self.path.push(value.clone());
                let result = if let Some(array) = value.as_array() {
                    self.array(array)
                } else {
                    self.object(value.as_object().ok_or(READ_ERROR)?)
                };
                self.path.pop();
                result
            }
            _ => Ok(Yaml::Null),
        }
    }

    fn string(&mut self, value: rquickjs::String<'js>) -> OutputResult<Yaml> {
        // The UTF-8 view is allocated by QuickJS under its runtime memory limit.
        let text = value.to_cstring().map_err(|_| READ_ERROR)?;
        self.bytes_left = self
            .bytes_left
            .checked_sub(text.len())
            .ok_or("脚本输出过大")?;
        let text = text.validate().map_err(|_| READ_ERROR)?;
        Ok(Yaml::from(text.as_str()))
    }

    fn claim_nodes(&mut self, count: usize) -> OutputResult<()> {
        self.nodes_left = self
            .nodes_left
            .checked_sub(count)
            .ok_or("脚本输出节点过多")?;
        Ok(())
    }

    fn array(&mut self, array: &Array<'js>) -> OutputResult<Yaml> {
        let len: u32 = array.as_object().get("length").map_err(|_| READ_ERROR)?;
        let len = len as usize;
        self.claim_nodes(len)?;
        let mut items = Vec::new();
        items.try_reserve_exact(len).map_err(|_| "脚本输出过大")?;
        for i in 0..len {
            items.push(self.convert(array.get(i).map_err(|_| READ_ERROR)?)?);
        }
        Ok(Yaml::Sequence(items))
    }

    fn object(&mut self, object: &Object<'js>) -> OutputResult<Yaml> {
        // QuickJS owns the enumeration table. Charge both keys and values before
        // creating host-side entries or invoking any property getter.
        let props = object.props::<rquickjs::String, JsValue>();
        self.claim_nodes(props.len().saturating_mul(2))?;
        let mut map = serde_yaml_ng::Mapping::new();
        for item in props {
            let (key, value) = item.map_err(|_| READ_ERROR)?;
            map.insert(self.string(key)?, self.convert(value)?);
        }
        Ok(Yaml::Mapping(map))
    }
}

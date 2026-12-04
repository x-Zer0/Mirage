//! Conversion between `serde_yaml_ng::Value` and `rquickjs::Value`.
//!
//! Only structured data (Null, Bool, Number, String, Sequence, Mapping)
//! passes the sandbox boundary — symbols, functions, and modules never do.

use rquickjs::{Array, Ctx, Object, Value as JsValue};
use serde_yaml_ng::Value as Yaml;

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

/// Convert a QuickJS value back to a YAML value.
/// Returns `None` for unrepresentable types (Undefined, Symbol, Function, Module).
pub fn js_to_yaml(v: JsValue<'_>) -> Option<Yaml> {
    use rquickjs::Type;
    match v.type_of() {
        Type::Null | Type::Uninitialized => Some(Yaml::Null),
        Type::Undefined => Some(Yaml::Null), // treat undefined as null in config context
        Type::Bool => Some(Yaml::Bool(v.as_bool().unwrap_or(false))),
        Type::Int => Some(Yaml::Number(serde_yaml_ng::Number::from(
            v.as_int().unwrap_or(0) as i64,
        ))),
        Type::Float => {
            let f = v.as_float().unwrap_or(f64::NAN);
            if f.is_nan() || f.is_infinite() {
                Some(Yaml::Null)
            } else if f.fract() == 0.0 && f.abs() < i64::MAX as f64 {
                Some(Yaml::Number(serde_yaml_ng::Number::from(f as i64)))
            } else {
                // serde_yaml_ng doesn't expose from_f64, so serialise via Value.
                let s = format!("{f}");
                s.parse::<serde_yaml_ng::Number>().ok().map(Yaml::Number)
            }
        }
        Type::String => {
            let s: rquickjs::String = v.into_string()?;
            Some(Yaml::String(s.to_string().ok()?))
        }
        Type::Array => {
            let arr: Array = v.into_array()?;
            let len = arr.len();
            let mut seq = Vec::with_capacity(len);
            for i in 0..len {
                let item: JsValue = arr.get(i).ok()?;
                seq.push(js_to_yaml(item).unwrap_or(Yaml::Null));
            }
            Some(Yaml::Sequence(seq))
        }
        Type::Object => {
            let obj: Object = v.into_object()?;
            let mut map = serde_yaml_ng::Mapping::new();
            // own enumerable string properties
            for result in obj.props::<rquickjs::String, JsValue>() {
                let Ok((k, v)) = result else { continue };
                let key_str = k.to_string().ok()?;
                let val = js_to_yaml(v).unwrap_or(Yaml::Null);
                map.insert(Yaml::String(key_str), val);
            }
            Some(Yaml::Mapping(map))
        }
        // Function, Symbol, Module: not representable as YAML config data.
        Type::Function | Type::Symbol | Type::Module => None,
        // catch_all for exhaustiveness
        _ => None,
    }
}

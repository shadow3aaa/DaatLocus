//! Closed JSON Schema profile from DL.AgentTool.Schema. No references or coercion.
use serde_json::Value;

fn member_keys(v: &Value, allowed: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
}

fn integer(v: &Value) -> Option<i128> {
    v.as_i64()
        .map(Into::into)
        .or_else(|| v.as_u64().map(Into::into))
}

pub(super) fn supported(s: &Value, fuel: u8) -> bool {
    if fuel == 0 {
        return false;
    }
    match s["type"].as_str() {
        Some("null" | "boolean") => member_keys(s, &["type"]),
        Some("integer") => {
            member_keys(s, &["type", "minimum", "maximum"])
                && integer(&s["minimum"])
                    .zip(integer(&s["maximum"]))
                    .is_some_and(|(lo, hi)| lo <= hi)
        }
        Some("string") => member_keys(s, &["type", "maxLength"]) && s["maxLength"].is_u64(),
        Some("array") => {
            member_keys(s, &["type", "maxItems", "items"])
                && s["maxItems"].is_u64()
                && supported(&s["items"], fuel - 1)
        }
        Some("object") => {
            if !member_keys(
                s,
                &["type", "properties", "required", "additionalProperties"],
            ) || s["additionalProperties"] != false
            {
                return false;
            }
            let Some(properties) = s["properties"].as_object() else {
                return false;
            };
            let Some(required) = s["required"].as_array() else {
                return false;
            };
            required.iter().enumerate().all(|(i, k)| {
                k.as_str().is_some_and(|k| properties.contains_key(k)) && !required[..i].contains(k)
            }) && properties.values().all(|child| supported(child, fuel - 1))
        }
        _ => false,
    }
}

pub(super) fn valid(s: &Value, v: &Value, fuel: u8) -> bool {
    if fuel == 0 {
        return false;
    }
    match s["type"].as_str() {
        Some("null") => v.is_null(),
        Some("boolean") => v.is_boolean(),
        Some("integer") => integer(v)
            .zip(integer(&s["minimum"]))
            .zip(integer(&s["maximum"]))
            .is_some_and(|((x, lo), hi)| lo <= x && x <= hi),
        Some("string") => v
            .as_str()
            .zip(s["maxLength"].as_u64())
            .is_some_and(|(text, max)| text.len() as u64 <= max),
        Some("array") => v
            .as_array()
            .zip(s["maxItems"].as_u64())
            .is_some_and(|(xs, max)| {
                xs.len() as u64 <= max && xs.iter().all(|v| valid(&s["items"], v, fuel - 1))
            }),
        Some("object") => {
            let (Some(value), Some(fields), Some(required)) = (
                v.as_object(),
                s["properties"].as_object(),
                s["required"].as_array(),
            ) else {
                return false;
            };
            required
                .iter()
                .all(|k| k.as_str().is_some_and(|k| value.contains_key(k)))
                && value
                    .iter()
                    .all(|(k, v)| fields.get(k).is_some_and(|child| valid(child, v, fuel - 1)))
        }
        _ => false,
    }
}

/// Keep only the fields declared by the negotiated input schema. Output
/// validation still uses `valid` without projection.
pub(super) fn project_input(schema: &Value, value: &mut Value, fuel: u8) {
    if fuel == 0 {
        return;
    }
    match (schema["type"].as_str(), value) {
        (Some("object"), Value::Object(fields)) => fields.retain(|key, value| {
            let Some(child) = schema["properties"].get(key) else {
                return false;
            };
            project_input(child, value, fuel - 1);
            true
        }),
        (Some("array"), Value::Array(items)) => {
            for item in items {
                project_input(&schema["items"], item, fuel - 1);
            }
        }
        _ => {}
    }
}

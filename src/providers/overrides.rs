use crate::config::snapshot::Provider;
use serde_json::{Map, Value};

// Conditional removals can compare actual values. Keep the full parser
// for any rule targeting input, including model-specific rules.
pub(crate) fn overrides_input(provider: &Provider, request_model: &str) -> bool {
    fn affects_input(rule: &Value) -> bool {
        rule.as_str()
            .or_else(|| rule.get("path")?.as_str())
            .and_then(|path| path.split('.').map(str::trim).find(|part| !part.is_empty()))
            == Some("input")
    }
    let rules = provider
        .preferences
        .get("post_body_parameter_overrides")
        .and_then(Value::as_object);
    [
        provider.group_body.as_deref(),
        rules,
        rules
            .and_then(|s| s.get(request_model))
            .and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    .any(|section| {
        section.contains_key("input")
            || match section.get("__remove__") {
                Some(Value::Array(items)) => items.iter().any(affects_input),
                Some(rule) => affects_input(rule),
                None => false,
            }
    })
}

pub(crate) fn apply_overrides(
    root: &mut Map<String, Value>,
    provider: &Provider,
    request_model: &str,
) {
    if let Some(group) = provider.group_body.as_deref() {
        apply_override_section(root, group, provider, false, true);
    }
    if let Some(overrides) = provider
        .preferences
        .get("post_body_parameter_overrides")
        .and_then(Value::as_object)
    {
        apply_override_section(root, overrides, provider, true, false);
        if let Some(model) = overrides.get(request_model).and_then(Value::as_object) {
            apply_override_section(root, model, provider, false, false);
        }
    }
    // Codex wire requirements also apply when no overrides are configured,
    // and cannot be undone by provider-wide or model-specific overrides.
    // Endpoint-specific sanitizers still run afterwards (e.g. compact drops store).
    if provider.engine.trim().eq_ignore_ascii_case("codex") {
        root.insert("store".into(), Value::Bool(false));
        root.remove("response_format");
        root.remove("temperature");
        root.remove("top_p");
    }
}

pub(crate) fn apply_override_section(
    root: &mut Map<String, Value>,
    section: &Map<String, Value>,
    provider: &Provider,
    skip_model_keys: bool,
    group: bool,
) {
    for (key, value) in section {
        if key == "__remove__"
            || matches!(key.as_str(), "service_tier" | "translation_options")
            || (skip_model_keys && provider.models.contains_key(key))
        {
            continue;
        }
        merge_value(root.entry(key.clone()).or_insert(Value::Null), value);
    }
    if let Some(removals) = section.get("__remove__") {
        if group {
            remove_matching(root, removals, group_condition);
        } else {
            apply_removals(root, removals);
        }
    }
}

pub(crate) fn merge_value(target: &mut Value, replacement: &Value) {
    match (target, replacement) {
        (Value::Object(target), Value::Object(replacement)) => {
            for (key, value) in replacement {
                if key == "__remove__" {
                    continue;
                }
                merge_value(target.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (target, replacement) => *target = replacement.clone(),
    }
}

pub(crate) fn apply_removals(root: &mut Map<String, Value>, removals: &Value) {
    remove_matching(root, removals, matches_condition);
}

type Condition = fn(&Value, &Value) -> bool;
fn remove_matching(root: &mut Map<String, Value>, removals: &Value, matched: Condition) {
    let items = match removals {
        Value::Array(items) => items.clone(),
        value => vec![value.clone()],
    };
    for item in items {
        if let Some(path) = item.as_str() {
            if !matches!(path, "service_tier" | "translation_options") {
                delete_path(root, path);
            }
        } else if let Some(rule) = item.as_object() {
            if !matches!(
                rule.get("path").and_then(Value::as_str),
                Some("service_tier" | "translation_options")
            ) {
                apply_structured_removal(root, rule, matched);
            }
        }
    }
}

fn apply_structured_removal(
    root: &mut Map<String, Value>,
    rule: &Map<String, Value>,
    matched: Condition,
) {
    let Some(path) = rule.get("path").and_then(Value::as_str) else {
        return;
    };
    if !rule.contains_key("where") && !rule.contains_key("where_any") {
        delete_path(root, path);
        return;
    }
    let Some(target) = get_path_mut(root, path) else {
        return;
    };
    let should_remove = |value: &Value| {
        rule.get("where")
            .is_some_and(|condition| matched(value, condition))
            || rule.get("where_any").is_some_and(|condition| {
                condition.as_array().map_or_else(
                    || matched(value, condition),
                    |items| items.iter().any(|v| matched(value, v)),
                )
            })
    };
    if let Some(items) = target.as_array_mut() {
        items.retain(|item| !should_remove(item));
        if items.is_empty() && rule.get("drop_empty").and_then(Value::as_bool) == Some(true) {
            delete_path(root, path);
        }
    } else if should_remove(target) {
        delete_path(root, path);
    }
}

// Do not activate previously inert numeric filters in existing channel settings.
fn matches_condition(value: &Value, condition: &Value) -> bool {
    if condition.is_string() {
        return value == condition;
    }
    condition.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(path, expected)| get_value_path(value, path) == Some(expected))
    })
}

fn group_condition(value: &Value, condition: &Value) -> bool {
    if let Some(fields) = condition.as_object() {
        return fields.iter().all(|(path, expected)| {
            get_value_path(value, path).is_some_and(|actual| same_value(actual, expected))
        });
    }
    same_value(value, condition)
}

pub(crate) fn delete_path(root: &mut Map<String, Value>, path: &str) {
    let parts = path
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return;
    }
    let mut current = root;
    for part in &parts[..parts.len() - 1] {
        let Some(next) = current.get_mut(*part).and_then(Value::as_object_mut) else {
            return;
        };
        current = next;
    }
    current.remove(parts[parts.len() - 1]);
}

pub(crate) fn get_path_mut<'a>(
    root: &'a mut Map<String, Value>,
    path: &str,
) -> Option<&'a mut Value> {
    let mut parts = path.split('.').filter(|part| !part.trim().is_empty());
    let first = parts.next()?;
    let mut current = root.get_mut(first)?;
    for part in parts {
        current = current.as_object_mut()?.get_mut(part)?;
    }
    Some(current)
}

pub(crate) fn get_value_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in path.split('.').filter(|part| !part.trim().is_empty()) {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

// JSON clients can serialize the same number as 0 or 0.0. Never coerce a
// string (or round two different large integers to the same double).
fn same_value(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let (Some(a), Some(b)) = (a.as_number(), b.as_number()) else {
        return false;
    };
    if a.is_f64() == b.is_f64() {
        return false;
    }
    let (int, float) = if a.is_f64() { (b, a) } else { (a, b) };
    int.as_i64()
        .is_some_and(|n| n.unsigned_abs() < 1 << 53 && Some(n as f64) == float.as_f64())
}

// A group is a single wire-body section, never a map keyed by model name.
// Validate before persisting or restoring: a typo in "where" must not turn a
// conditional removal into an unconditional one. Transport is owned by routing.
pub(crate) fn validate_group_body(body: &Map<String, Value>) -> Result<(), &'static str> {
    fn path_ok(path: &str) -> bool {
        path.split('.').all(|part| {
            !part.is_empty()
                && !part.starts_with("__")
                && !part.chars().any(|c| c.is_whitespace() || c.is_control())
        })
    }
    fn target(path: &str) -> bool {
        path_ok(path)
            && !matches!(
                path.split('.').next(),
                Some("model" | "stream" | "service_tier" | "translation_options")
            )
    }
    fn condition(v: &Value) -> bool {
        match v {
            Value::Object(fields) => {
                !fields.is_empty() && fields.keys().all(|k| k.is_empty() || path_ok(k))
            }
            Value::Number(_) | Value::Bool(_) | Value::String(_) => true,
            _ => false,
        }
    }
    fn rule(v: &Value) -> bool {
        if let Some(path) = v.as_str() {
            return target(path);
        }
        let Some(r) = v.as_object() else { return false };
        r.keys()
            .all(|k| matches!(k.as_str(), "path" | "where" | "where_any" | "drop_empty"))
            && r.get("path").and_then(Value::as_str).is_some_and(target)
            && r.get("where").is_none_or(condition)
            && r.get("where_any").is_none_or(|v| {
                v.as_array()
                    .is_some_and(|list| !list.is_empty() && list.iter().all(condition))
            })
            && r.get("drop_empty").is_none_or(|v| {
                v.is_boolean() && (r.contains_key("where") || r.contains_key("where_any"))
            })
    }
    fn safe_keys(v: &Value) -> bool {
        match v {
            Value::Object(o) => o.iter().all(|(k, v)| !reserved(k) && safe_keys(v)),
            Value::Array(a) => a.iter().all(safe_keys),
            _ => true,
        }
    }
    fn reserved(k: &str) -> bool {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "__remove__"
                | "api_key"
                | "authorization"
                | "x-api-key"
                | "access_token"
                | "password"
                | "secret"
                | "private_key"
        )
    }
    if body.iter().all(|(k, v)| {
        if k == "__remove__" {
            v.as_array()
                .map_or_else(|| rule(v), |list| list.iter().all(rule))
                && safe_keys(v)
        } else {
            target(k) && !k.contains('.') && !reserved(k) && safe_keys(v)
        }
    }) {
        Ok(())
    } else {
        Err("Invalid routing group body overrides")
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn conditional_group_removal_preserves_unmatched_values() {
        let rules = json!([{"path":"thinking","where":{"type":"disabled"}},{"path":"temperature","where":0}]);
        for t in [
            json!(0),
            json!(0.0),
            json!(-0.0),
            json!("0"),
            json!(null),
            json!(false),
            json!(1),
            json!(0.2),
        ] {
            let mut x =
                json!({"temperature":t,"thinking":{"type":"adaptive"},"nested":{"temperature":0}});
            remove_matching(x.as_object_mut().unwrap(), &rules, group_condition);
            assert_eq!(x.get("temperature").is_none(), t.as_f64() == Some(0.0));
            assert_eq!(x["thinking"]["type"], "adaptive");
            assert_eq!(x["nested"]["temperature"], 0);
        }
        assert!(!matches_condition(&json!(0), &json!(0)));
        assert!(!same_value(
            &json!(9007199254740993u64),
            &json!(9007199254740992.0)
        ));
        for invalid in [
            json!({"model":"m"}),
            json!({"stream":false}),
            json!({"__remove__":["service_tier"]}),
            json!({"__remove__":[{"path":"a","where":{}}]}),
            json!({"__remove__":["."]}),
            json!({"__remove__":{"path":"thinking","where_any":[]}}),
            json!({"authorization":"forbidden"}),
        ] {
            assert!(validate_group_body(invalid.as_object().unwrap()).is_err());
        }
    }
}

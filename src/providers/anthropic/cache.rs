//! Prompt cache directives for the Chat → Messages adapter.
use crate::protocols::content::content_text;
use serde_json::{json, Map, Value};

pub(crate) const KEY: &str = "claude_chat_auto_cache";
const FABLE: &str = "claude-fable-5-2";

pub(crate) fn defaults() -> Value {
    json!({(FABLE): "keyed"})
}

pub(crate) fn validate(config: Option<&Value>) -> Result<(), String> {
    if config.is_none_or(|v| {
        v.as_object().is_some_and(|models| {
            models.iter().all(|(model, mode)| {
                !model.is_empty()
                    && model.trim() == model
                    && matches!(mode.as_str(), Some("off" | "keyed" | "always"))
            })
        })
    }) {
        Ok(())
    } else {
        Err(format!(
            "Invalid /preferences/{KEY}: expected a model map with off, keyed or always"
        ))
    }
}

// A marker on a specific block wins over a marker on the enclosing message.
pub(super) fn copy_marker(from: &Value, to: &mut Value) {
    if let Some(marker) = from.get("cache_control") {
        if to.get("cache_control").is_none() {
            to["cache_control"] = marker.clone();
        }
    }
}

fn marked(item: &Value) -> bool {
    item.get("cache_control").is_some()
}

fn marked_content(message: &Value) -> bool {
    marked(message)
        || message["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(marked))
}

pub(super) fn system_content(input: &Value) -> Option<Value> {
    let system = input["messages"]
        .as_array()?
        .iter()
        .filter(|m| m["role"] == "system");
    // Preserve the existing single-string representation for unmarked systems.
    if !system.clone().any(marked_content) {
        let texts: Vec<_> = system
            .filter_map(|m| content_text(m.get("content")))
            .collect();
        return (!texts.is_empty()).then(|| Value::String(texts.join("\n")));
    }
    let mut blocks = Vec::new();
    for message in system {
        let start = blocks.len();
        let content = &message["content"];
        if let Some(text) = content.as_str() {
            blocks.push(json!({"type":"text","text":text}));
        } else if let Some(parts) = content.as_array() {
            for part in parts {
                if let Some(text) = part["text"].as_str() {
                    let mut block = json!({"type":"text","text":text});
                    copy_marker(part, &mut block);
                    blocks.push(block);
                }
            }
        }
        if let Some(last) = blocks[start..].last_mut() {
            copy_marker(message, last);
        }
    }
    (!blocks.is_empty()).then_some(Value::Array(blocks))
}

// Inspect only protocol positions. A tool schema or argument can contain a
// property named cache_control without declaring a cache breakpoint.
fn has_directive(chat: &Value) -> bool {
    marked(chat)
        || chat["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| marked(t) || marked(&t["function"])))
        || chat["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|m| {
                marked_content(m)
                    || m["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| calls.iter().any(marked))
            })
        })
}

pub(crate) fn apply_auto(
    chat: &Value,
    wire: &mut Value,
    channel: &Map<String, Value>,
    global: &Map<String, Value>,
) {
    let Some(model) = wire["model"].as_str() else {
        return;
    };
    // Each configured map replaces the inherited map. An empty map disables
    // injection without changing explicit client directives.
    let enabled = match channel.get(KEY).or_else(|| global.get(KEY)) {
        Some(modes) => modes.get(model).and_then(Value::as_str),
        None if model == FABLE => Some("keyed"),
        None => None,
    };
    let keyed = chat["prompt_cache_key"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    if !(enabled == Some("always") || (enabled == Some("keyed") && keyed))
        || chat.get("prompt_cache_options").is_some()
        || has_directive(chat)
    {
        return;
    }
    // Claude advances the breakpoint on each turn. The OpenAI routing key
    // stays local and never determines the upstream TTL or billable usage.
    wire["cache_control"] = json!({"type":"ephemeral"});
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::anthropic::{chat_to_claude, normalize_tool_turns};

    fn convert(chat: &Value) -> Value {
        let mut wire = chat_to_claude(chat, FABLE, false).unwrap();
        apply_auto(chat, &mut wire, &Map::new(), &Map::new());
        normalize_tool_turns(&mut wire);
        wire
    }

    #[test]
    fn preserves_four_breakpoints_with_exact_system_boundaries() {
        let hour = json!({"type":"ephemeral","ttl":"1h"});
        let short = json!({"type":"ephemeral","ttl":"5m"});
        let chat = json!({
            "prompt_cache_key":"local",
            "tools":[{"type":"function","function":{"name":"lookup"},"cache_control":hour}],
            "messages":[
                {"role":"system","content":" intro "},
                {"role":"system","content":[{"type":"text","text":"static\n","cache_control":hour},{"type":"text","text":"suffix"}]},
                {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,AQID"},"cache_control":short}]},
                {"role":"assistant","content":null,"tool_calls":[{"id":"t","function":{"name":"lookup","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"t","content":[{"type":"text","text":"result","cache_control":short}]}
            ]
        });
        let wire = convert(&chat);
        assert!(!marked(&wire));
        assert_eq!(wire["tools"][0]["cache_control"], hour);
        assert_eq!(
            wire["system"],
            json!([
                {"type":"text","text":" intro "},
                {"type":"text","text":"static\n","cache_control":hour},
                {"type":"text","text":"suffix"}
            ])
        );
        assert_eq!(wire["messages"][0]["content"][0]["cache_control"], short);
        let result = &wire["messages"][2]["content"][0];
        assert_eq!(result["cache_control"], short);
        assert!(!marked(&result["content"][0]));
        assert!(chat["messages"][4]["content"][0]
            .get("cache_control")
            .is_some());
    }

    #[test]
    fn explicit_controls_prevent_implicit_writes_and_keep_their_ttl() {
        let marker = json!({"type":"ephemeral","ttl":"1h"});
        for chat in [
            json!({"tools":[{"function":{"name":"t","cache_control":marker}}]}),
            json!({"messages":[{"role":"system","content":"system","cache_control":marker}]}),
            json!({"messages":[{"role":"user","content":"a","cache_control":marker}]}),
            json!({"messages":[{"role":"assistant","tool_calls":[{"id":"t","function":{"name":"f"},"cache_control":marker}]}]}),
            json!({"messages":[{"role":"tool","tool_call_id":"t","content":"ok","cache_control":marker}]}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"one","cache_control":marker},{"type":"text","text":"two"}]}]}),
        ] {
            let mut keyed = chat;
            keyed["prompt_cache_key"] = json!("fixture");
            let wire = convert(&keyed);
            assert!(!marked(&wire));
            assert!(wire.to_string().contains(&marker.to_string()));
        }
        let wire = convert(&json!({"prompt_cache_key":"x","cache_control":marker}));
        assert_eq!(wire["cache_control"], marker);
        assert!(wire.get("prompt_cache_key").is_none());
    }

    #[test]
    fn defaults_require_a_real_key_and_ignore_tool_schema_properties() {
        let mut chat = json!({
            "messages":[{"role":"system","content":" a "},{"role":"system","content":[{"type":"text","text":"b"}]}],
            "tools":[{"function":{"name":"f","parameters":{"properties":{"cache_control":{"type":"string"}}}}}]
        });
        assert!(!marked(&convert(&chat)));
        for key in [json!(null), json!(false), json!("  "), json!(42)] {
            chat["prompt_cache_key"] = key;
            assert!(!marked(&convert(&chat)));
        }
        chat["prompt_cache_key"] = json!("session");
        let wire = convert(&chat);
        assert_eq!(wire["system"], "a\nb");
        assert_eq!(wire["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(
            wire["tools"][0]["input_schema"]["properties"]["cache_control"]["type"],
            "string"
        );
        chat["prompt_cache_options"] = json!({"mode":"disabled"});
        assert!(!marked(&convert(&chat)));
    }

    #[test]
    fn validates_exact_model_modes_and_channel_precedence() {
        assert!(validate(Some(&defaults())).is_ok());
        for bad in [
            json!(false),
            json!(null),
            json!({"":"always"}),
            json!({"test":"1h"}),
            json!({"test":1}),
        ] {
            assert!(validate(Some(&bad)).is_err());
        }
        let global = Map::from_iter([(KEY.into(), json!({"other":"always"}))]);
        let chat = json!({"prompt_cache_key":"local"});
        let mut wire = json!({"model":FABLE});
        apply_auto(&chat, &mut wire, &Map::new(), &global);
        assert!(!marked(&wire));
        wire["model"] = json!("other");
        for config in [json!({}), json!({"other":"off"})] {
            let channel = Map::from_iter([(KEY.into(), config)]);
            apply_auto(&chat, &mut wire, &channel, &global);
            assert!(!marked(&wire));
        }
        apply_auto(&json!({}), &mut wire, &Map::new(), &global);
        assert!(marked(&wire));
    }
}

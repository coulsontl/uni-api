use crate::storage::facts::FactWriter;
use crate::transport::replay_body::ReplayBody;
use reqwest::Client;
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Semaphore;

const COUNT_URL: &str = "https://api.openai.com/v1/responses/input_tokens";
pub(crate) const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
static SLOTS: Semaphore = Semaphore::const_new(8);
static CLIENT: OnceLock<Option<Client>> = OnceLock::new();

// Fixed labels, no request data. Emit cumulative counts at powers of two
// so an official outage cannot flood the log or delay the serving path.
#[derive(Clone, Copy)]
pub(crate) enum Skip {
    Oversize,
    MissingUsage,
    Busy,
    Projection,
    Client,
    Official,
    Timeout,
}
impl Skip {
    pub(crate) fn record(self) {
        use std::sync::atomic::{AtomicU64, Ordering};
        let (counter, label) = match self {
            Skip::Oversize => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "oversize")
            }
            Skip::MissingUsage => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "missingusage")
            }
            Skip::Busy => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "busy")
            }
            Skip::Projection => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "projection")
            }
            Skip::Client => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "client")
            }
            Skip::Official => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "official")
            }
            Skip::Timeout => {
                static N: AtomicU64 = AtomicU64::new(0);
                (&N, "timeout")
            }
        };
        let total = counter.fetch_add(1, Ordering::Relaxed) + 1;
        if total.is_power_of_two() {
            eprintln!("token_verification_skipped reason={label} total={total}");
        }
    }
}

pub(crate) fn submit(
    writer: FactWriter,
    key: &str,
    body: impl Into<ReplayBody>,
    mut fact: Value,
    reported: i64,
    returned_tool_call: Option<bool>,
) {
    let body = body.into();
    if body.len() > MAX_BODY_BYTES {
        return Skip::Oversize.record();
    }
    if reported <= 0 {
        Skip::MissingUsage.record();
        return;
    }
    let Ok(slot) = SLOTS.try_acquire() else {
        Skip::Busy.record();
        return;
    };
    let key = key.to_owned();
    tokio::spawn(async move {
        let _slot = slot;
        let mut detail = serde_json::json!({});
        let Some(payload) = body.map_metadata(|bytes| {
            let payload = count_payload(bytes)?;
            detail = verification_detail(&payload, returned_tool_call);
            Some(payload)
        }) else {
            Skip::Projection.record();
            return;
        };
        let Some(client) = CLIENT.get_or_init(|| {
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .https_only(true)
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(12))
                .build()
                .ok()
        }) else {
            Skip::Client.record();
            return;
        };
        let official = match count(client, &key, &payload).await {
            Ok(n) => n,
            Err(skip) => return skip.record(),
        };
        let abnormal =
            reported - official >= 128 && i128::from(reported) * 5 >= i128::from(official) * 6;
        fact["outcome"] = if abnormal { "abnormal" } else { "normal" }.into();
        // Schema 1 outcome remains the original inflation flag. Analytics
        // scores shrinkage from the counts, including pre-upgrade events.
        detail["reported_input_tokens"] = reported.into();
        detail["official_input_tokens"] = official.into();
        fact["trace_detail"] = detail;
        writer.enqueue(fact);
    });
}

fn verification_detail(payload: &Value, returned: Option<bool>) -> Value {
    let mut additional = false;
    let mut compact = false;
    let mut history = false;
    for item in payload["input"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("additional_tools") => {
                additional |= item["tools"].as_array().is_some_and(|v| !v.is_empty())
            }
            Some("compaction" | "compaction_summary") => compact = true,
            Some(
                "function_call"
                | "custom_tool_call"
                | "function_call_output"
                | "custom_tool_call_output",
            ) => history = true,
            _ => {}
        }
    }
    let choice = &payload["tool_choice"];
    let mode = match choice.as_str() {
        Some("auto") => "auto",
        Some("required") => "required",
        Some("none") => "none",
        _ if choice["type"] == "allowed_tools" => "allowed",
        _ if choice["type"] == "function" || choice["type"] == "custom" => "named",
        _ => "unknown",
    };
    serde_json::json!({
        "has_tools":payload["tools"].as_array().is_some_and(|v| !v.is_empty()),
        "has_additional_tools":additional,"has_compaction_history":compact,
        "has_tool_history":history,"tool_choice_mode":mode,"returned_tool_call":returned
    })
}

async fn count(client: &Client, key: &str, payload: &ReplayBody) -> Result<i64, Skip> {
    let failure = |e: reqwest::Error| {
        if e.is_timeout() {
            Skip::Timeout
        } else {
            Skip::Official
        }
    };
    let mut response = payload
        .request(
            client
                .post(COUNT_URL)
                .bearer_auth(key)
                .header("content-type", "application/json"),
        )
        .send()
        .await
        .map_err(failure)?
        .error_for_status()
        .map_err(failure)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failure)? {
        if bytes.len() + chunk.len() > 4096 {
            return Err(Skip::Official);
        }
        bytes.extend_from_slice(&chunk);
    }
    let count: Value = serde_json::from_slice(&bytes).map_err(|_| Skip::Official)?;
    (count["object"] == "response.input_tokens")
        .then(|| count["input_tokens"].as_i64())
        .flatten()
        .filter(|n| *n > 0)
        .ok_or(Skip::Official)
}

fn count_payload(body: impl AsRef<[u8]>) -> Option<Value> {
    let Value::Object(mut fields) = serde_json::from_slice(body.as_ref()).ok()? else {
        return None;
    };
    drop(body);
    if !fields.get("model").is_some_and(Value::is_string)
        || ["previous_response_id", "conversation"]
            .iter()
            .any(|field| fields.get(*field).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    if let Some(items) = fields.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if item["type"] == "item_reference" {
                return None;
            }
            if item["type"] == "message" && !item["content"].is_null() {
                if let Some(message) = item.as_object_mut() {
                    message.remove("id");
                }
            }
        }
    }
    fields.retain(|field, _| {
        matches!(
            field.as_str(),
            "model"
                | "input"
                | "instructions"
                | "tools"
                | "parallel_tool_calls"
                | "tool_choice"
                | "reasoning"
                | "text"
                | "truncation"
                | "access_programs"
                | "personality"
        )
    });
    Some(Value::Object(fields))
}

pub(crate) fn fact(
    key: &crate::observability::metrics::MetricKey,
    caller: &str,
    request: &str,
    attempt: &str,
) -> Value {
    serde_json::json!({
        "schema":1, "kind":"token_verification",
        "event_id":crate::storage::facts::new_event_id("token-verification"),
        "instance_id":crate::storage::facts::instance_id(),
        "at_ms":crate::storage::facts::now_ms(),
        "request_id":request, "attempt_id":attempt,
        "key_id":crate::routing::catalog::key_id(caller),
        "provider":key.provider, "model":key.model, "upstream_model":key.upstream_model,
        "endpoint":key.endpoint, "stream":key.stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn verification_labels_are_bounded_and_never_copy_values() {
        let input = json!({"tools":[{"name":"private"}],"tool_choice":{"type":"custom","name":"private"},
            "input":[{"type":"additional_tools","tools":[{"name":"private"}]},
            {"type":"compaction","encrypted_content":"private"},{"type":"function_call_output","output":"private"}]});
        assert_eq!(
            verification_detail(&input, Some(true)),
            json!({"has_tools":true,
            "has_additional_tools":true,"has_compaction_history":true,"has_tool_history":true,
            "tool_choice_mode":"named","returned_tool_call":true})
        );
        let absent = verification_detail(&json!({"tool_choice":"private"}), None);
        assert_eq!(absent["tool_choice_mode"], "unknown");
        assert!(absent["returned_tool_call"].is_null());
    }

    #[test]
    fn count_uses_only_self_contained_input_and_the_sent_model() {
        let body = json!({
            "model":"gpt-6.2-astra", "stream":true, "max_output_tokens":100,
            "input":[{"type":"message","role":"user","id":"item_relay","content":"hello"}],
            "tools":[{"type":"web_search"}]
        });
        assert_eq!(
            count_payload(body.to_string()),
            Some(json!({
                "model":"gpt-6.2-astra",
                "input":[{"type":"message","role":"user","content":"hello"}],
                "tools":[{"type":"web_search"}]
            }))
        );
        assert!(count_payload(
            json!({"model":"gpt-6.2-astra","previous_response_id":"resp_x"}).to_string()
        )
        .is_none());
        assert!(count_payload(
            json!({"model":"gpt-6.2-astra","input":[{"type":"item_reference","id":"x"}]})
                .to_string()
        )
        .is_none());
    }
}

//! Opt-in, single-image bridge. Only mapped Images fields may enter the tool
//! request. The original multipart spool remains available for native routes.
use super::types::PreparedInput;
use crate::config::snapshot::Provider;
use crate::routing::{filters, service_tier, types::ResolvedRoute};
use crate::runtime::{clock::unix_seconds, context::AppState};
use crate::upstream::input::{image_max_bytes, inspect_image_media_type, ImageMediaTypeInspection};
use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub(crate) const KEY: &str = "astra_images_via_responses";
const EDIT: &str = "/v1/images/edits";
const GENERATE: &str = "/v1/images/generations";
const TOOL_OPTIONS: &[&str] = &[
    "size",
    "quality",
    "background",
    "output_format",
    "output_compression",
    "moderation",
];

pub(crate) fn enabled(provider: &Provider, path: &str, target: &str) -> bool {
    matches!(path, GENERATE | EDIT)
        && target == service_tier::PERSISTENT_MODEL
        && provider.preferences.get(KEY).and_then(Value::as_bool) == Some(true)
}

pub(crate) fn supported(provider: &Provider, model: &str) -> bool {
    let endpoint = service_tier::ENDPOINT;
    matches!(
        provider.engine.to_ascii_lowercase().as_str(),
        "gpt" | "codex"
    ) && super::stream_mode::responses_wire(&provider.engine, &provider.base_url)
        && filters::capability_enabled(provider, filters::ALLOW_TOOL_USE)
        && !provider
            .excluded_endpoints
            .iter()
            .any(|e| e.trim_end_matches('/').eq_ignore_ascii_case(endpoint))
        && filters::provider_accepts_request_rules(provider, endpoint, model, None, None)
        && compatible_overrides(provider, model)
}

// A channel override must not turn an edit into a text-only request or
// silently change the caller's data retention or image generation settings.
fn compatible_overrides(provider: &Provider, model: &str) -> bool {
    if super::overrides::overrides_input(provider, model) {
        return false;
    }
    let mut probe = json!({"model":service_tier::PERSISTENT_MODEL,"stream":true,"store":false,
        "tools":[{"type":"image_generation"}],"tool_choice":{"type":"image_generation"}});
    let expected = probe.clone();
    super::overrides::apply_overrides(probe.as_object_mut().unwrap(), provider, model);
    expected
        .as_object()
        .unwrap()
        .iter()
        .all(|(k, v)| probe.get(k) == Some(v))
}

pub(crate) async fn prepare(
    state: &AppState,
    route: &mut ResolvedRoute,
    input: &mut PreparedInput,
    path: &str,
    model: &str,
) -> Result<(), (StatusCode, String)> {
    let selected = |p: &Provider| {
        p.models
            .get(model)
            .is_some_and(|target| enabled(p, path, target))
    };
    if !route.providers.iter().any(|p| selected(p)) {
        return Ok(());
    }
    route.retain_providers(|p| !selected(p) || supported(p, model));
    let bad = |msg: &str| (StatusCode::BAD_REQUEST, msg.to_owned());
    if route.providers.is_empty() {
        return Err(bad(
            "Astra image generation requires an enabled Responses tool channel",
        ));
    }
    if !route.providers.iter().any(|p| selected(p)) {
        return Ok(());
    }
    let result = if path == EDIT && input.replay.is_some() {
        // Account for the form parser, inline base64, wire JSON and retry copies.
        let (_, reservation) = state
            .resource_governor
            .reserve_memory_capacity(input.observation.body_bytes.saturating_mul(6))
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Insufficient memory capacity for image edit".to_owned(),
                )
            })?;
        input._memory_reservations.push(Arc::new(reservation));
        parse_edit(input, model)
            .await
            .map(|body| input.payload = Some(body))
    } else {
        Ok(())
    };
    if let Err(msg) = result.and_then(|_| validate(input, path)) {
        route.retain_providers(|p| !selected(p));
        if route.providers.is_empty() {
            return Err(bad(msg));
        }
    } else {
        // Try known tool routes before spending the retry budget on Images.
        // Preserve relative order and any preferred/ordinary boundary.
        let (preferred, ordinary) = route.providers.split_at_mut(route.preferred_count);
        for providers in [preferred, ordinary] {
            providers.sort_by_key(|p| !selected(p));
        }
    }
    Ok(())
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match inspect_image_media_type(bytes) {
        ImageMediaTypeInspection::Supported(kind @ ("image/png" | "image/jpeg" | "image/webp")) => {
            Some(kind)
        }
        _ => None,
    }
}

async fn parse_edit(input: &PreparedInput, model: &str) -> Result<Value, &'static str> {
    let invalid = "Invalid multipart image edit";
    let (storage, observation) = input.replay.as_ref().ok_or(invalid)?;
    let boundary = multer::parse_boundary(&input.content_type).map_err(|_| invalid)?;
    let body = storage
        .clone_for_replay()
        .into_body(observation)
        .await
        .map_err(|_| invalid)?;
    let mut form = multer::Multipart::new(body.into_data_stream(), boundary);
    let mut root = Map::new();
    let mut images = Vec::new();
    while let Some(mut field) = form.next_field().await.map_err(|_| invalid)? {
        let name = field.name().ok_or(invalid)?.to_owned();
        let image = matches!(name.as_str(), "image" | "image[]");
        if !image
            && (field.file_name().is_some() || root.contains_key(&name) || !known_field(&name))
        {
            return Err("Unsupported or duplicate image edit field");
        }
        if image && images.len() >= 16 {
            return Err("Too many edit images");
        }
        let limit = if image {
            image_max_bytes()
        } else {
            1024 * 1024
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|_| invalid)? {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err("Image edit field exceeds size limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        if image {
            let mime = image_type(&bytes).ok_or("Expected a PNG, JPEG or WebP image")?;
            images.push(format!("data:{mime};base64,{}", BASE64.encode(bytes)));
        } else {
            let text = String::from_utf8(bytes).map_err(|_| invalid)?;
            let value = match name.as_str() {
                "n" | "output_compression" => {
                    Value::from(text.parse::<u64>().map_err(|_| invalid)?)
                }
                "stream" => Value::Bool(text.parse().map_err(|_| invalid)?),
                "model" if text != model => return Err("Conflicting image edit model"),
                _ => Value::String(text),
            };
            root.insert(name, value);
        }
    }
    if images.is_empty() {
        return Err("Image edit requires an image");
    }
    root.insert("image".into(), Value::from(images));
    Ok(Value::Object(root))
}

fn known_field(name: &str) -> bool {
    matches!(
        name,
        "model" | "prompt" | "n" | "stream" | "response_format" | "group"
    ) || TOOL_OPTIONS.contains(&name)
}

fn validate(input: &PreparedInput, path: &str) -> Result<(), &'static str> {
    let root = input
        .payload
        .as_ref()
        .and_then(Value::as_object)
        .ok_or("Missing Images parameters")?;
    if path == EDIT && (input.replay.is_none() || !root.get("image").is_some_and(Value::is_array)) {
        return Err("Astra image edits require a multipart upload");
    }
    if root
        .keys()
        .any(|key| !(known_field(key) || (path == EDIT && key == "image")))
        || root.get("n").is_some_and(|v| v.as_u64() != Some(1))
        || root.get("stream").is_some_and(|v| v != false)
        || root.get("response_format").is_some_and(|v| v != "b64_json")
        || root
            .get("group")
            .is_some_and(|v| path != EDIT || !v.is_string())
    {
        return Err(
            "Astra Images supports one non-streaming b64_json result and mapped tool options only",
        );
    }
    if root
        .get("prompt")
        .and_then(Value::as_str)
        .is_none_or(|p| p.trim().is_empty())
    {
        return Err("Image prompt is required");
    }
    Ok(())
}

pub(crate) fn request(input: &PreparedInput, path: &str, model: &str) -> Result<Value, String> {
    validate(input, path)?;
    let root = input.payload.as_ref().ok_or("Missing Images parameters")?;
    let mut content = vec![json!({"type":"input_text","text":root["prompt"]})];
    if let Some(images) = root["image"].as_array() {
        for image in images {
            content.push(json!({"type":"input_image","image_url":image}));
        }
    }
    let mut tool = json!({"type":"image_generation"});
    for key in TOOL_OPTIONS {
        if let Some(value) = root.get(*key) {
            tool[*key] = value.clone();
        }
    }
    let mut body = json!({"model":model, "stream":true, "store":false,
        "input":[{"role":"user"}], "tools":[tool],"tool_choice":{"type":"image_generation"}});
    body["input"][0]["content"] = Value::Array(content);
    Ok(body)
}

pub(crate) fn response(mut payload: Value) -> Result<Value, &'static str> {
    let invalid = "Astra did not return one completed image";
    if payload["status"] != "completed" {
        return Err(invalid);
    }
    let mut calls = payload["output"]
        .as_array_mut()
        .ok_or(invalid)?
        .iter_mut()
        .filter(|item| item["type"] == "image_generation_call");
    let call = calls.next().ok_or(invalid)?;
    if calls.next().is_some() || call["status"] != "completed" {
        return Err(invalid);
    }
    let bytes = BASE64
        .decode(call["result"].as_str().ok_or(invalid)?)
        .map_err(|_| invalid)?;
    image_type(&bytes).ok_or(invalid)?;
    let mut data = json!({});
    data["b64_json"] = call["result"].take();
    if call["revised_prompt"].is_string() {
        data["revised_prompt"] = call["revised_prompt"].take();
    }
    let mut result = json!({"created":payload["created_at"].as_i64().unwrap_or_else(unix_seconds)});
    result["data"] = Value::Array(vec![data]);
    if payload["usage"].is_object() {
        result["usage"] = payload["usage"].take();
    }
    Ok(result)
}

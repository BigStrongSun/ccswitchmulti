//! Codex Responses ↔ OpenAI Chat Completions conversion.
//!
//! This module is used when the Codex client talks to CC Switch through the
//! Responses API, while the selected upstream provider only exposes an
//! OpenAI-compatible Chat Completions endpoint.

use super::codex_chat_common::{
    append_reasoning_content, extract_reasoning_field_text, extract_reasoning_summary_text,
    response_function_call_item, response_function_call_item_with_namespace,
    split_leading_think_block,
};
use super::codex_terminal::{
    chat_tool_arguments_are_complete, classify_chat_terminal, ChatTerminalEvidence,
    TerminalDisposition,
};
use super::hosted_tools::{
    image_generation::{self, HostedImageGenerationConfig, IMAGE_GENERATION_FUNCTION_NAME},
    web_search::{self, HostedWebSearchConfig},
};
use crate::protocol_compatibility::ReasoningProjection;
use crate::provider::{CodexCacheConfig, CodexChatReasoningConfig};
use crate::proxy::{
    error::ProxyError,
    json_canonical::{
        canonical_json_string, canonicalize_json_string_if_parseable, canonicalize_tool_arguments,
        short_sha256_hex,
    },
    tool_media::{
        chat_audio_from_input_audio, chat_file_from_input_file, flush_pending_chat_tool_media,
        normalize_chat_image_detail, plan_chat_tool_output_media, queue_chat_tool_output_media,
        strip_and_clamp_media_from_tool_value, ToolMediaScope, TOOL_RESULT_MEDIA_MOVED_MARKER,
    },
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const EXTRA_CHAT_PASSTHROUGH_FIELDS: &[&str] = &[
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "n",
    "parallel_tool_calls",
    "presence_penalty",
    "response_format",
    "seed",
    "stop",
    "stream_options",
    "top_logprobs",
    "user",
];

/// CCSwitchMulti-managed compaction envelope.
///
/// Official ChatGPT compaction payloads are opaque encrypted blobs that third-party
/// upstreams cannot read. For third-party Chat/Responses providers we return our own
/// readable envelope instead, and restore it to a system summary before forwarding
/// any follow-up request. The prefix is intentionally identical to opencodex's
/// convention so existing sessions remain compatible with that tooling.
pub(crate) const CODEX_COMPACTION_ENVELOPE_PREFIX: &str = "ocx1:";

pub(crate) fn codex_compaction_envelope(summary: &str) -> String {
    format!(
        "{CODEX_COMPACTION_ENVELOPE_PREFIX}{}",
        STANDARD.encode(summary)
    )
}

pub(crate) fn codex_compaction_summary_from_envelope(encrypted_content: &str) -> Option<String> {
    let encoded = encrypted_content.strip_prefix(CODEX_COMPACTION_ENVELOPE_PREFIX)?;
    let decoded = STANDARD.decode(encoded).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// Replace CCSwitchMulti compaction envelopes in a Responses request with a
/// readable user message before forwarding to third-party upstreams.
pub(crate) fn restore_codex_compaction_summary_in_request(body: &mut Value) -> bool {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in input {
        if item.get("type").and_then(Value::as_str) != Some("compaction") {
            continue;
        }
        let Some(encrypted_content) = item.get("encrypted_content").and_then(Value::as_str) else {
            continue;
        };
        let Some(summary) = codex_compaction_summary_from_envelope(encrypted_content) else {
            continue;
        };
        *item = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("Earlier conversation was compacted. Summary:\n{summary}")
            }]
        });
        changed = true;
    }
    changed
}

/// Canonical Responses message item ID derived from a synthetic response ID.
///
/// Chat/Anthropic upstream response IDs commonly begin with `chatcmpl_`, `msg_`,
/// or a vendor UUID. They are response IDs, not Responses message item IDs.
/// OpenAI validates replayed `type=message` output items with the `msg_` prefix,
/// so every CCSM-created message item must use this separate namespace.
pub(crate) fn response_message_item_id(response_id: &str) -> String {
    let suffix = response_id.strip_prefix("resp_").unwrap_or(response_id);
    format!("msg_{suffix}")
}

/// Normalize replay metadata created by third-party Responses implementations
/// before replaying mixed-provider history to an OpenAI official Responses
/// endpoint. Plain reasoning is inlined by removing its synthetic ID: OpenAI
/// otherwise treats any `rs_*` ID as stored server state and rejects it under
/// `store: false`. Other invalid vendor IDs are removed as well (their
/// `call_id` keeps call/output pairing); synthesizing `*_ccswitch_*` IDs left a
/// visible relay fingerprint in the official request. Encrypted reasoning is
/// left untouched because its opaque payload can be bound to the original
/// provider and item identity.
pub(crate) fn normalize_replayed_item_ids_for_openai(body: &mut Value) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut changed = 0;
    for item in input {
        let is_plain_reasoning = item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_none_or(|value| value.is_empty());
        if is_plain_reasoning {
            if let Some(object) = item.as_object_mut() {
                let removed_id = object.remove("id").is_some();
                let removed_status = object.remove("status").is_some();
                if removed_id || removed_status {
                    changed += 1;
                }
            }
            continue;
        }

        let Some(item_type) = item.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(required_prefix) = (match item_type {
            "message" => Some("msg_"),
            "function_call" => Some("fc_"),
            "custom_tool_call" => Some("ctc_"),
            "web_search_call" => Some("ws_"),
            _ => None,
        }) else {
            continue;
        };
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            continue;
        };
        if id.starts_with(required_prefix) {
            continue;
        }
        // Drop foreign item IDs instead of minting synthetic ones: a generated
        // `fc_ccswitch_...` style ID is a visible relay fingerprint in the
        // official ChatGPT request. `call_id` keeps the call/output pairing;
        // `id` is optional on replayed input items.
        if let Some(object) = item.as_object_mut() {
            object.remove("id");
            changed += 1;
        }
    }
    changed
}

/// Convert a completed Responses value into a compaction response containing
/// exactly one `type=compaction` output item.
pub(crate) fn responses_to_compaction_response(mut response: Value) -> Result<Value, ProxyError> {
    let summary = responses_output_text(&response);
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(ProxyError::TransformError(
            "Upstream returned an empty compaction summary".to_string(),
        ));
    }

    let compaction_item = json!({
        "type": "compaction",
        "encrypted_content": codex_compaction_envelope(summary),
    });
    response["output"] = json!([compaction_item]);
    Ok(response)
}

fn responses_output_text(response: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for item in output {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(text) = item.get("content").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    } else if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for part in content {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                parts.push(text.to_string());
                            }
                        }
                    }
                }
                Some("reasoning") => {
                    if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                        for part in summary {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                parts.push(text.to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    parts.join("\n")
}

const TOOL_SEARCH_PROXY_NAME: &str = "tool_search";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CHAT_TOOL_NAME_MAX_LEN: usize = 64;
const CUSTOM_TOOL_INPUT_DESCRIPTION: &str = "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description.";
const CUSTOM_TOOL_PRESERVED_METADATA_HEADING: &str = "Original tool definition:";
const TOOL_RESULT_MEDIA_OMITTED_MARKER: &str =
    "[cc-switch: tool result media omitted for text-only model]";
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexToolKind {
    Function,
    Namespace,
    Custom,
    ToolSearch,
    HostedWebSearch,
    HostedImageGeneration,
}

#[derive(Debug, Clone)]
pub(crate) struct CodexToolSpec {
    pub(crate) kind: CodexToolKind,
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CodexToolContext {
    chat_tools: Vec<Value>,
    seen_chat_names: HashSet<String>,
    chat_name_to_spec: HashMap<String, CodexToolSpec>,
    namespace_name_to_chat_name: HashMap<(String, String), String>,
    hosted_web_search: Option<HostedWebSearchConfig>,
    hosted_image_generation: Option<HostedImageGenerationConfig>,
    /// Responses tool types that CCSM cannot project to Chat safely.
    /// Keep these visible so callers fail loudly instead of silently dropping them.
    unsupported_response_tools: Vec<String>,
}

impl CodexToolContext {
    /// 返回转换后要暴露给 Chat 上游的工具定义。
    pub(crate) fn chat_tools(&self) -> &[Value] {
        &self.chat_tools
    }

    /// 按 Chat 工具名查找原始 Codex 工具元数据。
    pub(crate) fn lookup_chat_name(&self, chat_name: &str) -> Option<&CodexToolSpec> {
        self.chat_name_to_spec.get(chat_name)
    }

    /// 判断 Chat 工具名是否来自 Codex custom tool。
    pub(crate) fn is_custom_tool_chat_name(&self, chat_name: &str) -> bool {
        self.lookup_chat_name(chat_name)
            .is_some_and(|spec| matches!(&spec.kind, CodexToolKind::Custom))
    }

    /// Whether a Chat function name is a CCSM-hosted tool projection.
    ///
    /// The streaming Responses converter uses this classification to keep
    /// hosted calls inside the proxy loop instead of exposing them as ordinary
    /// client-executed function calls.
    pub(crate) fn is_hosted_tool_chat_name(&self, chat_name: &str) -> bool {
        self.canonical_hosted_tool_chat_name(chat_name).is_some()
    }

    /// Normalize common model-emitted aliases to the function name CCSM sent.
    /// Aliases are accepted only when this request actually declared the
    /// corresponding hosted tool, so an ordinary user function is unaffected.
    pub(crate) fn canonical_hosted_tool_chat_name(&self, chat_name: &str) -> Option<&'static str> {
        let trimmed = chat_name.trim();
        if self.lookup_chat_name(trimmed).is_some_and(|spec| {
            matches!(
                &spec.kind,
                CodexToolKind::HostedWebSearch | CodexToolKind::HostedImageGeneration
            )
        }) {
            return match trimmed {
                "web_search" => Some("web_search"),
                IMAGE_GENERATION_FUNCTION_NAME => Some(IMAGE_GENERATION_FUNCTION_NAME),
                _ => None,
            };
        }
        if self.hosted_image_generation.is_some()
            && matches!(trimmed, "image_gen" | "image_generation")
        {
            return Some(IMAGE_GENERATION_FUNCTION_NAME);
        }
        None
    }

    /// 返回 Codex 原始 hosted `web_search` 的安全配置子集。
    pub(crate) fn hosted_web_search_config(&self) -> Option<&HostedWebSearchConfig> {
        self.hosted_web_search.as_ref()
    }

    /// 返回 Codex 原始 hosted `image_generation` 的安全配置子集。
    pub(crate) fn hosted_image_generation_config(&self) -> Option<&HostedImageGenerationConfig> {
        self.hosted_image_generation.as_ref()
    }

    pub(crate) fn unsupported_response_tools(&self) -> &[String] {
        &self.unsupported_response_tools
    }

    /// 按 MultiRouter 开关移除已禁用的 hosted tools。
    ///
    /// 未显式写入开关时默认开启，保持现有行为。
    pub(crate) fn apply_hosted_tool_switches(
        &mut self,
        web_search_enabled: bool,
        image_generation_enabled: bool,
    ) {
        if !web_search_enabled {
            self.hosted_web_search = None;
            self.remove_chat_tool(web_search::WEB_SEARCH_FUNCTION_NAME);
        }
        if !image_generation_enabled {
            self.hosted_image_generation = None;
            self.remove_chat_tool(IMAGE_GENERATION_FUNCTION_NAME);
        }
    }

    fn remove_chat_tool(&mut self, name: &str) {
        self.seen_chat_names.remove(name);
        self.chat_name_to_spec.remove(name);
        self.chat_tools
            .retain(|tool| tool.pointer("/function/name").and_then(Value::as_str) != Some(name));
    }

    pub(crate) fn chat_name_for_response_function(
        &self,
        name: &str,
        namespace: Option<&str>,
    ) -> String {
        if let Some(namespace) = namespace.filter(|value| !value.is_empty()) {
            if let Some(chat_name) = self
                .namespace_name_to_chat_name
                .get(&(namespace.to_string(), name.to_string()))
            {
                return chat_name.clone();
            }
            return flatten_namespace_tool_name(namespace, name);
        }

        name.to_string()
    }

    fn add_chat_tool(&mut self, chat_name: String, spec: CodexToolSpec, chat_tool: Value) {
        if chat_name.trim().is_empty() || self.seen_chat_names.contains(&chat_name) {
            return;
        }
        self.seen_chat_names.insert(chat_name.clone());
        if let Some(namespace) = spec.namespace.as_ref() {
            self.namespace_name_to_chat_name
                .insert((namespace.clone(), spec.name.clone()), chat_name.clone());
        }
        self.chat_name_to_spec.insert(chat_name, spec);
        self.chat_tools.push(chat_tool);
    }

    fn add_function_tool(&mut self, tool: &Value, namespace: Option<&str>) {
        let Some(original_name) = responses_tool_name(tool) else {
            return;
        };
        let chat_name = namespace
            .map(|namespace| flatten_namespace_tool_name(namespace, &original_name))
            .unwrap_or_else(|| original_name.clone());

        let Some(chat_tool) = responses_function_tool_to_chat_tool(tool, &chat_name) else {
            return;
        };
        let spec = CodexToolSpec {
            kind: if namespace.is_some() {
                CodexToolKind::Namespace
            } else {
                CodexToolKind::Function
            },
            name: original_name,
            namespace: namespace.map(ToString::to_string),
        };
        self.add_chat_tool(chat_name, spec, chat_tool);
    }

    fn add_custom_tool(&mut self, tool: &Value) {
        let Some(name) = responses_tool_name(tool) else {
            return;
        };
        let description = json!(responses_custom_tool_description(tool));
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        CUSTOM_TOOL_INPUT_FIELD: {
                            "type": "string",
                            "description": CUSTOM_TOOL_INPUT_DESCRIPTION
                        }
                    },
                    "required": [CUSTOM_TOOL_INPUT_FIELD]
                }
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::Custom,
            name: name.clone(),
            namespace: None,
        };
        self.add_chat_tool(name, spec, chat_tool);
    }

    fn add_tool_search_tool(&mut self) {
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": TOOL_SEARCH_PROXY_NAME,
                "description": "Search and load Codex tools, plugins, connectors, and MCP namespaces for the current task.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query for tools or connectors to load."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of tool groups to return."
                        }
                    },
                    "required": ["query"]
                }
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::ToolSearch,
            name: TOOL_SEARCH_PROXY_NAME.to_string(),
            namespace: None,
        };
        self.add_chat_tool(TOOL_SEARCH_PROXY_NAME.to_string(), spec, chat_tool);
    }

    /// 把 OpenAI hosted `web_search` 暴露为第三方 Chat 上游可调用的普通 function。
    fn add_hosted_web_search_tool(&mut self, tool: &Value) {
        self.hosted_web_search = Some(web_search::config_from_tool(tool));
        let spec = CodexToolSpec {
            kind: CodexToolKind::HostedWebSearch,
            name: web_search::WEB_SEARCH_FUNCTION_NAME.to_string(),
            namespace: None,
        };
        self.add_chat_tool(
            web_search::WEB_SEARCH_FUNCTION_NAME.to_string(),
            spec,
            web_search::chat_tool_definition(),
        );
    }

    /// 把 OpenAI hosted `image_generation` 暴露为第三方 Chat 上游可调用的普通 function。
    fn add_hosted_image_generation_tool(&mut self, tool: &Value) {
        self.hosted_image_generation = Some(image_generation::config_from_tool(tool));
        let spec = CodexToolSpec {
            kind: CodexToolKind::HostedImageGeneration,
            name: IMAGE_GENERATION_FUNCTION_NAME.to_string(),
            namespace: None,
        };
        self.add_chat_tool(
            IMAGE_GENERATION_FUNCTION_NAME.to_string(),
            spec,
            image_generation::chat_tool_definition(),
        );
    }

    fn add_namespace_tool(&mut self, namespace_tool: &Value) {
        let Some(namespace) = namespace_tool.get("name").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(children) = namespace_tool
            .get("tools")
            .or_else(|| namespace_tool.get("children"))
            .and_then(|v| v.as_array())
        else {
            return;
        };

        for child in children {
            if child.get("type").and_then(|v| v.as_str()) == Some("function") {
                self.add_function_tool(child, Some(namespace));
            }
        }
    }

    fn add_response_tool(&mut self, tool: &Value) {
        match tool {
            Value::String(name) => {
                self.add_custom_tool(&json!({
                    "type": "custom",
                    "name": name
                }));
            }
            Value::Object(_) => match tool.get("type").and_then(|v| v.as_str()) {
                Some("function") => self.add_function_tool(tool, None),
                Some("custom") => self.add_custom_tool(tool),
                Some("tool_search") => self.add_tool_search_tool(),
                Some("web_search") => self.add_hosted_web_search_tool(tool),
                Some("image_generation") => self.add_hosted_image_generation_tool(tool),
                Some("namespace") => self.add_namespace_tool(tool),
                Some(tool_type) => self.unsupported_response_tools.push(tool_type.to_string()),
                None => self
                    .unsupported_response_tools
                    .push("<missing type>".to_string()),
            },
            _ => self
                .unsupported_response_tools
                .push("<non-object tool>".to_string()),
        }
    }
}

pub(crate) fn build_codex_tool_context_from_request(body: &Value) -> CodexToolContext {
    let mut context = CodexToolContext::default();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            context.add_response_tool(tool);
        }
    }

    if let Some(input) = body.get("input") {
        collect_additional_tools(input, &mut context);
        collect_tool_search_output_tools(input, &mut context);
    }

    context
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request.
#[allow(dead_code)]
pub fn responses_to_chat_completions(body: Value) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning(body, None)
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request,
/// using provider-declared Codex Chat reasoning capabilities when available.
pub fn responses_to_chat_completions_with_reasoning(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning_text_only_and_cache(
        body,
        reasoning_config,
        None,
        None,
    )
}

/// Convert an OpenAI Responses request into Chat Completions with an optional
/// route capability override for text-only upstreams.
#[allow(dead_code)]
pub fn responses_to_chat_completions_with_reasoning_and_text_only(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
    text_only_override: Option<bool>,
) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning_text_only_and_cache(
        body,
        reasoning_config,
        text_only_override,
        None,
    )
}

/// Convert an OpenAI Responses request into Chat Completions with route-level
/// reasoning, modality and cache capability metadata.
pub fn responses_to_chat_completions_with_reasoning_text_only_and_cache(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
    text_only_override: Option<bool>,
    cache_config: Option<&CodexCacheConfig>,
) -> Result<Value, ProxyError> {
    responses_to_chat_completions_with_reasoning_text_only_cache_and_history(
        body,
        reasoning_config,
        text_only_override,
        cache_config,
        true,
    )
}

/// Convert a Responses request while honoring the resolved history-replay
/// contract. `replay_reasoning_content=false` removes both real replayed
/// reasoning and synthetic tool-call placeholders from the Chat wire body.
pub(crate) fn responses_to_chat_completions_with_reasoning_text_only_cache_and_history(
    body: Value,
    reasoning_config: Option<&CodexChatReasoningConfig>,
    text_only_override: Option<bool>,
    cache_config: Option<&CodexCacheConfig>,
    replay_reasoning_content: bool,
) -> Result<Value, ProxyError> {
    let mut result = json!({});
    let tool_context = build_codex_tool_context_from_request(&body);
    if !tool_context.unsupported_response_tools().is_empty() {
        let mut types = tool_context.unsupported_response_tools().to_vec();
        types.sort();
        types.dedup();
        return Err(ProxyError::TransformError(format!(
            "Unsupported Responses tool type(s) for Chat upstream: {}",
            types.join(", ")
        )));
    }
    let text_only_model = text_only_override.unwrap_or(false)
        || body
            .get("model")
            .and_then(|value| value.as_str())
            .is_some_and(codex_chat_model_is_text_only);

    if let Some(model) = body.get("model") {
        result["model"] = model.clone();
    }

    let mut messages = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        let instructions = instruction_text(instructions);
        if !instructions.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": instructions
            }));
        }
    }

    if let Some(input) = body.get("input") {
        append_responses_input_as_chat_messages(
            input,
            &mut messages,
            &tool_context,
            text_only_model,
            replay_reasoning_content,
        )?;
    }
    let messages = collapse_system_messages_to_head(messages);
    result["messages"] = json!(messages);

    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(max_tokens) = body.get("max_output_tokens") {
        if super::transform::requires_max_completion_tokens(model) {
            result["max_completion_tokens"] = max_tokens.clone();
        } else {
            result["max_tokens"] = max_tokens.clone();
        }
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        result["max_tokens"] = max_tokens.clone();
    }
    if let Some(max_tokens) = body.get("max_completion_tokens") {
        result["max_completion_tokens"] = max_tokens.clone();
    }
    apply_default_output_tokens(&mut result, model, reasoning_config);
    apply_min_output_tokens(&mut result, model, reasoning_config);

    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = body.get(key) {
            result[key] = value.clone();
        }
    }

    apply_reasoning_options(&mut result, &body, reasoning_config)?;

    let tools = tool_context.chat_tools();
    if !tools.is_empty() {
        result["tools"] = json!(tools);
    }

    if let Some(tool_choice) = body.get("tool_choice") {
        result["tool_choice"] = responses_tool_choice_to_chat(tool_choice, &tool_context);
    }

    for key in EXTRA_CHAT_PASSTHROUGH_FIELDS {
        if let Some(value) = body.get(*key) {
            result[*key] = value.clone();
        }
    }

    apply_mimo_v26_chat_compatibility(&mut result, model, &tool_context);
    apply_openai_prompt_cache_options(&mut result, &body, cache_config);

    // Strict OpenAI-compatible upstreams (vLLM, enterprise gateways) reject
    // requests that carry tool_choice or parallel_tool_calls without a non-empty
    // tools array. Drop both fields when tools ended up absent or empty after
    // conversion to avoid 503/400 from such providers.
    let has_tools = result
        .get("tools")
        .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
    if !has_tools {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("tool_choice");
            obj.remove("parallel_tool_calls");
        }
    }
    // OpenAI 兼容上游在流式下默认不在 SSE 里返回 usage，必须显式声明
    // include_usage 才会在末尾吐 usage chunk。Codex CLI 用 Responses 协议、
    // 自身不带 stream_options，缺这一注入会导致 kimi/MiniMax 等第三方流式请求的
    // token/成本/缓存命中率全部漏记（input/output/cache 全为 0）。
    // 与 Claude→openai_chat 路径共用同一 helper，保证两个客户端方向一致。
    super::transform::inject_openai_stream_include_usage(&mut result);

    Ok(result)
}

fn is_mimo_v26_chat_model(model: &str) -> bool {
    matches!(
        model
            .rsplit('/')
            .next()
            .unwrap_or(model)
            .to_ascii_lowercase()
            .as_str(),
        "mimo-v2.6-pro" | "mimo-v2.6-flash"
    )
}

/// MiMo can follow the embedded FREEFORM definition and return a raw patch.
/// Wrap only a complete, declared apply_patch custom call; never repair or
/// unescape malformed JSON or invent a missing patch terminator.
pub(crate) fn normalize_mimo_raw_patch_arguments(
    model: &str,
    name: &str,
    arguments: &str,
    context: &CodexToolContext,
) -> Option<String> {
    if !is_mimo_v26_chat_model(model)
        || !context
            .lookup_chat_name(name)
            .is_some_and(|spec| spec.kind == CodexToolKind::Custom && spec.name == "apply_patch")
    {
        return None;
    }
    let patch = arguments.trim();
    if patch.lines().next() != Some("*** Begin Patch")
        || patch.lines().last() != Some("*** End Patch")
    {
        return None;
    }
    Some(canonical_json_string(&json!({"input": arguments})))
}

/// A completed function call with invalid JSON is a tool validation error.
/// Codex returns its parser error to the model; do not turn it into a broken
/// transport or rewrite it into a different, potentially executable argument.
pub(crate) fn delegate_mimo_function_validation(
    model: &str,
    name: &str,
    finish_reason: Option<&str>,
    context: &CodexToolContext,
) -> bool {
    is_mimo_v26_chat_model(model)
        && matches!(finish_reason, Some("tool_calls" | "function_call" | "stop"))
        && context.lookup_chat_name(name).is_some_and(|spec| {
            matches!(
                spec.kind,
                CodexToolKind::Function | CodexToolKind::Namespace
            )
        })
}

/// MiMo 2.6 Chat accepts function tools only, supports `tool_choice=auto`, and
/// does not expose the OpenAI parallel-tool switch. Keep the shared Responses
/// bridge unchanged for every other model and tighten only MiMo custom tools.
fn apply_mimo_v26_chat_compatibility(
    body: &mut Value,
    model: &str,
    tool_context: &CodexToolContext,
) {
    if !is_mimo_v26_chat_model(model) {
        return;
    }

    let Some(body) = body.as_object_mut() else {
        return;
    };
    body.remove("parallel_tool_calls");
    if body.contains_key("tool_choice") {
        body.insert("tool_choice".to_string(), json!("auto"));
    }

    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools {
        let is_custom = tool
            .pointer("/function/name")
            .and_then(Value::as_str)
            .is_some_and(|name| tool_context.is_custom_tool_chat_name(name));
        if !is_custom {
            continue;
        }
        let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        // The original FREEFORM/grammar contract describes the input value,
        // not the Chat function envelope.
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        function.insert("description".to_string(), json!(format!(
            "Chat transport: call this function with a JSON object containing exactly one string field, input. Escape newlines, quotes and backslashes as JSON. The FREEFORM and grammar instructions below apply only to the decoded input string, not to the outer arguments object.\n\n{description}"
        )));
        function.insert("strict".to_string(), Value::Bool(true));
        if let Some(parameters) = function
            .get_mut("parameters")
            .and_then(Value::as_object_mut)
        {
            parameters.insert("additionalProperties".to_string(), Value::Bool(false));
        }
    }
}

/// 把 forwarder 侧已决策的 hosted tool 开关同步到已转换的 Chat body。
///
/// `responses_to_chat_completions_with_reasoning_text_only_and_cache` 内部会基于
/// 原始 body 重新构建一份 `CodexToolContext`，因此 forwarder 对
/// `codex_chat_tool_context` 调用的 `apply_hosted_tool_switches` 不会作用到真正
/// 发给上游的 Chat body。这里在转换完成后按同一份 context 的开关移除被禁用的
/// hosted tool 定义，保证「模型可见的工具」与「hosted tool loop 是否接管」一致，
/// 避免模型调用一个不会被本地执行的 hosted tool 而得到 `unsupported call`。
pub(crate) fn apply_hosted_tool_switches_to_chat_body(
    chat_body: &mut Value,
    context: &CodexToolContext,
) {
    let mut removed_any = false;
    if context.hosted_web_search_config().is_none() {
        removed_any |= remove_chat_tool_from_body(chat_body, web_search::WEB_SEARCH_FUNCTION_NAME);
    }
    if context.hosted_image_generation_config().is_none() {
        removed_any |=
            remove_chat_tool_from_body(chat_body, image_generation::IMAGE_GENERATION_FUNCTION_NAME);
    }
    if removed_any {
        drop_orphaned_hosted_tool_choice(chat_body);
    }
}

fn remove_chat_tool_from_body(chat_body: &mut Value, name: &str) -> bool {
    let Some(tools) = chat_body.get_mut("tools").and_then(Value::as_array_mut) else {
        return false;
    };
    let before = tools.len();
    tools.retain(|tool| tool.pointer("/function/name").and_then(Value::as_str) != Some(name));
    tools.len() != before
}

/// 若 tool_choice 指向一个已被移除的 hosted tool，则丢弃该 tool_choice，
/// 避免上游因引用不存在的工具而报错。
fn drop_orphaned_hosted_tool_choice(chat_body: &mut Value) {
    let Some(tool_choice) = chat_body
        .get("tool_choice")
        .filter(|value| value.is_object())
    else {
        return;
    };
    let choice_type = tool_choice.get("type").and_then(Value::as_str);
    let choice_name = tool_choice.get("name").and_then(Value::as_str).or_else(|| {
        tool_choice
            .pointer("/function/name")
            .and_then(Value::as_str)
    });
    let references_hosted = matches!(choice_type, Some("web_search" | "image_generation"))
        || (choice_type == Some("function")
            && matches!(choice_name, Some("web_search" | "generate_image")));
    if references_hosted {
        if let Some(obj) = chat_body.as_object_mut() {
            obj.remove("tool_choice");
        }
    }
}

/// 按 provider/route 明确声明的能力透传 OpenAI prompt cache 参数。
///
/// DeepSeek、GLM/Z.AI、Qwen/DashScope 的自动前缀缓存不需要这些 OpenAI 私有字段；
/// 因此这里必须由 capability 显式放行，避免向未知 Chat 兼容上游发送它们。
fn apply_openai_prompt_cache_options(
    result: &mut Value,
    source_body: &Value,
    cache_config: Option<&CodexCacheConfig>,
) {
    let Some(cache_config) = cache_config else {
        return;
    };
    let mode = cache_config
        .cache_mode
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let supports_key =
        cache_config.supports_prompt_cache_key == Some(true) || mode == "openai_prompt_cache";
    let supports_retention =
        cache_config.supports_prompt_cache_retention == Some(true) || mode == "openai_prompt_cache";

    if supports_key {
        let key = source_body
            .get("prompt_cache_key")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                cache_config
                    .prompt_cache_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string)
            });
        if let Some(key) = key {
            result["prompt_cache_key"] = json!(key);
        }
    }

    if supports_retention {
        let retention = source_body
            .get("prompt_cache_retention")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                cache_config
                    .prompt_cache_retention
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string)
            });
        if let Some(retention) = retention {
            result["prompt_cache_retention"] = json!(retention);
        }
    }
}

/// 根据目标模型选择 Chat Completions 使用的输出 token 字段。
fn chat_output_token_field(model: &str) -> &'static str {
    if super::transform::requires_max_completion_tokens(model) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    }
}

/// 判断请求是否已经带有任意输出预算字段。
fn has_output_token_limit(result: &Value) -> bool {
    result.get("max_tokens").is_some() || result.get("max_completion_tokens").is_some()
}

/// 在 Codex 请求没有任何输出预算时，按 provider 的显式配置写入默认输出上限。
///
/// Codex 原生 Responses 请求经常不声明输出 token 上限；这个缺省语义应默认透传给
/// Chat 上游。只有当 provider 明确配置了 `default_output_tokens` 时，才把它当作
/// 用户/路由策略写入请求，且不覆盖 Codex 或用户显式传入的 token 字段。
fn apply_default_output_tokens(
    result: &mut Value,
    model: &str,
    config: Option<&CodexChatReasoningConfig>,
) {
    let Some(default_output_tokens) = config.and_then(|config| config.default_output_tokens) else {
        return;
    };
    if has_output_token_limit(result) {
        return;
    }

    let token_field = chat_output_token_field(model);
    result[token_field] = json!(default_output_tokens);
}

/// 根据 provider/route 声明抬高 Chat 上游的显式最小输出预算。
///
/// 某些 Chat 兼容上游在小 `max_tokens` 请求下会先生成内部思考并直接触发 length，
/// 导致 Codex 侧看不到正文。该函数只在请求已经携带输出预算时生效，避免把
/// Codex/vLLM 双方都没有要求的缺省请求变成有限制请求。
fn apply_min_output_tokens(
    result: &mut Value,
    model: &str,
    config: Option<&CodexChatReasoningConfig>,
) {
    let Some(min_output_tokens) = config.and_then(|config| config.min_output_tokens) else {
        return;
    };
    let token_field = chat_output_token_field(model);

    let Some(current) = result.get(token_field).and_then(|value| value.as_u64()) else {
        return;
    };
    if current < min_output_tokens {
        result[token_field] = json!(min_output_tokens);
    }
}

fn apply_reasoning_options(
    result: &mut Value,
    body: &Value,
    config: Option<&CodexChatReasoningConfig>,
) -> Result<(), ProxyError> {
    let Some(config) = config else {
        // P2：通用 GPT reasoning fallback 已封闭。GPT 模型统一经 resolver 的
        // official 来源（未知平台）或平台推断（聚合平台）解析；config 为 None
        // 表示该模型推理能力未知，不得再按模型名猜测档位注入 reasoning_effort。
        return Ok(());
    };

    let supports_effort = config.supports_effort.unwrap_or(false);
    let supports_thinking = config.supports_thinking.unwrap_or(false) || supports_effort;
    let thinking_param = config
        .thinking_param
        .as_deref()
        .unwrap_or("thinking")
        .trim()
        .to_ascii_lowercase();

    if !supports_thinking && thinking_param == "enable_thinking" {
        result["enable_thinking"] = json!(false);
    }
    if !supports_thinking && thinking_param == "chat_template_kwargs.enable_thinking" {
        set_chat_template_enable_thinking(result, false);
    }

    let Some(reasoning_enabled) = reasoning_requested(body) else {
        return Ok(());
    };

    if supports_thinking {
        // Codex 的 reasoning.effort=none 是 Responses 语义：只有上游存在显式关闭契约
        // （disable_contract）时才翻译为上游关闭信号；否则省略厂商字段、保留服务端默认。
        let emit_switch = reasoning_enabled || config.disable_contract;
        match thinking_param.as_str() {
            "thinking" if emit_switch => {
                result["thinking"] = json!({
                    "type": if reasoning_enabled { "enabled" } else { "disabled" }
                });
            }
            "enable_thinking" if emit_switch => {
                result["enable_thinking"] = json!(reasoning_enabled);
            }
            "chat_template_kwargs.enable_thinking" if emit_switch => {
                set_chat_template_enable_thinking(result, reasoning_enabled);
            }
            "reasoning_split" if emit_switch => {
                result["reasoning_split"] = json!(reasoning_enabled);
            }
            _ => {}
        }
    }

    // effort_param 在 early return 之前算出：reasoning.effort 形态的「显式关闭」分支要用到。
    let effort_param = config
        .effort_param
        .as_deref()
        .unwrap_or("reasoning_effort")
        .trim()
        .to_ascii_lowercase();

    if !reasoning_enabled {
        // OpenRouter 原生 reasoning.effort 支持显式 "none"（语义：彻底关闭推理）。
        // 上游显式发 effort=none/off/disabled（或 reasoning=null）时 reasoning_enabled 为 false，
        // 直接 return 会丢失关闭意图——OpenRouter 部分模型默认开思考，不带字段无法关闭，
        // 造成行为与成本偏差；故对该形态忠实转发 {"reasoning":{"effort":"none"}}。
        // 顶层 reasoning_effort 平台的枚举不含 none，仍走上方 thinking 关闭路径、不发 effort。
        // 注意：完全不带 reasoning 字段时 reasoning_requested 返回 None 已提前 return，
        // 不会走到这里，故只有上游「显式」表达关闭才透传 none。
        if effort_param == "reasoning.effort" {
            result["reasoning"] = json!({ "effort": "none" });
        }
        return Ok(());
    }

    if !supports_effort {
        return Ok(());
    }

    let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) else {
        return Ok(());
    };
    let Some(mapped) = map_codex_reasoning_effort(effort, config)? else {
        return Ok(());
    };

    match effort_param.as_str() {
        // OpenAI 风格顶层字段（DeepSeek 官方、OpenAI o-series 等）。
        "reasoning_effort" => {
            result["reasoning_effort"] = json!(mapped);
        }
        // OpenRouter 原生归一化对象：reasoning.effort 会被 OpenRouter 翻译成各底层模型
        // （OpenAI/Grok/Gemini/Anthropic）的正确推理参数，覆盖面比顶层 OpenAI 别名更全。
        // 本转换从空对象构造、不残留原始 reasoning 对象，故不会出现 reasoning 与
        // reasoning_effort 并存触发 400 的情况（参见 openclaw#24119）。
        "reasoning.effort" => {
            result["reasoning"] = json!({ "effort": mapped });
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn map_codex_reasoning_effort<'a>(
    effort: &'a str,
    config: &'a CodexChatReasoningConfig,
) -> Result<Option<&'a str>, ProxyError> {
    if !config.supports_effort.unwrap_or(false) {
        return Ok(None);
    }
    let effort_mode = config.effort_value_mode.as_deref();
    if effort_mode.is_some_and(|mode| mode.starts_with("capability|")) {
        return map_capability_reasoning_effort(effort, effort_mode.unwrap()).map(Some);
    }
    Ok(map_reasoning_effort(effort, effort_mode))
}

fn map_capability_reasoning_effort<'a>(
    effort: &'a str,
    mode: &'a str,
) -> Result<&'a str, ProxyError> {
    let mut sections = mode.splitn(3, '|');
    let _kind = sections.next();
    let allowed = sections.next().unwrap_or_default();
    let mappings = sections.next().unwrap_or_default();
    // 宽映射兜底：medium/xhigh 等映射档位直接命中，返回上游档位（如 high）。
    // 先查映射再校验 allowed，避免 Codex 端仍发送映射档位时被 fail closed。
    if let Some(target) = mappings
        .split(',')
        .filter_map(|mapping| mapping.split_once('='))
        .find_map(|(source, target)| (source == effort).then_some(target))
    {
        return Ok(target);
    }
    if allowed.split(',').any(|candidate| candidate == effort) {
        return Ok(effort);
    }
    // Codex 新版本的显式关闭档位（disabled/off/none）是产品级信号，不在
    // Provider 正向档位阶梯内，capability allowed 列表也不含它。实测官方
    // ChatGPT backend 接受 `reasoning.effort="disabled"`（200 response.created），
    // 因此关闭别名原样透传，交给上游执行用户意图；阶梯之外的真正未知
    // 档位仍保持 fail-closed，不静默猜测。
    if matches!(effort, "none" | "off" | "disabled") {
        return Ok(effort);
    }
    Err(ProxyError::TransformError(format!(
        "reasoning effort `{effort}` is not supported; allowed=[{allowed}]"
    )))
}

/// 写入 vLLM/HF chat template 常用的嵌套 thinking 开关，同时保留已有 kwargs。
fn set_chat_template_enable_thinking(result: &mut Value, enabled: bool) {
    if !result
        .get("chat_template_kwargs")
        .is_some_and(|value| value.is_object())
    {
        result["chat_template_kwargs"] = json!({});
    }
    result["chat_template_kwargs"]["enable_thinking"] = json!(enabled);
}

fn reasoning_requested(body: &Value) -> Option<bool> {
    if let Some(effort) = body.pointer("/reasoning/effort").and_then(|v| v.as_str()) {
        return Some(!matches!(
            effort.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled"
        ));
    }

    body.get("reasoning").map(|value| !value.is_null())
}

fn map_reasoning_effort(effort: &str, mode: Option<&str>) -> Option<&'static str> {
    let effort = effort.trim().to_ascii_lowercase();
    if matches!(effort.as_str(), "none" | "off" | "disabled") {
        return None;
    }

    match mode.unwrap_or("passthrough") {
        "deepseek" => match effort.as_str() {
            "max" | "xhigh" => Some("max"),
            _ => Some("high"),
        },
        "low_high" => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            _ => Some("high"),
        },
        // OpenRouter effort 枚举为 xhigh|high|medium|low|minimal（无 max）。max 是
        // Codex / 部分模型的扩展档位，对 OpenRouter 非法，会触发
        // `400 reasoning_effort: Invalid option`（见 openclaw#77350）；钳到最高合法档
        // xhigh，其余合法值透传，未知值丢弃以免被上游拒绝。
        "openrouter" => match effort.as_str() {
            "max" | "xhigh" => Some("xhigh"),
            "high" => Some("high"),
            "medium" => Some("medium"),
            "low" => Some("low"),
            "minimal" => Some("minimal"),
            _ => None,
        },
        _ => match effort.as_str() {
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            _ => None,
        },
    }
}

/// MiniMax 严格要求 messages 中只能首条出现 `role=system`，
/// 否则返回 `invalid params, chat content has invalid message role: system (2013)`。
/// 把所有 system 消息合并到首位，避免中间 system（如 Codex 的 `developer` 指令）触发该约束；
/// 该重排对 OpenAI / DeepSeek 等宽松兼容层也是无损的。
fn collapse_system_messages_to_head(messages: Vec<Value>) -> Vec<Value> {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut rest: Vec<Value> = Vec::with_capacity(messages.len());

    for msg in messages {
        if msg.get("role").and_then(|v| v.as_str()) == Some("system") {
            if let Some(text) = msg.get("content").and_then(|v| v.as_str()) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    system_chunks.push(text.to_string());
                }
                continue;
            }
        }
        rest.push(msg);
    }

    let mut out: Vec<Value> = Vec::with_capacity(rest.len() + 1);
    if !system_chunks.is_empty() {
        out.push(json!({
            "role": "system",
            "content": system_chunks.join("\n\n")
        }));
    }
    out.extend(rest);
    out
}

fn instruction_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| part.as_str())
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.as_str().unwrap_or_default().to_string(),
    }
}

/// 转换 Responses input 为 Chat messages 期间累积的 pending 状态。
///
/// 四个字段对应原先散落的四个 `&mut` 参数，收敛后
/// `append_responses_item_as_chat_message` 不再超过 7 个参数。
struct PendingChatItems {
    tool_calls: Vec<Value>,
    /// Assistant commentary text that arrived while tool calls were still
    /// waiting for their outputs; merged into the same assistant turn on flush.
    assistant_content: Option<Value>,
    media: Vec<Value>,
    reasoning: Option<String>,
    last_assistant_index: Option<usize>,
}

fn append_responses_input_as_chat_messages(
    input: &Value,
    messages: &mut Vec<Value>,
    tool_context: &CodexToolContext,
    text_only_model: bool,
    replay_reasoning_content: bool,
) -> Result<(), ProxyError> {
    let mut pending = PendingChatItems {
        tool_calls: Vec::new(),
        assistant_content: None,
        media: Vec::new(),
        reasoning: None,
        last_assistant_index: None,
    };

    match input {
        Value::String(text) => {
            messages.push(json!({
                "role": "user",
                "content": text
            }));
        }
        Value::Array(items) => {
            for item in items {
                append_responses_item_as_chat_message(
                    item,
                    messages,
                    &mut pending,
                    tool_context,
                    text_only_model,
                )?;
            }
        }
        Value::Object(_) => {
            append_responses_item_as_chat_message(
                input,
                messages,
                &mut pending,
                tool_context,
                text_only_model,
            )?;
        }
        _ => {}
    }

    // If a later assistant tool-call batch was accumulated after an earlier
    // media-bearing result, the synthetic user media belongs before that next
    // assistant turn.
    flush_pending_chat_tool_media(messages, &mut pending.media);
    flush_pending_tool_calls(
        messages,
        &mut pending.tool_calls,
        &mut pending.assistant_content,
        &mut pending.media,
        &mut pending.reasoning,
        &mut pending.last_assistant_index,
    );
    // 整个 input 处理完毕后仍剩余的 pending reasoning 属于「真正的尾部」思考
    // （其后已没有任何可前向附挂的 message / function_call），回溯附挂到最后一条
    // assistant；目标已有 reasoning_content 时追加，以保留同一 turn 的 embedded
    // reasoning 与 trailing reasoning。
    if replay_reasoning_content {
        attach_pending_reasoning_to_previous_assistant(
            messages,
            pending.last_assistant_index,
            &mut pending.reasoning,
        );
        backfill_tool_call_reasoning_placeholders(messages);
    } else {
        pending.reasoning = None;
        for message in messages.iter_mut() {
            if let Some(object) = message.as_object_mut() {
                object.remove("reasoning_content");
            }
        }
    }
    synthesize_missing_tool_outputs(messages);
    validate_chat_tool_history(messages)?;
    Ok(())
}

/// Insert placeholder tool results for assistant tool calls whose output is
/// missing from the replayed history.
///
/// Codex replays some synthetic calls (the `agent`/`codex_apps_*` family,
/// heartbeats, cross-thread messages) without a matching result. A Chat-wire
/// upstream requires every `tool_calls` entry to be answered before the next
/// non-tool message, so an unanswered call used to fail the whole request with
/// "missing outputs for <id>". Answer it with an empty placeholder instead;
/// this keeps the session usable and is what the client effectively observed
/// (no result was recorded).
fn synthesize_missing_tool_outputs(messages: &mut Vec<Value>) {
    let mut repaired = Vec::with_capacity(messages.len());
    let mut awaiting: Vec<String> = Vec::new();

    for message in messages.drain(..) {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role != "tool" && !awaiting.is_empty() {
            for call_id in awaiting.drain(..) {
                log::warn!(
                    "[Codex] Tool call {call_id} has no replayed output; inserting an empty placeholder result"
                );
                repaired.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": ""
                }));
            }
        }
        match role {
            "tool" => {
                if let Some(call_id) = message.get("tool_call_id").and_then(Value::as_str) {
                    awaiting.retain(|pending| pending != call_id);
                }
            }
            "assistant" => {
                if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for tool_call in tool_calls {
                        if let Some(id) = tool_call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                        {
                            awaiting.push(id.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
        repaired.push(message);
    }

    for call_id in awaiting.drain(..) {
        log::warn!(
            "[Codex] Tool call {call_id} has no replayed output; inserting an empty placeholder result"
        );
        repaired.push(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": ""
        }));
    }

    *messages = repaired;
}

fn validate_chat_tool_history(messages: &[Value]) -> Result<(), ProxyError> {
    let mut awaiting_outputs = HashSet::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role == "tool" {
            let call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ProxyError::TransformError(
                        "tool output history is incomplete: tool_call_id is missing".to_string(),
                    )
                })?;
            if !awaiting_outputs.remove(call_id) {
                return Err(ProxyError::TransformError(format!(
                    "tool output history is incomplete: orphan tool output call_id={call_id}"
                )));
            }
            continue;
        }

        if !awaiting_outputs.is_empty() {
            let mut call_ids = awaiting_outputs.into_iter().collect::<Vec<_>>();
            call_ids.sort_unstable();
            return Err(ProxyError::TransformError(format!(
                "tool output history is incomplete before role={role}: missing outputs for {}",
                call_ids.join(",")
            )));
        }

        if role != "assistant" {
            continue;
        }
        let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for tool_call in tool_calls {
            let call_id = tool_call
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ProxyError::TransformError(
                        "tool output history is incomplete: assistant tool call id is missing"
                            .to_string(),
                    )
                })?;
            if !awaiting_outputs.insert(call_id) {
                return Err(ProxyError::TransformError(format!(
                    "tool output history is incomplete: duplicate assistant tool call id={call_id}"
                )));
            }
        }
    }

    if !awaiting_outputs.is_empty() {
        let mut call_ids = awaiting_outputs.into_iter().collect::<Vec<_>>();
        call_ids.sort_unstable();
        return Err(ProxyError::TransformError(format!(
            "tool output history is incomplete: missing outputs for {}",
            call_ids.join(",")
        )));
    }
    Ok(())
}

/// Pair an output item that lost its call_id with the assistant batch that was
/// just flushed. Codex replays a call and its result adjacently, so a single
/// freshly flushed tool call is the only unambiguous partner; anything else
/// (no assistant tail, parallel calls awaiting outputs) returns `None` and the
/// caller degrades the item instead of guessing.
fn adopt_adjacent_chat_tool_call_id(messages: &[Value]) -> Option<String> {
    let assistant = messages.last().and_then(Value::as_object)?;
    if assistant.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let [only] = assistant.get("tool_calls")?.as_array()?.as_slice() else {
        return None;
    };
    only.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn append_responses_item_as_chat_message(
    item: &Value,
    messages: &mut Vec<Value>,
    pending: &mut PendingChatItems,
    tool_context: &CodexToolContext,
    text_only_model: bool,
) -> Result<(), ProxyError> {
    let item_type = item.get("type").and_then(|v| v.as_str());
    match item_type {
        Some("function_call") => {
            append_unique_pending_reasoning(
                &mut pending.reasoning,
                responses_item_reasoning_text(item),
            );
            pending
                .tool_calls
                .push(responses_function_call_to_chat_tool_call(
                    item,
                    tool_context,
                ));
        }
        Some("custom_tool_call") => {
            append_unique_pending_reasoning(
                &mut pending.reasoning,
                responses_item_reasoning_text(item),
            );
            pending
                .tool_calls
                .push(responses_custom_tool_call_to_chat_tool_call(item));
        }
        Some("tool_search_call") => {
            if item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                // A search event replayed without any identity is client-side
                // plumbing; the tools it loaded are registered separately, so
                // drop the item instead of emitting a dangling tool call.
                return Ok(());
            }
            append_unique_pending_reasoning(
                &mut pending.reasoning,
                responses_item_reasoning_text(item),
            );
            pending
                .tool_calls
                .push(responses_tool_search_call_to_chat_tool_call(item));
        }
        Some("function_call_output") => {
            flush_pending_tool_calls(
                messages,
                &mut pending.tool_calls,
                &mut pending.assistant_content,
                &mut pending.media,
                &mut pending.reasoning,
                &mut pending.last_assistant_index,
            );
            let raw_call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            let synthetic_codex_app = raw_call_id.is_empty()
                && item.get("namespace").and_then(Value::as_str) == Some("codex_app");
            let call_id: String = if raw_call_id.is_empty() && !synthetic_codex_app {
                adopt_adjacent_chat_tool_call_id(messages).unwrap_or_default()
            } else {
                raw_call_id.to_string()
            };
            // Codex App injected standalone synthetic events (cross-thread
            // messages from send_message_to_thread, heartbeats from
            // automation_update, etc.) have no preceding function_call and no
            // call_id. Projecting them as role=tool messages missing
            // tool_call_id permanently poisons the whole history of third-party
            // Chat routes (#98), so they become plain user messages. A result
            // whose call_id was lost in replay first pairs with the assistant
            // batch just flushed when that is unambiguous; every other
            // call-id-less output degrades the same way instead of failing the
            // whole request (field history shows the strict rule rejecting
            // otherwise usable sessions).
            if call_id.is_empty() {
                let namespace = item.get("namespace").and_then(Value::as_str).unwrap_or("");
                log::warn!(
                    "[Codex] Tool output replayed without call_id (type=function_call_output, namespace={namespace:?}); projecting it as a user message"
                );
                let output = match item.get("output") {
                    Some(Value::String(s)) => canonicalize_json_string_if_parseable(s),
                    Some(v) => canonical_json_string(v),
                    None => String::new(),
                };
                if !output.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": output
                    }));
                }
            } else {
                let output = if text_only_model {
                    let mut output = item.get("output").cloned().unwrap_or(Value::Null);
                    let output_was_string = output.is_string();
                    let mut discarded_media = Vec::new();
                    let replacement = json!({
                        "type": "text",
                        "text": TOOL_RESULT_MEDIA_OMITTED_MARKER
                    });
                    let replaced = strip_and_clamp_media_from_tool_value(
                        &mut output,
                        &mut discarded_media,
                        ToolMediaScope::AllSupported,
                        &replacement,
                        TOOL_RESULT_MEDIA_OMITTED_MARKER,
                    );
                    if replaced > 0 {
                        if output_was_string {
                            output.as_str().unwrap_or_default().to_string()
                        } else {
                            canonical_json_string(&output)
                        }
                    } else {
                        match item.get("output") {
                            Some(Value::String(s)) => canonicalize_json_string_if_parseable(s),
                            Some(v) => canonical_json_string(v),
                            None => String::new(),
                        }
                    }
                } else if let Some(media_plan) = item
                    .get("output")
                    .cloned()
                    .and_then(plan_chat_tool_output_media)
                {
                    queue_chat_tool_output_media(
                        &mut pending.media,
                        &call_id,
                        media_plan.media_parts,
                    );
                    media_plan.tool_content
                } else {
                    // Cache-sensitive no-media fallback: keep these expressions
                    // byte-for-byte equivalent to the pre-fix conversion.
                    match item.get("output") {
                        Some(Value::String(s)) => canonicalize_json_string_if_parseable(s),
                        Some(v) => canonical_json_string(v),
                        None => String::new(),
                    }
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output
                }));
            }
        }
        Some("custom_tool_call_output") | Some("tool_search_output") => {
            flush_pending_tool_calls(
                messages,
                &mut pending.tool_calls,
                &mut pending.assistant_content,
                &mut pending.media,
                &mut pending.reasoning,
                &mut pending.last_assistant_index,
            );
            let raw_call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            let call_id: String = if raw_call_id.is_empty() {
                adopt_adjacent_chat_tool_call_id(messages).unwrap_or_default()
            } else {
                raw_call_id.to_string()
            };
            if call_id.is_empty() {
                // Codex replays some search results without a call_id; the
                // loaded tools are already registered from the same input, so
                // keep the event visible as a user message instead of pushing
                // a role=tool message that can never pair.
                messages.push(json!({
                    "role": "user",
                    "content": canonical_json_string(item)
                }));
                return Ok(());
            }
            let mut transformed_item = item.clone();
            let replacement_text = if text_only_model {
                TOOL_RESULT_MEDIA_OMITTED_MARKER
            } else {
                TOOL_RESULT_MEDIA_MOVED_MARKER
            };
            let replacement_block = json!({
                "type": "text",
                "text": replacement_text
            });
            let mut media_parts = Vec::new();
            let replaced = transformed_item
                .get_mut("output")
                .map(|output| {
                    strip_and_clamp_media_from_tool_value(
                        output,
                        &mut media_parts,
                        ToolMediaScope::AllSupported,
                        &replacement_block,
                        replacement_text,
                    )
                })
                .unwrap_or(0);
            let output = if replaced > 0 {
                if !text_only_model {
                    queue_chat_tool_output_media(&mut pending.media, &call_id, media_parts);
                }
                canonical_json_string(&transformed_item)
            } else {
                // Preserve the legacy whole-item representation exactly.
                canonical_json_string(item)
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            }));
        }
        Some("reasoning") => {
            // reasoning 一律先进入 pending_reasoning，前向附挂到其后的
            // message / function_call（后者经 flush_pending_tool_calls 消费）。
            // 此前这里在 pending_tool_calls 为空时直接回溯附挂到上一条 assistant，
            // 会把新一轮的思考错拼进旧消息，导致紧跟的纯文本 assistant 丢失
            // reasoning_content，思考型模型（kimi 等）多轮对话因此中途"断片"。
            // 真正的尾部剩余由 input 结束时的收尾逻辑、或回合边界消息（user 等）
            // 到达时回溯附挂，见 attach_pending_reasoning_to_previous_assistant。
            append_pending_reasoning(&mut pending.reasoning, responses_reasoning_item_text(item));
        }
        // Responses Lite carries dynamically available tools as a structural
        // input item. Its `role=developer` describes ownership, not a Chat
        // message, and the item intentionally has no `content` field.
        Some("additional_tools") => {}
        Some("input_text" | "input_image" | "input_file" | "input_audio") => {
            flush_pending_tool_calls(
                messages,
                &mut pending.tool_calls,
                &mut pending.assistant_content,
                &mut pending.media,
                &mut pending.reasoning,
                &mut pending.last_assistant_index,
            );
            // `flush_pending_tool_calls` intentionally returns early when
            // there is no new assistant batch. A previous tool result may
            // still have media waiting, so flush it before this new message.
            flush_pending_chat_tool_media(messages, &mut pending.media);
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .map(responses_role_to_chat_role)
                .unwrap_or("user");
            let message = json!({
                "role": role,
                "content": responses_content_to_chat_content(
                    role,
                    &Value::Array(vec![item.clone()]),
                    text_only_model
                )
            });
            if role == "assistant" {
                let mut message = message;
                attach_pending_reasoning_to_assistant(&mut message, &mut pending.reasoning);
                update_last_assistant_index(messages, &message, &mut pending.last_assistant_index);
                messages.push(message);
                return Ok(());
            } else {
                // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接
                // 丢弃，优先回溯附挂到上一条 assistant；其已有 reasoning_content 时
                // 追加尾部 reasoning。reasoning 不允许跨 user 回合泄漏到之后的
                // assistant 消息；无上一条 assistant 可附挂时自然丢弃（等同原行为）。
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    pending.last_assistant_index,
                    &mut pending.reasoning,
                );
            }
            update_last_assistant_index(messages, &message, &mut pending.last_assistant_index);
            messages.push(message);
        }
        Some("message") | None => {
            if item.get("role").is_some() || item.get("content").is_some() {
                // Codex interleaves assistant progress text between a
                // function_call and its output. Flushing the pending calls here
                // would leave them unanswered when the next assistant item
                // arrives ("missing outputs for <id>"), so fold the text into
                // the pending batch; the outputs close the turn.
                if item.get("role").and_then(Value::as_str) == Some("assistant")
                    && !pending.tool_calls.is_empty()
                {
                    let content = responses_content_to_chat_content(
                        "assistant",
                        item.get("content").unwrap_or(&Value::Null),
                        text_only_model,
                    );
                    merge_pending_assistant_text(&mut pending.assistant_content, content);
                    return Ok(());
                }
                flush_pending_tool_calls(
                    messages,
                    &mut pending.tool_calls,
                    &mut pending.assistant_content,
                    &mut pending.media,
                    &mut pending.reasoning,
                    &mut pending.last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, &mut pending.media);
                let message = responses_message_item_to_chat_message(
                    item,
                    &mut pending.reasoning,
                    text_only_model,
                    messages,
                    pending.last_assistant_index,
                );
                update_last_assistant_index(messages, &message, &mut pending.last_assistant_index);
                messages.push(message);
            }
        }
        Some("compaction") => {
            flush_pending_tool_calls(
                messages,
                &mut pending.tool_calls,
                &mut pending.assistant_content,
                &mut pending.media,
                &mut pending.reasoning,
                &mut pending.last_assistant_index,
            );
            flush_pending_chat_tool_media(messages, &mut pending.media);

            let summary = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .and_then(codex_compaction_summary_from_envelope)
                .unwrap_or_else(|| {
                    "Earlier conversation was compacted, but its details are not readable by this provider."
                        .to_string()
                });
            messages.push(json!({
                "role": "system",
                "content": format!("Earlier conversation was compacted. Summary:\n{summary}")
            }));
        }
        _ => {
            if item.get("role").is_some() || item.get("content").is_some() {
                flush_pending_tool_calls(
                    messages,
                    &mut pending.tool_calls,
                    &mut pending.assistant_content,
                    &mut pending.media,
                    &mut pending.reasoning,
                    &mut pending.last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, &mut pending.media);
                let message = responses_message_item_to_chat_message(
                    item,
                    &mut pending.reasoning,
                    text_only_model,
                    messages,
                    pending.last_assistant_index,
                );
                update_last_assistant_index(messages, &message, &mut pending.last_assistant_index);
                messages.push(message);
            }
        }
    }

    Ok(())
}

/// Flatten assistant content parts to text so two interleaved commentary
/// messages can merge into one assistant turn without losing the words.
fn assistant_content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn merge_pending_assistant_text(pending: &mut Option<Value>, incoming: Value) {
    let next = assistant_content_text(&incoming);
    let combined = match pending.take() {
        Some(previous) => {
            let previous = assistant_content_text(&previous);
            if previous.is_empty() {
                next
            } else if next.is_empty() {
                previous
            } else {
                format!("{previous}\n{next}")
            }
        }
        None => next,
    };
    *pending = Some(Value::String(combined));
}

fn flush_pending_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_content: &mut Option<Value>,
    pending_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    // Media from the preceding tool-result batch must be presented before a
    // new assistant tool-call turn. Consecutive outputs do not enter here
    // because `pending_tool_calls` is empty after the first output.
    flush_pending_chat_tool_media(messages, pending_media);

    // A Responses turn may emit a commentary `message` item followed by one
    // or more tool-call items. Chat Completions represents that as one
    // assistant message containing both `content` and `tool_calls`. Keeping
    // the items as two consecutive assistant messages teaches chat models
    // that a text-only progress update is a complete turn, so they can stop
    // before emitting the tool call on the next sample.
    if let Some(previous) = messages.last_mut().filter(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message.get("tool_calls").is_none()
    }) {
        if let Some(previous_obj) = previous.as_object_mut() {
            previous_obj.insert(
                "tool_calls".to_string(),
                Value::Array(std::mem::take(pending_tool_calls)),
            );
            attach_unique_pending_reasoning_to_assistant(previous, pending_reasoning);
            *last_assistant_index = Some(messages.len() - 1);
            return;
        }
    }

    let mut message = json!({
        "role": "assistant",
        "content": pending_content.take().unwrap_or(Value::Null),
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    *last_assistant_index = Some(messages.len());
    messages.push(message);
}

fn responses_message_item_to_chat_message(
    item: &Value,
    pending_reasoning: &mut Option<String>,
    text_only_model: bool,
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
) -> Value {
    let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let chat_role = responses_role_to_chat_role(role);
    let mut content = item
        .get("content")
        .map(|value| responses_content_to_chat_content(chat_role, value, text_only_model))
        .unwrap_or(Value::Null);
    if chat_role != "assistant" && content.is_null() {
        content = Value::String(String::new());
    }

    let mut message = json!({
        "role": chat_role,
        "content": content
    });

    if chat_role == "assistant" {
        append_pending_reasoning(pending_reasoning, responses_message_reasoning_text(item));
        attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    } else {
        // 非 assistant 的回合边界消息（user 等）：pending reasoning 不再直接丢弃，
        // 回溯附挂到上一条 assistant；其已有 reasoning_content 时追加尾部
        // reasoning，同时防止 reasoning 跨 user 回合泄漏到之后的 assistant 消息。
        attach_pending_reasoning_to_previous_assistant(
            messages,
            last_assistant_index,
            pending_reasoning,
        );
    }

    message
}

fn responses_role_to_chat_role(role: &str) -> &'static str {
    match role {
        "system" | "developer" => "system",
        "assistant" => "assistant",
        "tool" => "tool",
        "user" | "latest_reminder" => "user",
        _ => "user",
    }
}

fn update_last_assistant_index(
    messages: &[Value],
    message: &Value,
    last_assistant_index: &mut Option<usize>,
) {
    match message.get("role").and_then(|v| v.as_str()) {
        Some("assistant") => {
            *last_assistant_index = Some(messages.len());
        }
        Some("tool") => {}
        _ => {
            *last_assistant_index = None;
        }
    }
}

fn append_pending_reasoning(pending_reasoning: &mut Option<String>, reasoning: Option<String>) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn append_unique_pending_reasoning(
    pending_reasoning: &mut Option<String>,
    reasoning: Option<String>,
) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if existing.contains(reasoning) => {}
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn attach_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    if reasoning.trim().is_empty() {
        return;
    }

    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, &reasoning);
    }
}

fn attach_unique_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let already_present = obj
        .get("reasoning_content")
        .and_then(Value::as_str)
        .is_some_and(|existing| existing.contains(reasoning));
    if !already_present {
        append_reasoning_content(obj, reasoning);
    }
}

/// 在所有 input 处理完毕后，对仍缺 `reasoning_content` 的 assistant tool-call 消息补占位。
/// 必须作为管线末端的最终兜底执行：真实 reasoning 可能以尾随 `reasoning` item 的形式经
/// `attach_pending_reasoning_to_previous_assistant` 回填，过早注入占位会被
/// `append_reasoning_content` 追加而污染真实思考。
fn backfill_tool_call_reasoning_placeholders(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        let is_assistant_tool_call = message.get("role").and_then(|value| value.as_str())
            == Some("assistant")
            && message
                .get("tool_calls")
                .and_then(|value| value.as_array())
                .is_some_and(|calls| !calls.is_empty());
        if is_assistant_tool_call {
            ensure_tool_call_reasoning_content(message);
        }
    }
}

/// kimi/Moonshot、DeepSeek 等 thinking 模型要求每条带 `tool_calls` 的 assistant
/// 消息都必须携带非空 `reasoning_content`。跨轮历史恢复 miss（如代理重启丢失内存缓存、
/// call_id 歧义无法恢复、上游某轮未产出思考）时，这里补一个占位，避免上游返回
/// `reasoning_content is missing in assistant tool call message`。
/// 与 `transform::anthropic_to_openai_with_reasoning_content` 的占位行为保持对称。
fn ensure_tool_call_reasoning_content(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let has_reasoning = obj
        .get("reasoning_content")
        .and_then(|value| value.as_str())
        .is_some_and(|text| !text.trim().is_empty());
    if !has_reasoning {
        obj.insert(
            "reasoning_content".to_string(),
            Value::String("tool call".to_string()),
        );
    }
}

/// 将仍未消费的 pending reasoning 回溯附挂到上一条 assistant 消息。
///
/// 只允许两种「真正的尾部」场景调用：
/// 1. 整个 input 处理完毕后 pending_reasoning 仍有剩余——其后已没有任何可
///    前向附挂的 message / function_call；
/// 2. user 等回合边界消息到达时 pending_reasoning 非空——reasoning 不允许
///    跨 user 回合泄漏到之后的 assistant 消息，也不能直接丢弃可归属的思考。
///
/// 这里已经处于尾部/边界收尾点，不是普通 reasoning 的前向归属路径；
/// 若目标已有 reasoning_content，追加尾部 reasoning 以保留同一 assistant turn
/// 中同时出现的 embedded reasoning 与尾随 reasoning。无论是否附挂成功，
/// pending 都会被消费（拿走），绝不留到下一条 assistant。
fn attach_pending_reasoning_to_previous_assistant(
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }
    let Some(message) = last_assistant_index.and_then(|index| messages.get_mut(index)) else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return;
    }
    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, reasoning);
    }
}

fn responses_message_reasoning_text(item: &Value) -> Option<String> {
    responses_item_reasoning_text(item)
}

fn responses_item_reasoning_text(item: &Value) -> Option<String> {
    extract_reasoning_field_text(item)
}

fn codex_chat_model_is_text_only(model: &str) -> bool {
    let normalized = model
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();

    normalized == "gpt53codexspark"
        || normalized.starts_with("deepseekv4")
        || matches!(normalized.as_str(), "glm51" | "glm52" | "glm5turbo")
}

fn responses_reasoning_item_text(item: &Value) -> Option<String> {
    responses_reasoning_raw_content_text(item).or_else(|| extract_reasoning_summary_text(item))
}

fn responses_reasoning_raw_content_text(item: &Value) -> Option<String> {
    let parts = item.get("content")?.as_array()?;
    let text = parts
        .iter()
        .filter(|part| {
            matches!(
                part.get("type").and_then(|value| value.as_str()),
                Some("reasoning_text" | "text")
            )
        })
        .filter_map(|part| part.get("text").and_then(|value| value.as_str()))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

fn responses_content_to_chat_content(_role: &str, content: &Value, text_only_model: bool) -> Value {
    if content.is_null() || content.is_string() {
        return content.clone();
    }

    let Some(parts) = content.as_array() else {
        return content.clone();
    };

    let mut chat_parts: Vec<Value> = Vec::new();
    let mut has_non_text_part = false;

    for part in parts {
        let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match part_type {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "refusal" => {
                if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "input_image" => {
                // 文本模型不能接收 Chat Completions 的 image_url 块；保留可读占位，
                // 避免 DeepSeek V4 这类上游在反序列化 messages 时直接返回 HTTP 400。
                if text_only_model {
                    chat_parts.push(json!({
                        "type": "text",
                        "text": "[image omitted: current model accepts text-only input]"
                    }));
                    continue;
                }
                if let Some(image_url) = part.get("image_url") {
                    let mut image_url = if let Some(object) = image_url.as_object() {
                        object.clone()
                    } else {
                        let mut object = serde_json::Map::new();
                        object.insert(
                            "url".to_string(),
                            json!(image_url.as_str().unwrap_or_default()),
                        );
                        if let Some(detail) = part.get("detail") {
                            object.insert("detail".to_string(), detail.clone());
                        }
                        object
                    };
                    normalize_chat_image_detail(&mut image_url);
                    chat_parts.push(json!({
                        "type": "image_url",
                        "image_url": image_url
                    }));
                    has_non_text_part = true;
                }
            }
            "input_file" => {
                if text_only_model {
                    chat_parts.push(json!({
                        "type": "text",
                        "text": "[file omitted: current model accepts text-only input]"
                    }));
                } else if let Some(file) = responses_input_file_to_chat_file(part) {
                    chat_parts.push(json!({
                        "type": "file",
                        "file": file
                    }));
                    has_non_text_part = true;
                } else {
                    chat_parts.push(json!({
                        "type": "text",
                        "text": "[file omitted: unsupported file URL]"
                    }));
                }
            }
            "input_audio" => {
                if text_only_model {
                    chat_parts.push(json!({
                        "type": "text",
                        "text": "[audio omitted: current model accepts text-only input]"
                    }));
                    continue;
                }
                let input_audio = chat_audio_from_input_audio(part);
                if let Some(input_audio) = input_audio {
                    chat_parts.push(json!({
                        "type": "input_audio",
                        "input_audio": input_audio
                    }));
                    has_non_text_part = true;
                } else {
                    chat_parts.push(json!({
                        "type": "text",
                        "text": "[audio omitted: unsupported audio URL]"
                    }));
                }
            }
            _ => {}
        }
    }

    if !has_non_text_part {
        return Value::String(
            chat_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    Value::Array(chat_parts)
}

fn responses_input_file_to_chat_file(part: &Value) -> Option<Value> {
    chat_file_from_input_file(part)
}

fn collect_additional_tools(value: &Value, context: &mut CodexToolContext) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_additional_tools(item, context);
            }
        }
        Value::Object(obj) => {
            if obj.get("type").and_then(Value::as_str) == Some("additional_tools") {
                if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
                    for tool in tools {
                        context.add_response_tool(tool);
                    }
                }
            }
            for child in obj.values() {
                collect_additional_tools(child, context);
            }
        }
        _ => {}
    }
}

fn collect_tool_search_output_tools(value: &Value, context: &mut CodexToolContext) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_tool_search_output_tools(item, context);
            }
        }
        Value::Object(obj) => {
            if obj.get("type").and_then(|v| v.as_str()) == Some("tool_search_output") {
                if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
                    for tool in tools {
                        context.add_response_tool(tool);
                    }
                }
            }
            for value in obj.values() {
                collect_tool_search_output_tools(value, context);
            }
        }
        _ => {}
    }
}

pub(crate) fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    let full_name = format!("{namespace}__{name}");
    if full_name.len() <= CHAT_TOOL_NAME_MAX_LEN {
        return full_name;
    }

    let hash = short_sha256_hex(full_name.as_bytes());
    let suffix = format!("__{hash}");
    let prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let mut prefix = String::new();
    for ch in full_name.chars() {
        if prefix.len() + ch.len_utf8() > prefix_len {
            break;
        }
        prefix.push(ch);
    }
    format!("{prefix}{suffix}")
}

fn responses_tool_name(tool: &Value) -> Option<String> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn responses_custom_tool_description(tool: &Value) -> String {
    let mut description = String::new();
    description.push_str(CUSTOM_TOOL_PRESERVED_METADATA_HEADING);
    description.push_str("\n```json\n");
    description.push_str(&serialize_tool_definition_for_description(tool));
    description.push_str("\n```");
    description
}

fn serialize_tool_definition_for_description(tool: &Value) -> String {
    // Keep the embedded definition compact to reduce tool-description token
    // overhead for chat-only upstreams, while remaining stable across map
    // storage order.
    canonical_json_string(tool)
}

/// Normalize a function's `parameters` JSON Schema so `type` is always `"object"`.
///
/// Some Responses tools carry `parameters: null` or `parameters: {"type": null}`,
/// but OpenAI Chat Completions strictly requires `{"type": "object", "properties": {...}}`.
fn normalize_function_parameters(params: Option<&Value>) -> Value {
    let mut params = match params {
        Some(Value::Object(obj)) => Value::Object(obj.clone()),
        _ => json!({"type": "object", "properties": {}}),
    };
    if let Some(obj) = params.as_object_mut() {
        match obj.get("type").and_then(|v| v.as_str()) {
            Some("object") => {}
            _ => {
                obj.insert("type".to_string(), json!("object"));
            }
        }
    }
    params
}

fn responses_function_tool_to_chat_tool(tool: &Value, chat_name: &str) -> Option<Value> {
    if tool.get("type").and_then(|v| v.as_str()) != Some("function") {
        return None;
    }

    if let Some(function) = tool.get("function") {
        let mut chat_tool = json!({
            "type": "function",
            "function": function.clone()
        });
        if let Some(obj) = chat_tool
            .get_mut("function")
            .and_then(|value| value.as_object_mut())
        {
            // Ensure parameters.type is "object" for strict OpenAI-compatible providers
            let parameters = normalize_function_parameters(obj.get("parameters"));
            obj.insert("parameters".to_string(), parameters);

            obj.insert("name".to_string(), json!(chat_name));
            if let Some(strict) = tool.get("strict").cloned() {
                obj.entry("strict".to_string()).or_insert(strict);
            }
        }
        return Some(chat_tool);
    }

    let mut function = json!({
        "name": chat_name,
        "parameters": normalize_function_parameters(tool.get("parameters"))
    });
    if let Some(description) = tool.get("description").filter(|value| !value.is_null()) {
        function["description"] = description.clone();
    }
    if let Some(strict) = tool.get("strict") {
        function["strict"] = strict.clone();
    }

    Some(json!({
        "type": "function",
        "function": function
    }))
}

fn responses_function_call_to_chat_tool_call(
    item: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let namespace = item.get("namespace").and_then(|v| v.as_str());
    let chat_name = tool_context.chat_name_for_response_function(name, namespace);
    let arguments = canonicalize_tool_arguments(item.get("arguments"));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": chat_name,
            "arguments": arguments
        }
    })
}

fn responses_custom_tool_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let input = item.get("input").cloned().unwrap_or_else(|| json!(""));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": canonical_json_string(&json!({ CUSTOM_TOOL_INPUT_FIELD: input }))
        }
    })
}

fn responses_tool_search_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let arguments = item
        .get("arguments")
        .map(canonical_json_string)
        .unwrap_or_else(|| "{}".to_string());

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": TOOL_SEARCH_PROXY_NAME,
            "arguments": arguments
        }
    })
}

fn responses_tool_choice_to_chat(tool_choice: &Value, tool_context: &CodexToolContext) -> Value {
    match tool_choice {
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("function") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let namespace = obj.get("namespace").and_then(|v| v.as_str());
            let chat_name = tool_context.chat_name_for_response_function(name, namespace);
            json!({
                "type": "function",
                "function": {
                    "name": chat_name
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("tool_search") => {
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("web_search") => {
            json!({
                "type": "function",
                "function": {
                    "name": web_search::WEB_SEARCH_FUNCTION_NAME
                }
            })
        }
        Value::Object(obj)
            if obj.get("type").and_then(|v| v.as_str()) == Some("image_generation") =>
        {
            json!({
                "type": "function",
                "function": {
                    "name": IMAGE_GENERATION_FUNCTION_NAME
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("custom") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            json!({
                "type": "function",
                "function": {
                    "name": name
                }
            })
        }
        _ => tool_choice.clone(),
    }
}

/// Convert a non-streaming Chat Completions response into a Responses response.
#[allow(dead_code)]
pub fn chat_completion_to_response(body: Value) -> Result<Value, ProxyError> {
    chat_completion_to_response_with_context(body, &CodexToolContext::default())
}

/// Convert a non-streaming Chat Completions response into a Responses response,
/// restoring Codex-specific tool names using the original Responses request.
pub(crate) fn chat_completion_to_response_with_context(
    body: Value,
    tool_context: &CodexToolContext,
) -> Result<Value, ProxyError> {
    chat_completion_to_response_with_context_and_projection(
        body,
        tool_context,
        ReasoningProjection::ReasoningSummary,
    )
}

/// Convert a non-streaming Chat Completions response into a Responses response
/// with an explicit detected reasoning shape.
pub(crate) fn chat_completion_to_response_with_context_and_projection(
    body: Value,
    tool_context: &CodexToolContext,
    reasoning_projection: ReasoningProjection,
) -> Result<Value, ProxyError> {
    let choices = body
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ProxyError::TransformError("No choices in chat response".to_string()))?;
    let choice = choices
        .first()
        .ok_or_else(|| ProxyError::TransformError("Empty choices in chat response".to_string()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| ProxyError::TransformError("No message in chat choice".to_string()))?;

    let response_id = response_id_from_chat_id(body.get("id").and_then(|v| v.as_str()));
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let created_at = body.get("created").and_then(|v| v.as_u64()).unwrap_or(0);
    let finish_reason = choice.get("finish_reason").and_then(|v| v.as_str());

    let mut normalized_message = message.clone();
    if is_mimo_v26_chat_model(model) {
        let normalize_function = |function: &mut Value| {
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                let name = function.get("name").and_then(Value::as_str).unwrap_or("");
                if let Some(normalized) =
                    normalize_mimo_raw_patch_arguments(model, name, arguments, tool_context)
                {
                    function["arguments"] = json!(normalized);
                }
            }
        };
        if let Some(calls) = normalized_message
            .get_mut("tool_calls")
            .and_then(Value::as_array_mut)
        {
            for call in calls {
                if let Some(function) = call.get_mut("function") {
                    normalize_function(function);
                }
            }
        }
        if let Some(function) = normalized_message.get_mut("function_call") {
            normalize_function(function);
        }
    }
    let message = &normalized_message;
    let reasoning = chat_reasoning_text(message);
    let mut output = Vec::new();
    if let Some(reasoning_item) = chat_reasoning_to_response_output_item(
        reasoning.as_deref(),
        &response_id,
        reasoning_projection,
    ) {
        output.push(reasoning_item);
    }
    let message_item = chat_message_to_response_output_item(message, &response_id);
    let has_final_message = message_item.is_some();
    if let Some(message_item) = message_item {
        output.push(message_item);
    }
    let tool_calls = chat_tool_calls_to_response_output_items(
        message,
        reasoning.as_deref(),
        tool_context,
        model,
        finish_reason,
    );
    let terminal = classify_chat_terminal(
        finish_reason,
        ChatTerminalEvidence {
            has_final_message,
            valid_tool_calls: tool_calls.items.len(),
            dropped_tool_calls: tool_calls.dropped,
        },
    );
    if let TerminalDisposition::Failed { code, message } = &terminal {
        return Err(ProxyError::TransformError(format!("[{code}] {message}")));
    }
    output.extend(tool_calls.items);
    if output
        .iter()
        .all(|item| item.get("type").and_then(|v| v.as_str()) == Some("reasoning"))
        && finish_reason == Some("length")
    {
        output.push(empty_assistant_message_output_item(&response_id));
    }

    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": terminal.status(),
        "model": model,
        "output": output,
        "usage": chat_usage_to_responses_usage(body.get("usage"))
    });

    if let TerminalDisposition::Incomplete { reason } = terminal {
        response["incomplete_details"] = json!({ "reason": reason });
    }

    Ok(response)
}

fn chat_reasoning_to_response_output_item(
    reasoning: Option<&str>,
    response_id: &str,
    reasoning_projection: ReasoningProjection,
) -> Option<Value> {
    let reasoning = reasoning?;
    if reasoning.is_empty() {
        return None;
    }

    match reasoning_projection {
        ReasoningProjection::RawReasoningText => Some(json!({
            "id": format!("rs_{response_id}"),
            "type": "reasoning",
            "summary": [],
            "content": [{
                "type": "reasoning_text",
                "text": reasoning
            }]
        })),
        ReasoningProjection::ReasoningSummary => Some(json!({
            "id": format!("rs_{response_id}"),
            "type": "reasoning",
            "summary": [{
                "type": "summary_text",
                "text": reasoning
            }]
        })),
        ReasoningProjection::None => None,
    }
}

fn chat_reasoning_text(message: &Value) -> Option<String> {
    if let Some(reasoning) = extract_reasoning_field_text(message) {
        return Some(reasoning);
    }

    if let Some(content) = message.get("content").and_then(|v| v.as_str()) {
        if let Some((reasoning, _answer)) = split_leading_think_block(content) {
            if !reasoning.is_empty() {
                return Some(reasoning);
            }
        }
    }

    None
}

fn chat_message_to_response_output_item(message: &Value, response_id: &str) -> Option<Value> {
    let mut content = Vec::new();

    if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
        let text = split_leading_think_block(text)
            .map(|(_reasoning, answer)| answer)
            .unwrap_or_else(|| text.to_string());
        if !text.is_empty() {
            content.push(json!({
                "type": "output_text",
                "text": text,
                "annotations": []
            }));
        }
    } else if let Some(parts) = message.get("content").and_then(|v| v.as_array()) {
        for part in parts {
            let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match part_type {
                "text" | "output_text" => {
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "output_text",
                                "text": text,
                                "annotations": []
                            }));
                        }
                    }
                }
                "refusal" => {
                    if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "refusal",
                                "refusal": text
                            }));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(refusal) = message.get("refusal").and_then(|v| v.as_str()) {
        if !refusal.is_empty() {
            content.push(json!({
                "type": "refusal",
                "refusal": refusal
            }));
        }
    }

    if content.is_empty() {
        return None;
    }

    Some(json!({
        "id": response_message_item_id(response_id),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": content
    }))
}

fn empty_assistant_message_output_item(response_id: &str) -> Value {
    json!({
        "id": response_message_item_id(response_id),
        "type": "message",
        "status": "incomplete",
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": "",
            "annotations": []
        }]
    })
}

struct ChatToolCallItems {
    items: Vec<Value>,
    dropped: usize,
}

fn chat_tool_calls_to_response_output_items(
    message: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
    model: &str,
    finish_reason: Option<&str>,
) -> ChatToolCallItems {
    let mut output = Vec::new();
    let mut dropped = 0usize;

    if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (index, tool_call) in tool_calls.iter().enumerate() {
            // Skip tool calls with missing function names (defensive: some models
            // may generate tool calls without providing a valid name)
            let function = tool_call.get("function").unwrap_or(&Value::Null);
            let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
            // 纯空白名同样对应不到任何已发布工具，与空名同等对待。
            let arguments = function.get("arguments");
            if !chat_tool_arguments_are_complete(arguments)
                && delegate_mimo_function_validation(model, name, finish_reason, tool_context)
            {
                if let Some(arguments) = arguments.and_then(Value::as_str) {
                    let call_id = tool_call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{index}"));
                    let item_id =
                        response_tool_call_item_id_from_chat_name(&call_id, name, tool_context);
                    output.push(response_tool_call_item_from_chat_name(
                        &item_id,
                        "completed",
                        &call_id,
                        name,
                        arguments,
                        reasoning,
                        tool_context,
                    ));
                    continue;
                }
            }
            if name.trim().is_empty() || !chat_tool_arguments_are_complete(arguments) {
                dropped += 1;
                // 只记结构信息，不记 arguments 内容（可能包含用户代码）。
                let call_id_empty = tool_call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .is_none_or(str::is_empty);
                let args_bytes = arguments
                    .and_then(|v| v.as_str())
                    .map(str::len)
                    .unwrap_or(0);
                log::warn!(
                    "[Codex] dropped tool call: index={index} call_id_empty={call_id_empty} \
                     args_bytes={args_bytes} tools_total={}",
                    tool_calls.len()
                );
                continue;
            }
            output.push(chat_tool_call_to_response_item(
                tool_call,
                index,
                reasoning,
                tool_context,
            ));
        }
    } else if let Some(function_call) = message
        .get("function_call")
        .filter(|value| value.is_object())
    {
        match chat_legacy_function_call_to_response_item(
            function_call,
            reasoning,
            tool_context,
            model,
            finish_reason,
        ) {
            Some(item) => output.push(item),
            None => dropped += 1,
        }
    }

    ChatToolCallItems {
        items: output,
        dropped,
    }
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let function = tool_call.get("function").unwrap_or(&Value::Null);
    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = canonicalize_tool_arguments(function.get("arguments"));

    let item_id = response_tool_call_item_id_from_chat_name(&call_id, name, tool_context);
    response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        &call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    )
}

fn chat_legacy_function_call_to_response_item(
    function_call: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
    model: &str,
    finish_reason: Option<&str>,
) -> Option<Value> {
    let call_id = function_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("call_0");
    let name = function_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Skip legacy function calls with missing names (defensive: some models
    // may generate function_call without providing a valid name)。
    // 纯空白名同样对应不到任何已发布工具，与空名同等对待。
    let arguments = function_call.get("arguments");
    if !chat_tool_arguments_are_complete(arguments)
        && delegate_mimo_function_validation(model, name, finish_reason, tool_context)
    {
        if let Some(arguments) = arguments.and_then(Value::as_str) {
            let item_id = response_tool_call_item_id_from_chat_name(call_id, name, tool_context);
            return Some(response_tool_call_item_from_chat_name(
                &item_id,
                "completed",
                call_id,
                name,
                arguments,
                reasoning,
                tool_context,
            ));
        }
    }
    if name.trim().is_empty() || !chat_tool_arguments_are_complete(arguments) {
        // 只记结构信息，不记 arguments 内容（可能包含用户代码）。
        let args_bytes = arguments
            .and_then(|v| v.as_str())
            .map(str::len)
            .unwrap_or(0);
        log::warn!(
            "[Codex] dropped legacy function_call: call_id={call_id} args_bytes={args_bytes}"
        );
        return None;
    }

    let arguments = canonicalize_tool_arguments(function_call.get("arguments"));

    let item_id = response_tool_call_item_id_from_chat_name(call_id, name, tool_context);
    Some(response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    ))
}

pub(crate) fn response_tool_call_item_id_from_chat_name(
    call_id: &str,
    chat_name: &str,
    tool_context: &CodexToolContext,
) -> String {
    if tool_context.is_custom_tool_chat_name(chat_name) {
        format!("ctc_{call_id}")
    } else {
        format!("fc_{call_id}")
    }
}

pub(crate) fn response_tool_call_item_from_chat_name(
    item_id: &str,
    status: &str,
    call_id: &str,
    chat_name: &str,
    arguments: &str,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    match tool_context.lookup_chat_name(chat_name) {
        Some(spec) if spec.kind == CodexToolKind::ToolSearch => {
            response_tool_search_call_item(call_id, status, arguments, reasoning)
        }
        Some(spec) if spec.kind == CodexToolKind::Custom => response_custom_tool_call_item(
            item_id, status, call_id, &spec.name, arguments, reasoning,
        ),
        Some(spec) if spec.kind == CodexToolKind::HostedWebSearch => {
            response_function_call_item(item_id, status, call_id, &spec.name, arguments, reasoning)
        }
        Some(spec) if spec.kind == CodexToolKind::HostedImageGeneration => {
            response_function_call_item(item_id, status, call_id, &spec.name, arguments, reasoning)
        }
        Some(spec) => response_function_call_item_with_namespace(
            item_id,
            status,
            call_id,
            &spec.name,
            spec.namespace.as_deref(),
            arguments,
            reasoning,
        ),
        None => {
            response_function_call_item(item_id, status, call_id, chat_name, arguments, reasoning)
        }
    }
}

fn response_tool_search_call_item(
    call_id: &str,
    status: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let parsed_arguments = parse_tool_arguments_object(arguments);
    let mut item = json!({
        "type": "tool_search_call",
        "call_id": call_id,
        "status": status,
        "execution": "client",
        "arguments": parsed_arguments
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn response_custom_tool_call_item(
    item_id: &str,
    status: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let input = custom_tool_input_from_chat_arguments(arguments);
    let mut item = json!({
        "id": item_id,
        "type": "custom_tool_call",
        "status": status,
        "call_id": call_id,
        "name": name,
        "input": input
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn parse_tool_arguments_object(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({ "query": arguments }))
}

pub(crate) fn custom_tool_input_from_chat_arguments(arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(obj)) => obj
            .get(CUSTOM_TOOL_INPUT_FIELD)
            .and_then(|value| value.as_str())
            .unwrap_or(arguments)
            .to_string(),
        _ => arguments.to_string(),
    }
}

pub(crate) fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage.filter(|value| value.is_object() && !value.is_null()) else {
        return json!({
            "input_tokens": 0,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": 0,
            "total_tokens": 0,
            "output_tokens_details": { "reasoning_tokens": 0 }
        });
    };

    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(input_tokens + output_tokens);

    let mut result = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens
    });

    let direct_cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cached = direct_cache_read
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    if cached > 0 || cache_write > 0 {
        result["input_tokens_details"] = json!({
            "cached_tokens": cached,
            "cache_write_tokens": cache_write
        });
    } else {
        result["input_tokens_details"] = json!({ "cached_tokens": 0 });
    }

    if let Some(details) = usage
        .get("completion_tokens_details")
        .filter(|v| v.is_object())
    {
        let mut details = details.clone();
        if details.get("reasoning_tokens").is_none() {
            details["reasoning_tokens"] = json!(0);
        }
        result["output_tokens_details"] = details;
    } else {
        result["output_tokens_details"] = json!({ "reasoning_tokens": 0 });
    }

    if let Some(cache_read) = direct_cache_read {
        result["cache_read_input_tokens"] = json!(cache_read);
    }
    if cache_write > 0 {
        result["cache_creation_input_tokens"] = json!(cache_write);
    }

    result
}

pub(crate) fn response_id_from_chat_id(id: Option<&str>) -> String {
    let id = id.unwrap_or("ccswitch");
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

/// 把 Chat Completions 上游的错误体规整成 OpenAI Responses API 风格的错误对象。
///
/// 兼容三类输入：
/// 1. 标准 OpenAI 形式 `{"error": {"message": "...", "type": "...", "code": ...}}`
/// 2. MiniMax 等非标形式（如 `{"base_resp": {"status_code": 2013, "status_msg": "..."}}`）
/// 3. 顶层只有 `message` / `detail` / 裸字符串的最小错误
///
/// 输出统一为 `{"error": {"message", "type", "code", "param"}}`，与 OpenAI Responses
/// API 错误响应一致；Codex 客户端的错误处理只识别这个形状。
pub fn chat_error_to_response_error(body: Option<&Value>) -> Value {
    let Some(value) = body else {
        return json!({
            "error": {
                "message": "Upstream returned an empty error response",
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    };

    if let Some(text) = value.as_str() {
        return json!({
            "error": {
                "message": text,
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    }

    let source = value.get("error").unwrap_or(value);

    let message = source
        .get("message")
        .or_else(|| source.get("detail"))
        .or_else(|| source.get("status_msg"))
        .or_else(|| source.pointer("/base_resp/status_msg"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| source.as_str().map(ToString::to_string))
        .unwrap_or_else(|| {
            // 没法从字段提取出文本，就把整个 JSON 序列化回去，方便用户排查。
            serde_json::to_string(source).unwrap_or_else(|_| "Upstream error".to_string())
        });

    let error_type = source
        .get("type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| "upstream_error".to_string());

    let code = source
        .get("code")
        .cloned()
        .or_else(|| source.pointer("/base_resp/status_code").cloned())
        .unwrap_or(serde_json::Value::Null);

    let param = source
        .get("param")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": code,
            "param": param,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_compatibility::ReasoningProjection;

    fn projected_chat_response(projection: ReasoningProjection) -> Value {
        chat_completion_to_response_with_context_and_projection(
            json!({
                "id": "chatcmpl_projection",
                "model": "qwen3.8",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Inspect the route.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &CodexToolContext::default(),
            projection,
        )
        .unwrap()
    }

    #[test]
    fn non_streaming_raw_projection_uses_reasoning_text_content() {
        let response = projected_chat_response(ReasoningProjection::RawReasoningText);
        assert_eq!(
            response["output"][0]["content"][0]["type"],
            "reasoning_text"
        );
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "Inspect the route."
        );
        assert_eq!(response["output"][0]["summary"], json!([]));
        assert_eq!(
            response["output"][1]["content"][0]["text"],
            "Visible answer."
        );
    }

    #[test]
    fn non_streaming_summary_projection_keeps_summary_shape() {
        let response = projected_chat_response(ReasoningProjection::ReasoningSummary);
        assert_eq!(response["output"][0]["summary"][0]["type"], "summary_text");
        assert_eq!(
            response["output"][0]["summary"][0]["text"],
            "Inspect the route."
        );
        assert!(response["output"][0].get("content").is_none());
    }

    #[test]
    fn non_streaming_no_projection_omits_reasoning_and_keeps_visible_answer() {
        let response = projected_chat_response(ReasoningProjection::None);
        assert_eq!(response["output"].as_array().unwrap().len(), 1);
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "Visible answer."
        );
    }

    #[test]
    fn capability_effort_mapping_narrow_display_wide_remap() {
        let mode = "capability|low,high,max|low=low,medium=high,high=high,xhigh=high,max=max";
        // 映射档位兜底：medium/xhigh 命中 effort_map 映射，转发到上游 high
        assert_eq!(
            map_capability_reasoning_effort("medium", mode).unwrap(),
            "high"
        );
        assert_eq!(
            map_capability_reasoning_effort("xhigh", mode).unwrap(),
            "high"
        );
        // 真实档位 identity 映射
        assert_eq!(map_capability_reasoning_effort("low", mode).unwrap(), "low");
        assert_eq!(map_capability_reasoning_effort("max", mode).unwrap(), "max");
        // Codex 新版显式关闭档位：不在正向阶梯也原样透传（官方 backend 实测接受）。
        assert_eq!(
            map_capability_reasoning_effort("disabled", mode).unwrap(),
            "disabled"
        );
        assert_eq!(map_capability_reasoning_effort("off", mode).unwrap(), "off");
        assert_eq!(
            map_capability_reasoning_effort("none", mode).unwrap(),
            "none"
        );
        // 未知档位：无映射且不在 allowed，仍 fail closed
        assert!(map_capability_reasoning_effort("foo", mode).is_err());
    }

    fn large_test_image_data_url() -> String {
        let bytes = b"CC_SWITCH_TOOL_MEDIA_SENTINEL".repeat(400);
        format!("data:image/png;base64,{}", STANDARD.encode(bytes))
    }

    fn message_roles(result: &Value) -> Vec<&str> {
        result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect()
    }

    fn test_function_call(call_id: &str) -> Value {
        json!({
            "type": "function_call",
            "call_id": call_id,
            "name": "view_image",
            "arguments": "{}"
        })
    }

    fn test_function_output(call_id: &str, output: Value) -> Value {
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        })
    }

    fn convert_test_input(items: Vec<Value>) -> Value {
        responses_to_chat_completions(json!({
            "model": "kimi-k3",
            "input": items
        }))
        .unwrap()
    }

    fn result_messages(result: &Value) -> &[Value] {
        result["messages"].as_array().unwrap()
    }

    #[test]
    fn responses_request_with_stream_injects_include_usage() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["stream"], true);
        assert_eq!(result["stream_options"]["include_usage"], true);
    }

    #[test]
    fn responses_request_without_stream_omits_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(result.get("stream_options").is_none());
    }

    #[test]
    fn responses_request_without_temperature_does_not_default_temperature() {
        // OpenAI-compatible 上游对 temperature 的约束不一致：OpenAI reasoning/GPT-5
        // 类模型可能拒绝该字段，Kimi coding 类模型又可能要求非 0 固定值。
        // 因此 Codex 缺省不带 temperature 时，转换层必须保持缺省，让上游或用户配置决定。
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("temperature").is_none(),
            "缺省 temperature 不能被自动补成 0 或其它值"
        );
    }

    #[test]
    fn responses_request_with_temperature_preserves_explicit_temperature() {
        // 用户或 provider override 显式给出的 temperature 代表有意的上游参数，
        // 转换层只负责忠实透传，不改写为自己的默认值。
        let input = json!({
            "model": "qwen3.5-coder",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "temperature": 0.6
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["temperature"], json!(0.6));
    }

    #[test]
    fn responses_request_merges_include_usage_into_existing_stream_options() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true,
            "stream_options": {"continuous_usage_stats": true}
        });

        let result = responses_to_chat_completions(input).unwrap();

        // 既补上 include_usage，又保留客户端原有的 stream_options 字段。
        assert_eq!(result["stream_options"]["include_usage"], true);
        assert_eq!(result["stream_options"]["continuous_usage_stats"], true);
    }

    #[test]
    fn responses_request_maps_input_file_content_parts() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this."},
                    {
                        "type": "input_file",
                        "file_id": "file_123",
                        "file_url": "https://example.com/spec.pdf",
                        "filename": "spec.pdf"
                    },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": "UklGRg==",
                            "format": "wav"
                        }
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "file");
        assert_eq!(content[1]["file"]["file_id"], "file_123");
        assert!(content[1]["file"].get("file_url").is_none());
        assert_eq!(content[1]["file"]["filename"], "spec.pdf");
        assert_eq!(content[2]["type"], "input_audio");
        assert_eq!(content[2]["input_audio"]["format"], "wav");
    }

    #[test]
    fn responses_request_does_not_emit_chat_file_for_url_only_input_file() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this URL file."},
                    {
                        "type": "input_file",
                        "file_url": "https://example.com/spec.pdf"
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["messages"][0]["content"],
            "Summarize this URL file.\n[file omitted: unsupported file URL]"
        );
    }

    #[test]
    fn responses_request_maps_top_level_input_file_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "input_file",
                    "file_id": "file_top",
                    "filename": "top.pdf"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(result["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "file");
        assert_eq!(content[0]["file"]["file_id"], "file_top");
        assert_eq!(content[0]["file"]["filename"], "top.pdf");
    }

    #[test]
    fn top_level_user_content_part_clears_pending_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"text": "stale reasoning"}]
                },
                {
                    "type": "input_text",
                    "text": "Please run the tool."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "lookup complete"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Please run the tool.");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["reasoning_content"], "tool call");
    }

    #[test]
    fn responses_request_to_chat_maps_messages_tools_and_limits() {
        let input = json!({
            "model": "gpt-5.4",
            "instructions": "You are concise.",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Weather?"},
                        {"type": "input_image", "image_url": "data:image/png;base64,abc"},
                        {"type": "input_text", "text": "Use Celsius."}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Tokyo\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Sunny"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"},
                "strict": true
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "max_output_tokens": 100,
            "reasoning": {"effort": "high"},
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["model"], "gpt-5.4");
        assert_eq!(result["messages"][0]["role"], "system");
        assert_eq!(result["messages"][1]["role"], "user");
        assert_eq!(result["messages"][1]["content"][0]["type"], "text");
        assert_eq!(result["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(result["messages"][1]["content"][2]["type"], "text");
        assert_eq!(result["messages"][1]["content"][2]["text"], "Use Celsius.");
        assert_eq!(result["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(result["messages"][3]["role"], "tool");
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(result["tools"][0]["function"]["strict"], true);
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
        assert_eq!(result["max_completion_tokens"], 100);
        assert!(result.get("max_tokens").is_none());
        // P2：通用 GPT reasoning fallback 已封闭。无 reasoning config 的简单转换
        // 不再按模型名猜测档位注入 reasoning_effort；GPT 模型统一经 resolver
        // 的 official 来源解析（请求路径始终携带 config，不会走到此分支）。
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_passes_openai_prompt_cache_options_when_capable() {
        let input = json!({
            "model": "gpt-5.5",
            "input": "hello",
            "prompt_cache_key": "codex-thread-1"
        });
        let cache_config = CodexCacheConfig {
            cache_mode: Some("openai_prompt_cache".to_string()),
            prompt_cache_retention: Some("24h".to_string()),
            ..CodexCacheConfig::default()
        };

        let result = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            input,
            None,
            None,
            Some(&cache_config),
        )
        .unwrap();

        assert_eq!(result["prompt_cache_key"], "codex-thread-1");
        assert_eq!(result["prompt_cache_retention"], "24h");
    }

    #[test]
    fn responses_request_to_chat_does_not_pass_cache_options_for_auto_prefix_cache() {
        let input = json!({
            "model": "deepseek-v3.2",
            "input": "hello",
            "prompt_cache_key": "must-not-leak",
            "prompt_cache_retention": "24h"
        });
        let cache_config = CodexCacheConfig {
            cache_mode: Some("deepseek_context_cache".to_string()),
            ..CodexCacheConfig::default()
        };

        let result = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            input,
            None,
            None,
            Some(&cache_config),
        )
        .unwrap();

        assert!(result.get("prompt_cache_key").is_none());
        assert!(result.get("prompt_cache_retention").is_none());
    }

    #[test]
    fn responses_request_to_chat_downgrades_images_for_text_only_models() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_str().unwrap();

        assert!(content.contains("Describe this."));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
    }

    #[test]
    fn responses_request_to_chat_downgrades_images_for_deepseekv4_aliases() {
        let input = json!({
            "model": "deepseekv4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_str().unwrap();

        assert!(content.contains("Describe this."));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
    }

    #[test]
    fn responses_request_to_chat_downgrades_deepseekv4_images_even_with_false_override() {
        let input = json!({
            "model": "DeepSeek V4 Pro",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let reasoning = None;
        let result = responses_to_chat_completions_with_reasoning_and_text_only(
            input,
            reasoning.as_ref(),
            Some(false),
        )
        .unwrap();
        let content = result["messages"][0]["content"].as_str().unwrap();

        assert!(content.contains("Describe this."));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
    }

    #[test]
    fn responses_request_to_chat_downgrades_images_for_glm_5_text_models() {
        // 智谱 GLM coding endpoint 的 Chat content part 只接受 text。
        // 即使旧配置没有 route capability，也必须按模型名降级图片块，避免
        // `messages.content.type 参数非法，取值范围 ['text']`。
        let input = json!({
            "model": "glm-5.2",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_str().unwrap();

        assert!(content.contains("Describe this."));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
    }

    #[test]
    fn responses_request_to_chat_keeps_images_for_glm_5v_vision_models() {
        // GLM-5V 属于视觉模型，不能被 GLM-5.x 文本模型兜底规则误伤。
        let input = json!({
            "model": "glm-5v-turbo",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let reasoning = None;
        let result = responses_to_chat_completions_with_reasoning_and_text_only(
            input,
            reasoning.as_ref(),
            Some(false),
        )
        .unwrap();
        let message_content = result["messages"][0]["content"]
            .as_array()
            .expect("message content");

        assert_eq!(message_content[1]["type"], "image_url");
        assert_eq!(
            message_content[1]["image_url"]["url"]
                .as_str()
                .expect("image url"),
            "data:image/png;base64,abc"
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "codex_app__automation_update",
                "description": "Update an automation.",
                "parameters": null
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_omits_missing_tool_description() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "function", "name": "without_description", "parameters": {"type": "object"}}],
            "input": "hi"
        });
        let result = responses_to_chat_completions(input).unwrap();
        assert!(result["tools"][0]["function"].get("description").is_none());
    }

    #[test]
    fn responses_request_to_chat_downgrades_images_with_text_only_override() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let reasoning = None;
        let result = responses_to_chat_completions_with_reasoning_and_text_only(
            input,
            reasoning.as_ref(),
            Some(true),
        )
        .unwrap();
        let content = result["messages"][0]["content"].as_str().unwrap();

        assert!(content.contains("Describe this."));
        assert!(content.contains("text-only"));
        assert!(!content.contains("image_url"));
    }

    #[test]
    fn responses_request_to_chat_keeps_images_without_text_only_override() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe this."},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc"}
                ]
            }]
        });

        let reasoning = None;
        let result = responses_to_chat_completions_with_reasoning_and_text_only(
            input,
            reasoning.as_ref(),
            Some(false),
        )
        .unwrap();
        let messages = result["messages"].as_array().expect("messages");
        let message_content = messages[0]["content"].as_array().expect("message content");

        assert_eq!(message_content[1]["type"], "image_url");
        assert_eq!(
            message_content[1]["image_url"]["url"]
                .as_str()
                .expect("url"),
            "data:image/png;base64,abc"
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation.",
                    "parameters": null
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_missing_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation."
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_normalizes_explicit_null_tool_parameter_type() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": null,
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        assert_eq!(parameters["required"], json!(["query"]));
    }

    #[test]
    fn responses_request_to_chat_defaults_top_level_one_of_tool_parameters_to_object() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"id": {"type": "string"}}
                        },
                        {
                            "type": "object",
                            "properties": {"slug": {"type": "string"}}
                        }
                    ]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(
            parameters["oneOf"],
            json!([
                {
                    "type": "object",
                    "properties": {"id": {"type": "string"}}
                },
                {
                    "type": "object",
                    "properties": {"slug": {"type": "string"}}
                }
            ])
        );
    }

    #[test]
    fn responses_request_to_chat_exposes_tool_search_and_loaded_namespace_tools() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "arguments": {"query": "Gmail search emails", "limit": 5}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__codex_apps__gmail",
                        "description": "Find and reference emails from your inbox.",
                        "tools": [{
                            "type": "function",
                            "name": "_search_emails",
                            "description": "Search Gmail for emails matching a query.",
                            "strict": false,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "query": {"type": "string"},
                                    "max_results": {"type": "integer"}
                                },
                                "required": ["query"]
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Search unread inbox mail."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().unwrap();
        let tool_names = tools
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>();

        assert!(tool_names.contains(&"tool_search"));
        assert!(tool_names.contains(&"mcp__codex_apps__gmail___search_emails"));
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["name"],
            "tool_search"
        );
        assert_eq!(result["messages"][1]["role"], "tool");
        assert_eq!(result["messages"][1]["tool_call_id"], "call_tool_search_1");
        assert!(result["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("mcp__codex_apps__gmail"));
    }

    #[test]
    fn responses_request_to_chat_pairs_tool_search_output_that_lost_its_call_id() {
        // Codex replays some search results without a call_id; the adjacent
        // single-call assistant batch is the only unambiguous partner.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {"type": "tool_search_call", "call_id": "call_ts_1", "status": "completed",
                 "arguments": {"query": "gmail"}},
                {"type": "tool_search_output", "status": "completed",
                 "tools": [{"type": "function", "name": "read_mail", "parameters": {"type": "object"}}]},
                {"type": "message", "role": "user", "content": "ok"}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        assert_eq!(result["messages"][1]["role"], "tool");
        assert_eq!(result["messages"][1]["tool_call_id"], "call_ts_1");
    }

    #[test]
    fn responses_request_to_chat_degrades_unpaired_identityless_tool_search_output() {
        // Neither replayed item carries an id: the call is dropped as plumbing
        // and the output becomes a user message, so the history still validates.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {"type": "tool_search_call", "status": "completed", "arguments": {"query": "gmail"}},
                {"type": "tool_search_output", "status": "completed",
                 "tools": [{"type": "function", "name": "read_mail", "parameters": {"type": "object"}}]},
                {"type": "message", "role": "user", "content": "ok"}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        let roles = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert!(
            !roles.contains(&"tool"),
            "identity-less search result must not dangle"
        );
        assert!(messages.iter().any(|message| message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|content| content.contains("read_mail"))));
    }

    #[test]
    fn responses_request_to_chat_maps_hosted_web_search_to_function_tool() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "tools": [{
                "type": "web_search",
                "external_web_access": true,
                "search_content_types": ["text", "image"]
            }],
            "tool_choice": {"type": "web_search"},
            "input": "Search for current OpenAI docs."
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().expect("tools");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "web_search");
        assert_eq!(tools[0]["function"]["parameters"]["required"][0], "query");
        assert!(
            tools
                .iter()
                .all(|tool| tool.get("type").and_then(Value::as_str) != Some("web_search")),
            "hosted web_search must not be sent to third-party Chat upstream"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "web_search");
    }

    #[test]
    fn responses_request_to_chat_maps_hosted_image_generation_to_function_tool() {
        let input = json!({
            "model": "kimi-k3",
            "tools": [{
                "type": "image_generation",
                "size": "1024x1024",
                "quality": "high",
                "format": "png"
            }],
            "tool_choice": {"type": "image_generation"},
            "input": "Generate a robot image."
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().expect("tools");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "generate_image");
        assert_eq!(tools[0]["function"]["parameters"]["required"][0], "prompt");
        assert!(
            tools
                .iter()
                .all(|tool| tool.get("type").and_then(Value::as_str) != Some("image_generation")),
            "hosted image_generation must not be sent to third-party Chat upstream"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "generate_image");
    }

    #[test]
    fn hosted_tool_switches_filter_context_chat_tools() {
        let request = json!({
            "model": "kimi-k3",
            "tools": [
                { "type": "web_search" },
                { "type": "image_generation" }
            ],
            "input": "Use hosted tools."
        });
        let mut context = build_codex_tool_context_from_request(&request);

        assert_eq!(context.chat_tools().len(), 2);
        context.apply_hosted_tool_switches(true, false);

        assert_eq!(context.chat_tools().len(), 1);
        assert_eq!(
            context.chat_tools()[0]
                .pointer("/function/name")
                .and_then(Value::as_str),
            Some("web_search")
        );
        assert!(context.hosted_web_search_config().is_some());
        assert!(context.hosted_image_generation_config().is_none());
    }

    /// 复现 streaming auto 下 hosted tool 泄漏：转换函数内部重建 context，
    /// forwarder 的 apply_hosted_tool_switches 不会作用到 Chat body。修复后
    /// apply_hosted_tool_switches_to_chat_body 必须把被禁用的 hosted tool 从
    /// 真正发给上游的 Chat body 中移除，同时保留普通 client tool。
    #[test]
    fn hosted_tool_switches_apply_to_converted_chat_body() {
        let request = json!({
            "model": "qwen3.8",
            "tools": [
                { "type": "web_search" },
                { "type": "image_generation" },
                {
                    "type": "function",
                    "name": "lookup",
                    "description": "Look up a value.",
                    "parameters": {
                        "type": "object",
                        "properties": { "id": { "type": "string" } },
                        "required": ["id"]
                    }
                }
            ],
            "input": "Use tools.",
            "tool_choice": "auto"
        });

        // 模拟 forwarder：先转换，再按 loop 关闭的开关同步 Chat body。
        let mut chat_body = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            request.clone(),
            None,
            None,
            None,
        )
        .unwrap();

        // 转换后（未同步开关）Chat body 仍会暴露 hosted tool —— 这是 bug 现象。
        let names_before: Vec<&str> = chat_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .collect();
        assert!(names_before.contains(&"web_search"));
        assert!(names_before.contains(&"generate_image"));

        let mut context = build_codex_tool_context_from_request(&request);
        context.apply_hosted_tool_switches(false, false);
        apply_hosted_tool_switches_to_chat_body(&mut chat_body, &context);

        let names_after: Vec<&str> = chat_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .collect();
        assert!(!names_after.contains(&"web_search"));
        assert!(!names_after.contains(&"generate_image"));
        assert!(names_after.contains(&"lookup"));
    }

    /// 当 tool_choice 指向被移除的 hosted tool 时，应丢弃孤儿 tool_choice。
    #[test]
    fn hosted_tool_switches_drop_orphaned_tool_choice() {
        let request = json!({
            "model": "qwen3.8",
            "tools": [{ "type": "web_search" }],
            "input": "Search.",
            "tool_choice": { "type": "web_search" }
        });

        let mut chat_body = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            request.clone(),
            None,
            None,
            None,
        )
        .unwrap();

        let mut context = build_codex_tool_context_from_request(&request);
        context.apply_hosted_tool_switches(false, false);
        apply_hosted_tool_switches_to_chat_body(&mut chat_body, &context);

        assert!(
            chat_body.get("tools").is_none() || chat_body["tools"].as_array().unwrap().is_empty()
        );
        assert!(chat_body.get("tool_choice").is_none());
    }

    #[test]
    fn responses_request_to_chat_leaves_non_hosted_function_tool_unchanged() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "description": "Look up a value.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"}
                    },
                    "required": ["id"]
                }
            }],
            "tool_choice": {"type": "function", "name": "lookup"},
            "input": "Use lookup."
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["tools"][0]["function"]["name"], "lookup");
        assert_eq!(
            result["tools"][0]["function"]["description"],
            "Look up a value."
        );
        assert_eq!(result["tool_choice"]["function"]["name"], "lookup");
    }

    #[test]
    fn unsupported_responses_tool_type_fails_loudly_instead_of_being_dropped() {
        let error = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            json!({
                "model": "third-party",
                "input": "use the hosted file index",
                "tools": [{ "type": "file_search" }]
            }),
            None,
            None,
            None,
        )
        .expect_err("unsupported hosted tools must not disappear silently");

        assert!(
            matches!(error, ProxyError::TransformError(message) if message.contains("file_search"))
        );
    }

    #[test]
    fn responses_request_to_chat_maps_custom_tool_and_choice() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [
                {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_patch",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch",
                    "output": "patched"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["required"][0],
            "input"
        );
        assert_eq!(result["tool_choice"]["function"]["name"], "apply_patch");
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["arguments"],
            r#"{"input":"*** Begin Patch\n*** End Patch"}"#
        );
    }

    #[test]
    fn mimo_v26_compatibility_does_not_change_other_chat_models() {
        for model in ["glm-5.3", "deepseek-v4-flash", "kimi-k3"] {
            let result = responses_to_chat_completions(json!({
                "model": model,
                "tools": [{
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a patch to files."
                }],
                "tool_choice": {"type": "custom", "name": "apply_patch"},
                "parallel_tool_calls": true,
                "input": "patch the file"
            }))
            .unwrap();

            assert_eq!(
                result["tool_choice"]["function"]["name"], "apply_patch",
                "{model} tool choice changed"
            );
            assert_eq!(
                result["parallel_tool_calls"], true,
                "{model} parallel tools changed"
            );
            assert!(
                result["tools"][0]["function"].get("strict").is_none(),
                "{model} strict mode changed"
            );
            assert!(
                result["tools"][0]["function"]["parameters"]
                    .get("additionalProperties")
                    .is_none(),
                "{model} schema changed"
            );
        }
    }

    #[test]
    fn responses_request_to_chat_preserves_custom_tool_metadata_in_description() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Use the `apply_patch` tool to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: begin_patch hunk+ end_patch"
                }
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let description = result["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();

        assert!(description.starts_with("Original tool definition:"));
        assert!(!description.contains("Original Codex tool definition"));
        assert!(description.contains("\"type\":\"custom\""));
        assert!(description.contains("\"format\":"));
        assert!(description.contains("\"syntax\":\"lark\""));
    }

    #[test]
    fn responses_request_to_chat_uses_provider_reasoning_effort_for_deepseek_model() {
        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "xhigh"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        assert_eq!(result["reasoning_effort"], "max");
    }

    #[test]
    fn responses_request_to_chat_uses_declared_capability_effort_map() {
        let input = json!({
            "model": "glm-5.2",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("capability|none,minimal,low,medium,high,xhigh,max|none=none,minimal=none,low=high,medium=high,high=high,xhigh=max,max=max".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();
        assert_eq!(result["reasoning_effort"], "high");
    }

    #[test]
    fn responses_request_to_chat_rejects_effort_hidden_by_capability() {
        let input = json!({
            "model": "step-3.5-flash-2603",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("capability|low,high|low=low,high=high".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning".to_string()),
            disable_contract: false,
        };
        let error = responses_to_chat_completions_with_reasoning(input, Some(&config))
            .expect_err("medium must be rejected");
        assert!(error.to_string().contains("allowed=[low,high]"));
    }

    #[test]
    fn responses_request_to_chat_maps_openrouter_to_native_reasoning_object() {
        // OpenRouter 平台形态：原生 reasoning:{effort} 对象 + "openrouter" 值映射
        // （与 infer_aggregator_platform_config 推断出的配置保持一致）。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("auto".to_string()),
            disable_contract: false,
        };

        // max 不在 OpenRouter 枚举内（见 openclaw#77350），必须钳成 xhigh，
        // 且写进原生 reasoning 对象，而非顶层 reasoning_effort 别名。
        let input = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "max"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "xhigh");
        assert!(result.get("reasoning_effort").is_none());
        // thinking_param=none：即使 supports_effort 把 supports_thinking 带成 true，
        // 也不写任何 thinking 字段（OpenRouter 不认 thinking:{type}）。
        assert!(result.get("thinking").is_none());

        // 合法档位原样透传。
        let input_high = json!({
            "model": "deepseek/deepseek-chat-v3.1",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let result_high =
            responses_to_chat_completions_with_reasoning(input_high, Some(&config)).unwrap();
        assert_eq!(result_high["reasoning"]["effort"], "high");
        assert!(result_high.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_passes_explicit_none_through_for_openrouter() {
        // OpenRouter 原生 reasoning 对象支持显式关闭：effort=none 应忠实转发为
        // {"reasoning":{"effort":"none"}}，而非被吞掉——否则默认开思考的模型无法关闭，
        // 带来行为与成本偏差。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("auto".to_string()),
            disable_contract: false,
        };

        let input = json!({
            "model": "openai/gpt-5",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["reasoning"]["effort"], "none");
        // none 不是 OpenAI 顶层 reasoning_effort 的合法枚举，不写顶层别名；也不写 thinking。
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_drops_explicit_none_for_top_level_effort_provider() {
        // 对照：顶层 reasoning_effort 平台（DeepSeek/OpenAI 风格）的 effort 枚举不含 none，
        // 显式 none 不应透传成 reasoning_effort:"none"（会被上游拒），仅走 thinking 关闭路径。
        // 锁定「none 透传仅限 reasoning.effort 形态」的边界，防止回归。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: true,
        };

        let input = json!({
            "model": "deepseek-v4-pro",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        // thinking 关闭信号照发；但不写 reasoning_effort，也不写原生 reasoning 对象。
        assert_eq!(result["thinking"]["type"], "disabled");
        assert!(result.get("reasoning_effort").is_none());
        assert!(result.get("reasoning").is_none());
    }

    // ===== P0 RED：无关闭契约时 none 不得翻译成厂商关闭信号 =====

    #[test]
    fn none_without_disable_contract_omits_vendor_disable_signal() {
        // 推断配置（无显式关闭契约）：Codex 的 reasoning.effort=none 是 Responses
        // 语义，不得翻译成上游 enable_thinking=false；省略厂商字段、保留服务端默认。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert!(
            result.get("enable_thinking").is_none(),
            "inferred config must not translate none into enable_thinking=false, got {result}"
        );
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn none_with_explicit_disable_contract_emits_disable_signal() {
        // 能力派生配置：模型显式声明 disableAllowed=true（等价 thinking 关闭契约），
        // none 翻译为上游关闭信号。
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some(
                "capability|low,high,max|low=low,high=high,max=max".to_string(),
            ),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: true,
        };

        let input = json!({
            "model": "deepseek-v4-flash",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "disabled");
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_thinking_only_provider_without_effort() {
        let input = json!({
            "model": "kimi-k2.6",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["thinking"]["type"], "enabled");
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_enable_thinking_provider() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("reasoning_effort").is_none());
    }

    /// 验证 vLLM/HF chat template 形态的 thinking 开关写入嵌套 kwargs，而不是顶层字段。
    #[test]
    fn responses_request_to_chat_maps_chat_template_enable_thinking_provider() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("chat_template_kwargs.enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["chat_template_kwargs"]["enable_thinking"], true);
        assert!(result.get("enable_thinking").is_none());
        assert!(result.get("reasoning_effort").is_none());
    }

    /// 验证显式关闭推理时，嵌套 chat template 参数也能关闭上游默认 thinking。
    #[test]
    fn responses_request_to_chat_disables_chat_template_enable_thinking_provider() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("chat_template_kwargs.enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: true,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["chat_template_kwargs"]["enable_thinking"], false);
        assert!(result.get("enable_thinking").is_none());
        assert!(result.get("reasoning_effort").is_none());
    }

    /// 验证 provider 明确不支持 thinking 时仍写入嵌套 false，避免上游模板默认开启思考。
    #[test]
    fn responses_request_to_chat_forces_chat_template_thinking_off_when_unsupported() {
        let input = json!({
            "model": "qwen3-max",
            "input": "hello"
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(false),
            thinking_param: Some("chat_template_kwargs.enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["chat_template_kwargs"]["enable_thinking"], false);
        assert!(result.get("enable_thinking").is_none());
        assert!(result.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_to_chat_applies_configured_min_output_tokens() {
        let input = json!({
            "model": "qwen3.6",
            "input": "hello",
            "max_output_tokens": 32,
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(false),
            thinking_param: Some("none".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(1024),
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["max_tokens"], 1024);
        assert!(result.get("enable_thinking").is_none());
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_gpt5_maps_explicit_budget_to_max_completion_tokens() {
        let input = json!({
            "model": "gpt-5.6-sol",
            "input": "hello",
            "max_output_tokens": 4096
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["max_completion_tokens"], 4096);
        assert!(result.get("max_tokens").is_none());
    }

    #[test]
    fn responses_request_to_chat_gpt5_maps_configured_default_to_max_completion_tokens() {
        let input = json!({
            "model": "gpt-5.6-sol",
            "input": "hello"
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: Some(4096),
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["max_completion_tokens"], 4096);
        assert!(result.get("max_tokens").is_none());
    }

    #[test]
    fn responses_request_to_chat_applies_explicit_default_output_tokens_when_missing() {
        let input = json!({
            "model": "qwen3.6",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(2048),
            default_output_tokens: Some(32_768),
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["max_tokens"], 32_768);
        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_missing_output_budget_unbounded_by_minimum() {
        let input = json!({
            "model": "qwen3.6",
            "input": "hello",
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(2048),
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert!(result.get("max_tokens").is_none());
        assert!(result.get("max_completion_tokens").is_none());
        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_explicit_large_output_budget() {
        let input = json!({
            "model": "qwen3.6",
            "input": "hello",
            "max_output_tokens": 65_536,
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(2048),
            default_output_tokens: Some(32_768),
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["max_tokens"], 65_536);
        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn responses_request_to_chat_raises_small_explicit_budget_to_minimum() {
        let input = json!({
            "model": "qwen3.6",
            "input": "hello",
            "max_output_tokens": 32,
            "reasoning": {"effort": "medium"}
        });
        let config = CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(2048),
            default_output_tokens: Some(32_768),
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        };

        let result = responses_to_chat_completions_with_reasoning(input, Some(&config)).unwrap();

        assert_eq!(result["max_tokens"], 2048);
        assert_eq!(result["enable_thinking"], true);
        assert!(result.get("thinking").is_none());
    }

    #[test]
    fn chat_response_to_responses_extracts_reasoning_details() {
        let input = json!({
            "id": "chatcmpl_minimax",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_details": [
                        {"type": "reasoning_text", "text": "Need to inspect the code."}
                    ],
                    "content": "Done"
                },
                "finish_reason": "stop"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "Need to inspect the code."
        );
        assert_eq!(result["output"][1]["content"][0]["text"], "Done");
    }

    #[test]
    fn responses_request_to_chat_normalizes_codex_internal_roles() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        {"type": "input_text", "text": "Follow project instructions."}
                    ]
                },
                {
                    "type": "message",
                    "role": "latest_reminder",
                    "content": "Keep the reply brief."
                },
                {
                    "type": "message",
                    "role": "unknown_codex_role",
                    "content": "Fallback content."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Follow project instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Keep the reply brief.");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "Fallback content.");
    }

    #[test]
    fn responses_request_to_chat_merges_mid_stream_system_into_head() {
        let input = json!({
            "model": "MiniMax-M2.7",
            "instructions": "You are Codex.",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions block"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "AGENTS.md"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Collaboration Mode: Default"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "你好"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        for (idx, msg) in messages.iter().enumerate() {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap();
            if idx == 0 {
                assert_eq!(role, "system", "first message must be system");
            } else {
                assert_ne!(
                    role, "system",
                    "no system role allowed past index 0 (got at {idx})"
                );
            }
        }

        let head_content = messages[0]["content"].as_str().unwrap();
        assert!(head_content.contains("You are Codex."));
        assert!(head_content.contains("Permissions block"));
        assert!(head_content.contains("Collaboration Mode: Default"));
    }

    #[test]
    fn responses_lite_additional_tools_preserves_tools_without_creating_a_message() {
        let input = json!({
            "model": "qwen3.6",
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [{
                        "type": "function",
                        "name": "read_workspace_file",
                        "description": "Read a file from the active workspace.",
                        "parameters": {
                            "type": "object",
                            "properties": {"path": {"type": "string"}},
                            "required": ["path"]
                        }
                    }]
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "You are Codex."}]
                }
            ]
        });

        let result = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            input, None, None, None,
        )
        .unwrap();
        let messages = result["messages"].as_array().unwrap();
        let tools = result["tools"].as_array().expect("additional tools");

        assert_eq!(
            messages,
            &vec![json!({
                "role": "system",
                "content": "You are Codex."
            })]
        );
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_workspace_file");
    }

    #[test]
    fn responses_lite_additional_tools_reuses_custom_namespace_and_deduplication_rules() {
        let input = json!({
            "model": "qwen3.6",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object", "properties": {}}
            }],
            "input": [{
                "type": "additional_tools",
                "role": "developer",
                "tools": [
                    {
                        "type": "function",
                        "name": "lookup",
                        "parameters": {"type": "object", "properties": {}}
                    },
                    {
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "Apply a free-form patch."
                    },
                    {
                        "type": "namespace",
                        "name": "mcp__mail",
                        "tools": [{
                            "type": "function",
                            "name": "search",
                            "parameters": {"type": "object", "properties": {}}
                        }]
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            input, None, None, None,
        )
        .unwrap();
        let names = result["tools"]
            .as_array()
            .expect("converted tools")
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["lookup", "apply_patch", "mcp__mail__search"]);
        assert_eq!(
            result["tools"][1]["function"]["parameters"]["required"][0],
            "input"
        );
    }

    #[test]
    fn responses_non_assistant_null_content_becomes_a_string_but_assistant_tool_call_stays_null() {
        let input = json!({
            "model": "qwen3.6",
            "input": [
                {"type": "message", "role": "system"},
                {"type": "message", "role": "developer", "content": null},
                {"type": "message", "role": "user"},
                {"type": "message", "role": "user", "content": null},
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "lookup complete"
                }
            ]
        });

        let result = responses_to_chat_completions_with_reasoning_text_only_and_cache(
            input, None, None, None,
        )
        .unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert!(messages
            .iter()
            .all(|message| { message["role"] == "assistant" || message["content"].is_string() }));
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["role"] == "user")
                .map(|message| message["content"].as_str())
                .collect::<Vec<_>>(),
            vec![Some(""), Some("")]
        );
        let assistant = messages
            .iter()
            .find(|message| message["role"] == "assistant")
            .expect("synthetic assistant tool-call message");
        assert!(assistant["content"].is_null());
        assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn collapse_system_messages_preserves_non_system_order() {
        let input = vec![
            json!({"role": "system", "content": "S1"}),
            json!({"role": "user", "content": "U1"}),
            json!({"role": "assistant", "content": "A1"}),
            json!({"role": "system", "content": "S2"}),
            json!({"role": "user", "content": "U2"}),
        ];
        let out = collapse_system_messages_to_head(input);

        assert_eq!(out.len(), 4);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[0]["content"], "S1\n\nS2");
        assert_eq!(out[1]["content"], "U1");
        assert_eq!(out[2]["content"], "A1");
        assert_eq!(out[3]["content"], "U2");
    }

    #[test]
    fn responses_request_to_chat_passes_reasoning_content_back_to_assistant_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Need to inspect the repo."}
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "I will check the files."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I will check the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Need to inspect the repo."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_previous_assistant() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "I checked the files."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "The answer came from README."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I checked the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "The answer came from README."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_embedded_assistant_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "I need to preserve thinking history.",
                    "content": "Done."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "I need to preserve thinking history."
        );
    }

    #[test]
    fn responses_compact_request_converts_to_unary_chat_without_losing_context() {
        let input = json!({
            "model": "route-model-before-switch",
            "instructions": "Summarize the conversation for continuation.",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"old context"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"old answer"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"new context after switch"}]}
            ],
            "stream": false
        });

        let result = responses_to_chat_completions(input).unwrap();
        assert_eq!(result["model"], "route-model-before-switch");
        assert_eq!(result["stream"], false);
        assert_eq!(result["messages"][0]["role"], "system");
        assert_eq!(
            result["messages"][0]["content"],
            "Summarize the conversation for continuation."
        );
        assert_eq!(result["messages"][1]["content"], "old context");
        assert_eq!(result["messages"][2]["content"], "old answer");
        assert_eq!(result["messages"][3]["content"], "new context after switch");
    }

    #[test]
    fn unary_chat_compaction_response_has_compact_api_output_shape() {
        let chat = json!({
            "id": "chatcmpl_compact",
            "model": "route-model-after-switch",
            "choices": [{
                "index": 0,
                "message": {"role":"assistant","content":"bounded compact summary"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 4, "total_tokens": 24}
        });

        let result = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .expect("chat response");
        assert_eq!(result["output"][0]["type"], "message");
        assert_eq!(result["output"][0]["role"], "assistant");
        assert_eq!(
            result["output"][0]["content"][0]["text"],
            "bounded compact summary"
        );
        assert_eq!(result["model"], "route-model-after-switch");
    }

    #[test]
    fn compaction_envelope_round_trips_readable_summary() {
        let envelope = codex_compaction_envelope("compact summary");
        assert!(envelope.starts_with(CODEX_COMPACTION_ENVELOPE_PREFIX));
        assert_eq!(
            codex_compaction_summary_from_envelope(&envelope).as_deref(),
            Some("compact summary")
        );
        assert!(codex_compaction_summary_from_envelope("not-an-envelope").is_none());
    }

    #[test]
    fn responses_compaction_response_has_single_compaction_output() {
        let chat = json!({
            "id": "chatcmpl_compact",
            "model": "deepseek-v4-flash",
            "choices": [{
                "index": 0,
                "message": {"role":"assistant","content":"bounded compact summary"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 4, "total_tokens": 24}
        });

        let responses =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default())
                .expect("responses response");
        let result = responses_to_compaction_response(responses).expect("compaction response");
        let output = result["output"].as_array().expect("output array");
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "compaction");
        assert_eq!(
            codex_compaction_summary_from_envelope(
                output[0]["encrypted_content"].as_str().expect("envelope")
            )
            .as_deref(),
            Some("bounded compact summary")
        );
    }

    #[test]
    fn responses_request_restores_compaction_summary_as_system_message() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "input": [
                {
                    "type": "compaction",
                    "encrypted_content": codex_compaction_envelope("compact summary")
                },
                {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
            ]
        });

        let result = responses_to_chat_completions(input).expect("chat request");
        let messages = result["messages"].as_array().expect("messages");
        let system = messages
            .iter()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .expect("restored system summary");
        assert!(system["content"]
            .as_str()
            .expect("system content")
            .contains("compact summary"));
        assert_eq!(messages.last().unwrap()["role"], "user");
        assert_eq!(messages.last().unwrap()["content"], "continue");
    }

    #[test]
    fn native_responses_request_restores_compaction_summary_before_forwarding() {
        let mut body = json!({
            "model": "deepseek-v4-flash",
            "input": [
                {
                    "type": "compaction",
                    "encrypted_content": codex_compaction_envelope("compact summary")
                },
                {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
            ]
        });

        assert!(restore_codex_compaction_summary_in_request(&mut body));
        let input = body["input"].as_array().expect("input");
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert!(input[0]["content"][0]["text"]
            .as_str()
            .expect("summary text")
            .contains("compact summary"));
        assert_eq!(input[1]["type"], "message");
    }

    #[test]
    fn responses_request_to_chat_preserves_trailing_reasoning_after_embedded_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "Embedded thought.",
                    "content": "Done."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Trailing thought."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Embedded thought.\n\nTrailing thought."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_deduplicates_identical_trailing_reasoning() {
        let input = json!({
            "model": "deepseek-v4-pro",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "Inspect the repository.",
                    "content": "I will inspect it now."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Inspect the repository."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["reasoning_content"], "Inspect the repository.");
    }

    #[test]
    fn responses_request_to_chat_replaces_tool_call_reasoning_placeholder() {
        let input = json!({
            "model": "kimi-k3",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "tool call",
                    "content": "I will inspect it now."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Inspect the repository."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["reasoning_content"], "Inspect the repository.");
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_images_as_multimodal_parts() {
        let input = json!({
            "model": "vision-model",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_image",
                    "name": "view_image",
                    "arguments": "{\"path\":\"screen.png\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_image",
                    "output": "[{\"type\":\"input_image\",\"image_url\":\"data:image/png;base64,AAAA\"}]"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[1]["role"], "tool");
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(TOOL_RESULT_MEDIA_MOVED_MARKER));
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        assert!(!messages[1]["content"].as_str().unwrap().contains("base64"));
    }

    #[test]
    fn responses_request_to_chat_normalizes_original_detail_from_view_image_output() {
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_image",
                    "name": "view_image",
                    "arguments": "{\"path\":\"slide.png\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_image",
                    "output": [{
                        "type": "input_image",
                        "image_url": "data:image/png;base64,AAAA",
                        "detail": "original"
                    }]
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[2]["content"][1]["image_url"]["detail"], "high");
    }

    #[test]
    fn responses_request_to_chat_normalizes_original_detail_inside_image_url_object() {
        let input = json!({
            "model": "qwen3.8",
            "input": [{
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": {
                        "url": "data:image/png;base64,AAAA",
                        "detail": "original"
                    }
                }]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["content"][0]["image_url"]["detail"], "high");
    }

    #[test]
    fn responses_request_to_chat_converts_all_structured_custom_tool_modalities() {
        let input = json!({
            "model": "vision-model",
            "input": [
                {
                    "type": "custom_tool_call",
                    "call_id": "custom_1",
                    "name": "inspect_media",
                    "input": "inspect"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "custom_1",
                    "output": [
                        {"type":"input_text","text":"inspection complete"},
                        {"type":"input_image","image_url":"data:image/png;base64,AAAA","detail":"high"},
                        {"type":"input_audio","audio_url":"data:audio/wav;base64,QVVESU8="},
                        {"type":"encrypted_content","encrypted_content":"opaque-secret"},
                        {"type":"future_binary","data":"SHOULD_NOT_LEAK"}
                    ]
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        let tool_text = messages[1]["content"].as_str().unwrap();
        assert!(tool_text.contains("inspection complete"));
        assert!(tool_text.contains("encrypted content"));
        assert!(tool_text.contains("unsupported structured"));
        assert!(!tool_text.contains("opaque-secret"));
        assert!(!tool_text.contains("SHOULD_NOT_LEAK"));
        assert_eq!(messages[2]["content"][1]["image_url"]["detail"], "high");
        assert_eq!(messages[2]["content"][2]["input_audio"]["format"], "wav");
        assert_eq!(messages[2]["content"][2]["input_audio"]["data"], "QVVESU8=");
    }

    #[test]
    fn responses_request_to_chat_bounds_tool_modalities_for_text_only_models() {
        let input = json!({
            "model": "deepseek-v4-pro",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "inspect_media",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": [
                        {"type":"input_image","image_url":"data:image/png;base64,VERY_LARGE_IMAGE"},
                        {"type":"input_audio","audio_url":"data:audio/wav;base64,VERY_LARGE_AUDIO"}
                    ]
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        let content = messages[1]["content"].as_str().unwrap();
        assert!(content.contains("omitted for text-only model"));
        assert!(!content.contains("VERY_LARGE"));
    }

    #[test]
    fn responses_request_to_chat_maps_current_audio_url_and_bounds_remote_media() {
        let input = json!({
            "model": "multimodal-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type":"input_audio","audio_url":"data:audio/mp3;base64,TVAz"},
                    {"type":"input_file","file_url":"https://example.test/report.pdf"}
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["input_audio"]["format"], "mp3");
        assert_eq!(content[0]["input_audio"]["data"], "TVAz");
        assert_eq!(content[1]["text"], "[file omitted: unsupported file URL]");
        assert!(!result
            .to_string()
            .contains("https://example.test/report.pdf"));
    }

    #[test]
    fn responses_request_to_chat_recovers_reasoning_from_function_call_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}",
                    "reasoning_content": "Need to read a file."
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_replays_raw_reasoning_content_with_tool_call() {
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {
                    "type": "reasoning",
                    "content": [{"type": "reasoning_text", "text": "Need to inspect the workspace."}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Need to inspect the workspace."
        );
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_injects_placeholder_reasoning_for_bare_tool_call() {
        // 历史恢复 miss 时，带 tool_calls 的 assistant 消息没有任何可用 reasoning，
        // 必须补占位，否则 kimi/Moonshot thinking 模型会拒绝整个请求。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "tool call");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_forward_to_following_assistant() {
        // 回归：reasoning 必须前向附挂到其后的 assistant 消息，不得回溯拼进
        // 上一条 assistant。此前多轮序列 [r1, m1, r2, m2] 中 r2 会被拼到 m1
        // 尾部、 m2 丢失 reasoning_content，思考型模型（kimi 等）因此中途"断片"。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "first thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "First answer."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "second thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Second answer."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "First answer.");
        assert_eq!(messages[0]["reasoning_content"], "first thought");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "Second answer.");
        assert_eq!(messages[1]["reasoning_content"], "second thought");
        assert_eq!(messages[2]["role"], "user");
        assert!(messages[2].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_coalesces_commentary_and_following_tool_call() {
        // One Responses model turn can contain a commentary message and a
        // function call as separate output items. Chat Completions must see
        // them as one assistant message; otherwise a chat model can imitate
        // the commentary-only message and finish before producing the call.
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need to update the file"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Part 1 written. Appending sections 4-5."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "apply_patch",
                    "arguments": "{\"patch\":\"next section\"}",
                    "reasoning_content": "need to update the file"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Success"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(
            messages[0]["content"],
            "Part 1 written. Appending sections 4-5."
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to update the file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
    }

    #[test]
    fn chat_response_round_trip_keeps_text_and_tool_call_in_one_assistant_turn() {
        let chat_response = json!({
            "id": "chatcmpl_round_trip",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "Inspect the repository before editing.",
                    "content": "I will inspect the repository now.",
                    "tool_calls": [{
                        "id": "call_round_trip",
                        "type": "function",
                        "function": {
                            "name": "list_files",
                            "arguments": "{\"path\":\"src\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let responses = chat_completion_to_response(chat_response).unwrap();
        let mut replay_input = responses["output"]
            .as_array()
            .expect("response output")
            .clone();
        replay_input.push(json!({
            "type": "function_call_output",
            "call_id": "call_round_trip",
            "output": "src/lib.rs"
        }));
        let replay = json!({
            "model": "deepseek-v4-pro",
            "input": replay_input
        });

        let result = responses_to_chat_completions(replay).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I will inspect the repository now.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_round_trip");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Inspect the repository before editing."
        );
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_round_trip");
    }

    #[test]
    fn responses_request_to_chat_never_merges_tool_call_across_user_boundary() {
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "The previous turn is complete."
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Inspect the new file."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "Need a fresh tool turn."}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_after_user",
                    "name": "read_file",
                    "arguments": "{\"path\":\"src/main.rs\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_after_user",
                    "output": "file contents"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "user", "assistant", "tool"]
        );
        assert!(messages[0].get("tool_calls").is_none());
        assert_eq!(messages[0]["content"], "The previous turn is complete.");
        assert_eq!(messages[1]["content"], "Inspect the new file.");
        assert!(messages[2]["content"].is_null());
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_after_user");
        assert_eq!(messages[2]["reasoning_content"], "Need a fresh tool turn.");
    }

    #[test]
    fn responses_request_to_chat_rejects_orphan_tool_outputs_before_upstream() {
        for (item_type, call_id) in [
            ("function_call_output", "call_function"),
            ("custom_tool_call_output", "call_custom"),
            ("tool_search_output", "call_search"),
        ] {
            let input = json!({
                "model": "deepseek-v4-flash",
                "input": [{
                    "type": item_type,
                    "call_id": call_id,
                    "output": "ok"
                }]
            });

            let error = responses_to_chat_completions(input)
                .expect_err("an orphan tool result must not reach a Chat upstream");
            let message = error.to_string();
            assert!(message.contains("tool output history is incomplete"));
            assert!(message.contains(call_id));
        }
    }
    #[test]
    fn responses_request_to_chat_projects_orphan_codex_app_synthetic_output_as_user_message() {
        // Regression (#98): standalone codex_app function_call_output without a
        // call_id must be projected as a plain user message, not as a broken
        // role=tool message, and the rest of the history must convert normally.
        let input = json!({
            "model": "deepseek-v4-flash",
            "input": [
                {
                    "type": "function_call_output",
                    "id": "fco_1",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "<codex_delegation>hello</codex_delegation>"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_2",
                    "name": "automation_update",
                    "namespace": "codex_app",
                    "output": "<heartbeat>tick</heartbeat>"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Only reply OK."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(message_roles(&result), vec!["user", "user", "user"]);
        assert_eq!(
            messages[0]["content"],
            "<codex_delegation>hello</codex_delegation>"
        );
        assert_eq!(messages[1]["content"], "<heartbeat>tick</heartbeat>");
        assert!(messages[2].get("tool_call_id").is_none());
    }

    #[test]
    fn responses_request_to_chat_degrades_non_codex_app_orphan_tool_outputs_without_call_id() {
        // Field history showed the strict fail-closed rule rejecting sessions
        // whose replayed output simply lost its call_id; the transform now
        // degrades such an orphan to a user message instead of failing.
        let input = json!({
            "model": "deepseek-v4-flash",
            "input": [{
                "type": "function_call_output",
                "name": "read_file",
                "output": "ok"
            }]
        });

        let result = responses_to_chat_completions(input)
            .expect("an orphan tool output must not fail the whole request");
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "ok");
        assert!(messages[0].get("tool_call_id").is_none());
    }

    #[test]
    fn responses_request_to_chat_merges_assistant_text_between_call_and_output() {
        // Field replay order: function_call A, assistant progress text,
        // function_call B, then outputs B and A. The text must join the same
        // assistant turn instead of splitting it, otherwise A is left waiting.
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {"role": "user", "content": "run it"},
                {"type": "function_call", "call_id": "call_A", "name": "exec_command",
                 "arguments": "{}"},
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "working"}]},
                {"type": "function_call", "call_id": "call_B", "name": "exec_command",
                 "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_B", "output": "b"},
                {"type": "function_call_output", "call_id": "call_A", "output": "a"}
            ]
        });

        let result = responses_to_chat_completions(input)
            .expect("interleaved progress text must not fail the request");
        let messages = result["messages"].as_array().unwrap();
        let assistant = messages
            .iter()
            .find(|message| message["tool_calls"].is_array())
            .expect("assistant batch");
        assert_eq!(assistant["content"], "working");
        let ids = assistant["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|call| call["id"].as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"call_A") && ids.contains(&"call_B"));
        let tool_ids = messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| message["tool_call_id"].as_str())
            .collect::<Vec<_>>();
        assert!(tool_ids.contains(&"call_A") && tool_ids.contains(&"call_B"));
    }

    #[test]
    fn responses_request_to_chat_answers_a_call_whose_output_was_lost() {
        // Field replay: an assistant tool call with no matching output followed
        // by another assistant turn used to fail with "missing outputs for
        // <id>". The transform now answers the call with a placeholder.
        let input = json!({
            "model": "qwen3.8",
            "input": [
                {"type": "message", "role": "user", "content": "open the page"},
                {"type": "function_call", "call_id": "call_lost_output",
                 "name": "codex_apps_open_page", "arguments": "{}"},
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "done"}]}
            ]
        });

        let result = responses_to_chat_completions(input)
            .expect("a lost output must not fail the whole request");
        let messages = result["messages"].as_array().unwrap();
        let placeholder = messages
            .iter()
            .find(|message| message["tool_call_id"] == "call_lost_output")
            .expect("placeholder tool result");
        assert_eq!(placeholder["role"], "tool");
        let assistant = messages
            .iter()
            .position(|message| message["tool_calls"].is_array())
            .unwrap();
        let answered = messages
            .iter()
            .position(|message| message["tool_call_id"] == "call_lost_output")
            .unwrap();
        assert!(answered > assistant, "placeholder must follow its call");
    }

    #[test]
    fn responses_request_to_chat_keeps_paired_codex_app_tool_outputs_as_tool_messages() {
        let input = json!({
            "model": "deepseek-v4-flash",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_codex_app",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "arguments": "{}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_codex_app",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "<codex_delegation>done</codex_delegation>"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(messages[1]["tool_call_id"], "call_codex_app");
        assert_eq!(
            messages[1]["content"],
            "<codex_delegation>done</codex_delegation>"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_reasoning_on_final_answer_after_tool_call() {
        // 回归（Kimi 契约）：[reasoning, function_call, output, reasoning, message]
        // 最后一个纯文本 assistant 必须保留自己的 reasoning_content，且该 reasoning
        // 不得被回溯拼进前面的 tool-call 消息（否则上游历史里 tool-call 消息的思考
        // 被污染、最终答复消息反而没有 reasoning_content）。
        let input = json!({
            "model": "kimi-k2-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need to read a file"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "now I can answer"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "The file says hello."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to read a file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "The file says hello.");
        assert_eq!(messages[2]["reasoning_content"], "now I can answer");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_multiple_tool_calls_adjacent_to_outputs() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call",
                    "call_id": "call_2",
                    "name": "list_files",
                    "arguments": "{\"path\":\"src\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_2",
                    "output": ["main.rs", "lib.rs"]
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert_eq!(messages[2]["content"], "[\"main.rs\",\"lib.rs\"]");
        assert_eq!(messages[3]["role"], "user");
    }

    #[test]
    fn responses_request_to_chat_canonicalizes_json_string_tool_payloads() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{ \"b\": 2, \"a\": 1 }"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{ \"z\": true, \"a\": [2, 1] }"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"a":1,"b":2}"#
        );
        assert_eq!(messages[1]["content"], r#"{"a":[2,1],"z":true}"#);
    }

    #[test]
    fn responses_request_to_chat_sanitizes_malformed_tool_arguments() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "not json"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "plain text result"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"raw_arguments":"not json"}"#
        );
        assert_eq!(messages[1]["content"], "plain text result");
    }

    #[test]
    fn responses_request_to_chat_sanitizes_partial_json_tool_arguments() {
        let input = json!({
            "model": "qwen3.6",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_bad",
                    "name": "update_plan",
                    "arguments": "{"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_bad",
                    "output": "tool parse error"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"raw_arguments":"{"}"#
        );
        assert_eq!(messages[1]["content"], "tool parse error");
    }

    #[test]
    fn responses_request_to_chat_moves_tool_image_to_synthetic_user_message() {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_image"),
            test_function_output(
                "call_image",
                json!([
                    {"type": "input_text", "text": "screenshot follows"},
                    {"type": "input_image", "image_url": data_url.clone()}
                ]),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert!(messages[1]["content"].is_string());
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content[0]["text"], "screenshot follows");
        assert_eq!(tool_content[1]["type"], "text");
        assert_eq!(tool_content[1]["text"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert!(!messages[1]["content"].as_str().unwrap().contains(&data_url));

        assert_eq!(
            messages[2]["content"][0]["text"],
            "[cc-switch: media output of tool call call_image]"
        );
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
        assert_eq!(messages[2]["content"][1]["image_url"]["url"], data_url);
    }

    #[test]
    fn responses_request_to_chat_groups_parallel_media_after_all_tool_outputs() {
        let first_url = large_test_image_data_url();
        let second_payload = "MCP_TOOL_MEDIA_SENTINEL";
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_call("call_2"),
            test_function_output(
                "call_1",
                json!({"type": "input_image", "image_url": first_url.clone()}),
            ),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "keep outputs adjacent"}]
            }),
            test_function_output(
                "call_2",
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": second_payload
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "tool", "user"]
        );
        assert_eq!(messages[0]["reasoning_content"], "keep outputs adjacent");
        assert_ne!(messages[0]["reasoning_content"], "tool call");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert!(messages[1]["content"].is_string());
        assert!(messages[2]["content"].is_string());
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(&first_url));
        assert!(!messages[2]["content"]
            .as_str()
            .unwrap()
            .contains(second_payload));
        assert_eq!(messages[3]["content"].as_array().unwrap().len(), 4);
        assert_eq!(
            messages[3]["content"][3]["image_url"]["url"],
            format!("data:image/webp;base64,{second_payload}")
        );
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_next_tool_call_batch() {
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_output(
                "call_1",
                json!({
                    "type": "input_image",
                    "image_url": large_test_image_data_url()
                }),
            ),
            test_function_call("call_2"),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_2");
        assert_eq!(messages[4]["tool_call_id"], "call_2");
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_real_user_messages() {
        let boundaries = [
            json!({"type": "input_text", "text": "continue"}),
            json!({"type": "future_message", "role": "user", "content": "continue"}),
        ];

        for boundary in boundaries {
            let result = convert_test_input(vec![
                test_function_call("call_1"),
                test_function_output(
                    "call_1",
                    json!({
                        "type": "input_image",
                        "image_url": large_test_image_data_url()
                    }),
                ),
                boundary,
            ]);
            let messages = result_messages(&result);

            assert_eq!(
                message_roles(&result),
                vec!["assistant", "tool", "user", "user"]
            );
            assert!(messages[2]["content"].is_array());
            assert_eq!(messages[3]["role"], "user");
        }
    }

    #[test]
    fn responses_request_to_chat_handles_raw_data_url_thresholds() {
        let large = large_test_image_data_url();
        let large_result = convert_test_input(vec![
            test_function_call("call_large"),
            test_function_output("call_large", Value::String(large.clone())),
        ]);
        let large_messages = result_messages(&large_result);

        assert_eq!(
            message_roles(&large_result),
            vec!["assistant", "tool", "user"]
        );
        assert_eq!(large_messages[1]["content"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert_eq!(large_messages[2]["content"][1]["image_url"]["url"], large);

        let small = "data:image/png;base64,YWJj";
        let small_result = convert_test_input(vec![
            test_function_call("call_small"),
            test_function_output("call_small", json!(small)),
        ]);
        assert_eq!(message_roles(&small_result), vec!["assistant", "tool"]);
        assert_eq!(small_result["messages"][1]["content"], small);
    }

    #[test]
    fn responses_request_to_chat_maps_supported_structured_image_shapes() {
        let cases = vec![
            (
                json!({
                    "type": "input_image",
                    "image_url": {"url": "https://example.com/input.png"},
                    "detail": "high"
                }),
                "https://example.com/input.png",
                Some("high"),
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": "https://example.com/chat-string.png"
                }),
                "https://example.com/chat-string.png",
                None,
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": {
                        "url": "https://example.com/chat-object.png",
                        "detail": "low"
                    }
                }),
                "https://example.com/chat-object.png",
                Some("low"),
            ),
            (
                json!({"image_url": "data:image/gif;base64,LOOSE_SENTINEL"}),
                "data:image/gif;base64,LOOSE_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "source": {
                        "media_type": "image/jpeg",
                        "data": "ANTHROPIC_SENTINEL"
                    }
                }),
                "data:image/jpeg;base64,ANTHROPIC_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": "MCP_SENTINEL"
                }),
                "data:image/webp;base64,MCP_SENTINEL",
                None,
            ),
        ];

        for (index, (output, expected_url, expected_detail)) in cases.into_iter().enumerate() {
            let call_id = format!("call_shape_{index}");
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);
            let image = &result["messages"][2]["content"][1];

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(image["type"], "image_url");
            assert_eq!(image["image_url"]["url"], expected_url);
            match expected_detail {
                Some(detail) => assert_eq!(image["image_url"]["detail"], detail),
                None => assert!(image["image_url"].get("detail").is_none()),
            }
        }
    }

    #[test]
    fn responses_request_to_chat_extracts_media_from_json_string_and_content_wrapper() {
        let output = json!({
            "content": [
                {"type": "input_text", "text": "MCP response"},
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": "STRING_MCP_SENTINEL"
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_string"),
            test_function_output("call_string", Value::String(output)),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content["content"][0]["text"], "MCP response");
        assert_eq!(
            tool_content["content"][1]["text"],
            TOOL_RESULT_MEDIA_MOVED_MARKER
        );
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("STRING_MCP_SENTINEL"));
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,STRING_MCP_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_tool_files_and_audio() {
        let result = convert_test_input(vec![
            test_function_call("call_media"),
            test_function_output(
                "call_media",
                json!({
                    "content": [
                        {
                            "type": "input_file",
                            "file_id": "file_123",
                            "filename": "report.pdf"
                        },
                        {
                            "type": "input_audio",
                            "input_audio": {"data": "AUDIO_SENTINEL", "format": "wav"}
                        }
                    ]
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert_eq!(messages[2]["content"][1]["type"], "file");
        assert_eq!(messages[2]["content"][1]["file"]["file_id"], "file_123");
        assert_eq!(messages[2]["content"][2]["type"], "input_audio");
        assert_eq!(
            messages[2]["content"][2]["input_audio"]["data"],
            "AUDIO_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_custom_and_tool_search_output_media() {
        let cases = [
            (
                json!({
                    "type": "custom_tool_call",
                    "call_id": "call_custom",
                    "name": "render",
                    "input": "draw"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": "call_custom",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "input_image",
                            "image_url": "data:image/png;base64,CUSTOM_SENTINEL"
                        }]
                    }
                }),
            ),
            (
                json!({
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "arguments": {"query": "image tool"}
                }),
                json!({
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "image",
                            "mimeType": "image/png",
                            "data": "SEARCH_SENTINEL"
                        }]
                    }
                }),
            ),
        ];

        for (call, output) in cases {
            let expected_type = output["type"].as_str().unwrap().to_string();
            let result = convert_test_input(vec![call, output]);
            let messages = result_messages(&result);
            let tool_content: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(tool_content["type"], expected_type);
            assert_eq!(tool_content["status"], "completed");
            assert_eq!(
                tool_content["output"]["content"][0]["text"],
                TOOL_RESULT_MEDIA_MOVED_MARKER
            );
        }
    }

    #[test]
    fn responses_request_to_chat_clamps_stringified_custom_output_residual_base64() {
        let encoded_output = json!({
            "content": [
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,CUSTOM_STRING_IMAGE_SENTINEL"
                },
                {
                    "type": "video",
                    "data": "A".repeat(20_000)
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            json!({
                "type": "custom_tool_call",
                "call_id": "call_custom_string",
                "name": "render",
                "input": "draw"
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom_string",
                "status": "completed",
                "output": encoded_output
            }),
        ]);
        let messages = result_messages(&result);
        let tool_item: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        let rewritten = tool_item["output"].as_str().unwrap();

        assert!(rewritten.contains("[cc-switch: omitted 20000 bytes]"));
        assert!(!rewritten.contains(&"A".repeat(64)));
        assert!(!rewritten.contains("CUSTOM_STRING_IMAGE_SENTINEL"));
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
    }

    #[test]
    fn responses_request_to_chat_rejects_false_positive_media_shapes() {
        let outputs = [
            json!({"type": "image", "name": "business metadata"}),
            json!({
                "type": "image",
                "mimeType": "text/plain",
                "data": "NOT_AN_IMAGE"
            }),
            json!({
                "image_url": {
                    "url": "https://example.com/search-thumbnail.png"
                }
            }),
        ];

        for (index, output) in outputs.into_iter().enumerate() {
            let call_id = format!("call_false_positive_{index}");
            let expected = canonical_json_string(&output);
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_keeps_no_media_tool_output_bytes_stable() {
        let cases = [
            (Some(json!("plain text")), "plain text".to_string()),
            (
                Some(json!("{ \"z\": true, \"a\": [2, 1] }")),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (
                Some(json!(["main.rs", "lib.rs"])),
                r#"["main.rs","lib.rs"]"#.to_string(),
            ),
            (
                Some(json!({"z": true, "a": [2, 1]})),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (Some(json!([])), "[]".to_string()),
            (None, String::new()),
        ];

        for (index, (output, expected)) in cases.into_iter().enumerate() {
            let call_id = format!("call_stable_{index}");
            let mut item = json!({
                "type": "function_call_output",
                "call_id": call_id
            });
            if let Some(output) = output {
                item["output"] = output;
            }
            let result = convert_test_input(vec![test_function_call(&call_id), item]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }

        for item in [
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom",
                "status": "completed",
                "output": {"text": "unchanged"}
            }),
            json!({
                "type": "tool_search_output",
                "call_id": "call_search",
                "status": "completed",
                "output": []
            }),
        ] {
            let expected = canonical_json_string(&item);
            let call_id = item["call_id"].as_str().unwrap();
            let call = if item["type"] == "custom_tool_call_output" {
                json!({
                    "type": "custom_tool_call",
                    "call_id": call_id,
                    "name": "render",
                    "input": "render"
                })
            } else {
                json!({
                    "type": "tool_search_call",
                    "call_id": call_id,
                    "status": "completed",
                    "arguments": {"query": "tools"}
                })
            };
            let result = convert_test_input(vec![call, item]);
            assert_eq!(result["messages"][1]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_keeps_inert_unknown_items_inside_parallel_tool_batch() {
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            json!({"type": "future_metadata", "value": 1}),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "second batch reasoning"}]
            }),
            test_function_call("call_2"),
            test_function_output("call_1", json!("first result")),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "tool"]);
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[0]["reasoning_content"], "second batch reasoning");
    }

    #[test]
    fn responses_request_to_chat_clamps_only_residual_base64ish_strings() {
        let data_url = large_test_image_data_url();
        let long_text = format!("{}end", "ordinary OCR text with spaces. ".repeat(3_500));
        let residual_base64 = "A".repeat(20_000);
        let encoded_output = json!([
            {"type": "input_image", "image_url": data_url.clone()},
            {"type": "text", "text": long_text.clone()},
            {"type": "video", "data": residual_base64}
        ])
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_clamp"),
            test_function_output("call_clamp", json!(encoded_output)),
        ]);
        let tool_content_text = result["messages"][1]["content"].as_str().unwrap();
        let tool_content: Value = serde_json::from_str(tool_content_text).unwrap();

        assert_eq!(tool_content[1]["text"], long_text);
        assert!(tool_content[2]["data"]
            .as_str()
            .unwrap()
            .starts_with("[cc-switch: omitted 20000 bytes]"));
        assert!(!tool_content_text.contains(&data_url));
        assert!(!tool_content_text.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
    }

    #[test]
    fn responses_request_to_chat_media_conversion_is_deterministic() {
        let input = json!({
            "model": "kimi-k3",
            "input": [
                test_function_call("call_repeat"),
                test_function_output(
                    "call_repeat",
                    json!({
                        "content": [{
                            "type": "input_image",
                            "image_url": large_test_image_data_url()
                        }]
                    })
                )
            ]
        });

        let first = responses_to_chat_completions(input.clone()).unwrap();
        let second = responses_to_chat_completions(input).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn chat_response_to_responses_maps_text_tool_calls_and_usage() {
        let input = json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "I should check the weather before answering.",
                    "content": "Let me check.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Tokyo\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 2}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["id"], "resp_chatcmpl_1");
        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should check the weather before answering."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["id"], "msg_chatcmpl_1");
        assert_eq!(result["output"][1]["content"][0]["text"], "Let me check.");
        assert_eq!(result["output"][2]["type"], "function_call");
        assert_eq!(result["output"][2]["call_id"], "call_1");
        assert_eq!(
            result["output"][2]["reasoning_content"],
            "I should check the weather before answering."
        );
        assert_eq!(result["usage"]["input_tokens"], 10);
        assert_eq!(result["usage"]["output_tokens"], 5);
        assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 3);
        assert_eq!(
            result["usage"]["input_tokens_details"]["cache_write_tokens"],
            2
        );
    }

    #[test]
    fn openai_request_drops_noncanonical_replayed_message_ids() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {
                    "id": "resp_chatcmpl-8adcdff0de8712dd_msg",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "from DeepSeek"}]
                },
                {
                    "id": "msg_official_unchanged",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "from OpenAI"}]
                }
            ]
        });

        assert_eq!(normalize_replayed_item_ids_for_openai(&mut body), 1);
        assert!(body["input"][0].get("id").is_none());
        assert_eq!(body["input"][1]["id"], "msg_official_unchanged");
    }

    #[test]
    fn openai_request_drops_noncanonical_replayed_web_search_ids() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {
                    "id": "call_00_A89zZLtxMP15J0arnpWo8734",
                    "type": "web_search_call",
                    "status": "completed",
                    "action": {"type": "search", "queries": ["CCSwitchMulti"]}
                },
                {
                    "id": "ws_official_unchanged",
                    "type": "web_search_call",
                    "status": "completed",
                    "action": {"type": "search", "queries": ["Codex"]}
                }
            ]
        });

        assert_eq!(normalize_replayed_item_ids_for_openai(&mut body), 1);
        assert!(body["input"][0].get("id").is_none());
        assert_eq!(body["input"][1]["id"], "ws_official_unchanged");
    }

    #[test]
    fn openai_request_inlines_synthetic_plain_reasoning_without_id() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [{
                "id": "rs_resp_chatcmpl-b4d3bcf7f34003ac",
                "type": "reasoning",
                "summary": [{
                    "type": "summary_text",
                    "text": "plain Qwen reasoning survives the provider switch"
                }]
            }]
        });

        assert_eq!(normalize_replayed_item_ids_for_openai(&mut body), 1);
        assert!(body["input"][0].get("id").is_none());
        assert_eq!(
            body["input"][0]["summary"][0]["text"],
            "plain Qwen reasoning survives the provider switch"
        );
    }

    #[test]
    fn openai_request_inlines_plain_reasoning_and_drops_tool_call_ids() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {
                    "id": "thinking_0",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "plain vendor reasoning"}]
                },
                {
                    "id": "call_vendor_function",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{}"
                },
                {
                    "id": "call_vendor_custom",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_2",
                    "name": "apply_patch",
                    "input": "*** Begin Patch"
                }
            ]
        });

        assert_eq!(normalize_replayed_item_ids_for_openai(&mut body), 3);
        assert!(body["input"][0].get("id").is_none());
        assert!(body["input"][1].get("id").is_none());
        assert_eq!(body["input"][1]["call_id"], "call_1");
        assert!(body["input"][2].get("id").is_none());
        assert_eq!(body["input"][2]["call_id"], "call_2");
    }

    #[test]
    fn openai_request_does_not_rewrite_encrypted_reasoning_item_ids() {
        let mut body = json!({
            "model": "gpt-5.6-sol",
            "input": [{
                "id": "vendor_encrypted_reasoning",
                "type": "reasoning",
                "summary": [],
                "encrypted_content": "opaque-provider-bound-payload"
            }]
        });

        assert_eq!(normalize_replayed_item_ids_for_openai(&mut body), 0);
        assert_eq!(body["input"][0]["id"], "vendor_encrypted_reasoning");
    }

    #[test]
    fn chat_response_to_responses_restores_loaded_namespace_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "description": "Find and reference emails from your inbox.",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail for emails matching a query.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"},
                                "label_ids": {"type": "array", "items": {"type": "string"}},
                                "max_results": {"type": "integer"}
                            }
                        }
                    }]
                }]
            }]
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_gmail",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_gmail",
                        "type": "function",
                        "function": {
                            "name": "mcp__codex_apps__gmail___search_emails",
                            "arguments": "{\"query\":\"-in:spam -in:trash\",\"label_ids\":[\"UNREAD\"],\"max_results\":5}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_gmail");
        assert_eq!(result["output"][0]["namespace"], "mcp__codex_apps__gmail");
        assert_eq!(result["output"][0]["name"], "_search_emails");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"label_ids":["UNREAD"],"max_results":5,"query":"-in:spam -in:trash"}"#
        );
    }

    #[test]
    fn chat_response_to_responses_restores_tool_search_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Find tools."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_tool_search",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_tool_search_1",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"Gmail search emails\",\"limit\":10}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "tool_search_call");
        assert_eq!(result["output"][0]["call_id"], "call_tool_search_1");
        assert_eq!(result["output"][0]["execution"], "client");
        assert_eq!(
            result["output"][0]["arguments"]["query"],
            "Gmail search emails"
        );
        assert_eq!(result["output"][0]["arguments"]["limit"], 10);
    }

    #[test]
    fn chat_response_to_responses_restores_hosted_web_search_function_call() {
        let request = json!({
            "model": "deepseek-v4-flash",
            "tools": [{
                "type": "web_search",
                "external_web_access": true,
                "search_content_types": ["text"]
            }],
            "input": "Search the web."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_web_search",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_web_search_1",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"query\":\"OpenAI Codex web search\",\"count\":5}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_web_search_1");
        assert_eq!(result["output"][0]["name"], "web_search");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"count":5,"query":"OpenAI Codex web search"}"#
        );
    }

    #[test]
    fn chat_response_to_responses_restores_hosted_image_generation_function_call() {
        let request = json!({
            "model": "kimi-k3",
            "tools": [{
                "type": "image_generation",
                "size": "1024x1024",
                "quality": "high",
                "format": "png"
            }],
            "input": "Generate a robot image."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_image",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_generate_image_1",
                        "type": "function",
                        "function": {
                            "name": "generate_image",
                            "arguments": "{\"prompt\":\"a robot in the rain\",\"format\":\"png\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_generate_image_1");
        assert_eq!(result["output"][0]["name"], "generate_image");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"format":"png","prompt":"a robot in the rain"}"#
        );
    }

    #[test]
    fn mimo_invalid_function_arguments_reach_client_validation() {
        let invalid = "{\"session_id\":4041,\"chars\":\"\u{3}\"}";
        assert!(serde_json::from_str::<Value>(invalid).is_err());
        for model in ["mimo-v2.6-flash", "mimo-v2.6-pro", "glm-5.3"] {
            let context = build_codex_tool_context_from_request(&json!({"tools": [
                {"type":"function", "name":"write_stdin", "parameters":{"type":"object"}}
            ]}));
            for legacy in [false, true] {
                let function = json!({"name":"write_stdin", "arguments":invalid});
                let message = if legacy {
                    json!({"function_call":function})
                } else {
                    json!({"tool_calls":[{"id":"call_bad", "function":function}]})
                };
                let result = chat_completion_to_response_with_context(
                    json!({
                        "model":model, "choices":[{"message":message,"finish_reason":"tool_calls"}]
                    }),
                    &context,
                );
                assert_eq!(result.is_ok(), model.starts_with("mimo-"));
                if let Ok(result) = result {
                    assert_eq!(result["output"][0]["type"], "function_call");
                    assert_eq!(result["output"][0]["arguments"], invalid);
                    assert!(result["output"][0].get("input").is_none());
                }
            }
            assert!(!delegate_mimo_function_validation(
                model,
                "write_stdin",
                None,
                &context
            ));
            assert!(!delegate_mimo_function_validation(
                model,
                "write_stdin",
                Some("length"),
                &context
            ));
            assert!(!delegate_mimo_function_validation(
                model,
                "unknown",
                Some("tool_calls"),
                &context
            ));
        }
    }

    #[test]
    fn mimo_raw_patch_round_trip_and_rejection_boundaries() {
        let patch = "*** Begin Patch\r\n*** Add File: demo.txt\r\n+中文🚀 \\\"quoted\\\"\r\n*** End Patch\r\n";
        for (model, kind, name, arguments, accepted) in [
            ("mimo-v2.6-flash", "custom", "apply_patch", patch, true),
            ("vendor/MIMO-V2.6-PRO", "custom", "apply_patch", patch, true),
            ("glm-5.3", "custom", "apply_patch", patch, false),
            ("deepseek-v4-flash", "custom", "apply_patch", patch, false),
            ("kimi-k2.5", "custom", "apply_patch", patch, false),
            ("mimo-v2.6-flash", "custom", "exec", patch, false),
            (
                "mimo-v2.6-flash",
                "custom",
                "apply_patch",
                "*** Begin Patch\n+truncated",
                false,
            ),
            (
                "mimo-v2.6-flash",
                "custom",
                "apply_patch",
                "{\"input\":\"*** Begin Patch\n*** End Patch",
                false,
            ),
            (
                "mimo-v2.6-flash",
                "custom",
                "apply_patch",
                "*** Begin Patch\n*** End Patch\nextra",
                false,
            ),
        ] {
            let request = json!({"model": model, "tools": [{"type": kind, "name": name}]});
            let context = build_codex_tool_context_from_request(&request);
            for legacy in [false, true] {
                let function = json!({"name": name, "arguments": arguments});
                let message = if legacy {
                    json!({"role": "assistant", "function_call": function})
                } else {
                    json!({"role": "assistant", "tool_calls": [{"id": "call_raw", "type": "function", "function": function}]})
                };
                let chat = json!({"model": model, "choices": [{"message": message, "finish_reason": "tool_calls"}]});
                let result = chat_completion_to_response_with_context(chat, &context);
                assert_eq!(
                    result.is_ok(),
                    accepted,
                    "{model}/{kind}/{name}: {arguments}"
                );
                if let Ok(result) = result {
                    assert_eq!(result["output"][0]["input"], patch);
                    let replay = responses_to_chat_completions(json!({"model": model, "tools": request["tools"], "input": [
                        result["output"][0], {"type": "custom_tool_call_output", "call_id": result["output"][0]["call_id"], "output": "ok"}
                    ]})).unwrap();
                    let replay_args = replay["messages"][0]["tool_calls"][0]["function"]
                        ["arguments"]
                        .as_str()
                        .unwrap();
                    assert_eq!(
                        serde_json::from_str::<Value>(replay_args).unwrap()["input"],
                        patch
                    );
                }
            }
        }
    }

    #[test]
    fn mimo_custom_description_distinguishes_transport_from_raw_input() {
        for model in ["mimo-v2.6-flash", "mimo-v2.6-pro", "glm-5.3"] {
            let result = responses_to_chat_completions(json!({"model": model, "tools": [{
                "type": "custom", "name": "apply_patch", "description": "FREEFORM: do not wrap the patch in JSON."
            }]})).unwrap();
            let description = result["tools"][0]["function"]["description"]
                .as_str()
                .unwrap();
            assert_eq!(
                description.starts_with("Chat transport:"),
                model.starts_with("mimo-")
            );
            assert!(description.contains("FREEFORM: do not wrap the patch in JSON."));
        }
    }

    #[test]
    fn chat_response_to_responses_restores_custom_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "input": "Patch it."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_custom",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "custom_tool_call");
        assert_eq!(result["output"][0]["id"], "ctc_call_patch");
        assert_eq!(result["output"][0]["call_id"], "call_patch");
        assert_eq!(result["output"][0]["name"], "apply_patch");
        assert_eq!(
            result["output"][0]["input"],
            "*** Begin Patch\n*** End Patch"
        );
    }

    /// #4341（非流式路径）：丢弃后一个工具调用都不剩时，必须如实报错，
    /// 而不是返回一个 Codex 会当成正常完成的空壳回合。
    #[test]
    fn chat_response_with_only_unnamed_tool_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_drop",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "让我继续处理这个文件",
                    "tool_calls": [{
                        "id": "call_bad",
                        "type": "function",
                        "function": {"arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("structurally incomplete"));
    }

    /// 并行调用中只执行“幸存”的合法子集会改变模型原本请求的动作集合；
    /// 任意一个调用损坏时，整个回合都必须失败并显式重试/报错。
    #[test]
    fn chat_response_rejects_valid_tool_call_beside_unnamed_one() {
        let chat = json!({
            "id": "chatcmpl_mixed",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {"id": "call_bad", "type": "function", "function": {"arguments": "{}"}},
                        {
                            "id": "call_good",
                            "type": "function",
                            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("structurally incomplete"));
        assert!(!err.to_string().contains("call_good"));
    }

    /// legacy `function_call` 形态同样受判据保护。
    #[test]
    fn chat_response_with_unnamed_legacy_function_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_legacy",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "function_call": {"id": "call_legacy", "arguments": "{}"}
                },
                "finish_reason": "function_call"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    #[test]
    fn chat_response_with_null_legacy_function_call_is_ignored() {
        // OpenAI-compatible servers, including vLLM, may serialize the
        // optional legacy field as `function_call: null` on every response.
        // That is absence of a call, not an unnamed call.
        let chat = json!({
            "id": "chatcmpl_null_legacy",
            "object": "chat.completion",
            "created": 123,
            "model": "qwen3.8",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "OK",
                    "tool_calls": null,
                    "function_call": null
                },
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();

        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"][0]["type"], "message");
        assert_eq!(result["output"][0]["content"][0]["text"], "OK");
    }

    /// `finish_reason=length` 是截断，不是"上游发了畸形数据"——归因必须保持
    /// incomplete，不能报成 tool_call_dropped。
    #[test]
    fn chat_response_truncated_stays_incomplete_instead_of_error() {
        let chat = json!({
            "id": "chatcmpl_trunc",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "我来看看",
                    "tool_calls": [{
                        "id": "call_cut",
                        "type": "function",
                        "function": {"arguments": "{\"pa"}
                    }]
                },
                "finish_reason": "length"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    /// 纯空白函数名必须与空名同等对待，否则会伪装成"本回合还有工具调用"。
    #[test]
    fn chat_response_whitespace_only_tool_name_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_ws",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_ws",
                        "type": "function",
                        "function": {"name": "   ", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    /// 纯文本回合（从未出现工具调用）不受判据影响。
    #[test]
    fn chat_response_text_only_still_completes() {
        let chat = json!({
            "id": "chatcmpl_text",
            "object": "chat.completion",
            "created": 123,
            "model": "kimi-k3",
            "choices": [{
                "message": {"role": "assistant", "content": "完成了"},
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "completed");
    }

    #[test]
    fn chat_response_terminal_missing_finish_reason_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_missing_finish",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {"role": "assistant", "content": "partial answer"},
                "finish_reason": null
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("finish_reason"));
    }

    #[test]
    fn chat_response_terminal_unknown_finish_reason_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_unknown_finish",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {"role": "assistant", "content": "answer"},
                "finish_reason": "vendor_done"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("vendor_done"));
    }

    #[test]
    fn chat_response_terminal_content_filter_is_incomplete() {
        let chat = json!({
            "id": "chatcmpl_filtered",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "content_filter"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "content_filter");
    }

    #[test]
    fn chat_response_terminal_empty_tool_calls_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_empty_tools",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": []},
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("tool_calls"));
    }

    #[test]
    fn chat_response_terminal_malformed_tool_arguments_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_malformed_tool",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_partial",
                        "type": "function",
                        "function": {
                            "name": "exec_command",
                            "arguments": "{"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("tool call"));
        assert!(!err.to_string().contains("raw_arguments"));
    }

    #[test]
    fn chat_response_terminal_reasoning_only_stop_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_reasoning_only",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "I still need to call a tool."
                },
                "finish_reason": "stop"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("final output"));
    }

    #[test]
    fn chat_response_terminal_empty_stop_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_empty_stop",
            "object": "chat.completion",
            "created": 123,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {"role": "assistant", "content": null},
                "finish_reason": "stop"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("final output"));
    }

    #[test]
    fn chat_response_to_responses_canonicalizes_json_string_tool_arguments() {
        let input = json!({
            "id": "chatcmpl_args",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "lookup",
                            "arguments": "{ \"b\": 2, \"a\": 1 }"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["arguments"], r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn chat_response_to_responses_splits_inline_think_content() {
        let input = json!({
            "id": "chatcmpl_think",
            "object": "chat.completion",
            "created": 123,
            "model": "MiniMax-M2.7",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<think>\nI should answer with pong.\n</think>\n\npong"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 20,
                "total_tokens": 30,
                "completion_tokens_details": {"reasoning_tokens": 18}
            }
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should answer with pong."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "pong");
        assert_eq!(
            result["usage"]["output_tokens_details"]["reasoning_tokens"],
            18
        );
    }

    #[test]
    fn chat_response_length_maps_to_incomplete_response() {
        let input = json!({
            "id": "chatcmpl_2",
            "model": "gpt-5.4",
            "choices": [{
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    #[test]
    fn chat_response_reasoning_only_length_keeps_message_slot() {
        let input = json!({
            "id": "chatcmpl_qwen_reasoning_only",
            "model": "qwen3.6",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning": "Need more tokens before answer.",
                    "tool_calls": ""
                },
                "finish_reason": "length"
            }]
        });

        let result = chat_completion_to_response(input).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["status"], "incomplete");
        assert_eq!(result["output"][1]["content"][0]["text"], "");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_standard_openai_shape() {
        let input = json!({
            "error": {
                "message": "Invalid API key",
                "type": "invalid_request_error",
                "code": "invalid_api_key",
                "param": "api_key"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Invalid API key");
        assert_eq!(result["error"]["type"], "invalid_request_error");
        assert_eq!(result["error"]["code"], "invalid_api_key");
        assert_eq!(result["error"]["param"], "api_key");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_minimax_base_resp() {
        // MiniMax 把错误塞在 base_resp 里，code 是数字而不是字符串
        let input = json!({
            "base_resp": {
                "status_code": 2013,
                "status_msg": "invalid params, chat content has invalid message role: system"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(
            result["error"]["message"],
            "invalid params, chat content has invalid message role: system"
        );
        assert_eq!(result["error"]["code"], 2013);
        // type 没有显式给出，应该回落到 upstream_error
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_handles_plain_text_body() {
        let input = json!("Upstream timeout");

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Upstream timeout");
        assert_eq!(result["error"]["type"], "upstream_error");
        assert!(result["error"]["code"].is_null());
        assert!(result["error"]["param"].is_null());
    }

    #[test]
    fn chat_error_to_response_error_handles_missing_body() {
        let result = chat_error_to_response_error(None);

        assert_eq!(
            result["error"]["message"],
            "Upstream returned an empty error response"
        );
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_falls_back_to_detail_field() {
        // 部分中转把错误塞在顶层 detail 字段（OpenAI 兼容层常见）
        let input = json!({
            "detail": "rate limit exceeded"
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "rate limit exceeded");
        assert_eq!(result["error"]["type"], "upstream_error");
    }
    // Regression tests for tool_choice without tools guard
    // https://github.com/farion1231/cc-switch/issues/3557

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_no_tools() {
        // When tools is absent from the request, tool_choice must be dropped
        // to avoid 503/400 from strict OpenAI-compatible upstreams.
        let input = json!({
            "model": "qwen3-7-max",
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert_eq!(result["model"], "qwen3-7-max");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_tools_empty_array() {
        // When tools is an empty array, tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is empty"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when input tools was empty"
        );
    }

    #[test]
    fn responses_request_to_chat_drops_parallel_tool_calls_when_no_tools() {
        // parallel_tool_calls must also be dropped when tools is absent,
        // as it is part of EXTRA_CHAT_PASSTHROUGH_FIELDS.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped"
        );
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be dropped"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_all_tools_filtered() {
        // When all tools are filtered out (e.g., missing name), tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function"}
            ],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when all tools filtered"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when all filtered"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_when_tools_present() {
        // When tools is present and non-empty, tool_choice must be preserved.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tools present"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result.get("parallel_tool_calls").is_some(),
            "parallel_tool_calls should be kept"
        );
        assert_eq!(result["parallel_tool_calls"], true);
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_function_when_tools_present() {
        // When tools is present, function-type tool_choice must be preserved and mapped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_no_tool_choice_no_tools_stays_clean() {
        // When neither tool_choice nor tools are present, the output should be clean.
        let input = json!({
            "model": "gpt-5.4",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be absent"
        );
    }

    #[test]
    fn responses_request_to_chat_drops_responses_only_metadata_and_service_tier() {
        // metadata/service_tier are OpenAI Responses or official-service fields.
        // Sending them to strict third-party Chat-compatible APIs such as GLM can
        // turn an otherwise valid converted request into HTTP 400.
        let input = json!({
            "model": "glm-5.2",
            "input": "hi",
            "metadata": {"codex_session": "session-1"},
            "service_tier": "priority"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(result.get("metadata").is_none());
        assert!(result.get("service_tier").is_none());
        assert_eq!(result["model"], "glm-5.2");
    }

    #[test]
    fn responses_request_to_chat_tool_choice_none_dropped_when_no_tools() {
        // Even tool_choice: "none" should be dropped when tools is absent,
        // because strict upstreams reject the combination regardless of value.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "none",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice 'none' should be dropped when no tools"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_search_output_provides_tools_keeps_tool_choice() {
        // When tool_search_output in input provides tools, tool_choice should be kept.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_ts_1",
                    "status": "completed",
                    "arguments": {"query": "search tools"}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_ts_1",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{
                        "type": "function",
                        "name": "search_docs",
                        "description": "Search documentation.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"}
                            }
                        }
                    }]
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tool_search_output provides tools"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present from tool_search_output"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "search_docs");
    }

    #[test]
    fn upstream_usage_contract_projects_required_cache_details_and_deepseek_hits() {
        let missing = chat_usage_to_responses_usage(None);
        assert_eq!(missing["input_tokens_details"], json!({"cached_tokens": 0}));

        let direct = chat_usage_to_responses_usage(Some(&json!({
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "cache_read_input_tokens": 4,
            "prompt_tokens_details": {"cached_tokens": 0}
        })));
        assert_eq!(direct["input_tokens_details"]["cached_tokens"], 4);
        assert_eq!(direct["cache_read_input_tokens"], 4);

        let deepseek = chat_usage_to_responses_usage(Some(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 100,
            "total_tokens": 1100,
            "prompt_cache_hit_tokens": 600,
            "prompt_cache_miss_tokens": 400
        })));
        assert_eq!(deepseek["input_tokens_details"]["cached_tokens"], 600);

        let standard_precedence = chat_usage_to_responses_usage(Some(&json!({
            "prompt_tokens_details": {"cached_tokens": 7},
            "prompt_cache_hit_tokens": 9
        })));
        assert_eq!(
            standard_precedence["input_tokens_details"]["cached_tokens"],
            7
        );
    }
}

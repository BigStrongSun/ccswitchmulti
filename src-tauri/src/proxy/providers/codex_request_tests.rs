use std::collections::HashMap;

use http::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};

use crate::protocol_compatibility::{HistoryReplay, ToolSchemaDialect};
use crate::provider::{LocalProxyRequestOverrides, Provider, ProviderMeta};

use super::codex_request::{
    CodexRequestOptions, CodexRequestTransport, CodexThirdPartyRequestPolicy,
};

fn third_party_provider(api_format: &str) -> Provider {
    let mut provider = Provider::with_id(
        "third-party-provider".to_string(),
        "Third Party".to_string(),
        json!({
            "auth": {"OPENAI_API_KEY": "request-policy-secret"},
            "config": format!(r#"model = "visible-model"
model_provider = "third-party"
[model_providers.third-party]
base_url = "https://gateway.example/custom/v1"
wire_api = "{}"
"#, if api_format == "openai_chat" { "chat" } else { "responses" }),
            "apiFormat": api_format,
            "modelCatalog": {"models": [{
                "model": "visible-model",
                "upstreamModel": "upstream/model-v2",
                "apiFormat": api_format,
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "xhigh"],
                    "defaultEffort": "medium",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {
                            "low": "low",
                            "medium": "medium",
                            "high": "xhigh",
                            "xhigh": "xhigh",
                            "max": "xhigh"
                        }
                    },
                    "outputFormat": "reasoning_content"
                }
            }]}
        }),
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some(api_format.to_string()),
        custom_user_agent: Some("CCSM-Contract/2".to_string()),
        local_proxy_request_overrides: Some(LocalProxyRequestOverrides {
            headers: HashMap::from([
                ("X-Provider-Policy".to_string(), "enabled".to_string()),
                ("Authorization".to_string(), "Bearer forbidden".to_string()),
                ("Content-Type".to_string(), "text/plain".to_string()),
            ]),
            body: Some(json!({
                "metadata": {"probePolicy": "shared"},
                "stream": false
            })),
        }),
        ..ProviderMeta::default()
    });
    provider
}

fn moonshot_chat_provider() -> Provider {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["base_url"] = json!("https://api.moonshot.cn/v1");
    provider.settings_config["config"] = json!(
        r#"model = "visible-model"
model_provider = "moonshot"
[model_providers.moonshot]
base_url = "https://api.moonshot.cn/v1"
wire_api = "chat"
"#
    );
    provider
}

fn logical_request() -> Value {
    json!({
        "model": "visible-model",
        "input": [{
            "role": "user",
            "content": [{"type": "input_text", "text": "contract probe"}]
        }],
        "reasoning": {"effort": "high", "summary": "auto"},
        "max_output_tokens": 128,
        "stream": true,
        "_privateProbeField": "must-not-leak"
    })
}

fn repeated_namespace_request() -> Value {
    let function = |name: &str| {
        json!({"type":"function", "name":name,
        "parameters":{"type":"object", "properties":{}}, "strict":false})
    };
    let mut body = logical_request();
    body["input"] = json!([
        {"type":"tool_search_call", "call_id":"search_1", "status":"completed",
            "execution":"client", "arguments":{"query":"first"}},
        {"type":"tool_search_output", "call_id":"search_1", "status":"completed",
            "execution":"client", "tools":[{"type":"namespace", "name":"mcp__hindsight",
                "description":"Memory tools", "tools":[function("search")]}]},
        {"type":"tool_search_call", "call_id":"search_2", "status":"completed",
            "execution":"client", "arguments":{"query":"second"}},
        {"type":"tool_search_output", "call_id":"search_2", "status":"completed",
            "execution":"client", "tools":[{"type":"namespace", "name":"mcp__hindsight",
                "description":"Memory tools", "tools":[function("search"), function("read")]}]},
        {"role":"user", "content":"Reply OK"}
    ]);
    body
}

#[test]
fn namespace_consolidation_is_shared_by_runtime_and_probe_preparation() {
    for base_url in [
        "https://opencode.ai/zen/go/v1",
        "https://api.deepseek.com/v1",
    ] {
        let mut provider = third_party_provider("openai_responses");
        provider.settings_config["base_url"] = json!(base_url);
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let options = CodexRequestOptions::default();
        let logical = repeated_namespace_request();
        let runtime_protocol = policy
            .prepare_protocol_body(CodexRequestTransport::Responses, logical.clone(), &options)
            .unwrap();
        assert_eq!(
            runtime_protocol["input"][1]["tools"][0]["tools"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(runtime_protocol["input"][3]["tools"], json!([]));
        assert_eq!(runtime_protocol["input"][3]["call_id"], "search_2");
        assert_eq!(runtime_protocol["input"].as_array().unwrap().len(), 5);
        let runtime = policy
            .finalize_body(CodexRequestTransport::Responses, runtime_protocol, &options)
            .unwrap();
        let probe = policy
            .prepare(CodexRequestTransport::Responses, logical, options)
            .unwrap();
        assert_eq!(runtime, probe.body);
    }
}

#[test]
fn namespace_consolidation_does_not_change_other_native_gateways() {
    let policy =
        CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses")).unwrap();
    let logical = repeated_namespace_request();
    let prepared = policy
        .prepare_protocol_body(
            CodexRequestTransport::Responses,
            logical.clone(),
            &CodexRequestOptions::default(),
        )
        .unwrap();
    assert_eq!(prepared["input"], logical["input"]);
}

#[test]
fn namespace_consolidation_does_not_change_chat_conversion() {
    let provider = third_party_provider("openai_chat");
    let mut go = provider.clone();
    go.settings_config["base_url"] = json!("https://opencode.ai/zen/go/v1");
    let options = CodexRequestOptions::default();
    let prepare = |provider: &Provider| {
        CodexThirdPartyRequestPolicy::compile(provider)
            .unwrap()
            .prepare_protocol_body(
                CodexRequestTransport::ChatCompletions,
                repeated_namespace_request(),
                &options,
            )
            .unwrap()
    };
    assert_eq!(prepare(&provider), prepare(&go));
}

fn realistic_codex_tool_request() -> Value {
    json!({
        "model": "visible-model",
        "input": [
            {
                "type": "reasoning",
                "id": "rs_strict_replay",
                "summary": [{
                    "type": "summary_text",
                    "text": "Plan the next automation update."
                }],
                "encrypted_content": "opaque-official-replay"
            },
            {
                "role": "user",
                "content": [{"type": "input_text", "text": "update the automation"}]
            }
        ],
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "description": "Create or update an automation.",
            "parameters": {
                "type": "object",
                "properties": {
                    "destination": {
                        "$ref": "#/$defs/__schema20",
                        "type": "object",
                        "description": "Destination selected by the user."
                    },
                    "mode": {
                        "oneOf": [
                            {"const": "create"},
                            {"const": "update"}
                        ]
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "minItems": 1,
                        "maxItems": 8
                    },
                    "metadata": {
                        "type": "object",
                        "properties": {
                            "trace": {
                                "type": "string",
                                "minLength": 2,
                                "maxLength": 64
                            },
                            "priority": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 10
                            }
                        }
                    }
                },
                "required": ["destination", "mode", "futureField"],
                "$defs": {
                    "__schema20": {
                        "type": "object",
                        "properties": {
                            "kind": {"enum": ["local", "thread"]},
                            "targetThreadId": {"type": ["string", "null"]}
                        },
                        "required": ["kind"]
                    }
                }
            }
        }],
        "stream": true,
        "max_output_tokens": 128
    })
}

#[test]
fn chat_request_policy_prepares_literal_production_wire_request() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_chat"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            logical_request(),
            CodexRequestOptions::default(),
        )
        .expect("prepare Chat request");

    assert_eq!(
        prepared.url,
        "https://gateway.example/custom/v1/chat/completions"
    );
    assert_eq!(
        prepared.headers[AUTHORIZATION],
        "Bearer request-policy-secret"
    );
    assert_eq!(prepared.headers[CONTENT_TYPE], "application/json");
    assert_eq!(prepared.headers[USER_AGENT], "CCSM-Contract/2");
    assert_eq!(prepared.headers["x-provider-policy"], "enabled");
    assert_ne!(prepared.headers[AUTHORIZATION], "Bearer forbidden");
    assert_eq!(prepared.body["model"], "upstream/model-v2");
    assert_eq!(prepared.body["reasoning_effort"], "xhigh");
    assert_eq!(prepared.body["max_tokens"], 128);
    assert_eq!(prepared.body["stream"], true);
    assert_eq!(prepared.body["metadata"]["probePolicy"], "shared");
    assert!(prepared.body.get("_privateProbeField").is_none());
}

#[test]
fn mimo_chat_request_policy_applies_minimal_compatibility_for_any_provider() {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["config"] = json!(
        r#"model = "mimo-v2.6-pro"
model_provider = "mimo-chat"
[model_providers.mimo-chat]
base_url = "https://chat.example.test/v1"
wire_api = "chat"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [{
            "model": "mimo-v2.6-pro",
            "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "boolean",
                "supportedEfforts": [],
                "disableAllowed": true,
                "upstream": {"format": "boolean", "parameter": "thinking"},
                "outputFormat": "reasoning_content"
            }
        }]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile MiMo Chat request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            json!({
                "model": "mimo-v2.6-pro",
                "input": [
                    {
                        "type": "reasoning",
                        "content": [{"type": "reasoning_text", "text": "Need to patch safely."}]
                    },
                    {
                        "type": "custom_tool_call",
                        "call_id": "call_patch",
                        "name": "apply_patch",
                        "input": "*** Begin Patch\n*** End Patch"
                    },
                    {
                        "type": "custom_tool_call_output",
                        "call_id": "call_patch",
                        "output": "patched"
                    },
                    {
                        "role": "user",
                        "content": [{"type": "input_text", "text": "continue"}]
                    }
                ],
                "tools": [{
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a patch to files."
                }],
                "tool_choice": {"type": "custom", "name": "apply_patch"},
                "parallel_tool_calls": true,
                "reasoning": {"effort": "high"},
                "max_output_tokens": 128,
                "stream": true
            }),
            CodexRequestOptions::default(),
        )
        .expect("prepare MiMo Chat request");

    assert_eq!(prepared.body["model"], "mimo-v2.6-pro");
    assert_eq!(prepared.body["max_completion_tokens"], 128);
    assert!(prepared.body.get("max_tokens").is_none());
    assert_eq!(prepared.body["thinking"], json!({"type": "enabled"}));
    assert!(prepared.body.get("reasoning_effort").is_none());
    assert_eq!(prepared.body["tool_choice"], "auto");
    assert!(prepared.body.get("parallel_tool_calls").is_none());
    assert_eq!(prepared.body["tools"][0]["function"]["name"], "apply_patch");
    assert_eq!(prepared.body["tools"][0]["function"]["strict"], true);
    assert_eq!(
        prepared.body["tools"][0]["function"]["parameters"],
        json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description."
                }
            },
            "required": ["input"],
            "additionalProperties": false
        })
    );
    assert_eq!(
        prepared.body["messages"][0]["reasoning_content"],
        "Need to patch safely."
    );
}

#[test]
fn responses_request_policy_maps_effort_model_and_provider_overrides() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            logical_request(),
            CodexRequestOptions::default(),
        )
        .expect("prepare Responses request");

    assert_eq!(prepared.url, "https://gateway.example/custom/v1/responses");
    assert_eq!(prepared.body["model"], "upstream/model-v2");
    assert_eq!(prepared.body["reasoning"]["effort"], "xhigh");
    assert_eq!(prepared.body["metadata"]["probePolicy"], "shared");
    assert_eq!(prepared.body["stream"], true);
    assert!(prepared.body.get("_privateProbeField").is_none());
    assert!(!policy.fingerprint().is_empty());
    assert!(!policy.credential_fingerprint().is_empty());

    let debug = format!("{policy:?}");
    assert!(!debug.contains("request-policy-secret"));
    assert!(!debug.contains("Bearer forbidden"));
}

#[test]
fn xai_responses_request_policy_applies_the_production_native_compatibility_layer() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["config"] = json!(
        r#"model = "grok-4.6"
model_provider = "xai"
[model_providers.xai]
base_url = "https://api.x.ai/v1"
wire_api = "responses"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [{"model": "grok-4.6", "upstreamModel": "grok-4.6"}]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile xAI request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            json!({
                "model": "grok-4.6",
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "probe"}]}],
                "prompt_cache_retention": "24h",
                "tools": [
                    {
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "Apply a patch.",
                        "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}
                    },
                    {
                        "type": "function",
                        "name": "dynamic_tool",
                        "parameters": {
                            "oneOf": [
                                {"type": "object", "properties": {"mode": {"const": "direct"}}, "required": ["mode"]},
                                {"type": "null"}
                            ]
                        }
                    }
                ]
            }),
            CodexRequestOptions::default(),
        )
        .expect("prepare xAI Responses request");

    assert!(prepared.body.get("prompt_cache_retention").is_none());
    assert_eq!(prepared.body["tools"][0]["type"], "function");
    assert_eq!(prepared.body["tools"][0]["parameters"]["type"], "object");
    assert_eq!(prepared.body["tools"][1]["parameters"]["type"], "object");
    assert!(prepared.body["tools"][1]["parameters"]
        .get("oneOf")
        .is_none());
}

#[test]
fn versioned_custom_api_root_does_not_gain_an_openai_v1_segment() {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["config"] = json!(
        r#"model = "visible-model"
model_provider = "third-party"
[model_providers.third-party]
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
wire_api = "chat"
"#
    );
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile versioned custom API request policy");

    assert_eq!(
        policy
            .prepare_url(CodexRequestTransport::ChatCompletions)
            .expect("prepare Chat endpoint"),
        "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
    );
    assert_eq!(
        policy
            .prepare_url(CodexRequestTransport::Responses)
            .expect("prepare Responses endpoint"),
        "https://open.bigmodel.cn/api/coding/paas/v4/responses"
    );
}

#[test]
fn responses_request_policy_falls_back_unknown_codex_role_model_to_provider_default() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["config"] = json!(
        r#"model = "grok-4.6"
model_provider = "xai"
[model_providers.xai]
base_url = "https://api.x.ai/v1"
wire_api = "responses"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [
            {"model": "grok-4.6", "upstreamModel": "grok-4.6"},
            {"model": "grok-4.5", "upstreamModel": "grok-4.5"}
        ]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile xAI request policy");

    let prepared = policy
        .prepare_protocol_body(
            CodexRequestTransport::Responses,
            json!({"model": "gpt-5.6-sol", "input": "continue"}),
            &CodexRequestOptions::default(),
        )
        .expect("prepare native Responses body");

    assert_eq!(prepared["model"], "grok-4.6");
}

#[test]
fn managed_provider_cannot_compile_into_active_probe_policy() {
    let mut provider = third_party_provider("openai_responses");
    provider.meta.as_mut().unwrap().provider_type = Some("codex_oauth".to_string());

    assert!(CodexThirdPartyRequestPolicy::compile(&provider).is_err());
}

#[test]
fn openai_request_policy_preserves_standard_tool_schema_and_summary_replay() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let logical = realistic_codex_tool_request();
    let original_schema = logical["tools"][0]["parameters"].clone();

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            logical,
            CodexRequestOptions::default(),
        )
        .expect("prepare strict OpenAI Responses request");

    assert_eq!(prepared.body["tools"][0]["parameters"], original_schema);
    assert_eq!(
        prepared.body["input"][0]["summary"][0]["text"],
        "Plan the next automation update."
    );
    assert_eq!(
        prepared.body["input"][0]["encrypted_content"],
        "opaque-official-replay"
    );
    assert!(prepared.body["input"][0].get("content").is_none());
}

#[test]
fn moonshot_request_policy_compiles_realistic_codex_schema_for_responses() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile tool schema into production Moonshot dialect");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("$defs").is_none());
    assert!(schema["properties"]["destination"].get("$ref").is_none());
    assert_eq!(schema["properties"]["destination"]["type"], "object");
    assert_eq!(
        schema["properties"]["destination"]["properties"]["kind"]["type"],
        "string"
    );
    assert!(schema["properties"]["mode"].get("oneOf").is_none());
    assert_eq!(
        schema["properties"]["mode"]["anyOf"][0]["enum"],
        json!(["create"])
    );
    assert_eq!(schema["properties"]["tags"]["minItems"], 1);
    assert_eq!(schema["properties"]["tags"]["maxItems"], 8);
    assert_eq!(schema["properties"]["tags"]["items"]["minLength"], 1);
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["trace"]["minLength"],
        2
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["trace"]["maxLength"],
        64
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["priority"]["minimum"],
        1
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["priority"]["maximum"],
        10
    );
    assert_eq!(
        schema["properties"]["futureField"]["anyOf"]
            .as_array()
            .map(Vec::len),
        Some(6)
    );
}

#[test]
fn moonshot_schema_strips_unsupported_title_annotations_without_losing_supported_metadata() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "find_workspace_file",
            "parameters": {
                "type": "object",
                "title": "Workspace query",
                "description": "Locate one file in the workspace.",
                "properties": {
                    "query": {
                        "type": "string",
                        "title": "Search text",
                        "description": "Text to find.",
                        "default": "README"
                    }
                },
                "required": ["query"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("unsupported title annotations should be removed from Moonshot MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("title").is_none());
    assert!(schema["properties"]["query"].get("title").is_none());
    assert_eq!(schema["description"], "Locate one file in the workspace.");
    assert_eq!(
        schema["properties"]["query"]["description"],
        "Text to find."
    );
    assert_eq!(schema["properties"]["query"]["default"], "README");
}

#[test]
fn moonshot_schema_strips_comments_that_cannot_affect_tool_arguments() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "read_workspace_file",
            "parameters": {
                "type": "object",
                "$comment": "Generated by a JSON Schema producer.",
                "properties": {
                    "path": {
                        "type": "string",
                        "$comment": "This annotation is not sent to the model.",
                        "description": "Absolute file path."
                    }
                },
                "required": ["path"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("$comment should be removed because it has no instance semantics");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("$comment").is_none());
    assert!(schema["properties"]["path"].get("$comment").is_none());
    assert_eq!(
        schema["properties"]["path"]["description"],
        "Absolute file path."
    );
}

#[test]
fn moonshot_schema_projects_root_object_union_for_real_codex_dynamic_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "mcp__codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"enum": ["create", "suggested_create"]},
                            "name": {"type": "string"},
                            "prompt": {"type": "string"}
                        },
                        "required": ["mode", "name", "prompt"],
                        "additionalProperties": false
                    },
                    {"type": "null"}
                ]
            }
        }]
    });

    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            body.clone(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("root object union should compile for strict Responses providers");
    let chat = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("root object union should compile for strict Chat providers");
    let responses_tool = &responses.body["tools"][0];
    let responses_schema = &responses_tool["parameters"];
    let chat_tool = &chat.body["tools"][0]["function"];
    let chat_schema = &chat_tool["parameters"];

    assert_eq!(responses_schema, chat_schema);
    assert_eq!(responses_schema["type"], "object");
    assert!(responses_schema.get("oneOf").is_none());
    assert!(responses_schema.get("anyOf").is_none());
    assert_eq!(responses_schema["required"], json!(["mode"]));
    assert_eq!(
        responses_schema["properties"]["mode"]["anyOf"],
        json!([
            {"type": "string", "enum": ["view"]},
            {"type": "string", "enum": ["create", "suggested_create"]}
        ])
    );
    assert_eq!(responses_schema["additionalProperties"], false);
    assert_eq!(responses_tool["strict"], false);
    assert_eq!(chat_tool["strict"], false);
}

#[test]
fn moonshot_schema_compiles_combined_root_union_and_nested_ref_siblings() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "destination": {"$ref": "#/$defs/__schema20"}
                        },
                        "required": ["mode", "destination"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"enum": ["create", "suggested_create"]},
                            "destination": {
                                "$ref": "#/$defs/__schema20",
                                "description": "Destination selected by the user."
                            }
                        },
                        "required": ["mode", "destination"],
                        "additionalProperties": false
                    },
                    {"type": "null"}
                ],
                "$defs": {
                    "__schema20": {
                        "$ref": "#/$defs/Destination",
                        "type": "object"
                    },
                    "Destination": {
                        "type": "object",
                        "properties": {
                            "kind": {"enum": ["local", "thread"]},
                            "targetThreadId": {"type": ["string", "null"]}
                        },
                        "required": ["kind"],
                        "additionalProperties": false
                    }
                }
            }
        }]
    });
    let options = CodexRequestOptions {
        tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
        ..CodexRequestOptions::default()
    };

    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            body.clone(),
            options.clone(),
        )
        .expect("combined dynamic schema should compile for Responses");
    let chat = policy
        .prepare(CodexRequestTransport::ChatCompletions, body, options)
        .expect("combined dynamic schema should compile for Chat Completions");
    let responses_tool = &responses.body["tools"][0];
    let responses_schema = &responses_tool["parameters"];
    let chat_tool = &chat.body["tools"][0]["function"];
    let chat_schema = &chat_tool["parameters"];

    assert_eq!(responses_schema, chat_schema);
    assert_eq!(responses_schema["type"], "object");
    assert!(responses_schema.get("oneOf").is_none());
    assert!(responses_schema.get("anyOf").is_none());
    assert!(responses_schema.get("$defs").is_none());
    assert!(!responses_schema.to_string().contains("\"$ref\""));
    let destination_variants = responses_schema["properties"]["destination"]["anyOf"]
        .as_array()
        .expect("both destination branches remain available");
    assert_eq!(destination_variants.len(), 2);
    assert!(destination_variants.iter().all(|variant| {
        variant["type"] == "object"
            && variant["properties"]["kind"]["type"] == "string"
            && variant["properties"]["targetThreadId"]["anyOf"].is_array()
    }));
    assert_eq!(responses_tool["strict"], false);
    assert_eq!(chat_tool["strict"], false);
}

#[test]
fn moonshot_schema_compilation_is_identical_after_chat_tool_shape_conversion() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_chat"))
        .expect("compile third-party request policy");
    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Responses request");
    let chat = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Chat request");

    assert_eq!(
        chat.body["tools"][0]["function"]["parameters"],
        responses.body["tools"][0]["parameters"]
    );
}

#[test]
fn upstream_protocol_moonshot_ref_siblings_are_rewritten_after_dialect_compilation() {
    let policy = CodexThirdPartyRequestPolicy::compile(&moonshot_chat_provider())
        .expect("compile Moonshot request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "$ref": "#/$defs/Query",
                        "description": "query to run"
                    }
                },
                "$defs": {"Query": {"type": "string"}}
            }
        }]
    });

    let openai = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body.clone(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::OpenAi),
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("OpenAI schema dialect should preserve the conjunction");
    let query = &openai.body["tools"][0]["function"]["parameters"]["properties"]["query"];
    assert!(query.get("$ref").is_none());
    assert_eq!(query["allOf"], json!([{"$ref": "#/$defs/Query"}]));
    assert_eq!(query["description"], "query to run");

    policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("MFJS compilation must run before the Moonshot wire rewrite");
}

#[test]
fn upstream_protocol_chat_history_omit_does_not_inject_reasoning_content() {
    let policy = CodexThirdPartyRequestPolicy::compile(&moonshot_chat_provider())
        .expect("compile Moonshot request policy");
    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            json!({
                "model": "visible-model",
                "input": [
                    {
                        "type": "function_call",
                        "id": "fc_1",
                        "call_id": "call_1",
                        "name": "lookup",
                        "arguments": "{}"
                    },
                    {
                        "type": "function_call_output",
                        "call_id": "call_1",
                        "output": "done"
                    }
                ]
            }),
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Kimi/Moonshot Chat replay");

    assert!(prepared.body["messages"][0]
        .get("reasoning_content")
        .is_none());
}

#[test]
fn reasoning_text_replay_is_opt_in_for_responses_dialect() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningTextContent),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare DeepSeek-style replay request");
    let replay = &prepared.body["input"][0];

    assert_eq!(
        replay["content"],
        json!([{
            "type": "reasoning_text",
            "text": "Plan the next automation update."
        }])
    );
    assert_eq!(
        replay["summary"],
        json!([]),
        "strict Responses replay keeps the required summary field empty instead of relabeling raw reasoning as a summary"
    );
    assert!(replay.get("encrypted_content").is_none());
}

#[test]
fn deepseek_responses_keeps_placeholder_reasoning_for_encrypted_only_history() {
    let policy = CodexThirdPartyRequestPolicy::compile(&{
        let mut provider = third_party_provider("openai_responses");
        provider.settings_config["base_url"] = json!("https://api.deepseek.com/v1");
        provider.settings_config["config"] = json!(
            r#"model = "deepseek-flash"
model_provider = "third-party"
[model_providers.third-party]
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
        );
        provider
    })
    .expect("compile DeepSeek request policy");
    let body = json!({
        "model": "deepseek-flash",
        "input": [
            {"type": "reasoning", "id": "rs_enc", "summary": [],
             "encrypted_content": "gAAAAAencrypted-only"},
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "hi"}]}
        ]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningTextContent),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare DeepSeek replay");
    let replay = &prepared.body["input"][0];
    assert_eq!(
        replay["content"],
        json!([{ "type": "reasoning_text", "text": " " }])
    );
    assert_eq!(replay["summary"], json!([]));
    assert!(replay.get("encrypted_content").is_none());
}

#[test]
fn generic_responses_still_drops_encrypted_only_reasoning_history() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": [
            {"type": "reasoning", "id": "rs_enc", "summary": [],
             "encrypted_content": "gAAAAAencrypted-only"},
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "hi"}]}
        ]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningTextContent),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare generic replay");
    assert_eq!(prepared.body["input"].as_array().unwrap().len(), 1);
    assert_eq!(prepared.body["input"][0]["role"], "user");
}

#[test]
fn third_party_native_responses_replaces_compaction_history_items() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            json!({
                "model": "visible-model",
                "input": [
                    {"type": "compaction", "encrypted_content": "gAAAAAopaque"},
                    {"type": "message", "role": "user",
                     "content": [{"type": "input_text", "text": "hi"}]}
                ]
            }),
            CodexRequestOptions::default(),
        )
        .expect("prepare third-party Responses request");
    let input = prepared.body["input"].as_array().expect("input array");
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[0]["role"], "user");
    assert!(input[0]["content"][0]["text"]
        .as_str()
        .is_some_and(|text| text.contains("details are not readable")));
    assert_eq!(input[1]["content"][0]["text"], "hi");
}

#[test]
fn moonshot_schema_requires_an_object_root_even_when_codex_omits_root_type() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "search_workspace",
            "parameters": {
                "properties": {
                    "query": {"type": "string"}
                },
                "required": ["query"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile an object-shaped Codex tool for Moonshot");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["query"]["type"], "string");
    assert!(schema.get("anyOf").is_none());
}

#[test]
fn moonshot_schema_drops_unrepresentable_composition_tool_and_sends_the_request() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "merge_guarded_settings",
            "parameters": {
                "type": "object",
                "allOf": [
                    {"properties": {"source": {"type": "string"}}},
                    {"properties": {"accountId": {"type": "string"}}}
                ]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a broken tool must not poison the whole request");

    assert_eq!(
        prepared.body["tools"],
        json!([]),
        "the unrepresentable tool must be dropped instead of being sent"
    );
}

#[test]
fn moonshot_schema_drops_semantic_constraint_and_tuple_item_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    for (tool_name, property_schema) in [
        (
            "pattern_guard",
            json!({"type": "string", "pattern": "^[a-z]+$"}),
        ),
        (
            "tuple_guard",
            json!({"type": "array", "items": [{"type": "string"}, {"type": "integer"}]}),
        ),
    ] {
        let body = json!({
            "model": "visible-model",
            "input": "probe",
            "tools": [{
                "type": "function",
                "name": tool_name,
                "parameters": {
                    "type": "object",
                    "properties": {"value": property_schema}
                }
            }]
        });

        let prepared = policy
            .prepare(
                CodexRequestTransport::Responses,
                body,
                CodexRequestOptions {
                    tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                    ..CodexRequestOptions::default()
                },
            )
            .expect("unsupported MFJS constructs must fail open by dropping the tool");

        assert_eq!(
            prepared.body["tools"],
            json!([]),
            "{tool_name}: the tool must not be sent in a loosened form"
        );
    }
}

#[test]
fn moonshot_schema_drops_format_annotations_and_disables_strict_validation() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "format_annotation",
            "strict": true,
            "parameters": {
                "type": "object",
                "properties": {
                    "host": {"type": "string", "format": "hostname", "minLength": 1}
                },
                "required": ["host"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("format is an annotation and can be removed without changing instance shape");
    let tool = &prepared.body["tools"][0];

    assert!(tool["parameters"]["properties"]["host"]
        .get("format")
        .is_none());
    assert_eq!(tool["parameters"]["properties"]["host"]["minLength"], 1);
    assert_eq!(tool["strict"], false);
}

#[test]
fn moonshot_schema_relaxes_overlapping_one_of_to_non_strict_any_of() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "exclusive_choice",
            "parameters": {
                "type": "object",
                "properties": {
                    "value": {
                        "oneOf": [
                            {"type": "number"},
                            {"type": "integer"}
                        ]
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("overlapping oneOf must fail open as a non-strict anyOf");
    let tool = &prepared.body["tools"][0];
    let value = &tool["parameters"]["properties"]["value"];

    assert_eq!(
        value["anyOf"]
            .as_array()
            .expect("oneOf must be widened to anyOf")
            .len(),
        2,
        "both branches must survive the widening: {value}"
    );
    assert!(
        value.get("oneOf").is_none(),
        "oneOf must be replaced: {value}"
    );
    assert_eq!(
        tool.get("strict").and_then(Value::as_bool),
        Some(false),
        "a widened union must mark the tool non-strict"
    );
}

#[test]
fn moonshot_schema_projects_nested_root_union_branches_for_codex_dynamic_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    },
                    {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "mode": {"const": "create"},
                                    "projectId": {"type": "string"}
                                },
                                "required": ["mode", "projectId"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "mode": {"const": "create"},
                                    "targetThreadId": {"type": "string"}
                                },
                                "required": ["mode"],
                                "additionalProperties": false
                            }
                        ]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "delete"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    }
                ]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("nested callable root-union branches should project for MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert!(schema.get("oneOf").is_none());
    assert!(schema.get("anyOf").is_none());
    assert_eq!(schema["required"], json!(["mode"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["id"]["type"], "string");
    assert_eq!(schema["properties"]["projectId"]["type"], "string");
    assert_eq!(schema["properties"]["targetThreadId"]["type"], "string");
    assert_eq!(
        schema["properties"]["mode"]["anyOf"]
            .as_array()
            .expect("all operation modes remain available")
            .len(),
        3
    );
    assert_eq!(prepared.body["tools"][0]["strict"], false);
}

#[test]
fn moonshot_schema_flattens_root_union_branches_reachable_through_local_refs() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "mcp__codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {"$ref": "#/$defs/create_or_heartbeat"},
                    {"$ref": "#/$defs/view"}
                ],
                "$defs": {
                    "view": {
                        "type": "object",
                        "properties": {"mode": {"const": "view"}},
                        "required": ["mode"],
                        "additionalProperties": false
                    },
                    "create_or_heartbeat": {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {"mode": {"const": "create"}},
                                "required": ["mode"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {"mode": {"const": "heartbeat"}},
                                "required": ["mode"],
                                "additionalProperties": false
                            }
                        ]
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("local-ref root-union branches should flatten for MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert!(schema.get("oneOf").is_none());
    assert!(schema.get("anyOf").is_none());
    assert_eq!(schema["required"], json!(["mode"]));
    assert_eq!(
        schema["properties"]["mode"]["anyOf"]
            .as_array()
            .expect("view/create/heartbeat modes remain available")
            .len(),
        3
    );
    assert_eq!(prepared.body["tools"][0]["strict"], false);
}

#[test]
fn moonshot_schema_merges_supported_ref_and_any_of_constraints_without_losing_them() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "bounded_choice",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "$ref": "#/$defs/name",
                        "minLength": 5
                    },
                    "code": {
                        "type": "string",
                        "minLength": 3,
                        "anyOf": [
                            {"maxLength": 8},
                            {"enum": ["fallback"]}
                        ]
                    }
                },
                "$defs": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 50
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("supported MFJS bounds can be merged exactly");
    let properties = &prepared.body["tools"][0]["parameters"]["properties"];

    assert_eq!(properties["name"]["type"], "string");
    assert_eq!(properties["name"]["minLength"], 5);
    assert_eq!(properties["name"]["maxLength"], 50);
    assert_eq!(properties["code"]["anyOf"][0]["type"], "string");
    assert_eq!(properties["code"]["anyOf"][0]["minLength"], 3);
    assert_eq!(properties["code"]["anyOf"][0]["maxLength"], 8);
    assert_eq!(properties["code"]["anyOf"][1]["type"], "string");
    assert_eq!(properties["code"]["anyOf"][1]["minLength"], 3);
    assert_eq!(properties["code"]["anyOf"][1]["enum"], json!(["fallback"]));
}

#[test]
fn moonshot_schema_compiles_recursive_local_refs_and_drops_remote_ref_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let recursive = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "walk_tree",
            "parameters": {
                "type": "object",
                "properties": {
                    "root": {"$ref": "#/$defs/node"}
                },
                "required": ["root"],
                "$defs": {
                    "node": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "children": {
                                "type": "array",
                                "items": {"$ref": "#/$defs/node"}
                            }
                        },
                        "required": ["name", "children"]
                    }
                }
            }
        }]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            recursive,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile recursive local refs into root-level MFJS definitions");
    let schema = &prepared.body["tools"][0]["parameters"];
    let definitions = schema["$defs"]
        .as_object()
        .expect("recursive aliases live at the schema root");

    assert_eq!(definitions.len(), 1);
    let recursive_ref = definitions
        .values()
        .next()
        .and_then(|definition| definition.pointer("/properties/children/items/$ref"))
        .and_then(Value::as_str)
        .expect("recursive child keeps a local MFJS ref");
    assert!(recursive_ref.starts_with("#/$defs/"));

    let remote = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "remote_lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"$ref": "https://schemas.example/query.json"}
                }
            }
        }]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            remote,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a remote-ref tool must be dropped, not fail the whole request");

    assert_eq!(
        prepared.body["tools"],
        json!([]),
        "remote refs cannot reach Moonshot; the tool must be dropped"
    );
}

#[test]
fn provider_override_tools_are_dropped_when_invalid_after_the_final_body_merge() {
    let mut provider = third_party_provider("openai_responses");
    provider
        .meta
        .as_mut()
        .expect("provider meta")
        .local_proxy_request_overrides
        .as_mut()
        .expect("provider overrides")
        .body = Some(json!({
        "additional_tools": [{
            "namespace": "settings",
            "tools": [{
                "type": "function",
                "name": "save_provider",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mode": {"const": "save", "pattern": "^save$"}
                    },
                    "required": ["mode"]
                }
            }]
        }]
    }));
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");

    let body = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            json!({"model": "visible-model", "input": "probe"}),
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("an invalid provider override tool must be dropped, not fail the request");

    assert_eq!(
        body["additional_tools"][0]["namespace"],
        json!("settings"),
        "the namespace wrapper must survive the tool-level drop"
    );
    assert_eq!(
        body["additional_tools"][0]["tools"],
        json!([]),
        "the invalid tool must not be sent in a loosened form"
    );
}

#[test]
fn moonshot_schema_drops_required_property_forbidden_by_additional_properties() {
    let provider = third_party_provider("openai_responses");
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");
    let request = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "closed_required_property",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": ["missing"],
                "additionalProperties": false
            }
        }]
    });

    let body = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            request,
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a required property forbidden by the source schema must fail open");

    assert_eq!(
        body["tools"],
        json!([]),
        "the unsatisfiable tool must be dropped instead of failing the request"
    );
}

#[test]
fn moonshot_schema_preserves_required_property_additional_properties_constraint() {
    let provider = third_party_provider("openai_responses");
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");
    let request = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "typed_required_property",
            "parameters": {
                "type": "object",
                "required": ["payload"],
                "additionalProperties": {
                    "type": "string",
                    "minLength": 2
                }
            }
        }]
    });

    let prepared = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            request,
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("the additionalProperties schema can be copied exactly");

    assert_eq!(
        prepared["tools"][0]["parameters"]["properties"]["payload"],
        json!({"type": "string", "minLength": 2})
    );
}

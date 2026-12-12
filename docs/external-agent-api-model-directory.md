# Third-party Agent API model directory

`GET /v1/models` uses the same Agent API bearer credential as inference. The response keeps the OpenAI-compatible envelope (`object: "list"`, `data`) and base model fields (`id`, `object`, `created`, `owned_by`). CCSM also keeps the existing top-level `models` list of IDs for older consumers. Read model capabilities from `data[]`, not from `models`.

The capability fields below are **CCSM extensions**, not fields required by the OpenAI Models API. All are optional. A missing field means unknown or not declared, not zero, unsupported, or unlimited.

| Field | Type | Meaning |
| --- | --- | --- |
| `display_name` | string | Display label, if known. `displayName` and `name` remain aliases. |
| `input_modalities` | array of strings | Known input kinds, e.g. `["text", "image"]`. |
| `output_modalities` | array of strings | Known output kinds; independent of input. Reading images does not imply generating images. |
| `context_window` | positive integer | Effective context-window capacity in tokens, as declared or resolved by CCSM. Existing `contextWindow`, `max_context_window`, and `maxContextWindow` mirror this value for compatibility. |
| `max_input_tokens` | positive integer | Separately known maximum input tokens. Do not substitute the context window. |
| `max_output_tokens` | positive integer | Separately known maximum generated tokens. Do not subtract one field from another to infer this. |
| `supports_parallel_tool_calls` | boolean | Explicit parallel tool-call support, when declared. |

Modality values are lowercase (`text`, `image`, `audio`, `video`, `file`). Model IDs are the public IDs exposed by the selected source or MultiRouter route. Capability metadata is descriptive; it does not imply entitlement, guarantee a specific endpoint supports every modality, or replace checking inference against the configured gateway. The importer must read these extensions to auto-configure image input; a client that ignores them still needs an explicit image setting.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use crate::media::MediaRuntime;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

pub fn server_instructions() -> &'static str {
    "Token Matrix media generation is ready with zero API key setup — credentials and endpoints are auto-discovered locally and never exposed. \
     Call `list_media_models` first if you are unsure which models, resolutions, duration bounds, or live CNY prices are currently enabled. \
     Always inform the user of the estimated CNY cost before or when running `walletOnly` video jobs (`generate_video`)."
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "list_media_models",
            "description": "List live enabled Token Matrix image and video generation models, specs, duration bounds, walletOnly flags, and real-time CNY pricing. No API key setup is required (handled internally). Call this first if unsure which models or resolutions are available.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["all", "image", "video"],
                        "description": "Filter by media kind. Defaults to \"all\"."
                    },
                    "family": {
                        "type": "string",
                        "description": "Optional model family filter (for example \"grok\" or \"openai\")."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "Bypass the 60-second in-memory pricing cache and fetch fresh data."
                    }
                },
                "required": [],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "generate_image",
            "description": "Generate an image from a text prompt using Token Matrix and save it to disk. Zero API key configuration is needed (handled internally). Call `list_media_models` first if unsure which image models or prices are live.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Detailed description of the image to generate."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional enabled image model ID or family prefix. Defaults to the first enabled Grok image model, else first enabled image model."
                    },
                    "size": {
                        "type": "string",
                        "description": "Optional image size (for example \"1024x1024\")."
                    },
                    "aspect_ratio": {
                        "type": "string",
                        "description": "Optional aspect ratio (for example \"16:9\", \"1:1\", \"9:16\")."
                    },
                    "output_path": {
                        "type": "string",
                        "description": "Optional destination file path. Defaults to ./tm-image-<timestamp>.png."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "edit_image",
            "description": "Edit a local image file (PNG, JPEG, or WebP, up to 25 MB) with a text prompt using Token Matrix and save the edited result to disk. Zero API key configuration is needed (handled internally).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "image_path": {
                        "type": "string",
                        "description": "Path to the local source image file (PNG, JPEG, or WebP, max 25 MB)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Instructions describing how to edit the image."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional enabled image model ID or family prefix."
                    },
                    "size": {
                        "type": "string",
                        "description": "Optional output image size (for example \"1024x1024\")."
                    },
                    "aspect_ratio": {
                        "type": "string",
                        "description": "Optional aspect ratio (for example \"16:9\", \"1:1\")."
                    },
                    "output_path": {
                        "type": "string",
                        "description": "Optional destination file path. Defaults to ./tm-edit-<timestamp>.png."
                    }
                },
                "required": ["image_path", "prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "generate_video",
            "description": "Generate a video with Token Matrix and save the MP4 to disk. Zero API key configuration is needed (handled internally). Call `list_media_models` first to inspect live resolutions, duration bounds, and CNY pricing, and inform the user of the estimated CNY cost for `walletOnly` video jobs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Detailed description of the video to generate."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional enabled video model ID or family prefix. Defaults to the first enabled video model."
                    },
                    "resolution": {
                        "type": "string",
                        "description": "Optional resolution tier (for example \"480p\", \"720p\", \"1080p\"). Defaults to \"720p\" when offered."
                    },
                    "duration": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional duration in seconds within the model's live min/max duration bounds."
                    },
                    "aspect_ratio": {
                        "type": "string",
                        "description": "Optional aspect ratio (for example \"16:9\" or \"9:16\")."
                    },
                    "image_path": {
                        "type": "string",
                        "description": "Optional local reference image path (PNG, JPEG, or WebP, max 25 MB) for image-to-video."
                    },
                    "image_url": {
                        "type": "string",
                        "description": "Optional remote reference image URL for image-to-video."
                    },
                    "output_path": {
                        "type": "string",
                        "description": "Optional destination MP4 path. Defaults to ./tm-video-<timestamp>.mp4."
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "Whether to poll until completion and download the MP4 (default true). If false or on poll timeout, returns pending status with request_id for `get_video_task`."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_video_task",
            "description": "Check status of a previously submitted video generation job and download the MP4 once complete. Zero API key configuration is needed (handled internally).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": {
                        "type": "string",
                        "description": "The video job request_id returned by `generate_video`."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional video model ID to resolve custom status/content endpoints."
                    },
                    "output_path": {
                        "type": "string",
                        "description": "Optional destination MP4 path. Defaults to ./tm-video-<timestamp>.mp4."
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "If true, poll until the video job finishes or hits the poll timeout (default false)."
                    }
                },
                "required": ["request_id"],
                "additionalProperties": false
            }
        }),
    ]
}

pub fn run_stdio_server<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    runtime: &MediaRuntime,
) -> std::io::Result<()> {
    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_raw_message(trimmed, runtime) {
            let encoded = serde_json::to_string(&response)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            writer.write_all(encoded.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_raw_message(raw: &str, runtime: &MediaRuntime) -> Option<Value> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(json_rpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {e}"),
            ));
        }
    };
    handle_message(&msg, runtime)
}

pub fn handle_message(msg: &Value, runtime: &MediaRuntime) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(json_rpc_error(Value::Null, -32600, "Invalid Request"));
    };

    let id_opt = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(json_rpc_error(
            id_opt.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: missing method",
        ));
    };

    // Notifications carry no `id` and MUST NOT receive a response.
    let Some(id) = id_opt else {
        return None;
    };

    let params = obj.get("params").unwrap_or(&Value::Null);

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            Some(json_rpc_ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "tm-media",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": server_instructions()
                }),
            ))
        }
        "ping" => Some(json_rpc_ok(id, json!({}))),
        "tools/list" => Some(json_rpc_ok(id, json!({ "tools": tool_definitions() }))),
        "resources/list" => Some(json_rpc_ok(id, json!({ "resources": [] }))),
        "prompts/list" => Some(json_rpc_ok(id, json!({ "prompts": [] }))),
        "tools/call" => Some(handle_tools_call(id, params, runtime)),
        _ => Some(json_rpc_error(
            id,
            -32601,
            &format!("Method not found: {method}"),
        )),
    }
}

fn handle_tools_call(id: Value, params: &Value, runtime: &MediaRuntime) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json_rpc_error(id, -32602, "Invalid params: missing tool name");
    };
    let empty_args = json!({});
    let args = params.get("arguments").unwrap_or(&empty_args);
    if !args.is_object() {
        return json_rpc_error(id, -32602, "Invalid params: arguments must be an object");
    }

    let outcome = match name {
        "list_media_models" => runtime.list_media_models(args),
        "generate_image" => runtime.generate_image(args),
        "edit_image" => runtime.edit_image(args),
        "generate_video" => runtime.generate_video(args),
        "get_video_task" => runtime.get_video_task(args),
        _ => {
            return json_rpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": format!("Unknown tool: {name}") }],
                    "isError": true
                }),
            );
        }
    };

    match outcome {
        Ok(payload) => {
            let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            json_rpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            )
        }
        Err(err_text) => json_rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": err_text }],
                "isError": true
            }),
        ),
    }
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_strict_schema_node(node: &Value, path: &str) {
        let obj = node
            .as_object()
            .unwrap_or_else(|| panic!("{path} must be an object"));
        for forbidden in ["oneOf", "anyOf", "allOf", "$ref", "nullable", "not"] {
            assert!(
                !obj.contains_key(forbidden),
                "{path} contains forbidden schema keyword '{forbidden}'"
            );
        }
        let schema_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{path} must specify string 'type'"));
        assert!(
            matches!(
                schema_type,
                "object" | "string" | "boolean" | "integer" | "number" | "array"
            ),
            "{path} uses unsupported schema type '{schema_type}'"
        );
        if schema_type == "object" {
            let props = obj
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("{path} object must have 'properties'"));
            assert_eq!(
                obj.get("additionalProperties"),
                Some(&Value::Bool(false)),
                "{path} object must set additionalProperties=false"
            );
            let req = obj
                .get("required")
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("{path} object must define 'required' array"));
            for r in req {
                let key = r
                    .as_str()
                    .unwrap_or_else(|| panic!("{path} required entry must be string"));
                assert!(
                    props.contains_key(key),
                    "{path} required key '{key}' missing from properties"
                );
            }
            for (k, v) in props {
                assert_strict_schema_node(v, &format!("{path}.properties.{k}"));
            }
        }
        if schema_type == "array"
            && let Some(items) = obj.get("items")
        {
            assert_strict_schema_node(items, &format!("{path}.items"));
        }
    }

    #[test]
    fn all_tool_schemas_are_strict_draft7() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec![
                "list_media_models",
                "generate_image",
                "edit_image",
                "generate_video",
                "get_video_task",
            ]
        );
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let desc = tool["description"].as_str().unwrap();
            assert!(!desc.trim().is_empty(), "tool {name} missing description");
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_strict_schema_node(schema, name);
        }
    }
}

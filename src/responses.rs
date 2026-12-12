//! Responses API <-> chat-completions translation for OpenAI-compatible targets.

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;

pub fn to_chat_request(original: &Value) -> Result<Value, String> {
    let object = original
        .as_object()
        .ok_or_else(|| "expected a JSON object".to_string())?;
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = object.get("instructions").and_then(Value::as_str) {
        if !instructions.is_empty() {
            messages.push(json!({"role": "system", "content": instructions}));
        }
    }
    match object.get("input") {
        Some(Value::String(text)) => messages.push(json!({"role": "user", "content": text})),
        Some(Value::Array(items)) => {
            for item in items {
                messages.extend(translate_input_item(item)?);
            }
        }
        Some(_) => return Err("input must be a string or an array".to_string()),
        None => return Err("input is required".to_string()),
    }

    let mut chat = Map::new();
    chat.insert(
        "model".into(),
        object.get("model").cloned().unwrap_or(Value::Null),
    );
    chat.insert("messages".into(), Value::Array(messages));
    if let Some(value) = object.get("max_output_tokens") {
        chat.insert("max_tokens".into(), value.clone());
    }
    for key in ["temperature", "top_p", "parallel_tool_calls", "user"] {
        if let Some(value) = object.get(key) {
            chat.insert(key.into(), value.clone());
        }
    }
    if let Some(tools) = object.get("tools").and_then(Value::as_array) {
        chat.insert(
            "tools".into(),
            Value::Array(tools.iter().map(translate_tool).collect()),
        );
    }
    if let Some(choice) = object.get("tool_choice") {
        chat.insert("tool_choice".into(), translate_tool_choice(choice));
    }
    let stream = object
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    chat.insert("stream".into(), Value::Bool(stream));
    if stream {
        chat.insert("stream_options".into(), json!({"include_usage": true}));
    }
    Ok(Value::Object(chat))
}

fn translate_input_item(item: &Value) -> Result<Vec<Value>, String> {
    let object = item
        .as_object()
        .ok_or_else(|| "input items must be objects".to_string())?;
    match object.get("type").and_then(Value::as_str) {
        Some("function_call") => {
            let call_id = object
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let arguments = object
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_owned();
            Ok(vec![json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            })])
        }
        Some("function_call_output") => Ok(vec![json!({
            "role": "tool",
            "tool_call_id": object.get("call_id").cloned().unwrap_or(Value::Null),
            "content": object.get("output").cloned().unwrap_or(Value::Null),
        })]),
        _ => {
            let role = object
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_owned();
            let content = match object.get("content") {
                Some(Value::String(text)) => Value::String(text.clone()),
                Some(Value::Array(parts)) => Value::Array(
                    parts
                        .iter()
                        .filter_map(translate_content_part)
                        .collect::<Vec<Value>>(),
                ),
                Some(other) => other.clone(),
                None => Value::String(String::new()),
            };
            Ok(vec![json!({"role": role, "content": content})])
        }
    }
}

fn translate_content_part(part: &Value) -> Option<Value> {
    let object = part.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some("input_text") | Some("output_text") | Some("text") => Some(json!({
            "type": "text",
            "text": object.get("text").cloned().unwrap_or(Value::String(String::new())),
        })),
        Some("input_image") => {
            let url = object
                .get("image_url")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    object
                        .get("image_url")
                        .and_then(|value| value.get("url"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })?;
            Some(json!({"type": "image_url", "image_url": {"url": url}}))
        }
        Some("refusal") => Some(json!({
            "type": "text",
            "text": object.get("refusal").cloned().unwrap_or(Value::String(String::new())),
        })),
        _ => None,
    }
}

fn translate_tool(tool: &Value) -> Value {
    let object = tool.as_object().cloned().unwrap_or_default();
    if object.get("type").and_then(Value::as_str) == Some("function")
        && object.get("function").is_none()
    {
        let mut function = Map::new();
        for key in ["name", "description", "parameters", "strict"] {
            if let Some(value) = object.get(key) {
                function.insert(key.into(), value.clone());
            }
        }
        return json!({"type": "function", "function": Value::Object(function)});
    }
    tool.clone()
}

fn translate_tool_choice(choice: &Value) -> Value {
    match choice {
        Value::String(text) => Value::String(text.clone()),
        Value::Object(object) => {
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({"type": "function", "function": {"name": name}})
        }
        other => other.clone(),
    }
}

pub fn from_chat_response(chat: &Value, original: &Value, model: &str) -> Value {
    let choice = chat
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .cloned()
        .unwrap_or(Value::Null);
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let mut items = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        items.push(message_item(text, 0));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in calls.iter().enumerate() {
            items.push(function_call_item(call, index + 1));
        }
    }
    let incomplete = if finish_reason == "length" {
        json!({"reason": "max_output_tokens"})
    } else {
        Value::Null
    };
    let status = if finish_reason == "length" {
        "incomplete"
    } else {
        "completed"
    };
    let mut response = response_skeleton(original, model);
    response["id"] = json!(response_id(chat.get("id").and_then(Value::as_str), model));
    response["created_at"] = json!(chat
        .get("created")
        .and_then(Value::as_u64)
        .unwrap_or_else(now_secs));
    response["status"] = json!(status);
    response["incomplete_details"] = incomplete;
    response["output"] = Value::Array(items.clone());
    response["output_text"] = json!(output_text(&items));
    response["usage"] = translate_usage(chat.get("usage"));
    response
}

fn message_item(text: &str, index: usize) -> Value {
    json!({
        "id": format!("msg_{index}"),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

fn function_call_item(call: &Value, index: usize) -> Value {
    let function = call.get("function").cloned().unwrap_or(Value::Null);
    json!({
        "id": format!("fc_{index}"),
        "type": "function_call",
        "status": "completed",
        "call_id": call.get("id").cloned().unwrap_or(Value::Null),
        "name": function.get("name").cloned().unwrap_or(Value::Null),
        "arguments": function.get("arguments").cloned().unwrap_or(Value::String("{}".into())),
    })
}

fn output_text(items: &[Value]) -> String {
    items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<&str>>()
        .join("")
}

fn translate_usage(usage: Option<&Value>) -> Value {
    let usage = usage.cloned().unwrap_or(Value::Null);
    let input = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": reasoning},
        "total_tokens": usage.get("total_tokens").and_then(Value::as_u64).unwrap_or(input + output),
    })
}

fn response_skeleton(original: &Value, model: &str) -> Value {
    json!({
        "id": Value::Null,
        "object": "response",
        "created_at": now_secs(),
        "status": "in_progress",
        "error": Value::Null,
        "incomplete_details": Value::Null,
        "instructions": original.get("instructions").cloned().unwrap_or(Value::Null),
        "max_output_tokens": original.get("max_output_tokens").cloned().unwrap_or(Value::Null),
        "model": model,
        "output": Value::Array(Vec::new()),
        "output_text": Value::String(String::new()),
        "parallel_tool_calls": original.get("parallel_tool_calls").cloned().unwrap_or(json!(true)),
        "previous_response_id": Value::Null,
        "reasoning": {"effort": Value::Null, "summary": Value::Null},
        "store": false,
        "temperature": original.get("temperature").cloned().unwrap_or(Value::Null),
        "text": {"format": {"type": "text"}},
        "tool_choice": original.get("tool_choice").cloned().unwrap_or(json!("auto")),
        "tools": original.get("tools").cloned().unwrap_or(Value::Array(Vec::new())),
        "top_p": original.get("top_p").cloned().unwrap_or(Value::Null),
        "truncation": "disabled",
        "usage": Value::Null,
        "user": original.get("user").cloned().unwrap_or(Value::Null),
        "metadata": original.get("metadata").cloned().unwrap_or(json!({})),
    })
}

fn response_id(chat_id: Option<&str>, model: &str) -> String {
    match chat_id {
        Some(id) if !id.is_empty() => format!("resp_{id}"),
        _ => format!("resp_{}", short_hash(model)),
    }
}

fn short_hash(seed: &str) -> String {
    let digest = blake3::hash(seed.as_bytes()).to_hex();
    digest[..16].to_string()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

struct MessageState {
    id: String,
    output_index: u64,
    text: String,
}

struct ToolState {
    id: String,
    output_index: u64,
    call_id: String,
    name: String,
    arguments: String,
}

struct Translator {
    model: String,
    original: Value,
    response_id: String,
    seq: u64,
    started: bool,
    next_output_index: u64,
    message: Option<MessageState>,
    tools: BTreeMap<u64, ToolState>,
    items: Vec<Value>,
    usage: Option<Value>,
    failed: Option<Value>,
}

impl Translator {
    fn new(original: Value, model: String) -> Self {
        Self {
            response_id: format!("resp_{}", short_hash(&model)),
            model,
            original,
            seq: 0,
            started: false,
            next_output_index: 0,
            message: None,
            tools: BTreeMap::new(),
            items: Vec::new(),
            usage: None,
            failed: None,
        }
    }

    fn emit(&mut self, out: &mut VecDeque<Bytes>, name: &str, mut payload: Value) {
        self.seq += 1;
        if let Some(object) = payload.as_object_mut() {
            object.insert("type".into(), json!(name));
            object.insert("sequence_number".into(), json!(self.seq));
        }
        let body = format!(
            "event: {name}\ndata: {}\n\n",
            serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        out.push_back(Bytes::from(body));
    }

    fn ensure_started(&mut self, out: &mut VecDeque<Bytes>) {
        if self.started {
            return;
        }
        self.started = true;
        let mut response = response_skeleton(&self.original, &self.model);
        response["id"] = json!(self.response_id.clone());
        self.emit(out, "response.created", json!({"response": response}));
    }

    fn push_chunk(&mut self, chunk: &Value, out: &mut VecDeque<Bytes>) {
        self.ensure_started(out);
        if let Some(usage) = chunk.get("usage") {
            if !usage.is_null() {
                self.usage = Some(translate_usage(Some(usage)));
            }
        }
        let choices = chunk
            .get("choices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for choice in choices {
            let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    if self.message.is_none() {
                        let id = format!("msg_{}", short_hash(&self.response_id));
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        self.emit(
                            out,
                            "response.output_item.added",
                            json!({
                                "output_index": output_index,
                                "item": {
                                    "id": id,
                                    "type": "message",
                                    "status": "in_progress",
                                    "role": "assistant",
                                    "content": [],
                                },
                            }),
                        );
                        self.emit(
                            out,
                            "response.content_part.added",
                            json!({
                                "item_id": id,
                                "output_index": output_index,
                                "content_index": 0,
                                "part": {"type": "output_text", "text": "", "annotations": []},
                            }),
                        );
                        self.message = Some(MessageState {
                            id,
                            output_index,
                            text: String::new(),
                        });
                    }
                    let (item_id, output_index) = {
                        let Some(state) = self.message.as_mut() else {
                            continue;
                        };
                        state.text.push_str(text);
                        (state.id.clone(), state.output_index)
                    };
                    self.emit(
                        out,
                        "response.output_text.delta",
                        json!({
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": 0,
                            "delta": text,
                        }),
                    );
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let function = call.get("function").cloned().unwrap_or(Value::Null);
                    if !self.tools.contains_key(&index) {
                        let id =
                            format!("fc_{}", short_hash(&format!("{}{index}", self.response_id)));
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let call_id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let name = function
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        self.emit(
                            out,
                            "response.output_item.added",
                            json!({
                                "output_index": output_index,
                                "item": {
                                    "id": id,
                                    "type": "function_call",
                                    "status": "in_progress",
                                    "call_id": call_id,
                                    "name": name,
                                    "arguments": "",
                                },
                            }),
                        );
                        self.tools.insert(
                            index,
                            ToolState {
                                id,
                                output_index,
                                call_id,
                                name,
                                arguments: String::new(),
                            },
                        );
                    }
                    if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                        if !arguments.is_empty() {
                            let (item_id, output_index) = {
                                let Some(state) = self.tools.get_mut(&index) else {
                                    continue;
                                };
                                state.arguments.push_str(arguments);
                                (state.id.clone(), state.output_index)
                            };
                            self.emit(
                                out,
                                "response.function_call_arguments.delta",
                                json!({
                                    "item_id": item_id,
                                    "output_index": output_index,
                                    "delta": arguments,
                                }),
                            );
                        }
                    }
                }
            }
            if choice
                .get("finish_reason")
                .is_some_and(|value| !value.is_null())
            {
                self.close_items(out);
            }
        }
    }

    fn close_items(&mut self, out: &mut VecDeque<Bytes>) {
        if let Some(state) = self.message.take() {
            self.emit(
                out,
                "response.output_text.done",
                json!({
                    "item_id": state.id,
                    "output_index": state.output_index,
                    "content_index": 0,
                    "text": state.text,
                }),
            );
            self.emit(
                out,
                "response.content_part.done",
                json!({
                    "item_id": state.id,
                    "output_index": state.output_index,
                    "content_index": 0,
                    "part": {"type": "output_text", "text": state.text, "annotations": []},
                }),
            );
            let item = json!({
                "id": state.id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": state.text, "annotations": []}],
            });
            self.emit(
                out,
                "response.output_item.done",
                json!({"output_index": state.output_index, "item": item.clone()}),
            );
            self.items.push(item);
        }
        let tools = std::mem::take(&mut self.tools);
        for (_, state) in tools {
            self.emit(
                out,
                "response.function_call_arguments.done",
                json!({
                    "item_id": state.id,
                    "output_index": state.output_index,
                    "arguments": state.arguments,
                }),
            );
            let item = json!({
                "id": state.id,
                "type": "function_call",
                "status": "completed",
                "call_id": state.call_id,
                "name": state.name,
                "arguments": state.arguments,
            });
            self.emit(
                out,
                "response.output_item.done",
                json!({"output_index": state.output_index, "item": item.clone()}),
            );
            self.items.push(item);
        }
    }

    fn finish(&mut self, out: &mut VecDeque<Bytes>) {
        self.ensure_started(out);
        self.close_items(out);
        let mut response = response_skeleton(&self.original, &self.model);
        response["id"] = json!(self.response_id.clone());
        response["status"] = json!(if self.failed.is_some() {
            "failed"
        } else {
            "completed"
        });
        response["error"] = self.failed.clone().unwrap_or(Value::Null);
        response["output"] = Value::Array(self.items.clone());
        response["output_text"] = json!(output_text(&self.items));
        response["usage"] = self.usage.clone().unwrap_or(translate_usage(None));
        let name = if self.failed.is_some() {
            "response.failed"
        } else {
            "response.completed"
        };
        self.emit(out, name, json!({"response": response}));
    }

    fn fail(&mut self, out: &mut VecDeque<Bytes>, message: String) {
        self.failed = Some(json!({"code": "server_error", "message": message}));
        self.finish(out);
    }
}

pub fn translate_stream<S>(
    upstream: S,
    original: Value,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    struct State<S> {
        upstream: Pin<Box<S>>,
        buffer: Vec<u8>,
        translator: Translator,
        pending: VecDeque<Bytes>,
        done: bool,
    }

    let state = State {
        upstream: Box::pin(upstream),
        buffer: Vec::new(),
        translator: Translator::new(original, model),
        pending: VecDeque::new(),
        done: false,
    };

    futures_util::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(bytes) = state.pending.pop_front() {
                return Some((Ok(bytes), state));
            }
            if state.done {
                return None;
            }
            match state.upstream.next().await {
                Some(Ok(chunk)) => {
                    state.buffer.extend_from_slice(&chunk);
                    while let Some(position) = find_separator(&state.buffer) {
                        let event: Vec<u8> = state.buffer.drain(..position).collect();
                        state.buffer.drain(..2);
                        for line in event.split(|byte| *byte == b'\n') {
                            let line = String::from_utf8_lossy(line);
                            let Some(payload) = line.trim().strip_prefix("data:") else {
                                continue;
                            };
                            let payload = payload.trim();
                            if payload == "[DONE]" {
                                continue;
                            }
                            if let Ok(chunk) = serde_json::from_str::<Value>(payload) {
                                state.translator.push_chunk(&chunk, &mut state.pending);
                            }
                        }
                    }
                }
                Some(Err(error)) => {
                    state.translator.fail(
                        &mut state.pending,
                        format!("upstream stream failed: {error}"),
                    );
                    state.done = true;
                }
                None => {
                    state.translator.finish(&mut state.pending);
                    state.done = true;
                }
            }
        }
    })
}

fn find_separator(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|window| window == b"\n\n")
}

//! Implements the OpenAI Chat Completions provider adapter.
use std::collections::BTreeMap;

use async_stream::try_stream;
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use crate::{
    config::ProviderConfig,
    model::{
        ContentPart, ModelInvocation, ModelLatency, ProjectedContent, ProjectedMessage, Role,
        ToolCallContent, Usage,
    },
    Error, Result,
};

use super::{
    apply_body_allowlist, apply_openai_prompt_cache_key,
    attempt::{send_once, Attempt},
    map_sse_error, merge_extra_params, provider_event_error,
    recorder::recorded_headers,
    CallRecorder, FinishReason, ModelEvent, Provider, ProviderStream,
};

#[derive(Default)]
struct ChatToolState {
    call_id: String,
    name: String,
    arguments: String,
    emitted_arguments: usize,
    started: bool,
}

pub struct OpenAiChatProvider {
    client: reqwest::Client,
    config: ProviderConfig,
    recorder: Option<CallRecorder>,
}

impl OpenAiChatProvider {
    pub fn new(client: reqwest::Client, config: ProviderConfig) -> Self {
        Self {
            client,
            config,
            recorder: None,
        }
    }

    pub fn with_recorder(mut self, recorder: Option<CallRecorder>) -> Self {
        self.recorder = recorder;
        self
    }
}

impl Provider for OpenAiChatProvider {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        let client = self.client.clone();
        let config = self.config.clone();
        let recorder = self.recorder.clone();
        Box::pin(try_stream! {
            let ModelInvocation { call_id, request, .. } = invocation;
            tracing::debug!(
                model = %request.model.model_id,
                call_id = %call_id,
                history_len = request.history.len(),
                tools_count = request.prompt.tools.len(),
                "OpenAI Chat provider stream started"
            );
            let messages = openai_chat_messages(&request.prompt.instructions, &request.history)?;
            let mut body = json!({
                "model": request.model.model_id,
                "messages": messages,
                "stream": true,
                "stream_options": {"include_usage": true}
            });
            if !request.prompt.tools.is_empty() {
                body["tools"] = json!(request.prompt.tools.iter().map(|tool| json!({"type":"function","function":{
                    "name": tool.name, "description": tool.description, "parameters": tool.parameters
                }})).collect::<Vec<_>>());
            }
            apply_model(&mut body, &request.model, config.max_output_tokens)?;
            merge_extra_params(&mut body, &request.model.extra_params)?;
            apply_openai_prompt_cache_key(&mut body, &request.model.model_id)?;
            apply_body_allowlist(&mut body, config.allowed_body_fields.as_ref())?;
            let request_headers = recorded_headers(&config, &[("content-type", "application/json")]);
            if let Some(recorder) = &recorder {
                recorder.request(request_headers.clone(), &body).await?;
            }
            let attempt = send_once(
                "OpenAI Chat",
                || client.post(&config.request_url)
                    .bearer_auth(&config.api_key).headers(config.custom_headers.clone()).json(&body),
                &cancellation,
                recorder.as_ref(),
            ).await?;
            let Attempt::Response(response) = attempt else { return };
            yield ModelEvent::Start { model_call_id: call_id };
            let chunk_recorder = recorder.clone();
            let chunks = response.bytes_stream()
                .map(|chunk| chunk.map_err(Error::from))
                .then(move |chunk| {
                    let recorder = chunk_recorder.clone();
                    async move {
                        let chunk = chunk?;
                        if let Some(recorder) = recorder { recorder.response_chunk(&chunk).await?; }
                        Ok::<_, Error>(chunk)
                    }
                });
            let source = chunks.eventsource();
            futures_util::pin_mut!(source);
            let mut text_open = false;
            let mut thinking_open = false;
            let mut reasoning = String::new();
            let mut tools = BTreeMap::<usize, ChatToolState>::new();
            let mut final_usage = None;
            let mut finish = None;
            let mut saw_done_marker = false;
            let mut loop_iteration: u64 = 0;
            loop {
                loop_iteration += 1;
                let event = tokio::select! {
                    _ = cancellation.cancelled() => {
                        tracing::debug!(
                            iteration = loop_iteration,
                            saw_done_marker,
                            tool_count = tools.len(),
                            "OpenAI Chat stream cancelled"
                        );
                        return;
                    }
                    event = source.next() => event,
                };
                let Some(event) = event else {
                    tracing::debug!(
                        iteration = loop_iteration,
                        saw_done_marker,
                        "OpenAI Chat SSE stream ended"
                    );
                    break;
                };
                let event = event.map_err(|error| {
                    tracing::debug!(iteration = loop_iteration, error = %error, "OpenAI Chat SSE event failed");
                    map_sse_error("OpenAI Chat", error)
                })?;
                if event.data == "[DONE]" { saw_done_marker = true; break; }
                let value: Value = serde_json::from_str(&event.data)?;
                if let Some(error) = provider_event_error("OpenAI Chat", &value) {
                    Err(error)?;
                }
                if let Some(usage) = value.get("usage").filter(|value| !value.is_null()) {
                    final_usage = Some(openai_usage(usage));
                }
                let Some(choice) = value.get("choices").and_then(Value::as_array).and_then(|values| values.first()) else { continue; };
                let delta = choice.get("delta").unwrap_or(&Value::Null);
                if let Some(reasoning_delta) = delta.get("reasoning_content").or_else(|| delta.get("reasoning")).and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    if !thinking_open { thinking_open = true; yield ModelEvent::ThinkingStart; }
                    reasoning.push_str(reasoning_delta);
                    yield ModelEvent::ThinkingDelta(reasoning_delta.into());
                }
                if let Some(content) = delta.get("content").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                    if !text_open { text_open = true; yield ModelEvent::TextStart; }
                    yield ModelEvent::TextDelta(content.into());
                }
                if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (position, tool) in tool_deltas.iter().enumerate() {
                        let index = tool.get("index").and_then(Value::as_u64).map_or(position, |index| index as usize);
                        let id = tool.get("id").and_then(Value::as_str);
                        let function = tool.get("function").unwrap_or(&Value::Null);
                        let name = function.get("name").and_then(Value::as_str);
                        let arguments = chat_tool_argument_fragment(function);
                        for event in update_chat_tool(index, id, name, arguments.as_deref(), &mut tools) { yield event; }
                    }
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    finish = Some(map_finish(reason, !tools.is_empty()));
                }
            }
            if thinking_open { yield ModelEvent::ThinkingEnd; }
            if text_open { yield ModelEvent::TextEnd; }
            if streamed_tools_need_argument_recovery(&body, &tools) && !cancellation.is_cancelled() {
                match recover_chat_tool_calls(&client, &config, &body, &cancellation, recorder.as_ref()).await {
                    Ok(Some(recovered)) => {
                        tracing::debug!(
                            tool_count = recovered.tools.len(),
                            "OpenAI Chat recovered tool arguments from a non-streaming request"
                        );
                        if let Some(usage) = recovered.usage {
                            final_usage = Some(match final_usage.take() {
                                Some(mut existing) => {
                                    existing += usage;
                                    existing
                                }
                                None => usage,
                            });
                        }
                        for (index, tool) in recovered.tools.into_iter().enumerate() {
                            yield ModelEvent::ToolCallStart { index, call_id: tool.call_id.clone(), name: tool.name.clone() };
                            if !tool.arguments.is_empty() {
                                yield ModelEvent::ToolCallArgumentsDelta { index, delta: tool.arguments };
                            }
                            yield ModelEvent::ToolCallEnd { index };
                        }
                        if let Some(usage) = final_usage { yield ModelEvent::Usage(usage); }
                        let finish = finish.or_else(|| saw_done_marker.then_some(FinishReason::ToolUse))
                            .ok_or_else(|| Error::Provider("OpenAI Chat stream ended without finish_reason".into()))?;
                        yield ModelEvent::Done(finish);
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "OpenAI Chat tool argument recovery failed");
                    }
                }
            }
            for (index, tool) in &mut tools {
                if !tool.started {
                    if tool.name.is_empty() {
                        Err(Error::Provider("OpenAI Chat tool call is missing name".into()))?;
                    }
                    if tool.call_id.is_empty() {
                        tool.call_id = format!("call-{index}");
                    }
                    tool.started = true;
                    yield ModelEvent::ToolCallStart { index: *index, call_id: tool.call_id.clone(), name: tool.name.clone() };
                    if !tool.arguments.is_empty() {
                        tool.emitted_arguments = tool.arguments.len();
                        yield ModelEvent::ToolCallArgumentsDelta { index: *index, delta: tool.arguments.clone() };
                    }
                }
                yield ModelEvent::ToolCallEnd { index: *index };
            }
            if let Some(usage) = final_usage { yield ModelEvent::Usage(usage); }
            if !reasoning.is_empty() {
                yield ModelEvent::ProviderReplayState(crate::model::ProviderReplayState {
                    provider_kind: "openai_chat".into(),
                    value: json!({"reasoning_content": reasoning}),
                });
            }
            let finish = finish.or_else(|| saw_done_marker.then_some(if tools.is_empty() { FinishReason::Stop } else { FinishReason::ToolUse }))
                .ok_or_else(|| Error::Provider("OpenAI Chat stream ended without finish_reason".into()))?;
            yield ModelEvent::Done(finish);
        })
    }
}

fn apply_model(
    body: &mut Value,
    model: &crate::model::ModelSpec,
    route_max_output_tokens: Option<u64>,
) -> Result<()> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Provider("OpenAI Chat request body is not an object".into()))?;
    if let Some(max) = model.max_output_tokens.or(route_max_output_tokens) {
        object.insert("max_completion_tokens".into(), json!(max));
    }
    if let Some(effort) = &model.reasoning.effort {
        object.insert("reasoning_effort".into(), json!(effort));
    }
    if model.latency == ModelLatency::Fast {
        object.insert("service_tier".into(), json!("fast"));
    }
    Ok(())
}

fn openai_chat_messages(instructions: &str, messages: &[ProjectedMessage]) -> Result<Vec<Value>> {
    let mut output = Vec::with_capacity(messages.len() + usize::from(!instructions.is_empty()));
    if !instructions.is_empty() {
        output.push(json!({"role": "system", "content": instructions}));
    }
    for message in messages {
        let mut value = Map::new();
        value.insert(
            "role".into(),
            Value::String(role_name(&message.role).into()),
        );
        match &message.content {
            ProjectedContent::Parts(parts) => {
                value.insert("content".into(), chat_content(&message.role, parts)?);
            }
            ProjectedContent::Assistant {
                text,
                replay_state,
                calls,
                ..
            } => {
                let replay_reasoning = replay_state
                    .as_ref()
                    .filter(|state| state.provider_kind == "openai_chat")
                    .and_then(|state| state.value.get("reasoning_content"))
                    .and_then(Value::as_str)
                    .filter(|reasoning| !reasoning.is_empty());

                // Chat Completions rejects an empty assistant content string. Tool-call
                // assistant messages use null content, while an assistant with no visible
                // content at all does not need to be sent.
                if text.is_empty() && calls.is_empty() && replay_reasoning.is_none() {
                    continue;
                }
                value.insert(
                    "content".into(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text.clone())
                    },
                );
                if let Some(reasoning) = replay_reasoning {
                    value.insert("reasoning_content".into(), Value::String(reasoning.into()));
                }
                if !calls.is_empty() {
                    value.insert(
                        "tool_calls".into(),
                        Value::Array(
                            calls
                                .iter()
                                .map(openai_tool_call)
                                .collect::<Result<Vec<_>>>()?,
                        ),
                    );
                }
            }
            ProjectedContent::ToolResult(result) => {
                value.insert(
                    "content".into(),
                    if result.provider_parts.is_empty() {
                        Value::String(result.content.clone())
                    } else {
                        chat_content(&Role::User, &result.provider_parts)?
                    },
                );
                value.insert("tool_call_id".into(), Value::String(result.call_id.clone()));
            }
        }
        output.push(Value::Object(value));
    }
    Ok(output)
}

fn chat_content(_role: &Role, parts: &[ContentPart]) -> Result<Value> {
    let mut text = String::new();
    let mut only_text = true;
    for part in parts {
        match part {
            ContentPart::Text { text: part } => text.push_str(part),
            ContentPart::Image { .. } => {
                only_text = false;
                break;
            }
        }
    }
    if only_text {
        return Ok(Value::String(text));
    }
    Ok(Value::Array(
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => Ok(json!({"type":"text", "text":text})),
                ContentPart::Image { mime_type, data } => Ok(json!({
                    "type":"image_url",
                    "image_url":{"url":format!(
                        "data:{mime_type};base64,{}",
                        STANDARD.encode(data)
                    )},
                })),
            })
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn openai_tool_call(call: &ToolCallContent) -> Result<Value> {
    Ok(json!({
        "id": call.call_id,
        "type": "function",
        "function": {
            "name": call.name,
            "arguments": serde_json::to_string(&call.arguments)?,
        }
    }))
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn map_finish(value: &str, has_tools: bool) -> FinishReason {
    match value {
        "tool_calls" | "function_call" => FinishReason::ToolUse,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::Stop,
        // Observed tool calls outrank ordinary or unknown stop labels because
        // OpenAI-compatible servers commonly emit tools with `stop`.
        _ if has_tools => FinishReason::ToolUse,
        _ => FinishReason::Stop,
    }
}

fn update_chat_tool(
    index: usize,
    call_id: Option<&str>,
    name: Option<&str>,
    arguments: Option<&str>,
    tools: &mut BTreeMap<usize, ChatToolState>,
) -> Vec<ModelEvent> {
    let tool = tools.entry(index).or_default();
    if let Some(call_id) = call_id {
        merge_chat_fragment(&mut tool.call_id, call_id);
    }
    if let Some(name) = name {
        merge_chat_fragment(&mut tool.name, name);
    }
    if let Some(arguments) = arguments {
        tool.arguments.push_str(arguments);
    }

    let mut events = Vec::new();
    // Hold the call until arguments arrive. vLLM can emit only the function name
    // for a large tool call, and starting it now would commit empty arguments.
    if !tool.started
        && !tool.call_id.is_empty()
        && !tool.name.is_empty()
        && tool.arguments_present()
    {
        tool.started = true;
        events.push(ModelEvent::ToolCallStart {
            index,
            call_id: tool.call_id.clone(),
            name: tool.name.clone(),
        });
    }
    if tool.started && tool.emitted_arguments < tool.arguments.len() {
        let delta = tool.arguments[tool.emitted_arguments..].to_string();
        tool.emitted_arguments = tool.arguments.len();
        events.push(ModelEvent::ToolCallArgumentsDelta { index, delta });
    }
    events
}

fn chat_tool_argument_fragment(function: &Value) -> Option<String> {
    match function.get("arguments") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(value) if !value.is_null() => Some(value.to_string()),
        _ => None,
    }
}

fn streamed_tools_need_argument_recovery(
    body: &Value,
    tools: &BTreeMap<usize, ChatToolState>,
) -> bool {
    !tools.is_empty()
        && tools
            .values()
            .all(|tool| !tool.arguments_present() && tool_requires_arguments(body, &tool.name))
}

fn tool_requires_arguments(body: &Value, name: &str) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("function"))
        .any(|function| {
            function.get("name").and_then(Value::as_str) == Some(name)
                && function
                    .pointer("/parameters/required")
                    .and_then(Value::as_array)
                    .is_some_and(|required| !required.is_empty())
        })
}

struct RecoveredChatTools {
    tools: Vec<ChatToolState>,
    usage: Option<Usage>,
}

async fn recover_chat_tool_calls(
    client: &reqwest::Client,
    config: &crate::config::ProviderConfig,
    body: &Value,
    cancellation: &tokio_util::sync::CancellationToken,
    recorder: Option<&CallRecorder>,
) -> Result<Option<RecoveredChatTools>> {
    let mut recovery_body = body.clone();
    let object = recovery_body
        .as_object_mut()
        .ok_or_else(|| Error::Provider("OpenAI Chat request body is not an object".into()))?;
    object.insert("stream".into(), Value::Bool(false));
    object.remove("stream_options");
    let attempt = super::attempt::send_once(
        "OpenAI Chat",
        || {
            client
                .post(&config.request_url)
                .bearer_auth(&config.api_key)
                .headers(config.custom_headers.clone())
                .json(&recovery_body)
        },
        cancellation,
        None,
    )
    .await?;
    let Attempt::Response(response) = attempt else {
        return Ok(None);
    };
    let bytes = response.bytes().await?;
    if let Some(recorder) = recorder {
        recorder.response_chunk(&bytes).await?;
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    if let Some(error) = provider_event_error("OpenAI Chat", &value) {
        return Err(error);
    }
    let tools = completion_tool_calls(&value);
    if tools.is_empty() {
        return Ok(None);
    }
    let usage = value
        .get("usage")
        .filter(|usage| !usage.is_null())
        .map(openai_usage);
    Ok(Some(RecoveredChatTools { tools, usage }))
}

fn completion_tool_calls(value: &Value) -> Vec<ChatToolState> {
    value
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            let arguments = chat_tool_argument_fragment(function).unwrap_or_default();
            if !arguments_present(&arguments) {
                return None;
            }
            Some(ChatToolState {
                call_id: tool
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call-{}", name)),
                name: name.to_string(),
                arguments,
                emitted_arguments: 0,
                started: false,
            })
        })
        .collect()
}

fn arguments_present(arguments: &str) -> bool {
    let arguments = arguments.trim();
    !arguments.is_empty() && arguments != "{}" && arguments != "null"
}

impl ChatToolState {
    fn arguments_present(&self) -> bool {
        arguments_present(&self.arguments)
    }
}

fn merge_chat_fragment(target: &mut String, fragment: &str) {
    if target == fragment || target.ends_with(fragment) {
        return;
    }
    if fragment.starts_with(target.as_str()) {
        *target = fragment.into();
    } else {
        target.push_str(fragment);
    }
}

pub(crate) fn openai_usage(value: &Value) -> Usage {
    let input_tokens = value.get("prompt_tokens").and_then(Value::as_u64);
    Usage {
        input_tokens,
        context_input_tokens: input_tokens,
        output_tokens: value.get("completion_tokens").and_then(Value::as_u64),
        total_tokens: value.get("total_tokens").and_then(Value::as_u64),
        cache_read_tokens: value
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
        cache_write_tokens: None,
        reasoning_tokens: value
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn tool_call_waits_for_required_arguments_before_it_starts() {
        let mut tools = BTreeMap::new();
        let events = update_chat_tool(0, Some("call-1"), Some("CreatePlan"), None, &mut tools);
        assert!(events.is_empty());
        let events = update_chat_tool(
            0,
            None,
            None,
            Some("{\"plan\":\"# Title\\n\\nDo the work.\"}"),
            &mut tools,
        );
        assert!(matches!(
            events.first(),
            Some(ModelEvent::ToolCallStart { name, .. }) if name == "CreatePlan"
        ));
        assert!(matches!(
            events.get(1),
            Some(ModelEvent::ToolCallArgumentsDelta { delta, .. }) if delta.contains("# Title")
        ));
    }

    #[test]
    fn empty_required_tool_call_is_recovered_from_the_completed_message() {
        let body = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "CreatePlan",
                    "parameters": {"type": "object", "required": ["plan"]}
                }
            }]
        });
        let mut tools = BTreeMap::new();
        update_chat_tool(0, Some("call-1"), Some("CreatePlan"), None, &mut tools);
        assert!(streamed_tools_need_argument_recovery(&body, &tools));

        let completed = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "call-recovered",
                        "function": {
                            "name": "CreatePlan",
                            "arguments": {"plan": "# Title\n\nDo the work.", "name": "short"}
                        }
                    }]
                }
            }]
        });
        let recovered = completion_tool_calls(&completed);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].name, "CreatePlan");
        assert!(recovered[0].arguments.contains("# Title"));
        assert!(recovered[0].arguments_present());
    }

    #[test]
    fn tool_calls_that_already_have_arguments_stay_on_the_stream() {
        let body = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "Shell",
                    "parameters": {"type": "object", "required": ["command"]}
                }
            }]
        });
        let mut tools = BTreeMap::new();
        update_chat_tool(
            0,
            Some("call-1"),
            Some("Shell"),
            Some("{\"command\":\"pwd\"}"),
            &mut tools,
        );
        assert!(!streamed_tools_need_argument_recovery(&body, &tools));
    }

    #[test]
    fn a_tool_without_required_arguments_can_finish_empty() {
        let body = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "Ping",
                    "parameters": {"type": "object", "properties": {}}
                }
            }]
        });
        let mut tools = BTreeMap::new();
        update_chat_tool(0, Some("call-1"), Some("Ping"), None, &mut tools);
        assert!(!streamed_tools_need_argument_recovery(&body, &tools));
    }

    #[tokio::test]
    async fn argument_recovery_requests_the_completed_message() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            let header_end = loop {
                let read = socket.read(&mut buf).await.unwrap();
                if read == 0 {
                    break 0;
                }
                request.extend_from_slice(&buf[..read]);
                if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let header = String::from_utf8_lossy(&request[..header_end]);
            let length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let read = socket.read(&mut buf).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
            }
            let _ = request_tx.send(String::from_utf8_lossy(&request).into_owned());
            let body = br##"{"choices":[{"message":{"tool_calls":[{"id":"call-plan","function":{"name":"CreatePlan","arguments":"{\"plan\":\"# Title\"}"}}]}}],"usage":{"prompt_tokens":3,"completion_tokens":5,"total_tokens":8}}"##;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        let recovered = recover_chat_tool_calls(
            &reqwest::Client::new(),
            &crate::config::ProviderConfig {
                kind: crate::config::ProviderKind::OpenAiChat,
                request_url: format!("http://{address}"),
                api_key: "test-key".into(),
                custom_headers: reqwest::header::HeaderMap::new(),
                max_output_tokens: None,
                request_timeout: std::time::Duration::from_secs(5),
                allowed_body_fields: None,
            },
            &json!({
                "model": "test",
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": []
            }),
            &tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(recovered.tools[0].name, "CreatePlan");
        assert!(recovered.tools[0].arguments.contains("# Title"));
        assert_eq!(recovered.usage.unwrap().output_tokens, Some(5));
        let request = request_rx.await.unwrap();
        assert!(request.contains("\"stream\":false"));
        assert!(!request.contains("stream_options"));
    }

    #[test]
    fn observed_tool_calls_outrank_ordinary_stop_reasons() {
        assert_eq!(map_finish("stop", true), FinishReason::ToolUse);
        assert_eq!(map_finish("", true), FinishReason::ToolUse);
    }

    #[test]
    fn content_filter_never_executes_observed_tool_calls() {
        assert_eq!(map_finish("content_filter", true), FinishReason::Stop);
        assert_eq!(map_finish("content_filter", false), FinishReason::Stop);
    }

    #[test]
    fn finish_reason_mapping_without_tool_calls_is_unchanged() {
        assert_eq!(map_finish("stop", false), FinishReason::Stop);
        assert_eq!(map_finish("content_filter", false), FinishReason::Stop);
        assert_eq!(map_finish("", false), FinishReason::Stop);
        assert_eq!(map_finish("tool_calls", false), FinishReason::ToolUse);
        assert_eq!(map_finish("function_call", false), FinishReason::ToolUse);
    }

    #[test]
    fn a_truncated_response_stays_truncated_even_with_tool_calls() {
        assert_eq!(map_finish("length", true), FinishReason::Length);
        assert_eq!(map_finish("length", false), FinishReason::Length);
    }
}

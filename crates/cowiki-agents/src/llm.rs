//! OpenAI-compatible chat completions with tool calling (DeepSeek by
//! default), plus disk record/replay so runs can be reproduced without
//! spending tokens.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    /// JSON text, as the wire format sends it.
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self::text("system", text)
    }
    pub fn user(text: impl Into<String>) -> Self {
        Self::text("user", text)
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text("assistant", text)
    }
    fn text(role: &str, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
    pub fn tool(id: &str, text: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(id.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub message: Message,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_prompt_tokens: u64,
    /// Served from the replay cache: no tokens were spent this time.
    #[serde(default)]
    pub replayed: bool,
}

pub trait ChatModel: Send + Sync {
    fn name(&self) -> String;
    fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Reply, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    /// Always call the API.
    Off,
    /// Reuse a cached reply when present, otherwise call and store it.
    Record,
    /// Only use cached replies; fail on a miss. Needs no API key.
    Replay,
}

pub struct OpenAiCompatible {
    pub endpoint: String,
    pub model: String,
    key: Option<String>,
    client: reqwest::blocking::Client,
    cache: Option<(PathBuf, CacheMode)>,
    pub temperature: f64,
    pub max_output_tokens: u64,
}

impl OpenAiCompatible {
    /// `DEEPSEEK_API_KEY` (not needed for replay), optional `DEEPSEEK_BASE_URL`
    /// and `DEEPSEEK_MODEL`.
    pub fn deepseek_from_env(cache: Option<(PathBuf, CacheMode)>) -> Result<Self, String> {
        let replay = matches!(cache, Some((_, CacheMode::Replay)));
        let key = std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty());
        if key.is_none() && !replay {
            return Err(
                "DEEPSEEK_API_KEY is not set (only --cache-mode replay works without it)".into(),
            );
        }
        let base = std::env::var("DEEPSEEK_BASE_URL")
            .unwrap_or_else(|_| "https://api.deepseek.com".into());
        let model = std::env::var("DEEPSEEK_MODEL").unwrap_or_else(|_| "deepseek-chat".into());
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .map_err(|e| e.to_string())?;
        if let Some((dir, _)) = &cache {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Ok(Self {
            endpoint: format!("{}/chat/completions", base.trim_end_matches('/')),
            model,
            key,
            client,
            cache,
            temperature: 0.0,
            max_output_tokens: 4096,
        })
    }

    fn body(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "temperature": self.temperature,
            "max_tokens": self.max_output_tokens,
            "stream": false,
        });
        if !tools.is_empty() {
            body["tools"] = tools
                .iter()
                .map(|t| {
                    json!({"type": "function", "function": {
                        "name": t.name, "description": t.description, "parameters": t.parameters
                    }})
                })
                .collect();
        }
        body
    }

    fn call(&self, body: &Value) -> Result<Reply, String> {
        let key = self
            .key
            .as_deref()
            .ok_or("no API key for a request missing from the replay cache")?;
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2u64.pow(attempt)));
            }
            let response = match self
                .client
                .post(&self.endpoint)
                .bearer_auth(key)
                .json(body)
                .send()
            {
                Ok(r) => r,
                Err(e) => {
                    last = format!("request failed: {e}");
                    continue;
                }
            };
            let status = response.status();
            let text = response.text().map_err(|e| e.to_string())?;
            if status.as_u16() == 429 || status.is_server_error() {
                last = format!("HTTP {status}: {}", truncate(&text, 300));
                continue;
            }
            if !status.is_success() {
                return Err(format!("HTTP {status}: {}", truncate(&text, 500)));
            }
            return parse_reply(&text);
        }
        Err(last)
    }
}

fn truncate(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

fn parse_reply(text: &str) -> Result<Reply, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("bad JSON reply: {e}"))?;
    let message = value["choices"][0]["message"].clone();
    let mut message: Message =
        serde_json::from_value(message).map_err(|e| format!("bad message in reply: {e}"))?;
    message.role = "assistant".into();
    let usage = &value["usage"];
    Ok(Reply {
        message,
        prompt_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
        cached_prompt_tokens: usage["prompt_cache_hit_tokens"]
            .as_u64()
            .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(0),
        replayed: false,
    })
}

impl ChatModel for OpenAiCompatible {
    fn name(&self) -> String {
        self.model.clone()
    }

    fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Reply, String> {
        let body = self.body(messages, tools);
        let Some((dir, mode)) = &self.cache else {
            return self.call(&body);
        };
        if *mode == CacheMode::Off {
            return self.call(&body);
        }
        let key = format!("{:x}", Sha256::digest(body.to_string().as_bytes()));
        let path = dir.join(format!("{key}.json"));
        if let Ok(text) = fs::read_to_string(&path) {
            let mut reply: Reply = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            reply.replayed = true;
            return Ok(reply);
        }
        if *mode == CacheMode::Replay {
            return Err(format!("replay cache miss ({key})"));
        }
        let reply = self.call(&body)?;
        let tmp = dir.join(format!("{key}.json.tmp"));
        fs::write(
            &tmp,
            serde_json::to_vec_pretty(&reply).map_err(|e| e.to_string())?,
        )
        .and_then(|_| fs::rename(&tmp, &path))
        .map_err(|e| e.to_string())?;
        Ok(reply)
    }
}

/// Test double: a function decides each reply. Usage is estimated at four
/// characters per token.
pub struct ScriptedModel<F>(pub F);

impl<F> ChatModel for ScriptedModel<F>
where
    F: Fn(&[Message]) -> Message + Send + Sync,
{
    fn name(&self) -> String {
        "scripted".into()
    }

    fn chat(&self, messages: &[Message], _tools: &[ToolSpec]) -> Result<Reply, String> {
        let message = (self.0)(messages);
        let prompt: usize = messages
            .iter()
            .map(|m| m.content.as_deref().map_or(0, str::len))
            .sum();
        let completion = message.content.as_deref().map_or(0, str::len)
            + message
                .tool_calls
                .iter()
                .map(|c| c.function.arguments.len())
                .sum::<usize>();
        Ok(Reply {
            message,
            prompt_tokens: (prompt / 4) as u64,
            completion_tokens: (completion / 4) as u64 + 1,
            cached_prompt_tokens: 0,
            replayed: false,
        })
    }
}

/// Assistant message that calls one tool, for scripted tests.
pub fn call(id: &str, name: &str, arguments: Value) -> Message {
    Message {
        role: "assistant".into(),
        content: None,
        tool_calls: vec![ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.to_string(),
            },
        }],
        tool_call_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tool_calls_and_cache_usage() {
        let reply = parse_reply(
            r#"{"choices":[{"message":{"role":"assistant","content":"","tool_calls":[
                {"id":"c1","type":"function","function":{"name":"read_page","arguments":"{\"path\":\"a.md\"}"}}]}}],
               "usage":{"prompt_tokens":120,"completion_tokens":7,"prompt_cache_hit_tokens":64}}"#,
        )
        .unwrap();
        assert_eq!(reply.message.tool_calls[0].function.name, "read_page");
        assert_eq!(
            (
                reply.prompt_tokens,
                reply.completion_tokens,
                reply.cached_prompt_tokens
            ),
            (120, 7, 64)
        );
    }

    #[test]
    fn replay_needs_no_key_and_misses_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let model = OpenAiCompatible {
            endpoint: "http://127.0.0.1:9/chat/completions".into(),
            model: "m".into(),
            key: None,
            client: reqwest::blocking::Client::new(),
            cache: Some((dir.path().to_path_buf(), CacheMode::Replay)),
            temperature: 0.0,
            max_output_tokens: 16,
        };
        let messages = [Message::user("hi")];
        let err = model.chat(&messages, &[]).unwrap_err();
        assert!(err.starts_with("replay cache miss"), "{err}");
        let key = format!(
            "{:x}",
            Sha256::digest(model.body(&messages, &[]).to_string().as_bytes())
        );
        let stored = Reply {
            message: Message::assistant("hello"),
            prompt_tokens: 3,
            completion_tokens: 1,
            cached_prompt_tokens: 0,
            replayed: false,
        };
        fs::write(
            dir.path().join(format!("{key}.json")),
            serde_json::to_vec(&stored).unwrap(),
        )
        .unwrap();
        let reply = model.chat(&messages, &[]).unwrap();
        assert!(reply.replayed);
        assert_eq!(reply.message.content.as_deref(), Some("hello"));
        assert_eq!(reply.prompt_tokens, 3, "replay reports the original cost");
    }
}

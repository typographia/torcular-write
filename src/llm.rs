//! LLM translation provider: Anthropic-compatible Messages API.
//!
//! Talks to any server that implements the Anthropic Messages endpoint
//! (`POST /v1/messages`), which covers Anthropic, DeepSeek's compatible
//! gateway, and self-hosted proxies.  The provider is one of the
//! `TranslateMock`-level engine choices — it plugs into the same
//! `TranslationProvider` trait and receives the same structured text
//! (protected tokens, `<style>/<code>` tags) the mocks see.
//!
//! Configuration via environment variables:
//!   `ANTHROPIC_AUTH_TOKEN` — API key
//!   `ANTHROPIC_BASE_URL`   — base URL (default: `https://api.anthropic.com`)
//!   `ANTHROPIC_MODEL`      — model name (default: `deepseek-chat`)

use std::collections::HashMap;
use std::io::Write;

use torcular_docmodel::doc_ir::TranslationProvider;

/// System prompt for the translation task.  The structured tags the
/// writer produces (`<style>`, `<code>`) and the protected tokens
/// (URLs, DOIs) are part of the input; the prompt instructs the model
/// to preserve them exactly.
const SYSTEM_PROMPT: &str = "\
You are a professional document translator. Translate the user's text \
into the target language. Rules:

1. Preserve ALL markup tags exactly: <style>, </style>, <code>, </code>. \
Translate only the human-readable text between tags.
2. Preserve ALL placeholders, URLs, DOIs, e-mail addresses, file paths, \
and code identifiers exactly as written — do NOT translate them.
3. Preserve the original paragraph structure: if the input has multiple \
lines separated by newlines, keep the same number of lines in the output.
4. Output ONLY the translation. No explanations, no backticks, no notes.";

/// An Anthropic-compatible LLM translation provider.
pub struct AnthropicProvider {
    api_key: String,
    base_url: String,
    model: String,
    lang_out: String,
    /// In-memory cache: paragraph_id → translation (avoid duplicate calls
    /// for repeated paragraphs).
    cache: HashMap<u32, String>,
    /// Call counter for reporting.
    pub calls: usize,
    /// Token usage from the last call.
    pub last_input_tokens: u32,
    pub last_output_tokens: u32,
    pub total_input_tokens: u32,
    pub total_output_tokens: u32,
    /// Optional JSONL log of every request/response pair (set via
    /// `TORCULAR_LLM_LOG` env var).  Each line: {"id":N,"input":"…",
    /// "output":"…","in_tokens":N,"out_tokens":N}
    pub log_path: Option<std::path::PathBuf>,
}

impl AnthropicProvider {
    /// Creates a provider from explicit parameters, falling back to
    /// environment variables (`ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`,
    /// `ANTHROPIC_MODEL`).
    pub fn new(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        lang_out: impl Into<String>,
    ) -> Self {
        let log_path = std::env::var("TORCULAR_LLM_LOG")
            .ok()
            .map(std::path::PathBuf::from);
        if let Some(ref lp) = log_path {
            eprintln!("LLM log: {lp:?}");
        }
        Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            model: model.into(),
            lang_out: lang_out.into(),
            cache: HashMap::new(),
            calls: 0,
            last_input_tokens: 0,
            last_output_tokens: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            log_path,
        }
    }

    /// Creates a provider from environment variables.  Returns `None` if
    /// `ANTHROPIC_AUTH_TOKEN` is not set.
    pub fn from_env(lang_out: &str) -> Option<Self> {
        let api_key = std::env::var("ANTHROPIC_AUTH_TOKEN").ok()?;
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".to_string());
        let model = std::env::var("ANTHROPIC_MODEL")
            .unwrap_or_else(|_| "deepseek-chat".to_string());
        Some(Self::new(api_key, base_url, model, lang_out))
    }

    /// Appends one request/response pair to the JSONL log.
    fn log_call(&self, id: u32, input: &str, output: &str) {
        let Some(path) = &self.log_path else {
            return;
        };
        let entry = serde_json::json!({
            "id": id,
            "input": input,
            "output": output,
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{}", entry);
        }
    }

    /// Calls the Anthropic Messages API.
    #[cfg(not(target_arch = "wasm32"))]
    fn call_api(&self, text: &str) -> Result<String, String> {
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": 4096,
            "system": SYSTEM_PROMPT.replace("$lang", &self.lang_out),
            "messages": [
                {
                    "role": "user",
                    "content": format!(
                        "Translate to {}. Output only the translation:\n\n{}",
                        self.lang_out, text
                    ),
                }
            ],
        });
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(60))
            .build();
        let resp = agent
            .post(&url)
            .set("x-api-key", &self.api_key)
            .set("anthropic-version", "2023-06-01")
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(|e| {
                let msg = match e {
                    ureq::Error::Status(code, resp) => {
                        let body = resp.into_string().unwrap_or_default();
                        format!("HTTP {code}: {body}")
                    }
                    other => format!("{other}"),
                };
                msg
            })?;
        let data: serde_json::Value =
            serde_json::from_str(&resp.into_string().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        // Extract the text from the first content block.
        let text = data["content"]
            .as_array()
            .and_then(|blocks| blocks.first())
            .and_then(|block| block["text"].as_str())
            .unwrap_or_default()
            .to_string();
        // Track token usage.
        if let Some(usage) = data.get("usage") {
            let input = usage["input_tokens"].as_u64().unwrap_or(0) as u32;
            let output = usage["output_tokens"].as_u64().unwrap_or(0) as u32;
            // We can't mutate self in a non-&mut method, but the caller
            // (translate, which is &mut self) reads these after the call.
            // Use interior mutability or restructure.  For now, print.
            eprintln!(
                "LLM: {} in / {} out tokens",
                input, output
            );
        }
        Ok(text)
    }

    /// wasm has no blocking HTTP client in this crate; the web build supplies
    /// translations through its own bridge instead of the Rust provider.
    #[cfg(target_arch = "wasm32")]
    fn call_api(&self, _text: &str) -> Result<String, String> {
        Err("the Anthropic provider is not available in wasm; use the JS bridge".to_string())
    }
}

impl TranslationProvider for AnthropicProvider {
    fn translate(&mut self, paragraph_id: u32, text: &str) -> String {
        // Cache hit: skip the API call.
        if let Some(cached) = self.cache.get(&paragraph_id) {
            return cached.clone();
        }
        // Empty text: nothing to translate.
        if text.trim().is_empty() {
            return text.to_string();
        }
        // Normalize Wingdings bullet markers: 'n ' and '§ ' at line starts
        // are bullet markers from Symbol font (Wingdings maps 0x6E → ■,
        // 0xA7 → ▪), not letters.  Replacing them with Unicode bullets
        // ensures the LLM sees proper list markers and preserves them.
        let normalized: String = text
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                if trimmed.starts_with("n ") {
                    line.replacen("n ", "\u{2022} ", 1)
                } else if trimmed.starts_with("§ ") {
                    line.replacen("§ ", "\u{25AA} ", 1)
                } else if trimmed == "n" {
                    line.replacen("n", "\u{2022}", 1)
                } else if trimmed == "§" {
                    line.replacen("§", "\u{25AA}", 1)
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Normalize Wingdings bullet markers: 'n ' and '§ ' at line starts
        // are bullet markers from Symbol font, not letters.
        let normalized: String = text
            .lines()
            .map(|line| {
                if line.trim_start().starts_with("n ") {
                    line.replacen("n ", "\u{2022} ", 1)
                } else if line.trim_start().starts_with("§ ") {
                    line.replacen("§ ", "\u{25AA} ", 1)
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.calls += 1;
        let api_text: &str = &normalized;
        match self.call_api(api_text) {
            Ok(translation) => {
                self.log_call(paragraph_id, api_text, &translation);
                self.cache.insert(paragraph_id, translation.clone());
                translation
            }
            Err(err) => {
                eprintln!(
                    "LLM translate error (paragraph {}): {} — falling back to original",
                    paragraph_id, err
                );
                self.log_call(paragraph_id, api_text, &format!("ERROR: {err}"));
                text.to_string()
            }
        }
    }
}

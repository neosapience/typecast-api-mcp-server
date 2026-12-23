use std::{borrow::Cow, env, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::http::{HeaderMap, HeaderValue, header, request::Parts};
use reqwest::{Client, Url, redirect};
use rmcp::{
    ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RoleServer},
};
use serde_json::{Map, Value, json};

use crate::audio::{AudioStore, home_dir};

pub const AUTH_REQUIRED: &str =
    "Authentication required. Send your Typecast API key as X-API-KEY or Bearer token.";
const LOCAL_PLAYBACK: &str =
    "play_audio is available only when the MCP server runs on your local computer.";
const SERVER_NAME: &str = env!("CARGO_PKG_NAME");
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub struct Typecast(Arc<Config>);

impl std::ops::Deref for Typecast {
    type Target = Config;

    fn deref(&self) -> &Config {
        &self.0
    }
}

pub struct Config {
    pub remote: bool,
    pub client: Client,
    pub api_url: Url,
    pub docs_url: Url,
    pub audio: AudioStore,
    local_key: Option<HeaderValue>,
    attribution: (Option<String>, Option<String>),
    tools: Vec<Tool>,
}

impl Typecast {
    pub fn from_env(remote: bool) -> Result<Self> {
        let local_key = if remote {
            None
        } else {
            env_string("TYPECAST_API_KEY")
                .map(|key| sensitive_header(key.as_bytes()))
                .transpose()
                .context("Invalid TYPECAST_API_KEY header value")?
        };

        let output = env::var_os("TYPECAST_OUTPUT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                home_dir()
                    .unwrap_or_default()
                    .join("Downloads/typecast_output")
            });
        ensure!(
            output.to_str().is_some(),
            "TYPECAST_OUTPUT_DIR must be a UTF-8 path"
        );

        Ok(Self(Arc::new(Config {
            remote,
            client: Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(120))
                .redirect(redirect::Policy::none())
                .build()?,
            api_url: env_url("TYPECAST_API_HOST", "https://api.typecast.ai")?,
            docs_url: env_url("DOCS_SERVICE_URL", "https://typecast.ai/docs")?,
            audio: AudioStore::new(
                remote,
                output,
                Duration::from_secs(
                    env_value("MCP_FILE_TTL_SECONDS", "3600")
                        .parse()
                        .context("MCP_FILE_TTL_SECONDS must be a nonnegative integer")?,
                ),
                env_url("PUBLIC_FILE_URL", "https://typecast.ai/docs/mcp/files")?,
            ),
            local_key,
            attribution: (
                env_string("TYPECAST_INTEGRATION_SOURCE"),
                env_string("TYPECAST_GENERATED_BY"),
            ),
            tools: serde_json::from_str(include_str!("../app/mcp_tools.json"))?,
        })))
    }

    fn credentials<'a>(&'a self, context: &'a RequestContext<RoleServer>) -> Credentials<'a> {
        let headers = context
            .extensions
            .get::<Parts>()
            .map(|parts| &parts.headers);
        let key = if self.remote {
            headers.and_then(request_key)
        } else {
            self.local_key.clone()
        };
        let attribution = headers
            .filter(|headers| {
                headers.contains_key("x-typecast-integration-source")
                    || headers.contains_key("x-typecast-generated-by")
            })
            .map(|headers| {
                let extract = |name| {
                    headers.get(name).and_then(|value| match value.to_str() {
                        Ok("") => None,
                        Ok(value) => Some(value),
                        Err(_) => Some("\u{fffd}"),
                    })
                };
                (
                    extract("x-typecast-integration-source"),
                    extract("x-typecast-generated-by"),
                )
            })
            .unwrap_or_else(|| (self.attribution.0.as_deref(), self.attribution.1.as_deref()));
        Credentials {
            key,
            attribution,
            remote: self.remote,
        }
    }
}

impl ServerHandler for Typecast {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_resources()
            .build();
        capabilities.experimental = Some(Default::default());
        capabilities
            .tools
            .as_mut()
            .expect("tools enabled")
            .list_changed = Some(false);
        capabilities
            .prompts
            .as_mut()
            .expect("prompts enabled")
            .list_changed = Some(false);
        let resources = capabilities.resources.as_mut().expect("resources enabled");
        resources.list_changed = Some(false);
        resources.subscribe = Some(false);
        ServerConfig::new(capabilities)
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new(SERVER_NAME, VERSION))
            .with_instructions(include_str!("../app/knowledge.md"))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_11_25))
    }

    async fn list_tools(
        &self,
        _params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        let authorized = self.credentials(&context).key.is_some();
        let tools = self
            .tools
            .iter()
            .filter(|tool| {
                !self.remote
                    || (tool.name != "play_audio"
                        && (authorized || tool.name == "search_documentation"))
            })
            .cloned()
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let name = params.name.as_ref();
        let credentials = self.credentials(&context);
        let result = async {
            if self.remote && name != "search_documentation" {
                ensure!(credentials.key.is_some(), AUTH_REQUIRED);
                ensure!(name != "play_audio", LOCAL_PLAYBACK);
            }
            let tool = self
                .tools
                .iter()
                .find(|tool| tool.name == name)
                .with_context(|| format!("Unknown tool: {name}"))?;
            let args = Arguments::validate(tool, params.arguments.unwrap_or_default())?;
            let output = self.execute(name, args, &credentials).await?;
            let mut content = Vec::new();
            format_output(&output, &mut content)?;
            let mut result = CallToolResult::success(content);
            if tool.output_schema.is_some() {
                result.structured_content = Some(json!({"result": output}));
            }
            Ok::<_, anyhow::Error>(result)
        }
        .await;
        Ok(result
            .unwrap_or_else(|error| {
                let message = credentials.redact(&format!("{error:#}"));
                CallToolResult::error(vec![ContentBlock::text(message)])
            })
            .into())
    }
}

fn format_output(value: &Value, content: &mut Vec<ContentBlock>) -> Result<()> {
    match value {
        Value::Null => {}
        Value::Array(items) => {
            for item in items {
                format_output(item, content)?;
            }
        }
        Value::String(text) => content.push(ContentBlock::text(text)),
        value => content.push(ContentBlock::text(serde_json::to_string_pretty(value)?)),
    }
    Ok(())
}

pub struct Credentials<'a> {
    key: Option<HeaderValue>,
    attribution: (Option<&'a str>, Option<&'a str>),
    remote: bool,
}

impl Credentials<'_> {
    pub fn api_key(&self) -> Result<HeaderValue> {
        self.key.clone().context(AUTH_REQUIRED)
    }

    pub fn user_agent(&self) -> Result<String> {
        let deployment = if self.remote { "hosted" } else { "self-hosted" };
        let mut agent = format!("typecast-mcp/{VERSION} Rust (deployment={deployment})");
        match self.attribution {
            (None, None) => {}
            (Some(source), Some(generated_by)) => {
                ensure!(
                    matches!(
                        source,
                        "llms" | "skill" | "api-page" | "api-docs" | "chatgpt-plugin"
                    ),
                    "Typecast integration source must be 'llms', 'skill', 'api-page', 'api-docs', or 'chatgpt-plugin'."
                );
                let valid = u8::is_ascii_lowercase;
                let mut token = generated_by.bytes();
                ensure!(
                    generated_by.len() <= 32
                        && token
                            .next()
                            .is_some_and(|b| valid(&b) || b.is_ascii_digit())
                        && token.all(|b| valid(&b)
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'_' | b'-')),
                    "Typecast generated_by must be a lowercase ASCII token of 1-32 characters."
                );
                agent.push_str(&format!(
                    " typecast-integration/1 (source={source}; generated_by={generated_by})"
                ));
            }
            _ => {
                bail!("TYPECAST_INTEGRATION_SOURCE and TYPECAST_GENERATED_BY must be set together.")
            }
        }
        Ok(agent)
    }

    fn redact(&self, message: &str) -> String {
        if let Some(key) = self.key.as_ref().and_then(|key| key.to_str().ok()) {
            return message.replace(key, "[redacted]");
        }
        message.to_owned()
    }
}

fn sensitive_header(bytes: &[u8]) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_bytes(bytes)?;
    value.set_sensitive(true);
    Ok(value)
}

fn request_key(headers: &HeaderMap) -> Option<HeaderValue> {
    let key = headers
        .get("x-api-key")
        .map(HeaderValue::as_bytes)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let auth = headers.get(header::AUTHORIZATION)?.as_bytes();
            let prefix = auth.get(..7)?;
            prefix
                .eq_ignore_ascii_case(b"bearer ")
                .then_some(&auth[7..])
        })?;
    let key = std::str::from_utf8(key).ok()?;
    let len = key
        .char_indices()
        .nth(512)
        .map_or(key.len(), |(index, _)| index);
    (!key.is_empty())
        .then(|| sensitive_header(&key.as_bytes()[..len]).ok())
        .flatten()
}

pub fn env_value(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn env_string(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_url(name: &str, default: &str) -> Result<Url> {
    let value = env_value(name, default);
    let url = Url::parse(value.trim_end_matches('/')).with_context(|| format!("Invalid {name}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{name} must be an HTTP or HTTPS base URL"
    );
    Ok(url)
}

pub fn endpoint(base: &Url, path: &str, id: Option<&str>) -> Result<Url> {
    let mut url = base.clone();
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| anyhow!("Invalid upstream URL"))?;
    segments
        .pop_if_empty()
        .extend(path.trim_start_matches('/').split('/'));
    if let Some(id) = id {
        ensure!(!matches!(id, "." | ".."), "Invalid voice_id");
        segments.push(id);
    }
    drop(segments);
    Ok(url)
}

pub struct Arguments(Map<String, Value>);

impl Arguments {
    // FastMCP's generated inputs use scalar types and nullable unions.
    fn validate(tool: &Tool, mut supplied: Map<String, Value>) -> Result<Self> {
        let schema = &tool.input_schema;
        let required = schema.get("required").and_then(Value::as_array);
        let mut normalized = Map::new();
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, property) in properties {
                let value = supplied
                    .remove(name)
                    .or_else(|| property.get("default").cloned());
                let Some(value) = value else {
                    ensure!(
                        !required.is_some_and(|keys| keys.iter().any(|key| key == name)),
                        "Input validation error: '{name}' is a required property"
                    );
                    continue;
                };
                let variants = property.get("anyOf").and_then(Value::as_array);
                let type_schema = if let Some(variants) = variants {
                    variants
                        .iter()
                        .find(|variant| matches_type(&value, &variant["type"]))
                } else {
                    matches_type(&value, &property["type"]).then_some(property)
                };
                let type_schema = type_schema.with_context(|| {
                    format!("Input validation error: invalid type for '{name}'")
                })?;
                if let Some(minimum) = type_schema.get("minimum").and_then(Value::as_f64) {
                    ensure!(
                        value.as_f64().is_some_and(|number| number >= minimum),
                        "Input validation error: {name} must be at least {minimum}"
                    );
                }
                if let Some(maximum) = type_schema.get("maximum").and_then(Value::as_f64) {
                    ensure!(
                        value.as_f64().is_some_and(|number| number <= maximum),
                        "Input validation error: {name} must be at most {maximum}"
                    );
                }
                if name == "remove_silence_ms" {
                    ensure!(
                        value.is_null() || value.is_i64(),
                        "Input validation error: remove_silence_ms must be an integer"
                    );
                }
                normalized.insert(name.to_owned(), value);
            }
        }
        Ok(Self(normalized))
    }

    pub fn text(&self, name: &str) -> &str {
        self.optional_text(name).unwrap_or_default()
    }

    pub fn optional_text(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str)
    }

    pub fn number(&self, name: &str) -> f64 {
        self.optional_number(name).unwrap_or_default()
    }

    pub fn optional_number(&self, name: &str) -> Option<f64> {
        self.0.get(name).and_then(Value::as_f64)
    }

    pub fn value(&self, name: &str) -> Value {
        self.0.get(name).cloned().unwrap_or(Value::Null)
    }
}

fn matches_type(value: &Value, expected: &Value) -> bool {
    match expected.as_str() {
        Some("null") => value.is_null(),
        Some("string") => value.is_string(),
        Some("integer") => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        Some("number") => value.is_number(),
        _ => false,
    }
}

#[cfg(test)]
pub(crate) fn test_args(name: &str, supplied: Value) -> Result<Arguments> {
    let tools = serde_json::from_str::<Vec<Tool>>(include_str!("../app/mcp_tools.json"))?;
    let tool = tools
        .iter()
        .find(|tool| tool.name == name)
        .expect("known tool");
    Arguments::validate(tool, supplied.as_object().expect("test arguments").clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_prefer_explicit_key_and_keep_metadata_independent() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("local-test-key"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bEaReR other-key"),
        );
        let credentials = Credentials {
            key: request_key(&headers),
            attribution: (Some("api-docs"), Some("codex")),
            remote: true,
        };
        let key = credentials.api_key().unwrap();
        assert_eq!(key, "local-test-key");
        assert!(key.is_sensitive());
        let user_agent = credentials.user_agent().unwrap();
        assert!(user_agent.ends_with("(source=api-docs; generated_by=codex)"));
        assert!(!user_agent.contains("local-test-key"));
        assert_eq!(credentials.redact("echo local-test-key"), "echo [redacted]");
        headers.remove("x-api-key");
        assert_eq!(request_key(&headers).unwrap(), "other-key");
        assert!(request_key(&HeaderMap::new()).is_none());
    }

    #[test]
    fn tool_validation_preserves_defaults_and_strict_silence() {
        let name = "text_to_speech_stream";
        let args = test_args(
            name,
            json!({"voice_id":"tc_fixture", "text":"hi", "seed":12, "remove_silence_ms":0}),
        )
        .unwrap();
        assert_eq!(args.text("model"), "ssfm-v30");
        assert_eq!(args.value("remove_silence_ms"), json!(0));
        assert_eq!(args.value("seed"), Value::Null);
        for invalid in [json!(-1), json!(1001), json!(0.0), json!(true), json!("1")] {
            assert!(
                test_args(
                    name,
                    json!({"voice_id":"tc_fixture", "text":"hi", "remove_silence_ms":invalid})
                )
                .is_err()
            );
        }
        assert!(test_args(name, json!({"text":"hi"})).is_err());
    }

    #[test]
    fn endpoints_keep_base_paths_and_escape_voice_ids() {
        let base = Url::parse("http://127.0.0.1:8080/root/").unwrap();
        let url = endpoint(&base, "/v3/voices", Some("tc_보이스/part?")).unwrap();
        assert_eq!(
            url.path(),
            "/root/v3/voices/tc_%EB%B3%B4%EC%9D%B4%EC%8A%A4%2Fpart%3F"
        );
        assert!(endpoint(&base, "/v3/voices", Some("..")).is_err());
    }
}

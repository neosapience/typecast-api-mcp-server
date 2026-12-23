use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, RequestBuilder, Response, Url, header, multipart::Form};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::{
    audio::{AudioFile, AudioFormat, clone_audio, play_audio},
    service::{Arguments, Credentials, Typecast, endpoint},
};

const VOICES: &str = "/v3/voices";
const CUSTOM_VOICES: &str = "/v1/custom-voices";
const TTS: &str = "/v1/text-to-speech";
const MODEL_NAMES: &[&str] = &["ssfm-v21", "ssfm-v30", "ssfm-v31"];
const GENDERS: &[&str] = &["male", "female"];
const AGES: &[&str] = &["child", "teenager", "young_adult", "middle_age", "elder"];
const EMOTIONS: &[&str] = &[
    "normal", "sad", "happy", "angry", "whisper", "toneup", "tonedown",
];

impl Typecast {
    pub async fn execute(
        &self,
        name: &str,
        args: Arguments,
        credentials: &Credentials<'_>,
    ) -> Result<Value> {
        match name {
            "search_documentation" => self.search_documentation(&args, credentials).await,
            "get_voices" => self.get_voices(&args, credentials).await,
            "recommend_voices" => self.recommend_voices(&args, credentials).await,
            "get_voice" => {
                let id = args.text("voice_id");
                ensure!(!id.trim().is_empty(), "voice_id is required");
                self.api_get_json::<VoiceV3>(VOICES, Some(id), credentials, "Failed to get voice")
                    .await
            }
            "clone_voice" | "create_professional_voice" => {
                self.clone_voice(&args, credentials, name == "create_professional_voice")
                    .await
            }
            "get_custom_voices" => {
                self.api_get_json::<Vec<CustomVoice>>(
                    CUSTOM_VOICES,
                    None,
                    credentials,
                    "Failed to get custom voices",
                )
                .await
            }
            "get_custom_voice" => {
                let id = args.text("voice_id");
                ensure!(id.starts_with("uc_"), "voice_id must start with 'uc_'");
                self.api_get_json::<CustomVoice>(
                    CUSTOM_VOICES,
                    Some(id),
                    credentials,
                    "Failed to get custom voice",
                )
                .await
            }
            "delete_cloned_voice" => {
                self.delete_cloned_voice(args.text("voice_id"), credentials)
                    .await
            }
            "text_to_speech" => {
                self.synthesize(&args, credentials, Synthesis::Standard)
                    .await
            }
            "text_to_speech_stream" => {
                self.synthesize(&args, credentials, Synthesis::Streaming)
                    .await
            }
            "text_to_speech_with_timestamps" => {
                self.synthesize(&args, credentials, Synthesis::Timestamps)
                    .await
            }
            "get_my_subscription" => {
                let url = endpoint(&self.api_url, "/v1/users/me/subscription", None)?;
                let request = self
                    .api_request(Method::GET, url, credentials)?
                    .timeout(Duration::from_secs(30));
                let response = check_status(
                    send(request).await?,
                    &[200],
                    "Failed to get subscription",
                    true,
                )
                .await?;
                decode_json(response).await
            }
            "play_audio" => Ok(play_audio(args.text("file_path")).await),
            _ => bail!("Unknown tool: {name}"),
        }
    }

    fn api_request(
        &self,
        method: Method,
        url: Url,
        credentials: &Credentials<'_>,
    ) -> Result<RequestBuilder> {
        Ok(self
            .client
            .request(method, url)
            .header("x-api-key", credentials.api_key()?)
            .header(header::USER_AGENT, credentials.user_agent()?))
    }

    async fn api_get_json<T: DeserializeOwned + Serialize>(
        &self,
        path: &str,
        id: Option<&str>,
        credentials: &Credentials<'_>,
        failure: &str,
    ) -> Result<Value> {
        let url = endpoint(&self.api_url, path, id)?;
        let request = self
            .api_request(Method::GET, url, credentials)?
            .timeout(Duration::from_secs(5));
        let response = check_status(send(request).await?, &[200], failure, false).await?;
        Ok(serde_json::to_value(decode_json::<T>(response).await?)?)
    }

    async fn search_documentation(
        &self,
        args: &Arguments,
        credentials: &Credentials<'_>,
    ) -> Result<Value> {
        let query = args.text("query");
        let limit = args.number("limit");
        ensure!(
            !query.trim().is_empty() && query.chars().count() <= 500,
            "query must be between 1 and 500 characters"
        );
        ensure!(
            (1.0..=10.0).contains(&limit),
            "limit must be between 1 and 10"
        );
        let url = endpoint(&self.docs_url, "/__mcp/search", None)?;
        let request = self
            .client
            .get(url)
            .header(header::USER_AGENT, credentials.user_agent()?)
            .query(&[("q", query), ("limit", &limit.to_string())])
            .timeout(Duration::from_secs(15));
        let response = send(request).await?;
        if !response.status().is_success() {
            bail!(
                "Failed to search documentation: {}",
                response.status().as_u16()
            );
        }
        let mut payload: Value = decode_json(response).await?;
        match payload.get_mut("results").map(Value::take) {
            Some(Value::Array(items)) => {
                ensure!(
                    items.iter().all(Value::is_object),
                    "Invalid documentation search result"
                );
                Ok(Value::Array(items))
            }
            _ => Ok(json!([])),
        }
    }

    async fn get_voices(&self, args: &Arguments, credentials: &Credentials<'_>) -> Result<Value> {
        let mut filters = Vec::new();
        for (field, allowed) in [
            ("model", MODEL_NAMES),
            ("gender", GENDERS),
            ("age", AGES),
            ("use_cases", &[][..]),
        ] {
            let Some(value) = args.optional_text(field).filter(|value| !value.is_empty()) else {
                continue;
            };
            ensure!(
                allowed.is_empty() || allowed.contains(&value),
                "Invalid {field}: {value}"
            );
            filters.push((field, value));
        }
        let url = endpoint(&self.api_url, VOICES, None)?;
        let request = self
            .api_request(Method::GET, url, credentials)?
            .query(&filters)
            .timeout(Duration::from_secs(5));
        let response =
            check_status(send(request).await?, &[200], "Failed to get voices", false).await?;
        Ok(serde_json::to_value(
            decode_json::<Vec<VoiceV3>>(response).await?,
        )?)
    }

    async fn recommend_voices(
        &self,
        args: &Arguments,
        credentials: &Credentials<'_>,
    ) -> Result<Value> {
        let query = args.text("query");
        let count = args.number("count");
        ensure!(!query.trim().is_empty(), "query is required");
        ensure!(
            (1.0..=10.0).contains(&count),
            "count must be between 1 and 10"
        );
        let url = endpoint(&self.api_url, "/v1/voices/recommendations", None)?;
        let request = self
            .api_request(Method::GET, url, credentials)?
            .query(&[("query", query), ("count", &count.to_string())])
            .timeout(Duration::from_secs(5));
        let response = check_status(
            send(request).await?,
            &[200],
            "Failed to recommend voices",
            false,
        )
        .await?;
        Ok(serde_json::to_value(
            decode_json::<Vec<RecommendedVoice>>(response).await?,
        )?)
    }

    async fn clone_voice(
        &self,
        args: &Arguments,
        credentials: &Credentials<'_>,
        professional: bool,
    ) -> Result<Value> {
        let name = args.text("name");
        let model = args.text("model");
        let language = args.text("language");
        if professional {
            ensure!(
                !language.trim().is_empty(),
                "language is required and must be an ISO 639-3 code"
            );
        } else {
            let count = name.chars().count();
            ensure!(
                (1..=30).contains(&count),
                "Voice name must be 1-30 characters; got {count}."
            );
        }
        ensure!(
            MODEL_NAMES.contains(&model),
            "'{model}' is not a valid TTSModel"
        );
        ensure!(
            model != "ssfm-v31",
            "Cloning requires ssfm-v21 or ssfm-v30; SSFM 3.1 TTS support does not imply cloning support."
        );

        let clone_path = if professional {
            "professional-clone"
        } else {
            "instant-clone"
        };
        let url = endpoint(&self.api_url, CUSTOM_VOICES, Some(clone_path))?;
        let request = self.api_request(Method::POST, url, credentials)?;
        let (audio, size) = clone_audio(args, self.remote).await?;
        let form = Form::new()
            .text("name", name.to_owned())
            .text("model", model.to_owned());
        let form = if professional {
            form.text("language", language.to_lowercase())
                .part("files", audio)
        } else {
            form.part("file", audio)
        };
        let response = send(request.multipart(form).timeout(Duration::from_secs(120))).await?;
        if professional {
            let response =
                check_status(response, &[202], "Failed to start professional clone", true).await?;
            Ok(serde_json::to_value(
                decode_json::<CustomVoice>(response).await?,
            )?)
        } else {
            let response =
                check_status(response, &[200, 201], "Failed to clone voice", true).await?;
            let payload = decode_json::<Value>(response).await?;
            normalize_clone(payload, name, model, size)
        }
    }

    async fn delete_cloned_voice(&self, id: &str, credentials: &Credentials<'_>) -> Result<Value> {
        ensure!(
            id.starts_with("uc_"),
            "Only cloned voice IDs that start with 'uc_' can be deleted."
        );
        let url = endpoint(&self.api_url, CUSTOM_VOICES, Some(id))?;
        let request = self
            .api_request(Method::DELETE, url, credentials)?
            .timeout(Duration::from_secs(30));
        check_status(
            send(request).await?,
            &[200, 204],
            "Failed to delete cloned voice",
            true,
        )
        .await?;
        Ok(json!({"id": id, "voice_id": id, "success": true}))
    }

    async fn synthesize(
        &self,
        args: &Arguments,
        credentials: &Credentials<'_>,
        synthesis: Synthesis,
    ) -> Result<Value> {
        let format = AudioFormat::from_name(args.text("audio_format"))?;
        let payload = speech_payload(args, synthesis, format)?;
        let (endpoint_path, error, variant) = match synthesis {
            Synthesis::Standard => (TTS, "Failed to generate speech", ""),
            Synthesis::Streaming => (
                "/v1/text-to-speech/stream",
                "Failed to stream speech",
                "_stream",
            ),
            Synthesis::Timestamps => (
                "/v1/text-to-speech/with-timestamps",
                "Failed to generate timestamped speech",
                "_ts",
            ),
        };
        let file = AudioFile {
            text: args.text("text"),
            voice: args.text("voice_id"),
            variant,
            format,
        };
        let url = endpoint(&self.api_url, endpoint_path, None)?;
        let request = self
            .api_request(Method::POST, url, credentials)?
            .json(&payload);
        // Use the client's idle read timeout. Chunks can arrive for longer than one timeout.
        let response = check_status(send(request).await?, &[200], error, true).await?;
        if synthesis != Synthesis::Timestamps {
            let path = self.audio.save_response(response, &file).await?;
            return Ok(self.audio.result(&path));
        }

        let mut payload = decode_json::<Map<String, Value>>(response).await?;
        let audio = payload.shift_remove("audio").unwrap_or(Value::Null);
        let bytes = match audio {
            Value::Null => Vec::new(),
            Value::String(mut audio) => {
                audio.retain(|c| !c.is_ascii_whitespace());
                STANDARD
                    .decode(audio)
                    .context("Invalid base64 in the timestamped audio response")?
            }
            _ => bail!("Invalid timestamped audio response"),
        };
        let path = self.audio.save(bytes.as_slice(), &file).await?;
        let mut result = self.audio.fields(&path);
        result["words"] = payload.get("words").cloned().unwrap_or(Value::Null);
        result["characters"] = payload.get("characters").cloned().unwrap_or(Value::Null);
        result["raw"] = Value::Object(payload);
        Ok(result)
    }
}

async fn send(request: RequestBuilder) -> Result<Response> {
    request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Upstream request failed")
}

async fn check_status(
    mut response: Response,
    expected: &[u16],
    error: &str,
    detail: bool,
) -> Result<Response> {
    let status = response.status().as_u16();
    if expected.contains(&status) {
        return Ok(response);
    }
    if !detail {
        bail!("{error}: {status}");
    }
    // Keep upstream diagnostics bounded, including errors sent with a chunked body.
    const MAX_ERROR_BODY: usize = 8192;
    let mut body = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        while body.len() < MAX_ERROR_BODY {
            let Some(chunk) = response.chunk().await.ok().flatten() else {
                break;
            };
            body.extend_from_slice(&chunk[..chunk.len().min(MAX_ERROR_BODY - body.len())]);
        }
    });
    let _ = read.await;
    bail!("{error}: {status}, {}", String::from_utf8_lossy(&body));
}

async fn decode_json<T: DeserializeOwned>(response: Response) -> Result<T> {
    response
        .json()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Invalid upstream JSON response")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Synthesis {
    Standard,
    Streaming,
    Timestamps,
}

fn speech_payload(args: &Arguments, kind: Synthesis, format: AudioFormat) -> Result<Value> {
    let model = args.text("model");
    let preset = args.text("emotion_preset");
    let intensity = args.number("emotion_intensity");
    let lufs = args.optional_number("target_lufs");
    let pitch = args.number("audio_pitch");
    let tempo = args.number("audio_tempo");
    let volume = args.number("volume");
    ensure!(
        MODEL_NAMES.contains(&model),
        "'{model}' is not a valid TTSModel"
    );

    let prompt = if model != "ssfm-v21" && args.text("emotion_type") == "smart" {
        let mut prompt = json!({"emotion_type": "smart"});
        for field in ["previous_text", "next_text"] {
            if let Some(text) = args.optional_text(field) {
                prompt[field] = json!(text);
            }
        }
        prompt
    } else {
        ensure!(
            EMOTIONS.contains(&preset),
            "Invalid emotion_preset: {preset}"
        );
        ensure!(
            (0.0..=2.0).contains(&intensity),
            "emotion_intensity must be between 0.0 and 2.0"
        );
        let mut prompt = json!({"emotion_preset": preset, "emotion_intensity": intensity});
        if model != "ssfm-v21" {
            prompt["emotion_type"] = json!("preset");
        }
        prompt
    };

    if kind != Synthesis::Streaming {
        ensure!(
            (-12.0..=12.0).contains(&pitch),
            "audio_pitch must be between -12 and 12"
        );
        ensure!(
            (0.5..=2.0).contains(&tempo),
            "audio_tempo must be between 0.5 and 2.0"
        );
        if let Some(lufs) = lufs {
            ensure!(
                (-70.0..=0.0).contains(&lufs),
                "target_lufs must be between -70.0 and 0.0, got {lufs}"
            );
            ensure!(
                volume == 100.0,
                "target_lufs is mutually exclusive with a custom volume; leave volume at the default (100) or unset target_lufs."
            );
        } else {
            ensure!(
                (0.0..=200.0).contains(&volume),
                "volume must be between 0 and 200"
            );
        }
    }

    let mut output = json!({
        "audio_pitch": args.value("audio_pitch"),
        "audio_tempo": tempo,
        "audio_format": format.suffix(),
    });
    if let Some(lufs) = lufs {
        output["target_lufs"] = json!(lufs);
    } else if kind != Synthesis::Streaming {
        output["volume"] = json!(volume as i64);
    }
    let silence = args.value("remove_silence_ms");
    if !silence.is_null() {
        output["remove_silence_ms"] = silence;
    }

    let mut payload = json!({
        "voice_id": args.text("voice_id"),
        "text": args.text("text"),
        "model": model,
        "prompt": prompt,
        "output": output,
    });
    if kind == Synthesis::Timestamps {
        for field in ["language", "granularity"] {
            let value = args.text(field);
            if !value.is_empty() {
                payload[field] = json!(value);
            }
        }
    }
    Ok(payload)
}

#[derive(Deserialize, Serialize)]
struct VoiceV3 {
    voice_id: String,
    voice_name: LocalizedVoiceName,
    models: Vec<VoiceModel>,
    gender: Option<Gender>,
    age: Option<AgeGroup>,
    use_cases: Option<Vec<String>>,
    voice_type: String,
    preview_url: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct LocalizedVoiceName {
    eng: String,
    kor: String,
}

#[derive(Deserialize, Serialize)]
struct VoiceModel {
    version: Model,
    emotions: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Model {
    SsfmV21,
    SsfmV30,
    SsfmV31,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Gender {
    Male,
    Female,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AgeGroup {
    Child,
    Teenager,
    YoungAdult,
    MiddleAge,
    Elder,
}

#[derive(Deserialize, Serialize)]
struct RecommendedVoice {
    voice_id: String,
    voice_name: String,
    score: f64,
}

#[derive(Deserialize, Serialize)]
struct CustomVoice {
    voice_id: String,
    name: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn normalize_clone(mut payload: Value, name: &str, model: &str, size: usize) -> Result<Value> {
    let result = ["result", "data"].iter().find_map(|key| {
        payload
            .get_mut(key)
            .filter(|value| truthy(value))
            .map(Value::take)
    });
    let mut result = match result {
        Some(Value::Object(result)) => result,
        Some(_) => bail!("Invalid clone response"),
        None => payload
            .as_object_mut()
            .map(std::mem::take)
            .context("Invalid clone response")?,
    };
    let first = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| result.get(*key))
            .find(|value| truthy(value))
    };
    let id = first(&["voice_id", "voiceId"])
        .context("Failed to extract voice_id from clone response")?
        .as_str()
        .context("Invalid voice_id in clone response")?
        .to_owned();
    ensure!(
        id.starts_with("uc_"),
        "Only cloned voice IDs that start with 'uc_' can be deleted."
    );
    let voice_name = match first(&["name", "voice_name"]) {
        Some(value) => value.as_str().context("Invalid name in clone response")?,
        None => name,
    }
    .to_owned();
    let model = match first(&["model"]) {
        Some(value) => value.as_str().context("Invalid model in clone response")?,
        None => model,
    }
    .to_owned();
    result.insert("voice_id".into(), json!(id));
    result.insert("name".into(), json!(voice_name));
    result.insert("model".into(), json!(model));

    let custom_voice = serde_json::from_value::<CustomVoice>(Value::Object(result))?;
    let mut output = serde_json::to_value(&custom_voice)?;
    output["cloned_voice_id"] = json!(id);
    output["voice_name"] = json!(voice_name);
    output["file_size"] = json!(size);
    output["next_step_voice_id"] = json!(id);
    output["next_step_model"] = json!(custom_voice.model);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_args;

    #[test]
    fn speech_payload_preserves_model_and_output_contracts() {
        let speech = json!({
            "voice_id": "tc_fixture",
            "text": "fixture",
            "model": "ssfm-v31",
            "emotion_type": "smart",
            "previous_text": "before",
            "target_lufs": -20.0,
            "remove_silence_ms": 0,
            "language": "kor",
            "granularity": "both",
        });
        let args = test_args("text_to_speech_with_timestamps", speech).unwrap();
        let payload = speech_payload(&args, Synthesis::Timestamps, AudioFormat::Wav).unwrap();
        assert_eq!(
            payload,
            json!({
                "voice_id": "tc_fixture", "text": "fixture", "model": "ssfm-v31",
                "prompt": {"emotion_type": "smart", "previous_text": "before"},
                "output": {"remove_silence_ms": 0, "audio_pitch": 0, "audio_tempo": 1.0, "audio_format": "wav", "target_lufs": -20.0},
                "language": "kor", "granularity": "both",
            })
        );

        let speech = json!({"voice_id": "tc_fixture", "text": "fixture", "model": "ssfm-v21", "volume": 125, "target_lufs": -10});
        let args = test_args("text_to_speech", speech.clone()).unwrap();
        assert!(speech_payload(&args, Synthesis::Standard, AudioFormat::Wav).is_err());
        let args = test_args("text_to_speech_stream", speech).unwrap();
        let payload = speech_payload(&args, Synthesis::Streaming, AudioFormat::Wav).unwrap();
        assert_eq!(
            payload["prompt"],
            json!({"emotion_preset": "normal", "emotion_intensity": 1.0})
        );
        assert!(payload["output"].get("volume").is_none());
        assert!(payload["output"].get("remove_silence_ms").is_none());
    }

    #[test]
    fn instant_clone_normalizes_nested_aliases() {
        let voice = normalize_clone(json!({"data": {
            "voiceId": "uc_fixture", "voice_name": "Fixture", "status": "completed", "unused": true,
        }}), "requested", "ssfm-v30", 4).unwrap();
        assert_eq!(
            voice,
            json!({
                "voice_id": "uc_fixture", "name": "Fixture", "model": "ssfm-v30", "status": "completed",
                "cloned_voice_id": "uc_fixture", "voice_name": "Fixture", "file_size": 4,
                "next_step_voice_id": "uc_fixture", "next_step_model": "ssfm-v30",
            })
        );
        assert!(
            normalize_clone(
                json!({"voice_id": "tc_fixture"}),
                "requested",
                "ssfm-v30",
                4
            )
            .is_err()
        );
    }
}

use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderValue, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures::{SinkExt, StreamExt, channel::mpsc, stream};
use reqwest::Url;
use rmcp::{
    ServiceExt,
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::{
    audio::MAX_MCP_BODY_BYTES,
    service::{Typecast, env_value},
};

pub async fn serve(server: Typecast, port: u16) -> Result<()> {
    let stop = CancellationToken::new();
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/files/{filename}", get(download_audio))
        .with_state(server.clone());
    let router = if server.remote {
        router.merge(streamable_http(server.clone(), stop.clone()))
    } else {
        router
            .merge(legacy_sse(server.clone(), stop.clone()))
            .layer(middleware::from_fn(only_loopback))
    };
    let host = if server.remote {
        env_value("MCP_BIND_HOST", "0.0.0.0")
            .parse::<IpAddr>()
            .context("MCP_BIND_HOST must be an IP address")?
    } else {
        Ipv4Addr::LOCALHOST.into()
    };
    let address = SocketAddr::from((host, port));
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("Bind {address}"))?;
    eprintln!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            stop.cancel();
        })
        .await?;
    Ok(())
}

fn streamable_http(server: Typecast, stop: CancellationToken) -> Router {
    let origin = server.audio.public_url().origin().ascii_serialization();
    // The public endpoint uses request credentials and can sit behind a reverse proxy.
    let mut config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_allowed_origins([origin])
        .enforce_origin_validation();
    config.legacy_session_mode = false;
    config.cancellation_token = stop;
    config.max_request_body_bytes = MAX_MCP_BODY_BYTES;
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        LocalSessionManager::default().into(),
        config,
    );
    Router::new()
        .route_service("/mcp", service.clone())
        .route_service("/mcp/", service)
}

async fn download_audio(
    State(server): State<Typecast>,
    Path(filename): Path<String>,
    request: Request,
) -> Response {
    let not_found =
        || (StatusCode::NOT_FOUND, Json(json!({"detail": "Not found"}))).into_response();
    let Some((path, format)) = server.audio.find_download(&filename).await else {
        return not_found();
    };
    let Ok(response) = ServeFile::new(path).oneshot(request).await;
    if response.status() == StatusCode::NOT_FOUND {
        return not_found();
    }
    let mut response = response.map(Body::new);
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(match format {
            crate::audio::AudioFormat::Wav => "attachment; filename=\"typecast-audio.wav\"",
            crate::audio::AudioFormat::Mp3 => "attachment; filename=\"typecast-audio.mp3\"",
        }),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[derive(Clone)]
struct LegacySse {
    server: Typecast,
    sessions: Arc<Mutex<HashMap<Uuid, mpsc::Sender<ClientJsonRpcMessage>>>>,
    stop: CancellationToken,
}

fn legacy_sse(server: Typecast, stop: CancellationToken) -> Router {
    Router::new()
        .route("/sse", get(connect_sse))
        .route("/messages/", post(receive_sse))
        .route("/messages", post(receive_sse))
        .layer(DefaultBodyLimit::max(MAX_MCP_BODY_BYTES))
        .with_state(LegacySse {
            server,
            sessions: Arc::default(),
            stop,
        })
}

struct SseConnection {
    session: Uuid,
    legacy: LegacySse,
    stop: CancellationToken,
}

impl Drop for SseConnection {
    fn drop(&mut self) {
        self.stop.cancel();
        self.legacy
            .sessions
            .lock()
            .expect("SSE sessions")
            .remove(&self.session);
    }
}

async fn connect_sse(State(legacy): State<LegacySse>) -> impl IntoResponse {
    let session = Uuid::new_v4();
    let (incoming, receive) = mpsc::channel::<ClientJsonRpcMessage>(16);
    let (send, outgoing) = mpsc::channel::<ServerJsonRpcMessage>(16);
    legacy
        .sessions
        .lock()
        .expect("SSE sessions")
        .insert(session, incoming);
    let server = legacy.server.clone();
    let stop = legacy.stop.child_token();
    let connection = SseConnection {
        session,
        legacy,
        stop: stop.clone(),
    };
    tokio::spawn(async move {
        if let Ok(service) = server.serve_with_ct((send, receive), stop).await {
            let _ = service.waiting().await;
        }
    });
    let endpoint = Event::default()
        .event("endpoint")
        .data(format!("/messages/?session_id={}", session.simple()));
    let events = stream::once(async move { Ok::<_, Infallible>(endpoint) }).chain(
        outgoing.filter_map(move |message| {
            // Keep the session until its event stream is dropped.
            let _ = &connection;
            let event = Event::default()
                .event("message")
                .json_data(message)
                .ok()
                .map(Ok);
            std::future::ready(event)
        }),
    );
    Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Deserialize)]
struct SessionQuery {
    session_id: Option<String>,
}

async fn receive_sse(
    State(legacy): State<LegacySse>,
    Query(query): Query<SessionQuery>,
    request: Request,
) -> Response {
    let Some(session) = query.session_id else {
        return (StatusCode::BAD_REQUEST, "session_id is required").into_response();
    };
    let Ok(session) = Uuid::parse_str(&session) else {
        return (StatusCode::BAD_REQUEST, "Invalid session ID").into_response();
    };
    let sender = legacy
        .sessions
        .lock()
        .expect("SSE sessions")
        .get(&session)
        .cloned();
    let Some(mut sender) = sender else {
        return (StatusCode::NOT_FOUND, "Could not find session").into_response();
    };
    let valid_content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
        });
    if !valid_content_type {
        return (StatusCode::BAD_REQUEST, "Invalid Content-Type").into_response();
    }
    use axum::extract::FromRequest;
    let bytes = match Bytes::from_request(request, &()).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let Ok(message) = serde_json::from_slice::<ClientJsonRpcMessage>(&bytes) else {
        return (StatusCode::BAD_REQUEST, "Could not parse message").into_response();
    };
    if sender.send(message).await.is_err() {
        return (StatusCode::NOT_FOUND, "Could not find session").into_response();
    }
    (StatusCode::ACCEPTED, "Accepted").into_response()
}

async fn only_loopback(request: Request, next: Next) -> Response {
    let authority = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok())
        .or_else(|| request.uri().authority().cloned());
    if !authority
        .as_ref()
        .is_some_and(|authority| loopback(authority.host()))
    {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let allowed = origin
            .to_str()
            .ok()
            .and_then(|value| Url::parse(value).ok())
            .is_some_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(loopback)
            });
        if !allowed {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    next.run(request).await
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

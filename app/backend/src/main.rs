#[path = "../../shared/inference.rs"]
mod inference;
#[path = "../../shared/protocol.rs"]
mod protocol;

use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use protocol::{Identity, SEGMENT, Start};
use reqwest::{Client, Url};
use serde_json::Value;
use std::{
    env,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Semaphore, time::timeout};

struct Config {
    organization: String,
    organization_name: String,
    origin: String,
    retention: String,
    issuer: String,
    introspect_url: String,
    introspect_client: String,
    introspect_secret: String,
    audience: String,
    desktop_client: String,
    allowed_group: String,
    gateway: String,
    http: Client,
    sessions: Arc<Semaphore>,
}

fn setting(name: &str) -> String {
    env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("Missing setting: {name}"))
}
fn endpoint(name: &str, schemes: &[&str]) -> String {
    let s = setting(name);
    assert!(
        Url::parse(&s).is_ok_and(|u| schemes.contains(&u.scheme())
            && u.host().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()),
        "Invalid endpoint: {name}"
    );
    s
}
impl Config {
    fn load() -> Self {
        fn origin(name: &str) -> String {
            let value = endpoint(name, &["https"]);
            let url = Url::parse(&value).expect("validated origin");
            assert_eq!(url.path(), "/", "Expected an HTTPS origin: {name}");
            url.origin().ascii_serialization()
        }
        Self {
            organization: setting("RECORDER_ORG"),
            organization_name: setting("RECORDER_ORG_NAME"),
            origin: origin("RECORDER_ORIGIN"),
            retention: setting("RECORDER_RETENTION_NOTICE"),
            issuer: endpoint("RECORDER_ISSUER", &["https"]),
            introspect_url: endpoint("RECORDER_INTROSPECTION_URL", &["https"]),
            introspect_client: setting("RECORDER_INTROSPECTION_CLIENT"),
            introspect_secret: setting("RECORDER_INTROSPECTION_SECRET"),
            audience: setting("RECORDER_AUDIENCE"),
            desktop_client: setting("RECORDER_DESKTOP_CLIENT"),
            allowed_group: setting("RECORDER_ALLOWED_GROUP"),
            gateway: origin("RECORDER_GATEWAY_ORIGIN"),
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(75))
                .build()
                .expect("HTTP client unavailable"),
            sessions: Arc::new(Semaphore::new(4)),
        }
    }
}
async fn discovery(State(cfg): State<Arc<Config>>) -> Json<Value> {
    Json(serde_json::json!({
        "version": 1, "id": cfg.organization, "name": cfg.organization_name,
        "origin": cfg.origin, "issuer": cfg.issuer, "client_id": cfg.desktop_client
    }))
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
async fn authorize<'a>(
    cfg: &Config,
    headers: &'a HeaderMap,
) -> Result<(String, u64, &'a str), StatusCode> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty() && s.len() <= 16384)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let res = cfg
        .http
        .post(&cfg.introspect_url)
        .basic_auth(&cfg.introspect_client, Some(&cfg.introspect_secret))
        .form(&[("token", token)])
        .send()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !res.status().is_success() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let claims: Value = res
        .json()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let subject = claims["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let exp = claims["exp"].as_u64().unwrap_or(0);
    if claims["active"] != true || claims["iss"] != cfg.issuer || exp <= now() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let audience = &claims["aud"];
    let has_audience = |expected: &str| {
        audience == expected
            || audience
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v == expected))
    };
    let client_id = claims["client_id"].as_str().or(claims["azp"].as_str());
    let in_allowed_group = claims["groups"]
        .as_array()
        .is_some_and(|groups| groups.iter().any(|v| v == &cfg.allowed_group));
    if !has_audience(&cfg.audience)
        || !has_audience("agentgateway")
        || client_id != Some(cfg.desktop_client.as_str())
        || !in_allowed_group
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let user = claims["preferred_username"].as_str().unwrap_or(subject);
    Ok((user.to_owned(), exp, token))
}
async fn profile(
    State(cfg): State<Arc<Config>>,
    h: HeaderMap,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let (user, _, _) = authorize(&cfg, &h).await?;
    Ok((
        [("cache-control", "no-store")],
        Json(Identity {
            user,
            organization: cfg.organization.clone(),
            retention: cfg.retention.clone(),
        }),
    ))
}
async fn session(
    State(cfg): State<Arc<Config>>,
    h: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let (_, exp, token) = authorize(&cfg, &h).await?;
    let endpoints = inference::Endpoints {
        whisper_url: format!("{}/self-hosted/api/v1/audio/transcriptions", cfg.gateway),
        whisper_key: token.to_owned(),
        diar_url: format!(
            "wss://{}/self-hosted/api/v1/audio/diarization/stream",
            cfg.gateway.trim_start_matches("https://")
        ),
        diar_key: token.to_owned(),
    };
    let permit = cfg
        .sessions
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    Ok(ws
        .max_message_size(SEGMENT * 4 + 4)
        .max_frame_size(SEGMENT * 4 + 4)
        .on_upgrade(move |mut socket| async move {
            let result = timeout(
                Duration::from_secs(exp.saturating_sub(now()).min(8 * 3600)),
                batch(&mut socket, &cfg, &endpoints),
            )
            .await
            .unwrap_or(Err("Session expired"));
            if let Err(reason) = result {
                let _ = timeout(
                    Duration::from_secs(3),
                    socket.send(Message::Text(
                        serde_json::json!({"error":reason}).to_string().into(),
                    )),
                )
                .await;
            }
            drop(permit);
        }))
}

async fn batch(
    socket: &mut WebSocket,
    cfg: &Config,
    endpoints: &inference::Endpoints,
) -> Result<(), &'static str> {
    let first = timeout(Duration::from_secs(10), socket.recv())
        .await
        .map_err(|_| "Session timed out")?;
    let Some(Ok(Message::Text(header))) = first else {
        return Err("Expected session settings");
    };
    let start: Start = serde_json::from_str(&header).map_err(|_| "Invalid session settings")?;
    if start.version != 1
        || start.language.as_ref().is_some_and(|l| {
            !(2..=3).contains(&l.len()) || !l.bytes().all(|b| b.is_ascii_lowercase())
        })
    {
        return Err("Invalid transcription language or protocol");
    }
    let mut speakers = timeout(
        Duration::from_secs(15),
        inference::TrackSpeakers::open(endpoints),
    )
    .await
    .map_err(|_| "Speaker service timed out")??;
    let result = process(socket, cfg, endpoints, &start, &mut speakers).await;
    let _ = timeout(Duration::from_secs(3), speakers.finish()).await;
    result
}

async fn process(
    socket: &mut WebSocket,
    cfg: &Config,
    endpoints: &inference::Endpoints,
    start: &Start,
    speakers: &mut inference::TrackSpeakers,
) -> Result<(), &'static str> {
    let mut base = 0u64;
    let mut ended = [false, false];
    socket
        .send(Message::Text("ready".into()))
        .await
        .map_err(|_| "Session closed")?;
    loop {
        let message = timeout(Duration::from_secs(90), socket.recv())
            .await
            .map_err(|_| "Upload timed out")?;
        let data = match message {
            Some(Ok(Message::Text(s))) if s == "finish" => {
                socket
                    .send(Message::Text("done".into()))
                    .await
                    .map_err(|_| "Session closed")?;
                return Ok(());
            }
            Some(Ok(Message::Binary(b))) => b,
            _ => return Err("Upload interrupted"),
        };
        if data.len() < 4 {
            return Err("Incomplete audio packet");
        }
        let mic_len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        if mic_len > data.len() - 4 {
            return Err("Invalid track lengths");
        }
        let (mic, remote) = data[4..].split_at(mic_len);
        for (i, track) in [mic, remote].iter().enumerate() {
            if track.len() > SEGMENT * 2 || track.len() % 2 != 0 || (ended[i] && !track.is_empty())
            {
                return Err("Invalid track boundary");
            }
            ended[i] = track.len() < SEGMENT * 2;
        }
        if mic.is_empty() && remote.is_empty() {
            return Err("Empty segment");
        }
        let infer = speakers.transcribe_segment(
            &cfg.http,
            endpoints,
            start.language.as_deref(),
            [base; 2],
            [mic, remote],
        );
        let phrases = tokio::select! {
            outcome = infer => outcome?,
            _ = socket.recv() => return Err("Upload interrupted"),
        };
        socket
            .send(Message::Text(
                serde_json::to_string(&phrases)
                    .map_err(|_| "Invalid transcript")?
                    .into(),
            ))
            .await
            .map_err(|_| "Session closed")?;
        base += SEGMENT as u64;
    }
}

#[tokio::main]
async fn main() {
    let cfg = Arc::new(Config::load());
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/.well-known/neurwerk-record", get(discovery))
        .route("/v1/profile", get(profile))
        .route("/v1/batch", get(session))
        .with_state(cfg);
    let listener = tokio::net::TcpListener::bind(
        env::var("RECORDER_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into()),
    )
    .await
    .expect("Cannot bind recorder service");
    axum::serve(listener, router)
        .await
        .expect("Recorder service stopped unexpectedly");
}

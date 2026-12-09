use crate::{
    Preview,
    clip::TrackReader,
    protocol::{Identity, Phrase},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{sync::Mutex, time::Duration};
use tauri::{State, ipc::Channel};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::watch,
    time::timeout,
};
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Organization {
    id: String,
    name: String,
    gateway: String,
    retention: String,
    issuer: String,
    client_id: String,
}
#[derive(Deserialize)]
struct RecorderDiscovery {
    version: u8,
    #[serde(flatten)]
    organization: Organization,
}

fn https(s: &str) -> Result<Url> {
    Url::parse(s)
        .ok()
        .filter(|u| {
            u.scheme() == "https"
                && u.host().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
        .ok_or("Invalid HTTPS configuration")
}
#[tauri::command]
pub async fn discover_recorder(studio: String) -> Result<Organization> {
    let url = https(studio.trim())?;
    if url.path() != "/"
        || studio.trim().trim_end_matches('/') != url.origin().ascii_serialization()
    {
        return Err("Enter the Studio HTTPS origin without a page path");
    }
    let client = http()?;
    let endpoint = url.join("/.well-known/neurwerk-record").unwrap();
    let fetch = || client.get(endpoint.clone()).send();
    let response = match fetch().await {
        Ok(response) => response,
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(750)).await;
            fetch().await.map_err(|error| {
                if error.is_timeout() {
                    "The recorder timed out connecting to Studio."
                } else {
                    "The recorder could not connect to Studio from this device."
                }
            })?
        }
    };
    if response.status() != reqwest::StatusCode::OK {
        return Err("Studio did not publish recorder settings at /.well-known/neurwerk-record");
    }
    let discovery: RecorderDiscovery = response
        .json()
        .await
        .map_err(|_| "Invalid recorder discovery document")?;
    let org = discovery.organization;
    if discovery.version != 2
        || org.id.trim().is_empty()
        || org.name.trim().is_empty()
        || org.client_id.trim().is_empty()
        || org.retention.trim().is_empty()
        || https(&org.gateway)?.path() != "/"
    {
        return Err("Unsupported recorder settings");
    }
    https(&org.issuer)?;
    Ok(org)
}

#[tauri::command]
pub fn direct_transcription_enabled() -> Result<bool> {
    Ok(cfg!(feature = "direct-transcription"))
}

#[derive(Clone)]
struct Account {
    studio: String,
    org: Organization,
    token: String,
    refresh_token: Option<String>,
    token_url: Url,
}
#[derive(Serialize, Deserialize)]
struct SavedSession {
    studio: String,
    org: Organization,
    refresh_token: String,
}

fn session_entry() -> Result<keyring::Entry> {
    keyring::Entry::new("neurwerk.record", "studio-session")
        .map_err(|_| "Device credential store unavailable")
}

fn forget_session() -> Result<()> {
    match session_entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("Could not remove saved sign-in from the device credential store"),
    }
}

fn remember_session(studio: &str, org: &Organization, refresh_token: Option<&str>) -> Result<()> {
    let Some(token) = refresh_token else {
        return forget_session();
    };
    let saved = SavedSession {
        studio: studio.to_owned(),
        org: org.clone(),
        refresh_token: token.to_owned(),
    };
    let bytes = serde_json::to_vec(&saved).map_err(|_| "Cannot save sign-in")?;
    session_entry()?
        .set_secret(&bytes)
        .map_err(|_| "Could not save sign-in in the device credential store")
}
#[derive(Default)]
struct Session {
    account: Option<Account>,
    #[cfg(feature = "direct-transcription")]
    gateway_token: Option<(String, String, String)>,
    cancel: Option<watch::Sender<bool>>,
    signing_in: bool,
}
#[derive(Default)]
pub struct Accounts(Mutex<Session>);

pub(super) struct ActiveTranscription<'a> {
    accounts: &'a Accounts,
    cancel: watch::Receiver<bool>,
}

impl ActiveTranscription<'_> {
    pub(super) async fn until_cancelled(
        &mut self,
        work: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        tokio::select! {
            biased;
            _ = self.cancel.changed() => Err("Transcription cancelled; results may be incomplete."),
            result = work => result,
        }
    }
}

impl Accounts {
    fn begin_transcription(&self) -> Result<ActiveTranscription<'_>> {
        let mut session = self.0.lock().unwrap();
        if session.cancel.is_some() {
            return Err("A transcription is already running");
        }
        let (sender, cancel) = watch::channel(false);
        session.cancel = Some(sender);
        Ok(ActiveTranscription {
            accounts: self,
            cancel,
        })
    }
}

impl Drop for ActiveTranscription<'_> {
    fn drop(&mut self) {
        self.accounts.0.lock().unwrap().cancel = None;
    }
}

impl Session {
    fn cancel_transcription(&self) {
        if let Some(cancel) = &self.cancel {
            let _ = cancel.send(true);
        }
    }
}

fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| "Cannot start sign-in")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
fn http() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| "HTTPS client unavailable")
}
#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
}
#[derive(Deserialize)]
struct Token {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
}

async fn wait_for_code(listener: TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut socket, _) = listener
            .accept()
            .await
            .map_err(|_| "Sign-in callback unavailable")?;
        let mut reader = BufReader::new(&mut socket).take(8192);
        let mut line = String::new();
        let read = timeout(Duration::from_secs(2), reader.read_line(&mut line)).await;
        if !matches!(read, Ok(Ok(1..=8191))) {
            continue;
        }
        let Some(path) = line
            .strip_prefix("GET ")
            .filter(|request| request.starts_with("/callback?"))
            .and_then(|request| request.split_whitespace().next())
        else {
            continue;
        };
        let Ok(url) = Url::parse(&format!("http://127.0.0.1{path}")) else {
            continue;
        };
        let param = |name| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        };
        if param("state").as_deref() != Some(state) {
            continue;
        }
        let response = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n",
            "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n",
            "Connection: close\r\n\r\nYou can return to neurwerk.record."
        );
        let _ = socket.write_all(response.as_bytes()).await;
        return param("code")
            .map(|code| code.into_owned())
            .ok_or("Sign-in was not completed");
    }
}

async fn oidc_endpoints(issuer_url: &str) -> Result<(Url, Url, Url)> {
    let client = http()?;
    let issuer = https(issuer_url)?;
    let discovery: Discovery = client
        .get(format!(
            "{}/.well-known/openid-configuration",
            issuer_url.trim_end_matches('/')
        ))
        .send()
        .await
        .map_err(|_| "Sign-in server unavailable")?
        .error_for_status()
        .map_err(|_| "Sign-in configuration unavailable")?
        .json()
        .await
        .map_err(|_| "Invalid sign-in metadata")?;
    let browser = https(&discovery.authorization_endpoint)?;
    let token_url = https(&discovery.token_endpoint)?;
    let userinfo_url = https(&discovery.userinfo_endpoint)?;
    if userinfo_url.origin() != issuer.origin()
        || discovery.issuer != issuer_url
        || browser.origin() != issuer.origin()
        || token_url.origin() != issuer.origin()
    {
        return Err("Untrusted sign-in endpoints");
    }
    Ok((browser, token_url, userinfo_url))
}

async fn browser_token(issuer_url: &str, client_id: &str) -> Result<(Token, Url, Url)> {
    let client = http()?;
    let (mut browser, token_url, userinfo_url) = oidc_endpoints(issuer_url).await?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| "Cannot open local sign-in callback")?;
    let redirect = format!(
        "http://{}/callback",
        listener
            .local_addr()
            .map_err(|_| "Local callback unavailable")?
    );
    let state = random()?;
    let verifier = random()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    browser.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", &redirect),
        ("scope", "openid profile"),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    #[cfg(target_os = "macos")]
    let open = std::process::Command::new("/usr/bin/open")
        .arg(browser.as_str())
        .status();
    #[cfg(target_os = "windows")]
    let open = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", browser.as_str()])
        .status();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let open = std::process::Command::new("xdg-open")
        .arg(browser.as_str())
        .status();
    if !open.is_ok_and(|s| s.success()) {
        return Err("Could not open the system browser");
    }
    let code = timeout(Duration::from_secs(150), wait_for_code(listener, &state))
        .await
        .map_err(|_| "Sign-in timed out")??;
    let token: Token = client
        .post(token_url.clone())
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", client_id),
            ("code_verifier", &verifier),
        ])
        .send()
        .await
        .map_err(|_| "Token exchange unavailable")?
        .error_for_status()
        .map_err(|_| "Token exchange rejected")?
        .json()
        .await
        .map_err(|_| "Invalid token response")?;
    if !token.token_type.eq_ignore_ascii_case("bearer") || token.access_token.is_empty() {
        return Err("Invalid access token");
    }
    Ok((token, token_url, userinfo_url))
}

async fn identify(
    studio: String,
    org: Organization,
    token: Token,
    token_url: Url,
    userinfo_url: Url,
) -> Result<(Account, Identity)> {
    #[derive(Deserialize)]
    struct UserInfo {
        sub: String,
        preferred_username: Option<String>,
    }
    let user: UserInfo = http()?
        .get(userinfo_url)
        .bearer_auth(&token.access_token)
        .send()
        .await
        .map_err(|_| "Sign-in server unavailable")?
        .error_for_status()
        .map_err(|_| "Sign-in session rejected")?
        .json()
        .await
        .map_err(|_| "Invalid identity response")?;
    let profile = Identity {
        user: user.preferred_username.unwrap_or(user.sub),
        organization: org.id.clone(),
        retention: org.retention.clone(),
    };
    Ok((
        Account {
            studio,
            org,
            token: token.access_token,
            token_url,
            refresh_token: token.refresh_token,
        },
        profile,
    ))
}

#[tauri::command]
pub async fn sign_in(
    studio: String,
    confirmed: Organization,
    accounts: State<'_, Accounts>,
) -> Result<Identity> {
    let org = discover_recorder(studio.clone()).await?;
    if org != confirmed {
        return Err("Studio settings changed. Review the destination again.");
    }
    {
        let mut session = accounts.0.lock().unwrap();
        if session.account.is_some() || session.signing_in {
            return Err("Already signed in or awaiting browser");
        }
        session.signing_in = true;
    }
    let result: Result<_> = async {
        let (token, endpoint, userinfo) = browser_token(&org.issuer, &org.client_id).await?;
        let (account, identity) = identify(studio, org, token, endpoint, userinfo).await?;
        remember_session(
            &account.studio,
            &account.org,
            account.refresh_token.as_deref(),
        )?;
        Ok((account, identity))
    }
    .await;
    let mut session = accounts.0.lock().unwrap();
    session.signing_in = false;
    let (account, profile) = result?;
    session.account = Some(account);
    Ok(profile)
}

#[tauri::command]
pub async fn restore_sign_in(
    accounts: State<'_, Accounts>,
) -> Result<Option<(String, Organization, Identity)>> {
    {
        let mut session = accounts.0.lock().unwrap();
        if session.account.is_some() || session.signing_in {
            return Err("Sign-in already active");
        }
        session.signing_in = true;
    }
    let result = async {
        let bytes = match session_entry()?.get_secret() {
            Ok(bytes) => bytes,
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(_) => return Err("Cannot read saved sign-in from the device credential store"),
        };
        let saved: SavedSession =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid saved sign-in. Sign in again.")?;
        let org = discover_recorder(saved.studio.clone()).await?;
        if org != saved.org {
            return Err("Studio settings changed. Sign in again.");
        }
        let (_, endpoint, userinfo) = oidc_endpoints(&org.issuer).await?;
        let mut token = renew_token(&endpoint, &org.client_id, &saved.refresh_token).await?;
        if token.refresh_token.is_some() {
            remember_session(&saved.studio, &org, token.refresh_token.as_deref())?;
        } else {
            token.refresh_token = Some(saved.refresh_token);
        }
        identify(saved.studio, org, token, endpoint, userinfo)
            .await
            .map(Some)
    }
    .await;
    let mut session = accounts.0.lock().unwrap();
    session.signing_in = false;
    Ok(result?.map(|(account, identity)| {
        let restored = (account.studio.clone(), account.org.clone(), identity);
        session.account = Some(account);
        restored
    }))
}

#[tauri::command]
pub fn sign_out(accounts: State<'_, Accounts>) -> Result<()> {
    let mut session = accounts.0.lock().unwrap();
    if session.signing_in {
        return Err("Sign-in is in progress");
    }
    if session.account.is_some() {
        forget_session()?;
    }
    session.cancel_transcription();
    session.account = None;
    #[cfg(feature = "direct-transcription")]
    {
        session.gateway_token = None;
    }
    Ok(())
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub fn development_gateway() -> Result<Option<(String, String, String, String)>> {
    let Ok(base) = std::env::var("RECORDER_DEV_GATEWAY_ORIGIN") else {
        return Ok(None);
    };
    let base = https(&base)?;
    if base.path() != "/" {
        return Err("Invalid gateway origin");
    }
    let whisper = base
        .join("/self-hosted/api/v1/audio/transcriptions")
        .unwrap();
    let mut speakers = base
        .join("/self-hosted/api/v1/audio/diarization/stream")
        .unwrap();
    speakers.set_scheme("wss").unwrap();
    let issuer = std::env::var("RECORDER_DEV_ISSUER").map_err(|_| "Missing development issuer")?;
    https(&issuer)?;
    Ok(Some((
        whisper.into(),
        speakers.into(),
        issuer,
        std::env::var("RECORDER_DEV_CLIENT_ID").unwrap_or_default(),
    )))
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub async fn gateway_sign_in(client_id: String, accounts: State<'_, Accounts>) -> Result<()> {
    let (whisper, speakers, issuer, _) =
        development_gateway()?.ok_or("Missing development gateway")?;
    if client_id.trim().is_empty() {
        return Err("Enter the registered desktop client ID");
    }
    let (token, _, _) = browser_token(&issuer, client_id.trim()).await?;
    accounts.0.lock().unwrap().gateway_token = Some((whisper, speakers, token.access_token));
    Ok(())
}

#[tauri::command]
pub fn cancel_transcription(accounts: State<'_, Accounts>) {
    accounts.0.lock().unwrap().cancel_transcription();
}

pub type Tracks = [Option<TrackReader>; 2];

fn batch_tracks(
    app: &tauri::AppHandle,
    preview: &Mutex<Preview>,
    filename: Option<String>,
) -> Result<Tracks> {
    let preview = preview.lock().unwrap();
    if preview.is_capturing() {
        return Err("Stop capture before transcribing");
    }
    let Some(name) = filename else {
        let slot = preview.recording.lock().unwrap();
        let recording = slot.as_ref().ok_or("No recording is available")?;
        let tracks = [recording.tracks[0].reader()?, recording.tracks[1].reader()?];
        if tracks.iter().all(Option::is_none) {
            return Err("Recording contains no audio");
        }
        return Ok(tracks);
    };
    drop(preview);
    let mut tracks = [None, None];
    if let Some(base) = name.strip_suffix(" Combined.wav") {
        for (i, channel) in ["Mic", "Playback"].iter().enumerate() {
            let path = crate::saved_path(app, &format!("{base} {channel}.wav"))?;
            tracks[i] = Some(TrackReader::saved(&path)?);
        }
        return Ok(tracks);
    }
    let index = usize::from(name.ends_with(" Playback.wav") || name.ends_with(" Imported.wav"));
    let path = crate::saved_path(app, &name)?;
    tracks[index] = Some(TrackReader::saved(&path)?);
    Ok(tracks)
}

pub async fn read_segment(tracks: &mut Tracks, size: usize) -> Result<[Vec<u8>; 2]> {
    let mut readers = std::mem::take(tracks);
    let (returned, [mic, playback]) = tokio::task::spawn_blocking(move || {
        let chunks = readers.each_mut().map(|track| match track {
            Some(reader) => reader.read_samples(size),
            None => Ok(Vec::new()),
        });
        (readers, chunks)
    })
    .await
    .map_err(|_| "Recording read interrupted")?;
    *tracks = returned;
    Ok([mic?, playback?])
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub async fn transcribe_direct(
    filename: Option<String>,
    settings: crate::direct::Settings,
    language: Option<String>,
    rows: Channel<Vec<Phrase>>,
    webview: tauri::Webview,
    progress: Option<tauri::ipc::JavaScriptChannelId>,
    accounts: State<'_, Accounts>,
) -> Result<()> {
    use tauri::Manager;
    if !direct_transcription_enabled()? {
        return Err("Direct transcription is disabled.");
    }
    let mut job = accounts.begin_transcription()?;
    let app = webview.app_handle().clone();
    let preview = app.state::<Mutex<Preview>>();
    let input = transcription_input(&app, &preview, webview, filename, progress, &language)?;
    let token = if let Some((whisper, speakers, _, _)) = development_gateway()? {
        if settings.whisper_url != whisper || settings.diar_url != speakers {
            return Err("Gateway URLs changed. Review the configured gateway before signing in.");
        }
        let session = accounts.0.lock().unwrap();
        let (_, _, token) = session
            .gateway_token
            .as_ref()
            .filter(|(w, s, _)| w == &whisper && s == &speakers)
            .ok_or("Sign in to the gateway before transcribing")?;
        Some(token.clone())
    } else {
        None
    };
    let endpoints = crate::direct::development_endpoints(app, &settings, token).await?;
    crate::direct::upload(&settings, endpoints, input, language, rows, &mut job).await
}

fn transcription_input(
    app: &tauri::AppHandle,
    preview: &Mutex<Preview>,
    webview: tauri::Webview,
    filename: Option<String>,
    progress: Option<tauri::ipc::JavaScriptChannelId>,
    language: &Option<String>,
) -> Result<crate::direct::Input> {
    Ok(if let Some(progress) = progress {
        let recording = preview.lock().unwrap().recording.clone();
        let (created, offset) = {
            let mut slot = recording.lock().unwrap();
            let clip = slot
                .as_mut()
                .filter(|c| c.started.is_some())
                .ok_or("Start recording first.")?;
            clip.live_limit = None;
            clip.live_language = language.clone();
            (
                clip.created,
                (clip.duration().as_secs_f64() * crate::protocol::RATE as f64).ceil() as u64,
            )
        };
        crate::direct::Input::Live(crate::direct::LiveInput {
            recording,
            created,
            offset,
            progress: progress.channel_on(webview),
        })
    } else {
        crate::direct::Input::Batch(batch_tracks(app, preview, filename)?)
    })
}

async fn renew_token(endpoint: &Url, client_id: &str, refresh: &str) -> Result<Token> {
    let response = http()?
        .post(endpoint.clone())
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh),
        ])
        .send()
        .await
        .map_err(|_| "Sign-in server unavailable")?;
    let renewed: Token = response
        .error_for_status()
        .map_err(|_| "Cannot renew this session. Sign in again.")?
        .json()
        .await
        .map_err(|_| "Invalid token response")?;
    if !renewed.token_type.eq_ignore_ascii_case("bearer") || renewed.access_token.is_empty() {
        return Err("Invalid access token");
    }
    Ok(renewed)
}

async fn access_token(accounts: &Accounts, account: &Account) -> Result<String> {
    Ok(if let Some(refresh) = &account.refresh_token {
        let renewed = renew_token(&account.token_url, &account.org.client_id, refresh).await?;
        let mut session = accounts.0.lock().unwrap();
        let current = session
            .account
            .as_mut()
            .filter(|a| a.org == account.org && a.token == account.token)
            .ok_or("Sign-in changed; transcription stopped")?;
        current.token = renewed.access_token.clone();
        if renewed.refresh_token.is_some() {
            current.refresh_token = renewed.refresh_token;
            remember_session(
                &current.studio,
                &current.org,
                current.refresh_token.as_deref(),
            )?;
        }
        renewed.access_token
    } else {
        account.token.clone()
    })
}

#[tauri::command]
pub async fn transcribe(
    webview: tauri::Webview,
    filename: Option<String>,
    language: Option<String>,
    rows: Channel<Vec<Phrase>>,
    progress: Option<tauri::ipc::JavaScriptChannelId>,
    accounts: State<'_, Accounts>,
) -> Result<()> {
    use tauri::Manager;
    let mut job = accounts.begin_transcription()?;
    let account = accounts
        .0
        .lock()
        .unwrap()
        .account
        .clone()
        .ok_or("Sign in before transcribing")?;
    let gateway = https(&account.org.gateway)?;
    let whisper = gateway
        .join("/self-hosted/api/v1/audio/transcriptions")
        .unwrap();
    let mut diar = gateway
        .join("/self-hosted/api/v1/audio/diarization/stream")
        .unwrap();
    diar.set_scheme("wss").unwrap();
    let settings = crate::direct::Settings::gateway(whisper.into(), diar.into());
    let token = access_token(&accounts, &account).await?;
    let endpoints = crate::inference::Endpoints {
        whisper_url: settings.whisper_url.clone(),
        diar_url: settings.diar_url.clone(),
        whisper_key: token.clone(),
        diar_key: token,
    };
    let app = webview.app_handle().clone();
    let input = transcription_input(
        &app,
        &app.state::<Mutex<Preview>>(),
        webview,
        filename,
        progress,
        &language,
    )?;
    crate::direct::upload(&settings, endpoints, input, language, rows, &mut job).await
}

use crate::{
    inference::{self, Endpoints, LiveSpeaker, TRACK_NAMES, TrackSpeakers, Word},
    protocol::{Phrase, RATE, SEGMENT},
    transcription::{ActiveTranscription, Tracks, read_segment},
};
#[cfg(feature = "direct-transcription")]
use keyring::{Entry, Error::NoEntry};
use serde::{Deserialize, Serialize};
use std::time::Duration;
#[cfg(feature = "direct-transcription")]
use std::{fs, io::Write, path::PathBuf};
use tauri::ipc::Channel;
#[cfg(feature = "direct-transcription")]
use tauri::{AppHandle, Manager};
use tokio::time::timeout;
#[cfg(feature = "direct-transcription")]
use url::{Host, Url};

type Result<T> = std::result::Result<T, &'static str>;

#[cfg(feature = "direct-transcription")]
#[cfg(target_os = "macos")]
async fn network_status(endpoint: &str) -> Result<i32> {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        fn neurwerk_record_network_access(host: *const c_char, port: *const c_char) -> c_int;
    }
    let url = Url::parse(endpoint).map_err(|_| "Invalid speaker endpoint.")?;
    let host = CString::new(
        url.host_str()
            .ok_or("Missing speaker host.")?
            .trim_matches(['[', ']']),
    )
    .map_err(|_| "Invalid speaker host.")?;
    let port = CString::new(
        url.port_or_known_default()
            .ok_or("Missing speaker port.")?
            .to_string(),
    )
    .unwrap();
    tokio::task::spawn_blocking(move || unsafe {
        neurwerk_record_network_access(host.as_ptr(), port.as_ptr())
    })
    .await
    .map_err(|_| "Network check interrupted.")
}

#[cfg(feature = "direct-transcription")]
#[cfg(target_os = "macos")]
pub async fn check_network_access(endpoint: &str) -> Result<()> {
    match network_status(endpoint).await? {
        1 | 2 => Ok(()),
        -1 => Err(
            "macOS reports Local Network access is blocked for neurwerk.record. If prompted, choose Allow; otherwise check System Settings → Privacy & Security → Local Network, then retry.",
        ),
        _ => Err(
            "The speaker endpoint could not be reached. macOS did not report a Local Network denial. Check the network route and service port, then retry.",
        ),
    }
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub async fn check_permissions(app: AppHandle) -> serde_json::Value {
    use crate::audio::{PermissionKind, PermissionState};
    let report = tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "macos")]
        {
            // The report includes microphone status, but only probe playback.
            crate::audio::request_permission_kinds(
                &[PermissionKind::SystemAudio],
                &crate::backends(),
                Duration::from_secs(10),
                false,
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            crate::audio::check_permission_kinds(
                &[PermissionKind::Microphone, PermissionKind::SystemAudio],
                &crate::backends(),
            )
        }
    })
    .await
    .ok()
    .and_then(|r| r.ok());
    let state = |kind| match report.as_ref().map(|r| r.state_for(kind)) {
        Some(PermissionState::Granted) => "Allowed",
        Some(PermissionState::Denied) => "Denied",
        Some(PermissionState::Restricted) => "Restricted",
        _ => "Not determined",
    };
    #[cfg(target_os = "macos")]
    let network = match direct_settings(app) {
        Ok(Some(saved)) => match network_status(&saved.diar_url).await {
            Ok(2) => "Allowed",
            Ok(-1) => "Denied",
            Ok(1) => "Not determined (endpoint reachable; LAN access not verified)",
            _ => "Not determined (endpoint unreachable)",
        },
        _ => "Not determined (no valid saved endpoint)",
    };
    #[cfg(not(target_os = "macos"))]
    let network = {
        let _ = app;
        "Not determined"
    };
    serde_json::json!({"Microphone":state(PermissionKind::Microphone), "Playback capture":state(PermissionKind::SystemAudio), "Local Network":network})
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    version: u8,
    pub(crate) whisper_url: String,
    pub(crate) diar_url: String,
    #[serde(default = "default_live_chunk_ms")]
    live_chunk_ms: u32,
    #[serde(default)]
    whisper_context_ms: Option<u32>,
    #[serde(default = "default_speaker_flush_ms")]
    speaker_flush_ms: u32,
}

fn default_live_chunk_ms() -> u32 {
    2000
}
fn default_speaker_flush_ms() -> u32 {
    5000
}

#[cfg(feature = "direct-transcription")]
fn settings_path(app: &AppHandle) -> Result<PathBuf> {
    if !crate::transcription::direct_transcription_enabled()? {
        return Err("Direct service settings are disabled in managed builds.");
    }
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("direct-transcription-v1.json"))
        .map_err(|_| "Cannot locate app settings.")
}

#[cfg(feature = "direct-transcription")]
fn endpoint(raw: &str, secure: &str, private: &str) -> Result<String> {
    let url = Url::parse(raw.trim()).map_err(|_| "Enter a full service URL.")?;
    let private_host = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("URLs must contain a host and no credentials, query, or fragment.");
    }
    if url.scheme() != secure && !(url.scheme() == private && private_host) {
        return Err(
            "Use HTTPS for Whisper and WSS for diarization. Plain HTTP/WS is available only on private IP addresses or localhost.",
        );
    }
    Ok(url.into())
}

impl Settings {
    pub fn gateway(whisper_url: String, diar_url: String) -> Self {
        Self {
            version: 1,
            whisper_url,
            diar_url,
            live_chunk_ms: default_live_chunk_ms(),
            whisper_context_ms: Some(12000),
            speaker_flush_ms: default_speaker_flush_ms(),
        }
    }

    #[cfg(feature = "direct-transcription")]
    fn validate(&mut self) -> Result<()> {
        if self.version != 1 {
            return Err("Unsupported service settings version.");
        }
        self.whisper_url = endpoint(&self.whisper_url, "https", "http")?;
        self.diar_url = endpoint(&self.diar_url, "wss", "ws")?;
        if !matches!(self.live_chunk_ms, 500 | 1000 | 2000 | 3000 | 5000) {
            return Err("Choose a supported live chunk duration.");
        }
        let context = self
            .whisper_context_ms
            .get_or_insert_with(|| 12000u32.div_ceil(self.live_chunk_ms) * self.live_chunk_ms);
        if !(self.live_chunk_ms..=30000).contains(context)
            || !context.is_multiple_of(self.live_chunk_ms)
        {
            return Err("Whisper context must contain whole updates and be at most 30 seconds.");
        }
        if !matches!(self.speaker_flush_ms, 500 | 1000 | 2000 | 5000 | 10000) {
            return Err("Choose a supported speaker finalization interval.");
        }
        Ok(())
    }
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub fn direct_settings(app: AppHandle) -> Result<Option<Settings>> {
    let path = settings_path(&app)?;
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read service settings."),
    };
    let mut settings: Settings = serde_json::from_slice(&bytes)
        .map_err(|_| "Invalid service settings. Save the endpoints again.")?;
    settings.validate()?;
    Ok(Some(settings))
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub async fn check_speakers(app: AppHandle) -> Result<()> {
    let saved = direct_settings(app)?.ok_or("Save service settings first.")?;
    #[cfg(target_os = "macos")]
    check_network_access(&saved.diar_url).await?;
    let cfg = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok(Endpoints {
            diar_key: key(SPEAKERS, &saved.diar_url)?,
            diar_url: saved.diar_url,
            whisper_url: saved.whisper_url,
            whisper_key: String::new(),
        })
    })
    .await
    .map_err(|_| "Credential store interrupted.")??;
    let mut sessions = TrackSpeakers::open(&cfg).await?;
    timeout(Duration::from_secs(3), sessions.finish())
        .await
        .map_err(|_| "Speaker session cleanup timed out.")?;
    Ok(())
}

#[cfg(feature = "direct-transcription")]
fn entry(service: &str, url: &str) -> Result<Entry> {
    Entry::new(service, url).map_err(|_| "OS credential store unavailable.")
}
#[cfg(feature = "direct-transcription")]
const WHISPER: &str = "com.neurwerk.record.whisper";
#[cfg(feature = "direct-transcription")]
const SPEAKERS: &str = "com.neurwerk.record.diarization";

// None keeps the existing credential for this exact URL; an empty key removes it.
#[cfg(feature = "direct-transcription")]
fn update_key(service: &str, url: &str, key: Option<String>) -> Result<()> {
    let Some(key) = key else { return Ok(()) };
    let entry = entry(service, url)?;
    if key.is_empty() {
        return match entry.delete_credential() {
            Ok(()) | Err(NoEntry) => Ok(()),
            Err(_) => Err("Cannot remove saved key."),
        };
    }
    if key.trim() != key || !key.bytes().all(|b| b.is_ascii_graphic()) || key.len() > 8192 {
        return Err("Invalid API key format.");
    }
    entry
        .set_password(&key)
        .map_err(|_| "Cannot save key in the OS credential store.")
}
#[cfg(feature = "direct-transcription")]
fn key(service: &str, url: &str) -> Result<String> {
    match entry(service, url)?.get_password() {
        Ok(k) => Ok(k),
        Err(NoEntry) => Ok(String::new()),
        Err(_) => Err("Cannot read saved API key. Check OS credential-store access."),
    }
}

#[cfg(feature = "direct-transcription")]
#[tauri::command]
pub fn save_direct_settings(
    app: AppHandle,
    mut settings: Settings,
    whisper_key: Option<String>,
    diar_key: Option<String>,
) -> Result<Settings> {
    let path = settings_path(&app)?;
    settings.validate()?;
    let dir = path.parent().ok_or("Cannot locate settings folder.")?;
    fs::create_dir_all(dir).map_err(|_| "Cannot create settings folder.")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| "Cannot save settings.")?;
    serde_json::to_writer(&mut temp, &settings).map_err(|_| "Cannot write service settings.")?;
    temp.flush().map_err(|_| "Cannot write service settings.")?;
    update_key(WHISPER, &settings.whisper_url, whisper_key)?;
    update_key(SPEAKERS, &settings.diar_url, diar_key)?;
    temp.persist(path)
        .map_err(|_| "Cannot replace service settings.")?;
    Ok(settings)
}

pub enum Input {
    Batch(Tracks),
    Live(LiveInput),
}

type Drafts = Vec<(usize, Vec<Phrase>)>;
type LiveProgress = ([u64; 2], [SpeakerProgress; 2], Drafts);

pub struct LiveInput {
    pub recording: std::sync::Arc<std::sync::Mutex<Option<crate::clip::Recording>>>,
    pub created: std::time::Instant,
    pub offset: u64,
    pub progress: Channel<LiveProgress>,
}
#[derive(Serialize)]
pub struct SpeakerProgress {
    error: Option<&'static str>,
    acknowledged_seconds: f64,
    finalized_seconds: f64,
}
fn status(tracks: &[LiveSpeaker; 2]) -> [SpeakerProgress; 2] {
    tracks.each_ref().map(|t| SpeakerProgress {
        error: t.error,
        acknowledged_seconds: t.accepted as f64 / RATE as f64,
        finalized_seconds: t.finalized as f64 / RATE as f64,
    })
}

struct TranscriptBlock {
    words: Vec<Word>,
    start: u64,
    end: u64,
    from: u64,
    unconfirmed: bool,
}
impl TranscriptBlock {
    fn render(&self, name: &str, events: &[inference::Activity]) -> Vec<Phrase> {
        let mut rows = inference::phrases(&self.words, self.start, name, events);
        for row in &mut rows {
            row.unconfirmed = self.unconfirmed;
        }
        rows
    }
}
#[derive(Default)]
struct ContextWindow {
    pcm: Vec<u8>,
    origin: u64,
    confirmed_prefix: Vec<String>,
    events: Vec<inference::Activity>,
    committed: u64,
    draft: Option<TranscriptBlock>,
    pending: std::collections::VecDeque<TranscriptBlock>,
}

impl ContextWindow {
    fn word_key(word: &Word) -> String {
        word.word
            .trim()
            .trim_matches(|c: char| c.is_ascii_punctuation())
            .to_lowercase()
    }

    fn end_sample(start: u64, word: &Word) -> u64 {
        start + (word.end * RATE as f64).round() as u64
    }

    fn seal_prefix(&mut self, count: usize, unconfirmed: bool) {
        if count == 0 {
            return;
        }
        let block = self.draft.as_mut().unwrap();
        let words: Vec<_> = block.words.drain(..count).collect();
        let end = Self::end_sample(block.start, words.last().unwrap());
        self.confirmed_prefix
            .extend(words.iter().map(Self::word_key));
        self.pending.push_back(TranscriptBlock {
            words,
            start: block.start,
            end,
            from: block.from,
            unconfirmed,
        });
        self.committed = self.committed.max(end);
        block.from = self.committed;
    }

    fn revise(&mut self, mut words: Vec<Word>, end: u64) {
        let start = self.origin;
        // Prefer lexical alignment to timestamps: word times can move on a re-decode.
        let skip = if words.len() >= self.confirmed_prefix.len()
            && words
                .iter()
                .zip(&self.confirmed_prefix)
                .all(|(w, key)| Self::word_key(w) == *key)
        {
            self.confirmed_prefix.len()
        } else {
            words
                .iter()
                .take_while(|w| {
                    start + ((((w.start + w.end) * 0.5) * RATE as f64) as u64) < self.committed
                })
                .count()
        };
        self.confirmed_prefix = words[..skip].iter().map(Self::word_key).collect();
        words.drain(..skip);
        let agreed = self.draft.as_ref().map_or(0, |previous| {
            previous
                .words
                .iter()
                .zip(&words)
                .take_while(|(a, b)| {
                    let key = Self::word_key(a);
                    let right = Self::end_sample(start, b);
                    !a.uncertain_time
                        && !b.uncertain_time
                        && !key.is_empty()
                        && key == Self::word_key(b)
                        && Self::end_sample(previous.start, a).abs_diff(right) <= RATE as u64 / 2
                        && right + RATE as u64 / 4 <= end
                })
                .count()
        });
        if let Some(previous) = &self.draft {
            for word in &mut words[agreed..] {
                let left = start + (word.start * RATE as f64).round() as u64;
                let right = Self::end_sample(start, word);
                // New audio hasn't had a second opinion yet. Only mark changes
                // inside audio that was covered by both decodes.
                if left >= right || right > previous.end || word.uncertain_time {
                    continue;
                }
                let key = Self::word_key(word);
                word.disputed = !previous.words.iter().any(|old| {
                    previous.start + ((old.start * RATE as f64).round() as u64) < right
                        && Self::end_sample(previous.start, old) > left
                        && Self::word_key(old) == key
                });
            }
        }
        self.draft = Some(TranscriptBlock {
            words,
            start,
            end,
            from: self.committed,
            unconfirmed: false,
        });
        self.seal_prefix(agreed, false);
    }

    fn append(&mut self, pcm: &[u8], context: usize) -> &[u8] {
        if pcm.is_empty() {
            return &[];
        }
        let overflow = (self.pcm.len() + pcm.len()).saturating_sub(context * 2) / 2;
        if overflow > 0 {
            let needed = self.origin + overflow as u64;
            if self.committed < needed {
                // A long disagreement (or non-overlapping settings) can exhaust the
                // buffer. Preserve expiring words as best effort, not as agreement.
                let count = self.draft.as_ref().map_or(0, |b| {
                    b.words
                        .iter()
                        .take_while(|w| b.start + ((w.start * RATE as f64) as u64) < needed)
                        .count()
                });
                self.seal_prefix(count, true);
                self.committed = self.committed.max(needed);
            }
            self.pcm
                .drain(..(self.committed - self.origin) as usize * 2);
            self.origin = self.committed;
            self.confirmed_prefix.clear();
        }
        self.pcm.extend_from_slice(pcm);
        &self.pcm
    }

    fn collect(&mut self, name: &str, finalized: u64, finished: &mut Vec<Phrase>) -> Vec<Phrase> {
        while self
            .pending
            .front()
            .is_some_and(|block| block.end <= finalized)
        {
            let block = self.pending.pop_front().unwrap();
            finished.extend(block.render(name, &self.events));
        }
        let earliest = self
            .pending
            .front()
            .map_or(self.committed, |block| block.from);
        self.events.retain(|e| e.end > earliest);
        let mut drafts: Vec<_> = self
            .pending
            .iter()
            .chain(self.draft.iter())
            .flat_map(|b| b.render(name, &self.events))
            .collect();
        if finalized != u64::MAX {
            for row in &mut drafts {
                if row.speaker_reason.is_some() && row.end_ms > finalized * 1000 / RATE as u64 {
                    row.speaker_reason = Some("speaker results pending".into());
                }
            }
        }
        drafts
    }
}

impl LiveInput {
    async fn next_chunk(&self, base: [u64; 2], size: usize) -> Result<[Vec<u8>; 2]> {
        loop {
            let (mut tracks, stopped) = {
                let slot = self.recording.lock().unwrap();
                let clip = slot
                    .as_ref()
                    .filter(|c| c.created == self.created)
                    .ok_or("Recording was replaced.")?;
                let stopped = clip.started.is_none() || clip.live_limit.is_some();
                let reader = |i: usize| {
                    clip.tracks[i].live_reader(
                        self.offset + base[i],
                        size,
                        stopped,
                        clip.live_limit.map(|limit| limit[i]),
                    )
                };
                ([reader(0)?, reader(1)?], stopped)
            };
            if stopped || tracks.iter().any(Option::is_some) {
                return read_segment(&mut tracks, size).await;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    fn report(&self, base: [u64; 2], speakers: &[LiveSpeaker; 2], drafts: Drafts) -> Result<()> {
        self.progress
            .send((base.map(|s| s + self.offset), status(speakers), drafts))
            .map_err(|_| "Transcript window closed.")
    }

    fn recording_times(&self, mut phrases: Vec<Phrase>) -> Vec<Phrase> {
        let offset_ms = self.offset * 1000 / RATE as u64;
        for phrase in &mut phrases {
            phrase.start_ms += offset_ms;
            phrase.end_ms += offset_ms;
        }
        phrases
    }

    async fn transcribe(
        &self,
        http: &reqwest::Client,
        cfg: &Endpoints,
        settings: &Settings,
        speakers: &mut [LiveSpeaker; 2],
        rows: &Channel<Vec<Phrase>>,
    ) -> Result<()> {
        let chunk = RATE * settings.live_chunk_ms as usize / 1000;
        let context = RATE
            * settings
                .whisper_context_ms
                .ok_or("Missing Whisper context.")? as usize
            / 1000;
        let flush_interval = RATE as u64 * u64::from(settings.speaker_flush_ms) / 1000;
        let mut base = [0; 2];
        let mut windows: [ContextWindow; 2] = Default::default();
        self.report(base, speakers, vec![])?;
        loop {
            let audio = self.next_chunk(base, chunk).await?;
            if audio.iter().all(Vec::is_empty) {
                break;
            }
            let language = self
                .recording
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|r| r.live_language.clone());
            let [mic, playback] = &audio;
            let [mic_window, playback_window] = &mut windows;
            let [mic_speaker, playback_speaker] = &mut *speakers;
            let (mic_words, playback_words, mic_events, playback_events) = tokio::join!(
                inference::whisper(
                    http,
                    cfg,
                    mic_window.append(mic, context),
                    language.as_deref()
                ),
                inference::whisper(
                    http,
                    cfg,
                    playback_window.append(playback, context),
                    language.as_deref()
                ),
                mic_speaker.update(cfg, base[0], mic, flush_interval, false),
                playback_speaker.update(cfg, base[1], playback, flush_interval, false)
            );
            let words = [mic_words?, playback_words?];
            let events = [mic_events, playback_events];
            let mut finished = vec![];
            let mut drafts = vec![];
            for (i, (words, events)) in words.into_iter().zip(events).enumerate() {
                if audio[i].is_empty() {
                    continue;
                }
                base[i] += audio[i].len() as u64 / 2;
                let window = &mut windows[i];
                window.events.extend(events);
                window.revise(words, base[i]);
                let before = finished.len();
                let mut draft =
                    window.collect(TRACK_NAMES[i], speakers[i].watermark(), &mut finished);
                speakers[i].annotate(&mut finished[before..]);
                speakers[i].annotate(&mut draft);
                drafts.push((i, self.recording_times(draft)));
            }
            rows.send(self.recording_times(finished))
                .map_err(|_| "Transcript window closed.")?;
            self.report(base, speakers, drafts)?;
        }

        // Publish the last draft as final, retaining its word-level disputes.
        for (i, window) in windows.iter_mut().enumerate() {
            window.events.extend(
                speakers[i]
                    .update(cfg, base[i], &[], flush_interval, true)
                    .await,
            );
            let mut finished = vec![];
            let tail = window.collect(TRACK_NAMES[i], u64::MAX, &mut finished);
            finished.extend(tail);
            speakers[i].annotate(&mut finished);
            rows.send(self.recording_times(finished))
                .map_err(|_| "Transcript window closed.")?;
        }
        self.report(base, speakers, vec![(0, vec![]), (1, vec![])])
    }
}

#[cfg(feature = "direct-transcription")]
pub async fn development_endpoints(
    app: AppHandle,
    confirmed: &Settings,
    gateway_token: Option<String>,
) -> Result<Endpoints> {
    let saved = direct_settings(app)?.ok_or("Save service settings before transcribing.")?;
    if &saved != confirmed {
        return Err("Destination changed. Review it and confirm again.");
    }
    tokio::task::spawn_blocking(move || -> Result<_> {
        let (whisper_key, diar_key) = match gateway_token {
            Some(token) => (token.clone(), token),
            None => (
                key(WHISPER, &saved.whisper_url)?,
                key(SPEAKERS, &saved.diar_url)?,
            ),
        };
        Ok(Endpoints {
            whisper_key,
            diar_key,
            whisper_url: saved.whisper_url,
            diar_url: saved.diar_url,
        })
    })
    .await
    .map_err(|_| "Credential store interrupted.")?
}

pub async fn upload(
    confirmed: &Settings,
    cfg: Endpoints,
    input: Input,
    language: Option<String>,
    rows: Channel<Vec<Phrase>>,
    job: &mut ActiveTranscription<'_>,
) -> Result<()> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(75))
        .build()
        .map_err(|_| "HTTP client unavailable.")?;
    match input {
        Input::Batch(mut tracks) => {
            let mut speakers = TrackSpeakers::open(&cfg).await?;
            let work = async {
                let mut base = [0; 2];
                loop {
                    let [mic, playback] = read_segment(&mut tracks, SEGMENT).await?;
                    if mic.is_empty() && playback.is_empty() {
                        return Ok(());
                    }
                    let phrases = speakers
                        .transcribe_segment(
                            &http,
                            &cfg,
                            language.as_deref(),
                            base,
                            [&mic, &playback],
                        )
                        .await?;
                    rows.send(phrases)
                        .map_err(|_| "Transcript window closed.")?;
                    base[0] += mic.len() as u64 / 2;
                    base[1] += playback.len() as u64 / 2;
                }
            };
            let result = job.until_cancelled(work).await;
            let _ = timeout(Duration::from_secs(3), speakers.finish()).await;
            result
        }
        Input::Live(input) => {
            let (mic, playback) = tokio::join!(LiveSpeaker::open(&cfg), LiveSpeaker::open(&cfg));
            let mut speakers = [mic, playback];
            let work = input.transcribe(&http, &cfg, confirmed, &mut speakers, &rows);
            let result = job.until_cancelled(work).await;
            let [mic, playback] = &mut speakers;
            tokio::join!(mic.close(), playback.close());
            result
        }
    }
}

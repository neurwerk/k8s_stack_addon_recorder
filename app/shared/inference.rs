use crate::protocol::{Phrase, RATE};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, multipart};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

type Result<T> = std::result::Result<T, &'static str>;
pub const TRACK_NAMES: [&str; 2] = ["Local mic", "Playback"];

pub struct Endpoints {
    pub whisper_url: String,
    pub whisper_key: String,
    pub diar_url: String,
    pub diar_key: String,
}

#[derive(Deserialize)]
struct Words {
    text: String,
    #[serde(default)]
    words: Vec<Word>,
}

#[derive(Clone, Deserialize)]
pub struct Word {
    pub start: f64,
    pub end: f64,
    pub word: String,
    #[serde(skip)]
    pub uncertain_time: bool,
    #[serde(skip)]
    pub disputed: bool,
}

impl Words {
    // Keep Whisper's transcript authoritative. When its two representations
    // differ, recover nearby matching timestamps rather than discarding all of them.
    fn align(&mut self, duration: f64) {
        let joined: String = self
            .words
            .iter()
            .flat_map(|w| w.word.split_whitespace())
            .collect();
        if joined != self.text.split_whitespace().collect::<String>() {
            let timed = std::mem::take(&mut self.words);
            let mut cursor = 0;
            for token in self.text.split_whitespace() {
                let key = token.trim_matches(|c: char| c.is_ascii_punctuation());
                let offset = timed[cursor..].iter().take(6).position(|w| {
                    w.word
                        .trim()
                        .trim_matches(|c: char| c.is_ascii_punctuation())
                        .eq_ignore_ascii_case(key)
                });
                let mut word = offset
                    .map(|n| {
                        cursor += n + 1;
                        timed[cursor - 1].clone()
                    })
                    .unwrap_or_else(|| Word {
                        start: 0.,
                        end: 0.,
                        word: String::new(),
                        uncertain_time: true,
                        disputed: false,
                    });
                word.word = token.to_owned();
                self.words.push(word);
            }
        }
        let mut previous: f64 = 0.;
        let mut gap = 0;
        for i in 0..=self.words.len() {
            let next = if i == self.words.len() {
                duration
            } else {
                let w = &mut self.words[i];
                if w.uncertain_time
                    || w.end <= previous
                    || w.start < 0.
                    || w.end <= w.start
                    || w.end > duration
                {
                    w.uncertain_time = true;
                    continue;
                }
                if w.start < previous {
                    w.uncertain_time = true;
                    w.start = previous;
                }
                w.start
            };
            // Estimated times are for display only: never assign these words a speaker.
            let count = i - gap;
            for (j, w) in self.words[gap..i].iter_mut().enumerate() {
                w.start = previous + (next - previous) * j as f64 / count as f64;
                w.end = previous + (next - previous) * (j + 1) as f64 / count as f64;
            }
            if i < self.words.len() {
                previous = self.words[i].end;
                gap = i + 1;
            }
        }
    }
}

pub async fn whisper(
    http: &Client,
    cfg: &Endpoints,
    pcm: &[u8],
    language: Option<&str>,
) -> Result<Vec<Word>> {
    if pcm.is_empty() || pcm.iter().all(|&b| b == 0) {
        return Ok(vec![]);
    }
    let len = pcm.len() as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + len).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend((RATE as u32).to_le_bytes());
    wav.extend((RATE as u32 * 2).to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(len.to_le_bytes());
    wav.extend(pcm);
    let file = multipart::Part::bytes(wav)
        .file_name("segment.wav")
        .mime_str("audio/wav")
        .map_err(|_| "Invalid audio format")?;
    let model = if cfg
        .whisper_url
        .ends_with("/self-hosted/api/v1/audio/transcriptions")
    {
        "self-hosted/stt-general"
    } else {
        "Systran/faster-whisper-large-v3"
    };
    let mut form = multipart::Form::new()
        .part("file", file)
        .text("model", model)
        .text("response_format", "verbose_json")
        .text("timestamp_granularities[]", "word");
    if let Some(lang) = language {
        form = form.text("language", lang.to_owned());
    }
    let mut request = http.post(&cfg.whisper_url).multipart(form);
    if !cfg.whisper_key.is_empty() {
        request = request.bearer_auth(&cfg.whisper_key);
    }
    let mut res = request
        .send()
        .await
        .map_err(|_| "Whisper unavailable")?
        .error_for_status()
        .map_err(|e| match e.status().map(|s| s.as_u16()) {
            Some(401) => "The transcription endpoint did not accept the credential (HTTP 401).",
            Some(403) => "The transcription endpoint refused permission (HTTP 403).",
            Some(429) => "Whisper is busy. Retry later.",
            _ => "Whisper rejected the segment",
        })?;
    let mut data = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| "Incomplete Whisper response")?
    {
        if data.len() + chunk.len() > 262144 {
            return Err("Whisper response too large");
        }
        data.extend(chunk);
    }
    let mut words: Words = serde_json::from_slice(&data).map_err(|_| "Invalid Whisper response")?;
    words.align(pcm.len() as f64 / (2 * RATE) as f64);
    Ok(words.words)
}

pub struct Activity {
    start: u64,
    pub end: u64,
    speaker: u8,
}

pub struct Diarization {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: String,
    accepted: u64,
    sent: u64,
    sequence: u64,
    finalized: u64,
    events: Vec<Activity>,
}

impl Diarization {
    const UNREACHABLE: &'static str =
        "The speaker host is unreachable from neurwerk.record. Check the route and service port.";
    const DENIED: &'static str = "The OS denied the speaker connection.";
    async fn connect(cfg: &Endpoints) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
        let mut req = cfg
            .diar_url
            .as_str()
            .into_client_request()
            .map_err(|_| "Invalid speaker endpoint")?;
        if !cfg.diar_key.is_empty() {
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {}", cfg.diar_key)
                    .parse()
                    .map_err(|_| "Invalid speaker credential")?,
            );
        }
        let limits = WebSocketConfig::default()
            .max_message_size(Some(65536))
            .max_frame_size(Some(65536));
        let (ws, _) = connect_async_with_config(req, Some(limits), false)
            .await
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(r)
                    if matches!(r.status().as_u16(), 401 | 403) =>
                {
                    if r.status().as_u16() == 401 {
                        "The speaker endpoint did not accept the credential (HTTP 401)."
                    } else {
                        "The speaker endpoint refused permission (HTTP 403)."
                    }
                }
                tokio_tungstenite::tungstenite::Error::Http(r)
                    if matches!(r.status().as_u16(), 429 | 503) =>
                {
                    "Speaker service is busy."
                }
                tokio_tungstenite::tungstenite::Error::Io(io) => match io.kind() {
                    std::io::ErrorKind::PermissionDenied => Self::DENIED,
                    std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable => Self::UNREACHABLE,
                    std::io::ErrorKind::ConnectionRefused => {
                        "The speaker endpoint refused the TCP connection. Check its port."
                    }
                    std::io::ErrorKind::TimedOut => "The speaker connection timed out.",
                    _ => "Speaker connection failed before the WebSocket handshake.",
                },
                tokio_tungstenite::tungstenite::Error::Http(_) => {
                    "Speaker service rejected the WebSocket connection."
                }
                _ => "Speaker service could not establish a WebSocket connection.",
            })?;
        Ok(ws)
    }

    pub async fn open(cfg: &Endpoints) -> Result<Self> {
        let result = Self::start_with_timeout(cfg).await;
        #[cfg(all(target_os = "macos", feature = "direct-transcription"))]
        if matches!(result, Err(Self::UNREACHABLE | Self::DENIED)) {
            crate::direct::check_network_access(&cfg.diar_url).await?;
            return Self::start_with_timeout(cfg).await;
        }
        result
    }

    async fn start_with_timeout(cfg: &Endpoints) -> Result<Self> {
        tokio::time::timeout(std::time::Duration::from_secs(12), Self::start(cfg))
            .await
            .map_err(|_| "Speaker connection or session start timed out.")?
    }
    async fn start(cfg: &Endpoints) -> Result<Self> {
        let mut session = Self {
            ws: Self::connect(cfg).await?,
            id: String::new(),
            accepted: 0,
            sent: 0,
            sequence: 0,
            finalized: 0,
            events: vec![],
        };
        session
            .command(json!({
                "type": "start",
                "version": 1,
                "encoding": "pcm_s16le",
                "sample_rate_hz": RATE,
                "channels": 1
            }))
            .await?;
        let hello = session.receive().await?;
        if hello["code"] == "session_limit" {
            return Err("Speaker service has no free sessions.");
        }
        if hello["type"] != "started"
            || hello["next_sample"] != 0
            || hello["last_result_seq"] != 0
            || hello["finalized_through_sample"] != 0
        {
            return Err("Invalid speaker handshake");
        }
        session.id = hello["session_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or("Missing speaker session")?
            .to_owned();
        Ok(session)
    }

    async fn command(&mut self, data: Value) -> Result<()> {
        self.ws
            .send(Message::Text(data.to_string().into()))
            .await
            .map_err(|_| "Speaker connection interrupted")
    }
    async fn receive(&mut self) -> Result<Value> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(s))) => {
                    return serde_json::from_str(&s).map_err(|_| "Invalid speaker response");
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return Err("Speaker connection interrupted"),
            }
        }
    }
    fn event(&mut self, msg: &Value) -> Result<()> {
        match msg["type"].as_str() {
            Some("activity") => {
                let start = msg["start_sample"].as_u64().ok_or("Invalid activity")?;
                let end = msg["end_sample"].as_u64().ok_or("Invalid activity")?;
                let speaker = msg["speaker_id"]
                    .as_str()
                    .and_then(|s| s.strip_prefix("speaker_"))
                    .and_then(|s| s.parse::<u8>().ok())
                    .filter(|&n| n < 8)
                    .ok_or("Invalid speaker label")?;
                if msg["session_id"] != self.id
                    || msg["seq"] != self.sequence + 1
                    || msg["state"] != "final"
                    || start < self.finalized
                    || start >= end
                    || end > self.sent
                    || self.events.len() >= 24000
                {
                    return Err("Invalid speaker activity");
                }
                self.sequence += 1;
                self.events.push(Activity {
                    start,
                    end,
                    speaker,
                });
            }
            Some(kind @ ("progress" | "ack")) => {
                let next = msg[if kind == "ack" {
                    "next_sample"
                } else {
                    "accepted_through_sample"
                }]
                .as_u64()
                .ok_or("Invalid speaker progress")?;
                if !(self.accepted..=self.sent).contains(&next) {
                    return Err("Invalid speaker position");
                }
                self.accepted = next;
                if kind == "progress" {
                    let through = msg["finalized_through_sample"]
                        .as_u64()
                        .ok_or("Invalid speaker progress")?;
                    if !(self.finalized..=next).contains(&through) {
                        return Err("Invalid speaker finalization");
                    }
                    self.finalized = through;
                }
            }
            _ => return Err("Speaker service rejected request"),
        }
        Ok(())
    }
    pub async fn segment(
        &mut self,
        mut pcm: &[u8],
        interval: Option<u64>,
    ) -> Result<Vec<Activity>> {
        while !pcm.is_empty() {
            let until_flush = interval.map_or(5120, |n| n - self.sent % n);
            let size = pcm.len().min(until_flush.min(5120) as usize * 2);
            let (bytes, rest) = pcm.split_at(size);
            pcm = rest;
            let mut packet = self.sent.to_le_bytes().to_vec();
            packet.extend(bytes);
            self.sent += bytes.len() as u64 / 2;
            self.ws
                .send(Message::Binary(packet.into()))
                .await
                .map_err(|_| "Speaker upload failed")?;
            while self.accepted < self.sent {
                let msg = self.receive().await?;
                self.event(&msg)?;
            }
            if interval.map_or(pcm.is_empty(), |n| self.sent.is_multiple_of(n)) {
                self.flush().await?;
            }
        }
        Ok(std::mem::take(&mut self.events))
    }

    async fn resume(&mut self, cfg: &Endpoints) -> Result<()> {
        let _ = self.ws.close(None).await;
        self.ws = Self::connect(cfg).await?;
        self.command(json!({
            "type": "resume",
            "version": 1,
            "session_id": self.id,
            "after_result_seq": self.sequence
        }))
        .await?;
        let reply = self.receive().await?;
        if reply["type"] != "resumed" || reply["session_id"] != self.id {
            return Err("Speaker session could not be resumed.");
        }
        let accepted = reply["next_sample"]
            .as_u64()
            .ok_or("Missing speaker resume offset.")?;
        let seq = reply["last_result_seq"]
            .as_u64()
            .ok_or("Missing speaker replay position.")?;
        let finalized = reply["finalized_through_sample"]
            .as_u64()
            .ok_or("Missing speaker finalization.")?;
        if !(self.accepted..=self.sent).contains(&accepted)
            || seq < self.sequence
            || !(self.finalized..=accepted).contains(&finalized)
        {
            return Err("Speaker resume positions do not match.");
        }
        while self.sequence < seq {
            let event = self.receive().await?;
            if event["type"] != "activity" {
                return Err("Incomplete speaker replay.");
            }
            self.event(&event)?;
        }
        self.sent = accepted;
        self.accepted = accepted;
        self.finalized = finalized;
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        if self.finalized == self.sent {
            return Ok(());
        }
        let id = self.sent.to_string();
        self.command(json!({"type":"flush","through_sample":self.sent,"request_id":id}))
            .await?;
        loop {
            let msg = self.receive().await?;
            if msg["type"] == "flushed" {
                if msg["request_id"] != id
                    || msg["next_sample"] != self.sent
                    || msg["finalized_through_sample"] != self.sent
                {
                    return Err("Incomplete speaker results");
                }
                self.finalized = self.sent;
                return Ok(());
            }
            self.event(&msg)?;
        }
    }
    pub async fn finish(&mut self) {
        let _ = self.command(json!({"type":"delete"})).await;
        let _ = self.receive().await;
        let _ = self.ws.close(None).await;
    }
}

// Same ambiguity and minimum coverage rules as the demo's SpeakerSpan.speaker.
fn label(events: &[Activity], start: u64, end: u64) -> Result<u8> {
    let mut ranges: Vec<_> = events
        .iter()
        .filter(|e| e.start < end && e.end > start)
        .collect();
    ranges.sort_by_key(|e| e.start);
    let Some(first) = ranges.first() else {
        return Err("no speaker activity at this time");
    };
    let speaker = first.speaker;
    let mut cursor = start;
    let mut covered = 0;
    for event in ranges {
        if event.speaker != speaker {
            return Err("multiple speakers in this word’s time range");
        }
        let right = end.min(event.end);
        covered += right.saturating_sub(cursor.max(event.start));
        cursor = cursor.max(right);
    }
    if covered > 0 && covered * 2 >= (end - start).min(RATE as u64 / 5) {
        Ok(speaker + 1)
    } else {
        Err("too little speaker activity during this word")
    }
}

pub fn phrases(words: &[Word], base: u64, track: &str, events: &[Activity]) -> Vec<Phrase> {
    let ms = |s: u64| s * 1000 / RATE as u64;
    let mut rows: Vec<Phrase> = vec![];
    let mut previous = 0.;
    let mut word_count = 0;
    for w in words {
        let start = base + (w.start * RATE as f64).round() as u64;
        let end = base + (w.end * RATE as f64).round() as u64;
        let attribution = if w.uncertain_time {
            Err("unreliable word timing")
        } else {
            label(events, start, end)
        };
        let reason = attribution.err();
        let speaker = match attribution {
            Ok(id) => format!("{track} · Speaker {id}"),
            Err(_) => format!("{track} · Unknown"),
        };
        if let Some(last) = rows.last_mut().filter(|p| {
            p.speaker == speaker
                && p.speaker_reason.as_deref() == reason
                && w.start - previous < 1.0
        }) {
            last.text.push(' ');
            last.text.push_str(w.word.trim());
            last.end_ms = ms(end);
        } else {
            word_count = 0;
            rows.push(Phrase {
                start_ms: ms(start),
                end_ms: ms(end),
                speaker,
                text: w.word.trim().into(),
                unconfirmed: false,
                uncertain_words: vec![],
                speaker_reason: reason.map(str::to_owned),
            });
        }
        let next_count = word_count + w.word.split_whitespace().count();
        if w.disputed {
            rows.last_mut()
                .unwrap()
                .uncertain_words
                .extend(word_count..next_count);
        }
        word_count = next_count;
        previous = w.end;
    }
    rows
}

pub struct TrackSpeakers {
    mic: Diarization,
    playback: Diarization,
}

#[derive(Default)]
pub struct LiveSpeaker {
    session: Option<Diarization>,
    origin: u64,
    retry_at: Option<std::time::Instant>,
    pub error: Option<&'static str>,
    pub accepted: u64,
    pub finalized: u64,
}

impl LiveSpeaker {
    pub async fn open(cfg: &Endpoints) -> Self {
        let mut track = Self::default();
        track.try_open(cfg, 0).await;
        track
    }
    async fn try_open(&mut self, cfg: &Endpoints, base: u64) {
        match Diarization::open(cfg).await {
            Ok(session) => {
                self.origin = base;
                self.session = Some(session);
                self.retry_at = None;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error);
                self.retry_at =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(15));
            }
        }
    }
    pub fn annotate(&self, rows: &mut [Phrase]) {
        for row in rows {
            if row.speaker_reason.is_some()
                && (row.start_ms < self.origin * 1000 / RATE as u64
                    || (self.error.is_some()
                        && row.end_ms > (self.origin + self.finalized) * 1000 / RATE as u64))
            {
                row.speaker_reason = Some("speaker service unavailable for this audio".into());
            }
        }
    }
    pub fn watermark(&self) -> u64 {
        if self.error.is_some() {
            u64::MAX
        } else {
            self.origin + self.finalized
        }
    }
    pub async fn update(
        &mut self,
        cfg: &Endpoints,
        base: u64,
        pcm: &[u8],
        interval: u64,
        finishing: bool,
    ) -> Vec<Activity> {
        use std::time::Duration;
        use tokio::time::timeout;
        if !finishing
            && !pcm.is_empty()
            && self
                .retry_at
                .is_some_and(|t| t <= std::time::Instant::now())
        {
            self.try_open(cfg, base).await;
        }
        let Some(s) = &mut self.session else {
            return vec![];
        };
        let first = s.sent;
        let transmit = async {
            if finishing {
                s.flush().await?;
                Ok(std::mem::take(&mut s.events))
            } else {
                s.segment(pcm, Some(interval)).await
            }
        };
        let mut result = timeout(Duration::from_secs(20), transmit)
            .await
            .unwrap_or(Err("Speaker service timed out."));
        if matches!(
            result,
            Err("Speaker connection interrupted"
                | "Speaker upload failed"
                | "Speaker service timed out.")
        ) {
            // Resume the same speaker IDs and replay only bytes not accepted by the server.
            result = timeout(Duration::from_secs(20), async {
                s.resume(cfg).await?;
                let offset = (s
                    .accepted
                    .checked_sub(first)
                    .ok_or("Invalid speaker resume offset.")?
                    * 2) as usize;
                let tail = pcm.get(offset..).ok_or("Invalid speaker resume offset.")?;
                if finishing || (offset > 0 && s.sent.is_multiple_of(interval)) {
                    s.flush().await?;
                }
                s.segment(tail, Some(interval)).await
            })
            .await
            .unwrap_or(Err("Speaker session recovery timed out."));
        }
        self.accepted = s.accepted;
        self.finalized = s.finalized;
        let mut events = match result {
            Ok(events) => events,
            Err(error) => {
                self.error = Some(error);
                let events = std::mem::take(&mut s.events);
                self.close().await;
                events
            }
        };
        for event in &mut events {
            event.start += self.origin;
            event.end += self.origin;
        }
        events
    }
    pub async fn close(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.finish()).await;
        }
    }
}

impl TrackSpeakers {
    pub async fn open(cfg: &Endpoints) -> Result<Self> {
        let pair = tokio::join!(Diarization::open(cfg), Diarization::open(cfg));
        match pair {
            (Ok(mic), Ok(playback)) => Ok(Self { mic, playback }),
            (Ok(mut opened), Err(error)) | (Err(error), Ok(mut opened)) => {
                // Disconnect alone leaves a resumable session occupying a server slot.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(2), opened.finish()).await;
                Err(error)
            }
            (Err(error), Err(_)) => Err(error),
        }
    }

    pub async fn finish(&mut self) {
        tokio::join!(self.mic.finish(), self.playback.finish());
    }

    pub async fn transcribe_segment(
        &mut self,
        http: &Client,
        endpoints: &Endpoints,
        language: Option<&str>,
        base: [u64; 2],
        [mic, playback]: [&[u8]; 2],
    ) -> Result<Vec<Phrase>> {
        let speech = async {
            tokio::try_join!(
                whisper(http, endpoints, mic, language),
                whisper(http, endpoints, playback, language)
            )
        };
        let activity = tokio::time::timeout(std::time::Duration::from_secs(90), async {
            tokio::try_join!(
                self.mic.segment(mic, None),
                self.playback.segment(playback, None)
            )
        });
        let (words, events) = tokio::join!(speech, activity);
        let (mic_words, playback_words) = words?;
        let (mic_events, playback_events) = events.map_err(|_| "Speaker service timed out.")??;
        let mut rows = phrases(&mic_words, base[0], TRACK_NAMES[0], &mic_events);
        rows.extend(phrases(
            &playback_words,
            base[1],
            TRACK_NAMES[1],
            &playback_events,
        ));
        rows.sort_by_key(|row| row.start_ms);
        Ok(rows)
    }
}

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    path::Path,
    sync::{Mutex, OnceLock},
};

// Only these typed breadcrumbs cross the support boundary. Never include log lines,
// panic payloads, JavaScript messages, device names or user-supplied strings.
#[derive(Debug, Serialize, Deserialize)]
pub enum Event {
    Started,
    Preview,
    Record,
    Stop,
    Import,
    Playback,
    SignIn,
    Transcribe,
    SourceDiscoveryFailed,
    ServerUnavailable(usize),
    PermissionDenied(usize),
    DeviceUnavailable(usize),
    OpenFailed(usize),
    ReadError(usize),
    StreamEnded(usize),
    Javascript { line: u32, column: u32 },
    UnhandledRejection,
    Panic { module: Module, line: u32 },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Module {
    Main,
    Clip,
    Transcription,
    Direct,
    Diagnostics,
    Other,
}

#[derive(Serialize, Deserialize)]
struct Session {
    version: [u32; 3],
    events: VecDeque<(i64, Event)>,
}

impl Session {
    fn new() -> Self {
        Self {
            version: [
                env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap(),
                env!("CARGO_PKG_VERSION_MINOR").parse().unwrap(),
                env!("CARGO_PKG_VERSION_PATCH").parse().unwrap(),
            ],
            events: VecDeque::new(),
        }
    }

    fn text(&self, interrupted: bool) -> String {
        let [major, minor, patch] = self.version;
        let mut text = format!(
            "neurwerk.record {major}.{minor}.{patch} | {} {}\n{}\nRecent events (UTC; 0 = microphone, 1 = playback):",
            std::env::consts::OS,
            std::env::consts::ARCH,
            if interrupted {
                "Previous session ended unexpectedly"
            } else {
                "Problem report"
            }
        );
        for (time, event) in self.events.iter().rev().take(12).rev() {
            if let Some(time) = DateTime::from_timestamp(*time, 0) {
                text.push_str(&format!("\n{} {event:?}", time.format("%F %T")));
            }
        }
        text
    }
}

struct Reports {
    marker: Option<File>,
    previous: Option<Session>,
    current: Session,
    preview: Option<String>,
}

static REPORTS: OnceLock<Mutex<Reports>> = OnceLock::new();

impl Reports {
    fn new(dir: &Path) -> Self {
        // A second running instance must not interpret a live session as a crash.
        let mut marker = fs::create_dir_all(dir)
            .ok()
            .and_then(|_| {
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(dir.join("active-session.json"))
                    .ok()
            })
            .filter(|file| file.try_lock().is_ok());
        let previous = marker.as_mut().and_then(|file| {
            if file.metadata().ok()?.len() == 0 {
                return None;
            }
            Some(serde_json::from_reader(file.take(8192)).unwrap_or_else(|_| Session::new()))
        });
        Self {
            marker,
            previous,
            current: Session::new(),
            preview: None,
        }
    }

    fn push(&mut self, event: Event) {
        if self.current.events.len() == 12 {
            self.current.events.pop_front();
        }
        self.current
            .events
            .push_back((Utc::now().timestamp(), event));
        if let Some(file) = &mut self.marker
            && let Ok(bytes) = serde_json::to_vec(&self.current)
        {
            let _ = file
                .rewind()
                .and_then(|_| file.write_all(&bytes))
                .and_then(|_| file.set_len(bytes.len() as u64));
        }
    }

    fn finish(&mut self) {
        if let Some(file) = self.marker.take() {
            let _ = file.set_len(0);
        }
    }
}

pub fn start(dir: &Path) {
    REPORTS.get_or_init(|| Mutex::new(Reports::new(dir)));
    record(Event::Started);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A panic can happen while reporting. Never wait for our own lock.
        if let Some(mut reports) = REPORTS.get().and_then(|r| r.try_lock().ok()) {
            let location = info.location();
            let module = match location.and_then(|l| Path::new(l.file()).file_name()?.to_str()) {
                Some("main.rs") => Module::Main,
                Some("clip.rs") => Module::Clip,
                Some("transcription.rs") => Module::Transcription,
                Some("direct.rs") => Module::Direct,
                Some("diagnostics.rs") => Module::Diagnostics,
                _ => Module::Other,
            };
            reports.push(Event::Panic {
                module,
                line: location.map_or(0, |l| l.line()),
            });
        }
        default(info);
    }));
}

pub fn record(event: Event) {
    if let Some(mut reports) = REPORTS.get().and_then(|r| r.lock().ok()) {
        reports.push(event);
    }
}

pub fn finish() {
    if let Some(mut reports) = REPORTS.get().and_then(|r| r.lock().ok()) {
        reports.finish();
    }
}

#[tauri::command]
pub fn ui_failure(line: u32, column: u32, rejection: bool) {
    record(if rejection {
        Event::UnhandledRejection
    } else {
        Event::Javascript { line, column }
    });
}

#[tauri::command]
pub fn report(previous: bool) -> Option<String> {
    let mut reports = REPORTS.get()?.lock().ok()?;
    let session = if previous {
        reports.previous.as_ref()?
    } else {
        &reports.current
    };
    let text = session.text(previous);
    reports.preview = Some(text.clone());
    Some(text)
}

fn mailto(text: &str) -> String {
    let encoded = url::form_urlencoded::byte_serialize(text.replace('\n', "\r\n").as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    format!(
        "mailto:support@neurwerk.com?subject=neurwerk.record%20-%20Diagnostic%20report&body={encoded}"
    )
}

#[tauri::command]
pub async fn open_draft() -> Result<bool, ()> {
    let text = REPORTS
        .get()
        .ok_or(())?
        .lock()
        .map_err(|_| ())?
        .preview
        .clone()
        .ok_or(())?;
    let mut link = mailto(&text);
    let shortened = link.len() > 1800;
    if shortened {
        link = mailto(&format!(
            "{}\n\n[Paste the full report here]",
            text.lines().take(2).collect::<Vec<_>>().join("\n")
        ));
    }
    if crate::open_system_link(&link) {
        Ok(shortened)
    } else {
        Err(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_interrupted_sessions_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = Reports::new(dir.path());
        first.push(Event::PermissionDenied(0));
        assert!(Reports::new(dir.path()).previous.is_none());
        drop(first);
        let mut next = Reports::new(dir.path());
        assert!(
            next.previous
                .as_ref()
                .unwrap()
                .text(true)
                .contains("PermissionDenied(0)")
        );
        next.push(Event::Started);
        next.finish();
        assert!(Reports::new(dir.path()).previous.is_none());
    }

    #[test]
    fn arbitrary_log_text_cannot_enter_drafts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("active-session.json"), "private transcript").unwrap();
        let reports = Reports::new(dir.path());
        let text = reports.previous.unwrap().text(true);
        assert!(!text.contains("private"));
        let link = url::Url::parse(&mailto("é &cc=x+%#\nNext")).unwrap();
        assert_eq!(link.path(), "support@neurwerk.com");
        assert_eq!(link.query_pairs().count(), 2);
        assert_eq!(link.query_pairs().last().unwrap().1, "é &cc=x+%#\r\nNext");
    }
}

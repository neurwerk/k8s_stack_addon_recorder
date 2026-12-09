use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    const DEFAULT: Self = if cfg!(debug_assertions) {
        Self::Debug
    } else {
        Self::Info
    };

    fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
        }
    }
}

struct Session {
    file: File,
    preference: PathBuf,
    level: Level,
    bytes: u64,
    routes: Option<(Option<String>, Option<String>)>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

pub fn enable(directory: &Path, config_dir: &Path) -> std::io::Result<()> {
    let mut slot = SESSION.lock().unwrap();
    fs::create_dir_all(directory)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(directory.join("capture-debug.log"))?;
    let bytes = file.metadata()?.len();
    let preference = config_dir.join("logging-level.json");
    let level = fs::read(&preference)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Level::DEFAULT);
    *slot = Some(Session {
        file,
        preference,
        level,
        bytes,
        routes: None,
    });
    Ok(())
}

#[tauri::command]
pub fn logging_settings() -> Result<(Level, bool), &'static str> {
    let slot = SESSION.lock().unwrap();
    Ok((
        slot.as_ref().ok_or("Logging unavailable.")?.level,
        cfg!(debug_assertions),
    ))
}

#[tauri::command]
pub fn set_log_level(level: Level) -> Result<(), &'static str> {
    let mut slot = SESSION.lock().unwrap();
    let session = slot.as_mut().ok_or("Logging unavailable.")?;
    let dir = session
        .preference
        .parent()
        .ok_or("Cannot save logging preference.")?;
    let save = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &level)?;
        file.as_file().sync_all()?;
        file.persist(&session.preference)?;
        Ok(())
    };
    save().map_err(|_| "Cannot save logging preference.")?;
    session.level = level;
    Ok(())
}

#[tauri::command]
pub fn open_log_folder(app: tauri::AppHandle) -> Result<(), &'static str> {
    use tauri::Manager;
    let directory = app
        .path()
        .app_log_dir()
        .map_err(|_| "Cannot open the log folder.")?;
    #[cfg(target_os = "macos")]
    let opener = "/usr/bin/open";
    #[cfg(target_os = "windows")]
    let opener = "explorer.exe";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(directory)
        .spawn()
        .map_err(|_| "Cannot open the log folder.")?;
    Ok(())
}

pub fn event(level: Level, message: fmt::Arguments<'_>) {
    let mut slot = SESSION.lock().unwrap();
    let Some(s) = slot.as_mut() else { return };
    if level > s.level {
        return;
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let line = format!("{timestamp} {} {message}\n", level.label());
    let mut write = || -> std::io::Result<()> {
        if s.bytes + line.len() as u64 > 1_048_576 {
            s.file.set_len(0)?;
            s.file.seek(SeekFrom::Start(0))?;
            s.bytes = 0;
        }
        s.file.write_all(line.as_bytes())?;
        s.bytes += line.len() as u64;
        Ok(())
    };
    let _ = write();
}

pub fn routes(input: Option<&str>, output: Option<&str>) {
    let mut slot = SESSION.lock().unwrap();
    let Some(s) = slot.as_mut() else { return };
    let current = (input.map(str::to_owned), output.map(str::to_owned));
    let previous = s.routes.replace(current);
    drop(slot);
    if let Some((old_in, old_out)) = previous {
        let mic = old_in.as_deref() != input;
        let playback = old_out.as_deref() != output;
        if mic || playback {
            event(
                Level::Debug,
                format_args!("default_route_changed mic={mic} playback={playback}"),
            );
        }
    }
}

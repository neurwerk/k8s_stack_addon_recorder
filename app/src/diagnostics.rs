use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

struct Session {
    file: File,
    bytes: u64,
    routes: Option<(Option<String>, Option<String>)>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

pub fn enable(directory: &Path) -> std::io::Result<()> {
    let mut slot = SESSION.lock().unwrap();
    fs::create_dir_all(directory)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(directory.join("capture-debug.log"))?;
    let bytes = file.metadata()?.len();
    *slot = Some(Session {
        file,
        bytes,
        routes: None,
    });
    Ok(())
}

pub fn event(message: fmt::Arguments<'_>) {
    let mut slot = SESSION.lock().unwrap();
    let Some(s) = slot.as_mut() else { return };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let line = format!("{timestamp} DEBUG {message}\n");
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
    if write().is_err() {
        *slot = None;
    }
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
            event(format_args!(
                "default_route_changed mic={mic} playback={playback}"
            ));
        }
    }
}

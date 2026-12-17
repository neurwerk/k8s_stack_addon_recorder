#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clip;
mod diagnostics;
mod support;
use support::Event;
use diagnostics::Level;
mod direct;
#[path = "../shared/inference.rs"]
mod inference;
#[path = "../shared/protocol.rs"]
mod protocol;
mod transcription;
use audio::{
    BackendId, Backends, CaptureManager, CaptureRequest, CaptureTarget, DefaultDeviceMode,
    DiscoveryQuery, PartialReason, PlatformOs, SampleType, TargetCatalog,
};
use capture_system_or_process_audio as audio;
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tauri::Manager;

fn open_system_link(link: &str) -> bool {
    #[cfg(target_os = "macos")]
    let open = std::process::Command::new("/usr/bin/open").arg(link).status();
    #[cfg(windows)]
    let open = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", link])
        .status();
    #[cfg(not(any(windows, target_os = "macos")))]
    let open = std::process::Command::new("xdg-open").arg(link).status();
    open.is_ok_and(|s| s.success())
}

fn backends() -> Backends {
    Backends {
        macos: vec![BackendId::CoreAudio],
        ..Default::default()
    }
}

fn inventory() -> Result<TargetCatalog, String> {
    let query = DiscoveryQuery::all_for_os(PlatformOs::current()).with_backends(backends());
    let catalog = audio::discover_query(&query).map_err(|e| {
        support::record(Event::SourceDiscoveryFailed);
        diagnostics::event(Level::Error, format_args!("source_discovery_failed"));
        format!("Cannot list audio sources: {e}")
    })?;
    diagnostics::routes(
        catalog.default_input_device_id.as_deref(),
        catalog.default_output_device_id.as_deref(),
    );
    Ok(catalog)
}

#[cfg(debug_assertions)]
#[tauri::command]
async fn restart(app: tauri::AppHandle, state: State<'_>) -> Result<(), String> {
    diagnostics::event(Level::Info, format_args!("app_restart_requested"));
    state.lock().unwrap().clear();
    app.request_restart();
    Ok(())
}

#[derive(Serialize)]
struct Choice {
    id: String,
    name: String,
}

fn choices(targets: &[CaptureTarget]) -> Vec<Choice> {
    let mut list: Vec<_> = targets
        .iter()
        .map(|t| Choice {
            id: t.id().to_string(),
            name: t.name().or(t.app_id()).unwrap_or(t.id()).to_string(),
        })
        .collect();
    list.sort_by_cached_key(|c| c.name.to_lowercase());
    list
}

fn default_name(devices: &[CaptureTarget], id: Option<&str>) -> String {
    devices
        .iter()
        .find(|t| id.is_some() && t.clean_device_id() == id)
        .and_then(CaptureTarget::name)
        .map(ToString::to_string)
        .unwrap_or_else(|| "Unavailable".into())
}

#[derive(Serialize)]
struct Sources {
    inputs: Vec<Choice>,
    apps: Vec<Choice>,
    outputs: Vec<Choice>,
    default_input: String,
    default_output: String,
}

#[tauri::command]
async fn sources() -> Result<Sources, String> {
    let c = inventory()?;
    Ok(Sources {
        inputs: choices(&c.input_devices),
        apps: choices(&c.applications),
        outputs: choices(&c.output_devices),
        default_input: default_name(&c.input_devices, c.default_input_device_id.as_deref()),
        default_output: default_name(&c.output_devices, c.default_output_device_id.as_deref()),
    })
}

#[derive(Clone, Default, Serialize)]
struct Meter {
    level: f32,
    status: String,
}

#[derive(Default)]
struct Preview {
    saved_players: Vec<clip::Player>,
    recording: Arc<Mutex<Option<clip::Recording>>>,
    workers: [Option<thread::JoinHandle<()>>; 2],
    cancel: Arc<AtomicBool>,
    meters: [Arc<Mutex<Meter>>; 2],
}

impl Preview {
    fn is_capturing(&self) -> bool {
        self.workers.iter().any(Option::is_some)
    }

    fn clear(&mut self) {
        self.stop();
        self.recording.lock().unwrap().take();
    }

    fn stop(&mut self) {
        self.saved_players.clear();
        if let Some(clip) = self.recording.lock().unwrap().as_mut() {
            clip.pause();
        }
        self.cancel.store(true, Ordering::Release);
        for worker in self.workers.iter_mut().filter_map(Option::take) {
            let _ = worker.join();
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

fn peak(chunk: &audio::Slice) -> f32 {
    let bytes = chunk.bytes();
    // Both Apple Silicon Core Audio and Windows WASAPI deliver little-endian PCM.
    match chunk.block.format().sample() {
        SampleType::F32 => bytes
            .chunks_exact(4)
            .map(|s| f32::from_le_bytes(s.try_into().unwrap()).abs())
            .fold(0., f32::max),
        SampleType::I32 => bytes
            .chunks_exact(4)
            .map(|s| i32::from_le_bytes(s.try_into().unwrap()).unsigned_abs() as f32 / 2147483648.)
            .fold(0., f32::max),
        SampleType::I24 => bytes
            .chunks_exact(3)
            .map(|s| i32::from_le_bytes([0, s[0], s[1], s[2]]).unsigned_abs() as f32 / 2147483648.)
            .fold(0., f32::max),
        SampleType::I16 => bytes
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes(s.try_into().unwrap()).unsigned_abs() as f32 / 32768.)
            .fold(0., f32::max),
    }
}

fn measure(
    track_index: usize,
    target: CaptureTarget,
    cancel: Arc<AtomicBool>,
    meter: Arc<Mutex<Meter>>,
    recording: Arc<Mutex<Option<clip::Recording>>>,
    mut mic_ready: Option<mpsc::Sender<()>>,
) {
    let track = ["mic", "playback"][track_index];
    let update = |level, status: &str| {
        *meter.lock().unwrap() = Meter {
            level,
            status: status.into(),
        }
    };
    diagnostics::event(Level::Debug, format_args!(
        "track={track} opening kind={:?} mode={:?}",
        target.kind(),
        target.default_device_mode()
    ));
    let request = CaptureRequest::new(vec![target]).with_backends(backends());
    let mut opened = CaptureManager::open(request.clone());
    if matches!(opened, Err(audio::CapabilityError::ServerUnavailable)) {
        diagnostics::event(Level::Warn, format_args!(
            "track={track} retry reason=server_unavailable"
        ));
        update(0., "Audio service not ready — retrying this source once…");
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(100));
            if cancel.load(Ordering::Acquire) {
                return;
            }
        }
        opened = CaptureManager::open(request.clone());
    }
    let mut capture = match opened {
        Ok(c) => c,
        Err(audio::CapabilityError::ServerUnavailable) => {
            support::record(Event::ServerUnavailable(track_index));
            diagnostics::event(Level::Error, format_args!(
                "track={track} open_failed reason=server_unavailable"
            ));
            update(
                0.,
                "Could not open this source after retrying. Stop and select the source again.",
            );
            return;
        }
        Err(e) => {
            let (reason, event) = match &e {
                audio::CapabilityError::PermissionDenied => ("permission_denied", Event::PermissionDenied(track_index)),
                audio::CapabilityError::DeviceUnavailable => ("device_unavailable", Event::DeviceUnavailable(track_index)),
                audio::CapabilityError::NoSuchProcess => ("no_such_process", Event::OpenFailed(track_index)),
                _ => ("other_open_error", Event::OpenFailed(track_index)),
            };
            support::record(event);
            diagnostics::event(Level::Error, format_args!("track={track} open_failed reason={reason}"));
            update(
                0.,
                &format!("Unavailable: {e}. Check audio capture permissions, then retry."),
            );
            return;
        }
    };
    diagnostics::event(Level::Debug, format_args!(
        "track={track} opened backend={:?}",
        capture.selected_backend()
    ));
    if let Some(format) = capture.output_format() {
        diagnostics::event(Level::Debug, format_args!(
            "track={track} rate={} channels={}",
            format.rate(),
            format.channels()
        ));
    }
    let mut since = std::time::Instant::now();
    let (mut frames, mut timeouts, mut signal) = (0usize, 0usize, false);
    let mut recover_follow =
        track_index == 1 && request.targets()[0].kind() == audio::TargetKind::DefaultOutput;
    while !cancel.load(Ordering::Acquire) {
        let Ok(block) = capture.read(960, Duration::from_millis(100)) else {
            support::record(Event::ReadError(track_index));
            diagnostics::event(Level::Error, format_args!("track={track} read_error"));
            update(0., "Interrupted — stop and select the source again.");
            break;
        };
        if matches!(
            block.reason,
            PartialReason::Eof | PartialReason::Failure(_) | PartialReason::Cancelled
        ) {
            diagnostics::event(Level::Warn, format_args!(
                "track={track} stream_ended reason={:?}",
                block.reason
            ));
            support::record(Event::StreamEnded(track_index));
            update(0., "Interrupted — source ended. Stop and reselect.");
            break;
        }
        let level = block.chunks.iter().map(peak).fold(0., f32::max);
        if block.frames > 0 {
            recover_follow = false;
            if let Some(ready) = mic_ready.take() {
                let _ = ready.send(());
            }
        } else if recover_follow
            && since.elapsed() >= Duration::from_secs(2)
            && !cancel.load(Ordering::Acquire)
        {
            recover_follow = false;
            diagnostics::event(Level::Warn, format_args!(
                "track=playback reopening_follow_after_no_frames"
            ));
            capture.stop(audio::Stop::Abort);
            drop(capture);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match CaptureManager::open(request.clone()) {
                Ok(reopened) => capture = reopened,
                Err(e) => {
                    update(
                        0.,
                        &format!("Playback interrupted during route change: {e}"),
                    );
                    return;
                }
            }
        }
        if let Some(clip) = recording.lock().unwrap().as_mut() {
            clip.append(track_index, &block.chunks);
        }
        frames += block.frames;
        timeouts += usize::from(block.reason == PartialReason::Timeout);
        signal |= level > 0.;
        if since.elapsed() >= Duration::from_secs(2) {
            diagnostics::event(Level::Debug, format_args!(
                "track={track} frames={frames} timeouts={timeouts} nonzero_signal={signal}"
            ));
            (frames, timeouts, signal) = (0, 0, false);
            since = std::time::Instant::now();
        }
        update(
            level,
            if block.frames > 0 {
                "Active"
            } else {
                "Waiting for audio"
            },
        );
    }
    capture.stop(audio::Stop::Abort);
    diagnostics::event(Level::Debug, format_args!("track={track} stopped"));
}

type State<'a> = tauri::State<'a, Mutex<Preview>>;

fn recordings_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_local_data_dir()
        .map_err(|_| "Cannot locate app storage.")?
        .join("Recordings"))
}

#[tauri::command]
fn saved_recordings(app: tauri::AppHandle) -> Result<Vec<SavedRecording>, String> {
    let dir = recordings_dir(&app)?;
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut files = vec![];
    for entry in std::fs::read_dir(dir).map_err(|_| "Cannot list saved recordings.")? {
        let entry = entry.map_err(|_| "Cannot read recording entry.")?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("Meeting ") {
            continue;
        }
        let (path, original) = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let Ok(path) = imported_path(&entry.path()) else {
                continue;
            };
            let original = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Invalid imported filename.")?
                .to_owned();
            name.push_str(" Imported.wav");
            (path, Some(original))
        } else if (name.ends_with(" Mic.wav") || name.ends_with(" Playback.wav"))
            && entry.file_type().is_ok_and(|t| t.is_file())
            && entry.metadata().is_ok_and(|m| m.len() > 80)
        {
            (entry.path(), None)
        } else {
            continue;
        };
        let track = clip::TrackReader::saved(&path).ok();
        let seconds = track.as_ref().map(|r| r.duration_seconds());
        let combined_size = name.strip_suffix(" Mic.wav").and_then(|base| {
            let mic = track.as_ref()?;
            let path = saved_playback_path(&app, base).ok()?;
            let playback = clip::TrackReader::saved(&path).ok()?;
            Some(clip::mix_size(mic, &playback))
        });
        files.push(SavedRecording {
            name,
            seconds,
            combined_size,
            original,
            size: path
                .metadata()
                .map_err(|_| "Cannot read recording size.")?
                .len(),
        });
    }
    files.sort_unstable_by(|a, b| b.name.cmp(&a.name));
    Ok(files)
}

#[derive(Serialize)]
struct SavedRecording {
    original: Option<String>,
    name: String,
    seconds: Option<f64>,
    combined_size: Option<u64>,
    size: u64,
}

fn imported_path(dir: &Path) -> Result<PathBuf, &'static str> {
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("Imported recording unavailable.");
    }
    std::fs::read_dir(dir)
        .map_err(|_| "Cannot read imported recording.")?
        .flatten()
        .find(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.path()
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
        })
        .map(|e| e.path())
        .ok_or("Imported WAV unavailable.")
}

#[tauri::command]
async fn import_recording(app: tauri::AppHandle, title: Option<String>, filter: Option<String>) -> Result<(), String> {
    let Some(source) = rfd::AsyncFileDialog::new()
        .set_title(title.as_deref().unwrap_or("Add recording"))
        .add_filter(filter.as_deref().unwrap_or("WAV audio"), &["wav"])
        .pick_file()
        .await
    else {
        return Ok(());
    };
    support::record(Event::Import);
    let dir = recordings_dir(&app)?;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let source = source.path();
        if !source.is_file()
            || !source
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
        {
            return Err("Select a WAV recording.".into());
        }
        std::fs::create_dir_all(&dir).map_err(|_| "Cannot create recordings folder.")?;
        let staging = tempfile::tempdir_in(&dir).map_err(|_| "Cannot start import.")?;
        let dest = staging
            .path()
            .join(source.file_name().ok_or("Invalid filename.")?);
        let mut input =
            std::fs::File::open(source).map_err(|_| "Cannot open selected recording.")?;
        let mut output = tempfile::NamedTempFile::new_in(staging.path())
            .and_then(|f| f.persist_noclobber(&dest).map_err(|e| e.error))
            .map_err(|_| "Cannot create recording copy.")?;
        std::io::copy(&mut input, &mut output).map_err(|_| "Cannot copy recording.")?;
        output.sync_all().map_err(|_| "Cannot save recording.")?;
        drop(output);
        if clip::TrackReader::saved(&dest)?.duration_seconds() == 0. {
            return Err("Recording contains no audio.".into());
        }
        std::fs::rename(staging.path(), dir.join(clip::Recording::new_name()?))
            .map_err(|_| "Cannot finish import.")?;
        Ok(())
    })
    .await
    .map_err(|_| "Import interrupted.")?
}

fn saved_path(app: &tauri::AppHandle, name: &str) -> Result<PathBuf, &'static str> {
    if Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name)
        || !name.starts_with("Meeting ")
    {
        return Err("Invalid recording name.");
    }
    let dir = recordings_dir(app).map_err(|_| "Cannot locate recordings.")?;
    if let Some(base) = name.strip_suffix(" Imported.wav") {
        return imported_path(&dir.join(base));
    }
    if !(name.ends_with(" Mic.wav") || name.ends_with(" Playback.wav")) {
        return Err("Invalid recording name.");
    }
    let path = dir.join(name);
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err("Saved recording unavailable.");
    }
    Ok(path)
}

fn saved_playback_path(app: &tauri::AppHandle, meeting: &str) -> Result<PathBuf, &'static str> {
    saved_path(app, &format!("{meeting} Playback.wav"))
}

#[tauri::command]
fn play_saved(
    app: tauri::AppHandle,
    state: State<'_>,
    name: String,
    combined: bool,
) -> Result<(), String> {
    support::record(Event::Playback);
    let mut preview = state.lock().unwrap();
    if preview.is_capturing() {
        return Err("Stop capture before playing.".into());
    }
    preview.saved_players.clear();
    let mut paths = vec![saved_path(&app, &name)?];
    if combined {
        let base = name
            .strip_suffix(" Mic.wav")
            .ok_or("Missing microphone track.")?;
        paths.push(saved_playback_path(&app, base)?);
    }
    let mut players = Vec::new();
    for path in paths {
        let mut player = clip::Player::default();
        player.play(&path)?;
        players.push(player);
    }
    preview.saved_players = players;
    Ok(())
}

#[tauri::command]
fn saved_playing(state: State<'_>) -> bool {
    let mut preview = state.lock().unwrap();
    preview.saved_players.retain_mut(|p| p.playing());
    !preview.saved_players.is_empty()
}

#[tauri::command]
async fn download_recording(
    app: tauri::AppHandle,
    name: String,
    transcript: Option<String>,
    transcript_format: Option<String>,
    title: Option<String>,
    filter: Option<String>,
    combined: Option<bool>,
) -> Result<(), String> {
    let source_path = saved_path(&app, &name)?;
    let dir = recordings_dir(&app)?;
    let (mut filename, playback) = if combined == Some(true) {
        let base = name
            .strip_suffix(" Mic.wav")
            .ok_or("Missing microphone track.")?;
        (
            PathBuf::from(format!("{base} Combined.wav")),
            Some(saved_playback_path(&app, base)?),
        )
    } else {
        (
            PathBuf::from(source_path.file_name().ok_or("Invalid filename.")?),
            None,
        )
    };
    let (label, extension) = if transcript.is_some() {
        let kind = match transcript_format.as_deref().unwrap_or("txt") {
            "docx" => ("Word document", "docx"),
            "md" => ("Markdown", "md"),
            "txt" => ("Plain text", "txt"),
            _ => return Err("Unsupported transcript format.".into()),
        };
        filename.set_extension(kind.1);
        kind
    } else {
        ("WAV audio", "wav")
    };
    let Some(target) = rfd::AsyncFileDialog::new()
        .set_title(title.as_deref().unwrap_or("Save a copy"))
        .set_file_name(filename.to_str().ok_or("Invalid filename.")?)
        .add_filter(filter.as_deref().unwrap_or(label), &[extension])
        .save_file()
        .await
    else {
        return Ok(());
    };
    let path = target.path().to_owned();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let parent = path.parent().ok_or("Choose a destination folder.")?;
        if parent
            .canonicalize()
            .map_err(|_| "Cannot access destination.")?
            .starts_with(
                dir.canonicalize()
                    .map_err(|_| "Cannot access recordings.")?,
            )
        {
            return Err("Choose a folder outside the autosave folder.".into());
        }
        let mut copy = tempfile::NamedTempFile::new_in(parent)
            .map_err(|_| "Cannot create destination file.")?;
        if let Some(text) = transcript {
            if extension == "docx" {
                use docx_rs::{Docx, Paragraph, Run};
                let mut document = Docx::new();
                for line in text.lines() {
                    document = document.add_paragraph(Paragraph::new().add_run(Run::new().add_text(line)));
                }
                document.build().pack(copy.as_file_mut()).map_err(|_| "Could not write Word document.")?;
            } else {
                std::io::Write::write_all(&mut copy, text.as_bytes())
                    .map_err(|_| "Could not write transcript.")?;
            }
        } else if let Some(playback) = playback {
            clip::write_mix(copy.as_file_mut(), &source_path, &playback)?;
        } else {
            let mut source =
                std::fs::File::open(source_path).map_err(|_| "Cannot read recording.")?;
            std::io::copy(&mut source, &mut copy)
                .map_err(|_| "Could not finish copying the recording.")?;
        }
        copy.as_file()
            .sync_all()
            .map_err(|_| "Could not save the copy.")?;
        copy.persist(path)
            .map_err(|_| "Cannot save file at this location.")?;
        Ok(())
    })
    .await
    .map_err(|_| "Download interrupted.")?
}

#[tauri::command]
async fn start(
    app: tauri::AppHandle,
    mic: String,
    playback: String,
    record: bool,
    resume: Option<bool>,
    playback_quality: Option<clip::PlaybackQuality>,
    state: State<'_>,
) -> Result<(), String> {
    support::record(if record { Event::Record } else { Event::Preview });
    diagnostics::event(Level::Info, format_args!("preview_start_requested"));
    let c = inventory()?;
    let input = if mic == "follow" {
        CaptureTarget::microphone(DefaultDeviceMode::Follow)
    } else {
        c.input_devices
            .into_iter()
            .find(|t| **t.id() == mic)
            .ok_or("Microphone disappeared; refresh sources.")?
    };
    let output = if playback == "system" {
        CaptureTarget::default_output(DefaultDeviceMode::Follow)
    } else {
        c.applications
            .into_iter()
            .chain(c.output_devices)
            .find(|t| **t.id() == playback)
            .ok_or("Playback source disappeared; refresh sources.")?
    };
    let mut preview = state.lock().unwrap();
    if record {
        let mut slot = preview.recording.lock().unwrap();
        if resume == Some(true) {
            let clip = slot.as_mut().ok_or("No paused recording.")?;
            clip.resume()?;
        } else {
            *slot = Some(clip::Recording::new(
                &recordings_dir(&app)?,
                playback_quality.unwrap_or_default(),
            )?);
        }
        if preview.is_capturing() {
            return Ok(());
        }
    } else if preview.is_capturing() {
        return Err("Preview already running.".into());
    }
    preview.cancel = Arc::new(AtomicBool::new(false));
    let double_follow = input.kind() == audio::TargetKind::DefaultInput
        && output.kind() == audio::TargetKind::DefaultOutput;
    let (mic_ready, playback_wait) = if double_follow {
        let (sender, receiver) = mpsc::channel();
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    let tracks = [(input, mic_ready, None), (output, None, playback_wait)];
    for (index, (target, signal, wait)) in tracks.into_iter().enumerate() {
        let meter = preview.meters[index].clone();
        *meter.lock().unwrap() = Meter {
            level: 0.,
            status: "Opening — check for an audio permission prompt".into(),
        };
        let cancel = preview.cancel.clone();
        let recording = preview.recording.clone();
        preview.workers[index] = Some(thread::spawn(move || {
            if let Some(wait) = wait {
                diagnostics::event(Level::Debug, format_args!("track=playback waiting_for_mic_route"));
                // A failed or silent microphone must not block playback indefinitely.
                for _ in 0..30 {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if !matches!(
                        wait.recv_timeout(Duration::from_millis(100)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            }
            if !cancel.load(Ordering::Acquire) {
                measure(index, target, cancel, meter, recording, signal);
            }
        }));
    }
    Ok(())
}

#[tauri::command]
fn play(state: State<'_>) -> Result<(), String> {
    support::record(Event::Playback);
    let preview = state.lock().unwrap();
    if preview.is_capturing() {
        return Err("Stop capture before playing.".into());
    }
    preview
        .recording
        .lock()
        .unwrap()
        .as_mut()
        .ok_or("No recording.")?
        .play()
}

// Positional IPC response, unpacked once by the recorder UI.
type RecordingStatus = (
    bool,               // has audio
    bool,               // playing
    Option<String>,     // error or missing track
    [u64; 2],           // captured samples per track at the transcription rate
    u64,                // elapsed seconds
    u64,                // combined bitrate
    [Option<(u32, u16)>; 2], // recorded rate and channel count per track
    Option<u64>,        // total bytes in both WAV files
);

#[tauri::command]
fn recording_status(state: State<'_>) -> RecordingStatus {
    let preview = state.lock().unwrap();
    let mut slot = preview.recording.lock().unwrap();
    if let Some(clip) = slot.as_mut() {
        if preview.workers.iter().flatten().any(|w| w.is_finished()) && clip.error.is_none() {
            clip.pause();
            clip.error = Some(
                "Recording source unavailable. Check its meter and select the source again.".into(),
            );
        }
        let incomplete = if !preview.is_capturing() {
            match [clip.tracks[0].has_audio, clip.tracks[1].has_audio] {
                [true, false] => {
                    Some("Only the microphone delivered frames; playback is missing.".to_owned())
                }
                [false, true] => {
                    Some("Only playback delivered frames; the microphone is missing.".to_owned())
                }
                _ => None,
            }
        } else {
            None
        };
        return (
            clip.tracks.iter().any(|t| t.has_audio),
            clip.tracks.iter_mut().any(|t| t.playing()),
            clip.error.clone().or(incomplete),
            clip.tracks.each_ref().map(|t| t.samples()),
            clip.duration().as_secs(),
            clip.tracks.iter().map(|track| track.bitrate()).sum(),
            clip.tracks.each_ref().map(|track| track.format()),
            clip.tracks.iter().map(|track| track.file_size()).sum(),
        );
    }
    RecordingStatus::default()
}

#[tauri::command]
fn set_live_language(state: State<'_>, language: Option<String>) -> Result<(), String> {
    let preview = state.lock().unwrap();
    let mut slot = preview.recording.lock().unwrap();
    slot.as_mut().ok_or("Recording unavailable.")?.live_language = language;
    Ok(())
}

#[tauri::command]
fn finish_live(state: State<'_>) {
    let preview = state.lock().unwrap();
    let mut slot = preview.recording.lock().unwrap();
    if let Some(clip) = slot.as_mut() {
        clip.live_limit = Some(clip.tracks.each_ref().map(|track| track.samples()));
    }
}

#[tauri::command]
fn levels(state: State<'_>) -> Vec<Meter> {
    state
        .lock()
        .unwrap()
        .meters
        .iter()
        .map(|m| m.lock().unwrap().clone())
        .collect()
}

#[tauri::command]
async fn stop(state: State<'_>) -> Result<(), String> {
    support::record(Event::Stop);
    diagnostics::event(Level::Info, format_args!("preview_stop_requested"));
    state.lock().unwrap().stop();
    Ok(())
}

fn show_recorder(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

type TrayActions = (tauri::menu::MenuItem<tauri::Wry>, tauri::menu::MenuItem<tauri::Wry>);

#[tauri::command]
fn tray_labels(actions: tauri::State<'_, TrayActions>, show: String, quit: String) -> Result<(), String> {
    let (show_item, quit_item) = actions.inner();
    show_item.set_text(show).and_then(|_| quit_item.set_text(quit)).map_err(|e| e.to_string())
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            #[cfg(feature = "direct-transcription")]
            if let Some(check) = std::env::args()
                .find(|arg| matches!(arg.as_str(), "--check-speakers" | "--check-permissions"))
            {
                if let Some(window) = app.get_webview_window("main") {
                    window.hide()?;
                }
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if check == "--check-permissions" {
                        println!("{}", direct::check_permissions(handle.clone()).await);
                    } else {
                        let result = direct::check_speakers(handle.clone()).await;
                        println!(
                            "{}",
                            result
                                .err()
                                .unwrap_or("Both speaker connections opened; no audio sent.")
                        );
                    }
                    handle.exit(0);
                });
                return Ok(());
            }
            support::start(&app.path().app_log_dir()?);
            use tauri::menu::{Menu, MenuItem};
            let show = MenuItem::with_id(
                app,
                "show_recorder",
                "Show neurwerk.record",
                true,
                None::<&str>,
            )?;
            let quit = MenuItem::with_id(
                app,
                "quit_recorder",
                "Quit neurwerk.record",
                true,
                None::<&str>,
            )?;
            let tray = tauri::tray::TrayIconBuilder::with_id("recorder");
            #[cfg(target_os = "macos")]
            let tray = tray.icon_templated(tauri::include_image!("icons/tray.png"));
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(tauri::include_image!("icons/tray-windows.png"));
            tray
                .tooltip("neurwerk.record")
                .menu(&Menu::with_items(app, &[&show, &quit])?)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show_recorder" => show_recorder(app),
                    "quit_recorder" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            app.manage((show, quit));
            diagnostics::enable(&app.path().app_log_dir()?, &app.path().app_config_dir()?)?;
            diagnostics::event(Level::Info, format_args!(
                "app_started version={}",
                env!("CARGO_PKG_VERSION")
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.hide().is_ok()
            {
                api.prevent_close();
            }
        })
        .manage(Mutex::new(Preview::default()))
        .manage(transcription::Accounts::default())
        .invoke_handler(tauri::generate_handler![
            tray_labels,
            sources,
            start,
            levels,
            stop,
            diagnostics::logging_settings,
            diagnostics::set_log_level,
            diagnostics::open_log_folder,
            support::report,
            support::open_draft,
            support::ui_failure,
            #[cfg(debug_assertions)]
            restart,
            play,
            recording_status,
            saved_recordings,
            import_recording,
            play_saved,
            saved_playing,
            download_recording,
            finish_live,
            set_live_language,
            transcription::discover_recorder,
            transcription::direct_transcription_enabled,
            #[cfg(feature = "direct-transcription")]
            transcription::development_gateway,
            #[cfg(feature = "direct-transcription")]
            transcription::gateway_sign_in,
            #[cfg(feature = "direct-transcription")]
            direct::direct_settings,
            #[cfg(feature = "direct-transcription")]
            direct::save_direct_settings,
            #[cfg(feature = "direct-transcription")]
            direct::check_speakers,
            #[cfg(feature = "direct-transcription")]
            direct::check_permissions,
            #[cfg(feature = "direct-transcription")]
            transcription::transcribe_direct,
            transcription::sign_in,
            transcription::restore_sign_in,
            transcription::sign_out,
            transcription::transcribe,
            transcription::cancel_transcription
        ])
        .build(tauri::generate_context!())
        .expect("Unable to start neurwerk.record")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if matches!(event, tauri::RunEvent::Reopen { .. }) {
                show_recorder(app);
            }
            if matches!(
                event,
                tauri::RunEvent::Exit
                    | tauri::RunEvent::WindowEvent {
                        event: tauri::WindowEvent::Destroyed,
                        ..
                    }
            ) {
                let state = app.state::<Mutex<Preview>>();
                state.lock().unwrap().clear();
                if matches!(event, tauri::RunEvent::Exit) {
                    support::finish();
                }
            }
        });
}

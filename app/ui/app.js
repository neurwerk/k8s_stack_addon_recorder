import {errorMessage, t, translateMarkup} from "./i18n.js";
import "./support.js";
import "./settings.js";
import {clockTime, createPassageUpdater, transcriptLine} from "./transcript.js";

translateMarkup(document);

const invoke = window.__TAURI__.core.invoke;
void invoke("tray_labels", {show: t("Show neurwerk.record"), quit: t("Quit neurwerk.record")}).catch(console.error);

function saveRecording(args) {
  const filter = args.transcript == null ? "WAV audio"
    : args.transcriptFormat === "docx" ? "Word document" : args.transcriptFormat === "md" ? "Markdown" : "Plain text";
  return invoke("download_recording", {...args, title: t("Save a copy"), filter: t(filter)});
}
const el = id => document.getElementById(id);
window.__TAURI__.app.getVersion().then(version => {
  el("appVersion").textContent = `neurwerk.record · v${version}`;
  el("appVersion").hidden = false;
}).catch(error => console.error("Could not read the app version", error));
const playbackQuality = el("playbackQuality");
const qualityPreference = "neurwerk.record.playbackQuality";
try {
  const saved = localStorage.getItem(qualityPreference);
  if ([...playbackQuality.options].some(option => option.value === saved)) playbackQuality.value = saved;
} catch { el("qualityStatus").textContent = t("Recording preferences unavailable."); }
playbackQuality.onchange = () => {
  try {
    localStorage.setItem(qualityPreference, playbackQuality.value);
    el("qualityStatus").textContent = t("Saved for new recordings.");
  } catch { el("qualityStatus").textContent = t("Selected for this session only."); }
};
el("openSettings").onclick = () => {
  el("recorderPage").hidden = true;
  el("settingsPage").hidden = false;
  document.title = t("Settings — neurwerk.record");
  window.scrollTo(0, 0);
  el("settingsHeading").focus({preventScroll: true});
};
el("backToRecorder").onclick = () => {
  el("settingsPage").hidden = true;
  el("recorderPage").hidden = false;
  document.title = "neurwerk.record";
  el("openSettings").focus();
};
let running = false;
let busy = false;
let generation = 0;
let mode = "idle";
let hasAudio = false;
let organization = null, identity = null, uploading = false, signingIn = false;
let retrySavedSession = false;
let activeTranscript = null;
let playingRow = null;
let directTranscription = false, directSettings = null, directSettingsDirty = false;
let developmentGateway = null;
let transcriptGeneration = 0;
let live = false, captured = [0, 0], processed = [0, 0];
let finishingLive = false;

function showLag() {
  const pending = Math.max(...captured.map((samples, i) => samples - processed[i]), 0);
  el("liveLag").textContent = finishingLive ? t("Finishing the selected audio…") :
    live ? t("{seconds} s of recorded audio awaiting transcription", {seconds: Math.ceil(pending / 16000)}) : "";
}

function labelButton(button, title) {
  button.title = title;
  button.setAttribute("aria-label", title);
}

function liveButtonTitle(draining) {
  if (draining) return t("Cancel remaining transcription");
  if (finishingLive) return t("Finishing live transcription…");
  return live ? t("Turn off live transcription") : t("Enable live transcription");
}

function controls() {
  const locked = mode !== "idle" || uploading;
  el("addRecording").disabled = busy || locked;
  playbackQuality.disabled = busy || locked;
  const canUpload = directTranscription ? directSettings && !directSettingsDirty && (!developmentGateway || identity) : identity;
  const drainingLive = live && !running;
  el("live").hidden = mode !== "recording" && !drainingLive;
  el("live").disabled = busy || (!drainingLive && (finishingLive || !canUpload));
  el("live").setAttribute("aria-pressed", String(live && !finishingLive));
  labelButton(el("live"), liveButtonTitle(drainingLive));
  el("transcriptHeading").hidden = el("transcriptCard").hidden = !live;
  el("directSettings").disabled = busy || running || locked;
  el("organization").disabled = !!identity || signingIn || uploading;
  el("login").disabled = (!retrySavedSession && !el("organization").value.trim()) || signingIn || !!identity || busy;
  el("login").textContent = signingIn ? t("Signing in…") : retrySavedSession ? t("Retry connection") : t("Sign in");
  if (developmentGateway) {
    const manual = !!el("desktopClient").value.trim();
    el("desktopClient").disabled = !!identity || signingIn;
    el("login").disabled = busy || signingIn || (!manual && !el("organization").value.trim());
  }
  el("login").hidden = !!identity;
  el("logout").hidden = !identity;
  el("logout").disabled = busy;
  el("language").disabled = finishingLive || mode !== "recording";
  for (const button of el("savedRecordings").querySelectorAll(".downloadTranscript")) {
    const active = activeTranscript?.name === button.dataset.name;
    button.textContent = active ? t("Cancel") : t("Default");
    button.classList.toggle("cancelAction", active);
    button.disabled = active ? activeTranscript.cancelling : !canUpload || busy || locked;
    const advanced = button.nextElementSibling;
    advanced.hidden = active;
    advanced.disabled = button.disabled;
  }
  for (const button of el("savedRecordings").querySelectorAll(".rowPlayer")) {
    const active = mode === "archive" && playingRow === button.dataset.name;
    button.textContent = active ? "■" : "▶";
    labelButton(button, `${active ? t("Stop") : t("Play")} ${button.dataset.name}`);
    button.disabled = busy || uploading || (mode !== "idle" && mode !== "archive");
  }
  el("record").disabled = busy || locked || !el("mic").value || !el("playback").value;
  const pause = el("pause");
  pause.disabled = busy || (mode === "paused" && live) || !["recording", "paused"].includes(mode);
  pause.textContent = mode === "paused" ? "▶" : "Ⅱ";
  labelButton(pause, mode === "paused" ? t("Resume recording") : t("Pause recording"));
  el("stop").disabled = busy || !["recording", "paused", "playing"].includes(mode);
  el("play").disabled = busy || locked || running || !hasAudio;
  el("restart").disabled = busy;
  for (const id of ["mic", "playback"]) el(id).disabled = busy || running || locked;
}

function fill(select, options, previous) {
  select.replaceChildren(...options.map(([value, name]) => new Option(name, value)));
  if (previous !== undefined) select.value = previous;
}

function refresh() {
  return action(async () => {
    const data = await invoke("sources");
    const mic = el("mic"), playback = el("playback");
    fill(mic, [["", t("Choose a recording device…")], ["follow", t("Follow system default — {name}", {name: data.default_input})],
      ...data.inputs.map(device => [device.id, t("Use this device — {name}", {name: device.name})]), refreshEntry], mic.dataset.source ?? "follow");
    fill(playback, [["", t("Choose a running app or system playback…")],
      ...data.apps.map(device => [device.id, t("Application — {name}", {name: device.name})]),
      ["system", t("All system playback • follow default — {name}", {name: data.default_output})],
      ...data.outputs.map(device => [device.id, t("All playback on this device — {name}", {name: device.name})]), refreshEntry], playback.dataset.source ?? "system");
    for (const select of [mic, playback]) {
      if (select.selectedIndex < 0) select.value = "";
      select.dataset.source = select.value;
    }
    el("notice").textContent = "";
  });
}

async function monitor(session) {
  let nextRouteCheck = 0;
  while (running && generation === session) {
    try {
      const meters = await invoke("levels");
      if (generation !== session) return;
      meters.forEach(({level, status}, i) => {
        el(`m${i}`).value = level > 0 ? Math.max(0, 60 + 20 * Math.log10(level)) : 0;
        const state = status === "Active" ? "connected"
          : /^(Opening|Waiting|Audio service not ready)/.test(status) ? "working" : "error";
        const line = el(`s${i}`);
        line.dataset.state = state;
        if (line.firstElementChild.textContent !== t(status)) line.firstElementChild.textContent = t(status);
      });
      if (Date.now() >= nextRouteCheck) {
        const data = await invoke("sources");
        if (generation !== session) return;
        if (el("mic").value === "follow")
          el("mic").selectedOptions[0].text = t("Follow system default — {name}", {name: data.default_input});
        if (el("playback").value === "system")
          el("playback").selectedOptions[0].text = t("All system playback • follow default — {name}", {name: data.default_output});
        nextRouteCheck = Date.now() + 2000;
      }
    } catch (error) { if (generation === session) el("notice").textContent = errorMessage(error); }
    await new Promise(resolve => setTimeout(resolve, 100));
  }
}

async function action(work) {
  if (busy) return;
  busy = true;
  controls();
  try { await work(); }
  catch (error) { el("notice").textContent = errorMessage(error); }
  finally { busy = false; controls(); }
}

async function begin(resume = false) {
  if (!el("mic").value || !el("playback").value) throw t("Choose recording and playback devices first.");
  await invoke("start", {mic: el("mic").value, playback: el("playback").value, playbackQuality: playbackQuality.value, record: true, resume});
  if (!running) { running = true; void monitor(++generation); }
  mode = "recording";
  if (!resume) { hasAudio = false; captured = [0, 0]; showStats(0, 0); clearTranscript(); el("language").value = ""; }
  setState(el("clipStatus"), mode, t("Recording microphone and meeting playback."));
  el("notice").textContent = "";
}

function setState(element, state, message) {
  element.dataset.state = state;
  element.textContent = message;
}
const recordingNamesKey = "recordingNames.v1";

function readRecordingNames() {
  const saved = localStorage.getItem(recordingNamesKey);
  return saved ? JSON.parse(saved) : {next: 1, names: {}};
}

function recordingNames(meetings) {
  const labels = readRecordingNames();
  let changed = false;
  for (const name of [...meetings.keys()].sort()) {
    if (labels.names[name] !== undefined) continue;
    labels.names[name] = meetings.get(name)[0].original || t("Recording {n}", {n: labels.next++});
    changed = true;
  }
  if (changed) localStorage.setItem(recordingNamesKey, JSON.stringify(labels));
  return labels.names;
}

function recordingHeading(name, label) {
  const heading = document.createElement("div");
  heading.className = "recordingTitle";
  const displayName = document.createElement("strong");
  displayName.textContent = label;
  const edit = document.createElement("button");
  edit.textContent = "✎";
  labelButton(edit, t("Edit recording name"));
  edit.onclick = () => {
    const dialog = el("renameRecording"), input = el("recordingName");
    input.value = displayName.textContent;
    dialog.returnValue = "";
    dialog.onclose = () => {
      const newName = input.value.trim();
      if (dialog.returnValue !== "save" || !newName) return;
      try {
        const latest = readRecordingNames();
        latest.names[name] = newName;
        localStorage.setItem(recordingNamesKey, JSON.stringify(latest));
        displayName.textContent = newName;
      } catch {
        setState(el("archiveStatus"), "error", t("Could not save the recording name."));
      }
    };
    dialog.showModal();
    input.select();
  };
  heading.append(displayName, edit);
  return heading;
}

function fileSize(bytes) {
  if (bytes == null) return "—";
  if (bytes < 1000) return `${bytes} B`;
  if (bytes >= 1e12) return `${(bytes / 1e12).toFixed(1)} TB`;
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
  if (bytes >= 1000000) return `${(bytes / 1000000).toFixed(1)} MB`;
  return `${Math.ceil(bytes / 1000)} kB`;
}

function recordingRow({name, seconds, size}, label, combined = false, dateTime = null) {
  const row = document.createElement("tr");
  const source = combined ? name.replace(/ Combined\.wav$/, " Mic.wav") : name;
  const play = document.createElement("button");
  play.className = "rowPlayer";
  play.dataset.name = name;
  play.onclick = () => action(async () => {
    const stopping = playingRow === name;
    playingRow = null;
    mode = "idle";
    if (stopping) {
      await invoke("stop");
      return;
    }
    await invoke("play_saved", {name: source, combined});
    playingRow = name;
    mode = "archive";
  });
  const save = document.createElement("button");
  save.textContent = label;
  save.className = "filename";
  save.title = combined ? t("Save microphone and playback together…") : t("Save {name}…", {name: source});
  save.onclick = () => saveRecording({name: source, combined}).catch(error => {
    el("notice").textContent = errorMessage(error);
  });
  row.insertCell().append(play, save);
  if (dateTime === null) row.cells[0].colSpan = 2;
  else row.insertCell().textContent = dateTime;
  row.insertCell().textContent = seconds == null ? "—" : clockTime(seconds);
  row.insertCell().textContent = fileSize(size);

  const transcribe = language => downloadTranscript(name, language, source, combined);
  const download = document.createElement("button");
  download.className = "downloadTranscript";
  download.dataset.name = name;
  download.onclick = () => transcribe("");
  const advanced = document.createElement("button");
  advanced.textContent = t("Advanced");
  advanced.className = "advancedAction";
  advanced.setAttribute("aria-haspopup", "dialog");
  advanced.onclick = () => openTranscriptExport(name, source, combined);
  row.insertCell().append(download, advanced);
  return row;
}

function recordingCard(name, tracks, label, expanded) {
  const card = document.createElement("article");
  card.className = "recordingCard";
  const parts = /^Meeting (\d{4}-\d{2}-\d{2}) (\d{2}-\d{2}-\d{2})-([0-9a-f]{16})$/.exec(name);
  const title = parts ? parts[3] : name;
  const dateTime = parts ? `${parts[1]} ${parts[2].replaceAll("-", ":")}` : "—";
  const table = el("channelTable").content.cloneNode(true);
  const main = table.querySelector("tbody");
  card.append(recordingHeading(name, label), table);
  if (tracks.length === 1) {
    const [track] = tracks;
    const trackLabel = track.original ? title : t("{title} ({channel} only)", {title, channel: t(track.channel)});
    main.append(recordingRow(track, trackLabel, false, dateTime));
    return card;
  }
  const seconds = Math.max(...tracks.map(track => track.seconds ?? 0));
  const size = tracks.find(track => track.channel === "Mic")?.combined_size;
  const meeting = recordingRow({name: `${name} Combined.wav`, seconds, size}, title, true, dateTime);
  main.append(meeting);
  const toggle = document.createElement("button");
  toggle.className = "recordingToggle";
  toggle.dataset.meeting = name;
  labelButton(toggle, t("Channel downloads and transcripts for {title}", {title}));
  toggle.textContent = "▸";
  meeting.insertCell().append(toggle);
  const panel = main.parentElement.createTBody();
  panel.className = "recordingTracks";
  panel.id = `tracks-${encodeURIComponent(name)}`;
  panel.setAttribute("aria-label", t("Channels of {title}", {title}));
  toggle.setAttribute("aria-controls", panel.id);
  for (const track of tracks) {
    const row = recordingRow(track, `${track.channel}.wav`);
    row.lastElementChild.colSpan = 2;
    panel.append(row);
  }
  function setExpanded(open) {
    panel.hidden = !open;
    toggle.setAttribute("aria-expanded", String(open));
  }
  setExpanded(expanded);
  toggle.onclick = () => setExpanded(panel.hidden);
  return card;
}

const recordingsPerPage = 5;
let savedMeetings = [], recordingPage = 0;

function renderRecordingPage() {
  const list = el("savedRecordings");
  const openCards = list.querySelectorAll('[aria-expanded="true"]');
  const expanded = new Set(Array.from(openCards, button => button.dataset.meeting));
  const start = recordingPage * recordingsPerPage;
  const names = readRecordingNames().names;
  const cards = savedMeetings.slice(start, start + recordingsPerPage)
    .map(([name, tracks]) => recordingCard(name, tracks, names[name], expanded.has(name)));
  if (cards.length) list.replaceChildren(...cards);
  else list.textContent = t("No recordings yet.");
  const pages = Math.ceil(savedMeetings.length / recordingsPerPage);
  el("recordingPages").hidden = pages <= 1;
  el("previousRecordings").disabled = recordingPage === 0;
  el("nextRecordings").disabled = recordingPage + 1 >= pages;
  el("recordingPageStatus").textContent = pages ? t("Page {page} of {total}", {page: recordingPage + 1, total: pages}) : "";
  controls();
}

el("previousRecordings").onclick = () => { recordingPage--; renderRecordingPage(); };
el("nextRecordings").onclick = () => { recordingPage++; renderRecordingPage(); };

async function showSavedRecordings() {
  try {
    const files = await invoke("saved_recordings");
    const meetings = new Map();
    for (const file of files) {
      const match = /^(.*) (Mic|Playback|Imported)\.wav$/.exec(file.name);
      if (!match) continue;
      const [, name, channel] = match;
      if (!meetings.has(name)) meetings.set(name, []);
      meetings.get(name).push({...file, channel});
    }
    recordingNames(meetings);
    savedMeetings = Array.from(meetings);
    recordingPage = 0;
    renderRecordingPage();
  } catch (error) { setState(el("archiveStatus"), "error", errorMessage(error)); }
}
el("addRecording").onclick = () => action(async () => {
  try { await invoke("import_recording", {title: t("Add recording"), filter: t("WAV audio")}); await showSavedRecordings(); }
  catch (error) { setState(el("archiveStatus"), "error", errorMessage(error)); }
});
function openTranscriptExport(name, source, combined) {
  const dialog = el("advancedTranscript"), status = el("exportStatus");
  const close = el("closeExport"), start = el("startExport"), options = el("exportOptions");
  let text, working = false, saving = false;
  options.disabled = false;
  start.hidden = false;
  el("exportResult").hidden = true;
  close.textContent = t("Close");
  setState(status, "idle", t("Ready to transcribe."));
  dialog.oncancel = event => { if (working || saving) event.preventDefault(); };
  close.onclick = async () => {
    if (!working) { dialog.close(); return; }
    close.disabled = true;
    setState(status, "working", t("Cancelling transcription…"));
    await downloadTranscript(name, "", source, combined, {status});
    close.disabled = false;
  };
  el("exportForm").onsubmit = async event => {
    event.preventDefault();
    if (working || text || saving) return;
    const format = el("exportFormat").value;
    working = options.disabled = start.hidden = true;
    close.textContent = t("Cancel transcription");
    text = await downloadTranscript(name, el("archiveLanguage").value, source, combined, {
      format, status, showSpeaker: el("exportSpeaker").checked, showTimes: el("exportTimes").checked,
    });
    working = false;
    close.textContent = t("Close");
    options.disabled = start.hidden = !!text;
    if (!text) return;
    el("exportResult").hidden = false;
    el("saveExport").textContent = t("Save {name}…", {name: `${format === "docx" ? t("Word document") : format === "md" ? "Markdown" : t("plain text")} (.${format})`});
    el("copyExport").hidden = format === "docx";
    el("saveExport").onclick = async () => {
      if (saving) return;
      saving = close.disabled = el("saveExport").disabled = true;
      try { await saveRecording({name: source, combined, transcript: text, transcriptFormat: format}); }
      catch (error) { setState(status, "error", errorMessage(error)); }
      finally { saving = close.disabled = el("saveExport").disabled = false; }
    };
    el("copyExport").onclick = async () => {
      try { await navigator.clipboard.writeText(text); setState(status, "complete", t("Copied to clipboard.")); }
      catch { setState(status, "error", t("Could not copy to clipboard. Save the file instead.")); }
    };
    el("saveExport").focus();
  };
  dialog.onclose = () => {
    el("saveExport").onclick = el("copyExport").onclick = el("exportForm").onsubmit = null;
    text = null;
  };
  dialog.showModal();
  el("archiveLanguage").focus();
}

async function downloadTranscript(name, language, source, combined, options = {}) {
  const status = options.status || el("archiveStatus");
  if (activeTranscript?.name === name) {
    const job = activeTranscript;
    job.cancelling = true;
    controls();
    try { await invoke("cancel_transcription"); }
    catch (error) {
      if (activeTranscript === job) {
        job.cancelling = false;
        setState(status, "error", errorMessage(error));
        controls();
      }
    }
    return;
  }
  if (uploading || mode !== "idle") return;
  activeTranscript = {name, cancelling: false};
  uploading = true;
  controls();
  setState(status, "working", t("Transcribing {name}…", {name}));
  const rows = new window.__TAURI__.core.Channel();
  const lines = [];
  rows.onmessage = phrases => {
    for (const phrase of phrases) lines.push(transcriptLine(phrase, options));
  };
  try {
    const args = {filename: name, language: language || null, rows};
    if (directTranscription) args.settings = directSettings;
    await invoke(directTranscription ? "transcribe_direct" : "transcribe", args);
    if (activeTranscript.cancelling) {
      setState(status, "stopped", t("Transcription cancelled."));
      return;
    }
    activeTranscript = null;
    controls();
    setState(status, "complete", t("Transcription complete."));
    const transcript = lines.length ? lines.join(options.format === "md" ? "\n\n" : "\n") + "\n" : t("No speech recognized.") + "\n";
    if (options.format) return transcript;
    await saveRecording({name: source, combined, transcript});
  } catch (error) { setState(status, activeTranscript?.cancelling ? "stopped" : "error", errorMessage(error)); }
  finally { activeTranscript = null; uploading = false; controls(); }
}
function showStats(seconds, bitrate, formats = [], bytes = 0) {
  const parts = [clockTime(seconds), fileSize(bytes)];
  for (const i of [0, 1]) {
    let text = t("16-bit PCM");
    if (formats[i]) {
      const [rate, channels] = formats[i];
      const layout = channels === 1 ? "mono" : channels === 2 ? "stereo" : t("{count} channels", {count: channels});
      const detail = `${layout}, ${rate / 1000} kHz`;
      text += ` · ${detail}`;
    }
    const field = el(`format${i}`);
    if (field.textContent !== text) field.textContent = text;
  }
  if (bitrate) parts.push(t("{rate} kb/s combined", {rate: bitrate / 1000}));
  el("clipStats").textContent = parts.join(" · ");
}

function applyRecordingStatus([available, playing, error, lengths, seconds, bitrate, format, bytes]) {
  hasAudio = available;
  captured = lengths;
  showStats(seconds, bitrate, format, bytes);
  showLag();
  return {playing, error};
}

function resetMeters() {
  for (const i of [0, 1]) {
    el(`m${i}`).value = 0;
    const line = el(`s${i}`);
    line.dataset.state = "idle";
    line.firstElementChild.textContent = t("Idle");
  }
}

async function end(paused = false) {
  await invoke("stop");
  running = false;
  generation++;
  mode = paused ? "paused" : "idle";
  const {error} = applyRecordingStatus(await invoke("recording_status"));
  if (live) setState(el("transcriptStatus"), "working", t("Finishing live transcription…"));
  resetMeters();
  setState(el("clipStatus"), error ? "error" : paused ? "paused" : "stopped",
    (error && t(error)) || (paused ? t("Paused — capture released.") : hasAudio ? t("Stopped. Ready to play.") : t("Stopped. No recorded audio.")));
  el("notice").textContent = "";
  if (!paused) await showSavedRecordings();
}

el("record").onclick = () => action(() => begin());
el("pause").onclick = () => action(() => mode === "paused" ? begin(true) : end(true));
el("stop").onclick = () => action(() => end());
el("play").onclick = () => action(async () => {
  await invoke("play");
  mode = "playing";
  setState(el("clipStatus"), mode, t("Playing recording…"));
});
let checking = false;
setInterval(async () => {
  if (busy || checking || !["recording", "playing", "archive"].includes(mode)) return;
  checking = true;
  const previous = mode;
  try {
    if (mode === "archive") {
      const row = playingRow;
      if (!await invoke("saved_playing") && !busy && playingRow === row && mode === previous) {
        playingRow = null;
        mode = "idle";
        controls();
      }
      return;
    }
    const status = await invoke("recording_status");
    if (busy || mode !== previous) return;
    const {playing, error} = applyRecordingStatus(status);
    if (mode === "recording" && error) await action(() => end());
    if (mode === "playing" && !playing) {
      mode = "idle";
      setState(el("clipStatus"), "stopped", t("Playback finished."));
      controls();
    }
  } catch (error) { el("notice").textContent = errorMessage(error); }
  finally { checking = false; }
}, 500);
const logLevel = el("logLevel");
let savedLogLevel;
invoke("logging_settings").then(([level, development]) => {
  logLevel.value = savedLogLevel = level;
  logLevel.disabled = false;
  el("restart").hidden = !development;
}).catch(error => { el("loggingStatus").textContent = errorMessage(error); });
logLevel.onchange = async () => {
  logLevel.disabled = true;
  try {
    await invoke("set_log_level", {level: logLevel.value});
    savedLogLevel = logLevel.value;
    el("loggingStatus").textContent = t("Logging level saved.");
  } catch (error) {
    logLevel.value = savedLogLevel;
    el("loggingStatus").textContent = errorMessage(error);
  } finally { logLevel.disabled = false; }
};
el("openLogFolder").onclick = () => invoke("open_log_folder").catch(error => {
  el("loggingStatus").textContent = errorMessage(error);
});
el("restart").onclick = async () => {
  busy = true;
  controls();
  try {
    await invoke("restart");
  } catch (error) {
    el("notice").textContent = errorMessage(error);
    busy = false;
    controls();
  }
};
const refreshEntry = ["__refresh_sources__", t("Refresh sources…")];
for (const select of [el("mic"), el("playback")]) {
  fill(select, [["", t("Choose a device…")], refreshEntry], "");
  select.onchange = () => {
    if (select.value === refreshEntry[0]) {
      select.value = select.dataset.source ?? "";
      void refresh();
    } else {
      select.dataset.source = select.value;
      controls();
    }
  };
}
function clearTranscript() {
  transcriptGeneration++;
  el("phrases").replaceChildren();
  el("transcriptStatus").textContent = "";
  el("speakerStatus").textContent = "";
}

function accountStatus(icon, message) {
  el("accountIcon").textContent = icon;
  el("accountMessage").textContent = message;
}

function showSetup() {
  document.title = t("Connect to Studio");
  el("settingsPage").hidden = el("recorderPage").hidden = true;
  el("recordOffline").hidden = true;
  el("setupConnection").append(el("managedSettings"));
  el("setupPage").hidden = false;
  el("organization").focus();
}

function finishSetup() {
  document.title = "neurwerk.record";
  el("directSettings").before(el("managedSettings"));
  el("setupPage").hidden = true;
  el("recorderPage").hidden = false;
  el("openSettings").focus();
}

el("recordOffline").onclick = finishSetup;
el("organization").onkeydown = event => {
  if (event.key === "Enter") el("login").click();
};

function showDestination() {
  const gateway = developmentGateway ? new URL(developmentGateway[0]).origin
    : organization ? `${organization.name} — ${organization.gateway}` : "";
  el("gatewayStatus").hidden = !gateway;
  el("gatewayMessage").textContent = gateway ? t("Transcription: {gateway}", {gateway}) : "";
  if (directTranscription) {
    if (developmentGateway) {
      accountStatus(identity ? "✓" : "○", t(identity ? "Signed in at {issuer}" : "Sign in at {issuer}", {issuer: developmentGateway[2]}));
    }
    el("destination").textContent = directSettingsDirty ? t("Save settings before transcribing.") : directSettings ? "" : t("Set the Whisper and Nemotron endpoints in Settings before transcribing.");
    controls();
    return;
  }
  accountStatus(identity ? "✓" : "○", identity ? t("Signed in: {user}", {user: identity.user}) :
    el("setupPage").hidden ? t("Sign in under Settings to transcribe.") : t("Not signed in."));
  controls();
}

el("organization").oninput = () => {
  retrySavedSession = false;
  organization = null;
  showDestination();
};
el("desktopClient").oninput = controls;
el("login").onclick = async () => {
  if (retrySavedSession) return restoreSession();
  signingIn = true;
  el("recordOffline").disabled = true;
  controls();
  const studio = el("organization").value.trim();
  try {
    if (!developmentGateway || !el("desktopClient").value.trim()) {
      accountStatus("…", t("Checking Studio…"));
      organization = await invoke("discover_recorder", {studio});
      if (developmentGateway) {
        if (organization.issuer !== developmentGateway[2]) throw Error("Studio uses a different issuer than the configured gateway.");
        el("desktopClient").value = organization.client_id;
      }
    }
    accountStatus("↗", t("Finish sign-in in your browser."));
    if (developmentGateway) {
      await saveDirectSettings();
      await invoke("gateway_sign_in", {clientId: el("desktopClient").value.trim()});
      identity = {gateway: true};
    } else {
      identity = await invoke("sign_in", {studio, confirmed: organization});
      try {
        localStorage.setItem("confirmedRecorderSetup", JSON.stringify({studio, organization}));
      } catch { /* The confirmed session remains usable without local storage. */ }
    }
    if (!el("setupPage").hidden) finishSetup();
    showDestination();
  }
  catch (error) { organization = null; showDestination(); accountStatus("⚠", errorMessage(error)); }
  finally { signingIn = false; el("recordOffline").disabled = false; controls(); }
};
el("logout").onclick = () => action(async () => {
  clearTranscript();
  await invoke("sign_out");
  organization = null;
  identity = null;
  if (!directTranscription && mode === "idle" && !uploading) showSetup();
  showDestination();
});
el("live").onclick = () => action(async () => {
  if (live && !running) {
    await invoke("cancel_transcription");
  } else if (live) {
    finishingLive = true;
    try { await invoke("finish_live"); }
    catch (error) { finishingLive = false; throw error; }
  } else {
    processed = captured.slice();
    void startLiveTranscript();
  }
});
el("language").onchange = () => invoke("set_live_language", {language: el("language").value || null})
  .catch(error => { setState(el("transcriptStatus"), "error", errorMessage(error)); });
async function startLiveTranscript() {
  if (uploading || (directTranscription ? !directSettings || directSettingsDirty : !identity)) return;
  transcriptGeneration++;
  live = true;
  showLag();
  const current = transcriptGeneration;
  const rows = new window.__TAURI__.core.Channel();
  const updatePassages = createPassageUpdater(el("phrases"));
  let completed = false;
  let latestSpeakers = [];
  function showSpeakerStates(closed) {
    el("speakerStatus").replaceChildren(...latestSpeakers.map((s, i) => {
      const line = document.createElement("p");
      line.className = "stateLine";
      const state = closed ? "stopped" : "connected";
      setState(line, s.error ? "error" : state,
        t("{track}: {state} ({ack} s acknowledged, {final} s finalized)", {track: t(i === 0 ? "Mic" : "Playback"), state: t(s.error || state), ack: Math.floor(s.acknowledged_seconds), final: Math.floor(s.finalized_seconds)}));
      return line;
    }));
  }
  rows.onmessage = phrases => {
    if (current === transcriptGeneration) updatePassages(phrases);
  };
  uploading = true; controls();
  setState(el("transcriptStatus"), "working", t("Live transcription active."));
  try {
    const progress = new window.__TAURI__.core.Channel();
    progress.onmessage = ([lengths, speakers, drafts]) => {
      if (completed || current !== transcriptGeneration) return;
      updatePassages([], drafts);
      processed = lengths;
      latestSpeakers = speakers;
      showSpeakerStates(false);
      showLag();
    };
    const args = {language: el("language").value || null, rows, progress};
    if (directTranscription) args.settings = directSettings;
    await invoke(directTranscription ? "transcribe_direct" : "transcribe", args);
    if (current === transcriptGeneration) {
      updatePassages([], [[0, []], [1, []]]);
      setState(el("transcriptStatus"), "complete", el("phrases").childElementCount ? t("Transcription complete.") : t("No speech recognized."));
    }
  } catch (error) {
    if (current === transcriptGeneration) {
      el("notice").textContent = errorMessage(error) + (running ? " " + t("Local recording continues.") : "");
    }
  } finally {
    completed = true;
    if (current === transcriptGeneration) showSpeakerStates(true);
    finishingLive = live = uploading = false; showLag(); controls();
  }
}
function fillContext(preferred) {
  const step = Number(el("liveChunk").value);
  const options = [];
  for (let ms = step; ms <= 30000; ms += step) options.push([String(ms), `${ms / 1000} s`]);
  const selected = Math.min(Math.floor(30000 / step), Math.ceil(preferred / step)) * step;
  fill(el("whisperContext"), options, String(selected));
}
function displayDirectSettings(settings) {
  directSettings = settings;
  el("whisperUrl").value = settings?.whisper_url || "";
  el("diarUrl").value = settings?.diar_url || "";
  el("liveChunk").value = String(settings?.live_chunk_ms ?? 2000);
  fillContext(settings?.whisper_context_ms ?? 12000);
  el("speakerFlush").value = String(settings?.speaker_flush_ms ?? 5000);
  el("whisperKey").value = el("diarKey").value = "";
  directSettingsDirty = false;
  showDestination();
}

for (const id of ["whisperUrl", "diarUrl", "whisperKey", "diarKey", "liveChunk", "whisperContext", "speakerFlush"]) {
  el(id).oninput = () => {
    if (id === "whisperUrl") el("whisperKey").value = "";
    if (id === "diarUrl") el("diarKey").value = "";
    if (id === "diarUrl") el("permissions").textContent = "";
    if (id === "liveChunk") fillContext(Number(el("whisperContext").value));
    directSettingsDirty = true;
    el("directSettingsStatus").textContent = t("Unsaved changes.");
    showDestination();
  };
}
async function saveDirectSettings() {
  const settings = {
    version: 1, whisper_url: el("whisperUrl").value.trim(), diar_url: el("diarUrl").value.trim(),
    live_chunk_ms: Number(el("liveChunk").value), whisper_context_ms: Number(el("whisperContext").value),
    speaker_flush_ms: Number(el("speakerFlush").value),
  };
  const saved = await invoke("save_direct_settings", {
    settings, whisperKey: el("whisperKey").value || null,
    diarKey: el("diarKey").value || null,
  });
  displayDirectSettings(saved);
  el("directSettingsStatus").textContent = t("Settings saved.");
}
el("saveDirectSettings").onclick = () => action(async () => {
  try { await saveDirectSettings(); }
  catch (error) { el("directSettingsStatus").textContent = errorMessage(error); }
});
el("checkPermissions").onclick = () => action(async () => {
  el("permissions").textContent = t("Checking permissions…");
  try {
    const report = await invoke("check_permissions");
    el("permissions").replaceChildren(...Object.entries(report).map(([name, value]) => {
      const line = document.createElement("div");
      line.textContent = `${t(name)}: ${t(value)}`;
      return line;
    }));
  } catch (error) { el("permissions").textContent = errorMessage(error); }
});
async function loadConnection() {
  directTranscription = await invoke("direct_transcription_enabled");
  el("directSettings").hidden = !directTranscription;
  el("managedSettings").hidden = directTranscription;
  if (directTranscription) {
    el("recorderPage").hidden = false;
    displayDirectSettings(await invoke("direct_settings"));
    developmentGateway = await invoke("development_gateway");
    if (developmentGateway) {
      el("managedSettings").hidden = el("gatewayLogin").hidden = false;
      const [whisper, speakers, , clientId] = developmentGateway;
      el("whisperUrl").value = whisper;
      el("diarUrl").value = speakers;
      el("desktopClient").value = clientId;
      el("whisperUrl").readOnly = el("diarUrl").readOnly = true;
      el("whisperKey").disabled = el("diarKey").disabled = true;
      directSettingsDirty = !directSettings || directSettings.whisper_url !== whisper || directSettings.diar_url !== speakers;
      showDestination();
    }
  }
  else {
    try {
      const saved = JSON.parse(localStorage.getItem("confirmedRecorderSetup"));
      el("organization").value = saved?.studio || "";
    } catch { el("organization").value = ""; }
    await restoreSession();
  }
}

async function restoreSession() {
  signingIn = true;
  retrySavedSession = false;
  el("recordOffline").disabled = true;
  controls();
  accountStatus("…", t("Restoring sign-in…"));
  try {
    const restored = await invoke("restore_sign_in");
    if (restored) {
      [el("organization").value, organization, identity] = restored;
      if (!el("setupPage").hidden) finishSetup();
      else if (el("settingsPage").hidden) el("recorderPage").hidden = false;
    } else showSetup();
    showDestination();
  } catch (error) {
    retrySavedSession = ["The recorder could not connect to Studio from this device.",
      "The recorder timed out connecting to Studio.", "Sign-in server unavailable"].includes(String(error));
    if (!running && mode === "idle") showSetup();
    showDestination();
    accountStatus("⚠", errorMessage(error));
    el("recordOffline").hidden = !retrySavedSession;
  } finally {
    signingIn = false;
    el("recordOffline").disabled = false;
    controls();
    if (!el("setupPage").hidden) (retrySavedSession ? el("login") : el("organization")).focus();
  }
}
loadConnection().catch(error => {
  if (directTranscription) {
    el("recorderPage").hidden = false;
    el("destination").textContent = errorMessage(error);
  } else {
    showSetup();
    accountStatus("⚠", errorMessage(error));
  }
}).finally(() => { el("connectionLoading").hidden = true; });
void refresh();
void showSavedRecordings();

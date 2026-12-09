import {clockTime, createPassageUpdater, transcriptLine} from "./transcript.js";

const invoke = window.__TAURI__.core.invoke;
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
} catch { el("qualityStatus").textContent = "Recording preferences unavailable."; }
playbackQuality.onchange = () => {
  try {
    localStorage.setItem(qualityPreference, playbackQuality.value);
    el("qualityStatus").textContent = "Saved for new recordings.";
  } catch { el("qualityStatus").textContent = "Selected for this session only."; }
};
el("openSettings").onclick = () => {
  el("recorderPage").hidden = true;
  el("settingsPage").hidden = false;
  document.title = "Settings — neurwerk.record";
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
let activeTranscript = null;
let playingRow = null;
let directTranscription = false, directSettings = null, directSettingsDirty = false;
let developmentGateway = null;
let transcriptGeneration = 0;
let live = false, captured = [0, 0], processed = [0, 0];
let finishingLive = false;

function showLag() {
  const pending = Math.max(...captured.map((samples, i) => samples - processed[i]), 0);
  el("liveLag").textContent = finishingLive ? "Finishing the selected audio…" :
    live ? `${Math.ceil(pending / 16000)} s of recorded audio awaiting transcription` : "";
}

function labelButton(button, title) {
  button.title = title;
  button.setAttribute("aria-label", title);
}

function liveButtonTitle(draining) {
  if (draining) return "Cancel remaining transcription";
  if (finishingLive) return "Finishing live transcription…";
  return live ? "Turn off live transcription" : "Enable live transcription";
}

function controls() {
  const locked = mode !== "idle" || uploading;
  el("addRecording").disabled = busy || locked;
  playbackQuality.disabled = busy || locked;
  const canUpload = directTranscription ? directSettings && !directSettingsDirty && (!developmentGateway || identity) : identity && el("uploadConsent").checked;
  const drainingLive = live && !running;
  el("live").hidden = mode !== "recording" && !drainingLive;
  el("live").disabled = busy || (!drainingLive && (finishingLive || !canUpload));
  el("live").setAttribute("aria-pressed", String(live && !finishingLive));
  labelButton(el("live"), liveButtonTitle(drainingLive));
  el("transcriptCard").hidden = !live;
  el("directSettings").disabled = busy || running || locked;
  el("organization").disabled = !!identity || signingIn || uploading;
  el("login").disabled = !el("organization").value.trim() || signingIn || !!identity || busy;
  el("login").textContent = organization ? "Confirm and sign in" : "Connect to Studio";
  if (developmentGateway) {
    const manual = !!el("desktopClient").value.trim();
    el("desktopClient").disabled = !!identity || signingIn;
    el("login").disabled = busy || signingIn || (!manual && !el("organization").value.trim());
    el("login").textContent = manual ? "Sign in using browser" : "Connect to Studio";
  }
  el("login").hidden = !!identity;
  el("logout").hidden = !identity;
  el("logout").disabled = busy;
  el("language").disabled = finishingLive || mode !== "recording";
  el("uploadConsent").disabled = !canUpload || busy || locked;
  for (const button of el("savedRecordings").querySelectorAll(".downloadTranscript")) {
    const active = activeTranscript?.name === button.dataset.name;
    button.textContent = active ? "Cancel" : "Default";
    button.classList.toggle("cancelAction", active);
    button.disabled = active ? activeTranscript.cancelling : !canUpload || busy || locked || (!directTranscription && !el("uploadConsent").checked);
    const advanced = button.nextElementSibling;
    advanced.hidden = active;
    advanced.disabled = button.disabled;
  }
  for (const button of el("savedRecordings").querySelectorAll(".rowPlayer")) {
    const active = mode === "archive" && playingRow === button.dataset.name;
    button.textContent = active ? "■" : "▶";
    labelButton(button, `${active ? "Stop" : "Play"} ${button.dataset.name}`);
    button.disabled = busy || uploading || (mode !== "idle" && mode !== "archive");
  }
  el("record").disabled = busy || locked || !el("mic").value || !el("playback").value;
  const pause = el("pause");
  pause.disabled = busy || (mode === "paused" && live) || !["recording", "paused"].includes(mode);
  pause.textContent = mode === "paused" ? "▶" : "Ⅱ";
  labelButton(pause, mode === "paused" ? "Resume recording" : "Pause recording");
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
    fill(mic, [["", "Choose a recording device…"], ["follow", `Follow system default — ${data.default_input}`],
      ...data.inputs.map(t => [t.id, `Use this device — ${t.name}`]), refreshEntry], mic.dataset.source ?? "follow");
    fill(playback, [["", "Choose a running app or system playback…"],
      ...data.apps.map(t => [t.id, `Application — ${t.name}`]),
      ["system", `All system playback • follow default — ${data.default_output}`],
      ...data.outputs.map(t => [t.id, `All playback on this device — ${t.name}`]), refreshEntry], playback.dataset.source ?? "system");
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
        el(`s${i}`).textContent = status;
      });
      if (Date.now() >= nextRouteCheck) {
        const data = await invoke("sources");
        if (generation !== session) return;
        if (el("mic").value === "follow")
          el("mic").selectedOptions[0].text = `Follow system default — ${data.default_input}`;
        if (el("playback").value === "system")
          el("playback").selectedOptions[0].text = `All system playback • follow default — ${data.default_output}`;
        nextRouteCheck = Date.now() + 2000;
      }
    } catch (error) { if (generation === session) el("notice").textContent = String(error); }
    await new Promise(resolve => setTimeout(resolve, 100));
  }
}

async function action(work) {
  if (busy) return;
  busy = true;
  controls();
  try { await work(); }
  catch (error) { el("notice").textContent = String(error); }
  finally { busy = false; controls(); }
}

async function begin(resume = false) {
  if (!el("mic").value || !el("playback").value) throw "Choose recording and playback devices first.";
  await invoke("start", {mic: el("mic").value, playback: el("playback").value, playbackQuality: playbackQuality.value, record: true, resume});
  if (!running) { running = true; void monitor(++generation); }
  mode = "recording";
  if (!resume) { hasAudio = false; captured = [0, 0]; showStats(0, 0); clearTranscript(); el("language").value = ""; }
  setState(el("clipStatus"), mode, "Recording microphone and meeting playback.");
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
    labels.names[name] = meetings.get(name)[0].original || `Recording ${labels.next++}`;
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
  labelButton(edit, "Edit recording name");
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
        setState(el("archiveStatus"), "error", "Could not save the recording name.");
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
  save.title = combined ? "Save microphone and playback together…" : `Save ${source}…`;
  save.onclick = () => invoke("download_recording", {name: source, combined}).catch(error => {
    el("notice").textContent = String(error);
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
  advanced.textContent = "Advanced";
  advanced.className = "advancedAction";
  advanced.setAttribute("aria-haspopup", "dialog");
  advanced.onclick = () => {
    const dialog = el("advancedTranscript"), language = el("archiveLanguage");
    language.value = "";
    dialog.returnValue = "";
    dialog.onclose = () => {
      if (dialog.returnValue === "start" && !download.disabled) void transcribe(language.value);
    };
    dialog.showModal();
    language.focus();
  };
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
    const trackLabel = track.original ? title : `${title} (${track.channel} only)`;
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
  labelButton(toggle, `Channel downloads and transcripts for ${title}`);
  toggle.textContent = "▸";
  meeting.insertCell().append(toggle);
  const panel = main.parentElement.createTBody();
  panel.className = "recordingTracks";
  panel.id = `tracks-${encodeURIComponent(name)}`;
  panel.setAttribute("aria-label", `Channels of ${title}`);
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

async function showSavedRecordings() {
  try {
    const files = await invoke("saved_recordings");
    const list = el("savedRecordings");
    const openCards = list.querySelectorAll('[aria-expanded="true"]');
    const expanded = new Set(Array.from(openCards, button => button.dataset.meeting));
    const meetings = new Map();
    for (const file of files) {
      const match = /^(.*) (Mic|Playback|Imported)\.wav$/.exec(file.name);
      if (!match) continue;
      const [, name, channel] = match;
      if (!meetings.has(name)) meetings.set(name, []);
      meetings.get(name).push({...file, channel});
    }
    const names = recordingNames(meetings);
    const cards = Array.from(meetings, ([name, tracks]) => recordingCard(name, tracks, names[name], expanded.has(name)));
    if (cards.length) list.replaceChildren(...cards);
    else list.textContent = "No recordings yet.";
    controls();
  } catch (error) { setState(el("archiveStatus"), "error", String(error)); }
}
el("addRecording").onclick = () => action(async () => {
  try { await invoke("import_recording"); await showSavedRecordings(); }
  catch (error) { setState(el("archiveStatus"), "error", String(error)); }
});
async function downloadTranscript(name, language, source, combined) {
  if (activeTranscript?.name === name) {
    const job = activeTranscript;
    job.cancelling = true;
    controls();
    try { await invoke("cancel_transcription"); }
    catch (error) {
      if (activeTranscript === job) {
        job.cancelling = false;
        setState(el("archiveStatus"), "error", String(error));
        controls();
      }
    }
    return;
  }
  if (uploading || mode !== "idle") return;
  activeTranscript = {name, cancelling: false};
  uploading = true;
  controls();
  const status = el("archiveStatus");
  setState(status, "working", `Transcribing ${name}…`);
  const rows = new window.__TAURI__.core.Channel();
  const lines = [];
  rows.onmessage = phrases => {
    for (const phrase of phrases) lines.push(transcriptLine(phrase));
  };
  try {
    const args = {filename: name, language: language || null, rows};
    if (directTranscription) args.settings = directSettings;
    else args.confirmed = el("uploadConsent").checked;
    await invoke(directTranscription ? "transcribe_direct" : "transcribe", args);
    if (activeTranscript.cancelling) {
      setState(status, "stopped", "Transcription cancelled.");
      return;
    }
    activeTranscript = null;
    controls();
    setState(status, "complete", "Transcription complete.");
    await invoke("download_recording", {name: source, combined, transcript: lines.length ? lines.join("\n") + "\n" : "No speech recognized.\n"});
  } catch (error) { setState(status, activeTranscript?.cancelling ? "stopped" : "error", String(error)); }
  finally { activeTranscript = null; uploading = false; controls(); }
}
function showStats(seconds, bitrate, playbackFormat) {
  const parts = [clockTime(seconds), "16-bit PCM"];
  if (playbackFormat) {
    const [rate, channels] = playbackFormat;
    parts.push(`Playback: ${rate / 1000} kHz, ${channels === 1 ? "mono" : channels === 2 ? "stereo" : `${channels} channels`}`);
  }
  if (bitrate) parts.push(`${bitrate / 1000} kb/s combined`);
  el("clipStats").textContent = parts.join(" · ");
}

function applyRecordingStatus([available, playing, error, lengths, seconds, bitrate, format]) {
  hasAudio = available;
  captured = lengths;
  showStats(seconds, bitrate, format);
  showLag();
  return {playing, error};
}

function resetMeters() {
  for (const i of [0, 1]) {
    el(`m${i}`).value = 0;
    el(`s${i}`).textContent = "Idle";
  }
}

async function end(paused = false) {
  await invoke("stop");
  running = false;
  generation++;
  mode = paused ? "paused" : "idle";
  const {error} = applyRecordingStatus(await invoke("recording_status"));
  if (live) setState(el("transcriptStatus"), "working", "Finishing live transcription…");
  resetMeters();
  setState(el("clipStatus"), error ? "error" : paused ? "paused" : "stopped",
    error || (paused ? "Paused — capture released." : hasAudio ? "Stopped. Ready to play." : "Stopped. No recorded audio."));
  el("notice").textContent = "";
  if (!paused) await showSavedRecordings();
}

el("record").onclick = () => action(() => begin());
el("pause").onclick = () => action(() => mode === "paused" ? begin(true) : end(true));
el("stop").onclick = () => action(() => end());
el("play").onclick = () => action(async () => {
  await invoke("play");
  mode = "playing";
  setState(el("clipStatus"), mode, "Playing recording…");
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
      setState(el("clipStatus"), "stopped", "Playback finished.");
      controls();
    }
  } catch (error) { el("notice").textContent = String(error); }
  finally { checking = false; }
}, 500);
el("restart").onclick = async () => {
  busy = true;
  controls();
  try {
    await invoke("restart");
  } catch (error) {
    el("notice").textContent = String(error);
    busy = false;
    controls();
  }
};
const refreshEntry = ["__refresh_sources__", "Refresh sources…"];
for (const select of [el("mic"), el("playback")]) {
  fill(select, [["", "Choose a device…"], refreshEntry], "");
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
  el("uploadConsent").checked = false;
  el("phrases").replaceChildren();
  el("transcriptStatus").textContent = "";
  el("speakerStatus").textContent = "";
}

function showDestination() {
  if (directTranscription) {
    if (developmentGateway) {
      el("accountStatus").textContent = `${identity ? "Signed in" : "Sign in"} at ${developmentGateway[2]} • Recording destination: ${new URL(developmentGateway[0]).host}`;
    }
    el("destination").textContent = directSettingsDirty ? "Save settings before transcribing." : directSettings ? "" : "Set the Whisper and Nemotron endpoints in Settings before transcribing.";
    controls();
    return;
  }
  const org = organization;
  el("accountStatus").textContent = identity ? `Signed in: ${identity.user}` : org
    ? `${org.name} • Sign in at ${new URL(org.issuer).host} • Send recordings to ${org.gateway}` : "Not signed in.";
  el("destination").textContent = org
    ? `${org.name} — ${org.gateway}${identity ? "" : " • Sign in under Settings to transcribe."}`
    : "Connect to Studio in Settings to transcribe. Recording is local only.";
  el("policy").textContent = identity?.retention || "";
  controls();
}

el("organization").oninput = () => {
  organization = null;
  el("uploadConsent").checked = false;
  showDestination();
};
el("uploadConsent").onchange = controls;
el("desktopClient").oninput = controls;
el("login").onclick = async () => {
  signingIn = true;
  controls();
  const studio = el("organization").value.trim();
  try {
    if (developmentGateway && el("desktopClient").value.trim()) {
      await saveDirectSettings();
      el("accountStatus").textContent = "Finish sign-in in your browser.";
      await invoke("gateway_sign_in", {clientId: el("desktopClient").value.trim()});
      identity = {gateway: true};
    } else if (!organization || developmentGateway) {
      el("accountStatus").textContent = "Checking Studio…";
      organization = await invoke("discover_recorder", {studio});
      if (developmentGateway) {
        if (organization.issuer !== developmentGateway[2]) throw Error("Studio uses a different issuer than the configured gateway.");
        el("desktopClient").value = organization.client_id;
      }
    } else {
      el("accountStatus").textContent = "Finish sign-in in your browser.";
      identity = await invoke("sign_in", {studio, confirmed: organization});
      try {
        localStorage.setItem("confirmedRecorderSetup", JSON.stringify({studio, organization}));
      } catch { /* The confirmed session remains usable without local storage. */ }
    }
    showDestination();
  }
  catch (error) { organization = null; showDestination(); el("accountStatus").textContent = String(error); }
  finally { signingIn = false; controls(); }
};
el("logout").onclick = () => action(async () => {
  clearTranscript();
  await invoke("sign_out");
  organization = null;
  identity = null;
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
  .catch(error => { setState(el("transcriptStatus"), "error", String(error)); });
async function startLiveTranscript() {
  if (uploading || (directTranscription ? !directSettings || directSettingsDirty : !identity || !el("uploadConsent").checked)) return;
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
        `${i === 0 ? "Mic" : "Playback"}: ${s.error || state} (${Math.floor(s.acknowledged_seconds)} s acknowledged, ${Math.floor(s.finalized_seconds)} s finalized)`);
      return line;
    }));
  }
  rows.onmessage = phrases => {
    if (current === transcriptGeneration) updatePassages(phrases);
  };
  uploading = true; controls();
  setState(el("transcriptStatus"), "working", "Live transcription active.");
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
    else args.confirmed = el("uploadConsent").checked;
    await invoke(directTranscription ? "transcribe_direct" : "transcribe", args);
    if (current === transcriptGeneration) {
      updatePassages([], [[0, []], [1, []]]);
      setState(el("transcriptStatus"), "complete", el("phrases").childElementCount ? "Transcription complete." : "No speech recognized.");
    }
  } catch (error) {
    if (current === transcriptGeneration) {
      el("notice").textContent = String(error) + (running ? " Local recording continues." : "");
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
    el("uploadConsent").checked = false;
    el("directSettingsStatus").textContent = "Unsaved changes.";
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
  el("uploadConsent").checked = false;
  displayDirectSettings(saved);
  el("directSettingsStatus").textContent = "Settings saved.";
}
el("saveDirectSettings").onclick = () => action(async () => {
  try { await saveDirectSettings(); }
  catch (error) { el("directSettingsStatus").textContent = String(error); }
});
el("checkPermissions").onclick = () => action(async () => {
  el("permissions").textContent = "Checking permissions…";
  try {
    const report = await invoke("check_permissions");
    el("permissions").replaceChildren(...Object.entries(report).map(([name, value]) => {
      const line = document.createElement("div");
      line.textContent = `${name}: ${value}`;
      return line;
    }));
  } catch (error) { el("permissions").textContent = String(error); }
});
async function loadConnection() {
  directTranscription = await invoke("direct_transcription_enabled");
  el("directSettings").hidden = !directTranscription;
  el("managedSettings").hidden = directTranscription;
  el("managedConsent").hidden = directTranscription;
  if (directTranscription) {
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
    showDestination();
  }
}
loadConnection().catch(error => { el("destination").textContent = String(error); });
void refresh();
void showSavedRecordings();

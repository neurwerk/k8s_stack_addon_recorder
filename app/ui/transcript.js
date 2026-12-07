export function clockTime(seconds) {
  return `${Math.floor(seconds / 60)}:${String(Math.floor(seconds % 60)).padStart(2, "0")}`;
}

function stamp(ms, exact = false) {
  const seconds = Math.floor(ms / 1000);
  let time = clockTime(seconds);
  if (seconds >= 3600) {
    const withinHour = clockTime(seconds % 3600).padStart(5, "0");
    time = `${Math.floor(seconds / 3600)}:${withinHour}`;
  }
  return exact ? `${time}.${String(ms % 1000).padStart(3, "0")}` : time;
}

export function transcriptLine(phrase) {
  const notes = [phrase.speaker_reason, phrase.unconfirmed && "Best effort"].filter(Boolean);
  const speaker = notes.length ? `${phrase.speaker} (${notes.join("; ")})` : phrase.speaker;
  const disputed = new Set(phrase.uncertain_words);
  let word = 0;
  const text = phrase.text.replace(/\S+/gu, token => disputed.has(word++) ? `[${token}]` : token);
  return `${clockTime(phrase.start_ms / 1000)}–${clockTime(phrase.end_ms / 1000)} · ${speaker}: ${text}`;
}

function phraseText(phrase, draft) {
  const span = document.createElement("span");
  if (draft) {
    span.className = "draft";
    span.title = "Draft";
  }
  const uncertain = new Set(phrase.uncertain_words);
  let word = 0;
  for (const token of phrase.text.split(/(\s+)/u)) {
    if (!token || /^\s+$/u.test(token)) {
      span.append(token);
      continue;
    }
    if (phrase.unconfirmed || uncertain.has(word)) {
      const mark = document.createElement("span");
      mark.className = "uncertainWord";
      mark.title = phrase.unconfirmed ? "Not confirmed by two updates" : "Changed between Whisper updates";
      mark.textContent = token;
      span.append(mark);
    } else {
      span.append(token);
    }
    word++;
  }
  return span;
}

function drawPassage(list, group, open) {
  const row = document.createElement("li");
  const details = document.createElement("details");
  details.open = open;
  const header = document.createElement("summary");
  header.textContent = `${stamp(group.start)}–${stamp(group.end)} · ${group.speaker}`;
  header.title = "Show original phrase times and speaker details";
  details.append(header);
  const text = document.createElement("p");
  for (const {phrase, track} of group.entries) {
    const draft = track !== undefined;
    const detail = document.createElement("div");
    const notes = [draft && "Draft", phrase.unconfirmed && "Best effort", phrase.speaker_reason].filter(Boolean);
    detail.textContent = `${stamp(phrase.start_ms, true)}–${stamp(phrase.end_ms, true)}${notes.length ? ` · ${notes.join(" · ")}` : ""}: ${phrase.text}`;
    details.append(detail);
    if (text.childElementCount) text.append(" ");
    text.append(phraseText(phrase, draft));
  }
  row.append(details, text);
  list.append(row);
  return details;
}

function groupPassages(entries) {
  const groups = [];
  entries.sort((a, b) => a.phrase.start_ms - b.phrase.start_ms);
  for (const entry of entries) {
    const {speaker, start_ms, end_ms} = entry.phrase;
    let group = groups.at(-1);
    if (!group || speaker !== group.speaker || start_ms - group.end >= 3000 || start_ms - group.start >= 60000) {
      group = {speaker, start: start_ms, end: end_ms, entries: []};
      groups.push(group);
    }
    group.end = Math.max(group.end, end_ms);
    group.entries.push(entry);
  }
  return groups;
}

export function createPassageUpdater(list) {
  const passages = [];
  const draftStarts = [Infinity, Infinity];
  const key = group => `${group.start}:${group.speaker}`;

  // Regroup only the affected tail. A revision can move or remove an entire passage.
  return function updatePassages(final, revisions = []) {
    const additions = final.map(phrase => ({phrase}));
    let earliest = Infinity;
    const replaced = new Set();
    for (const [track, phrases] of revisions) {
      earliest = Math.min(earliest, draftStarts[track]);
      replaced.add(track);
      draftStarts[track] = Infinity;
      for (const phrase of phrases) {
        additions.push({phrase, track});
        draftStarts[track] = Math.min(draftStarts[track], phrase.start_ms);
      }
    }
    for (const {phrase} of additions) earliest = Math.min(earliest, phrase.start_ms);
    if (!Number.isFinite(earliest)) return;

    let first = passages.length;
    while (first && passages[first - 1].start >= earliest) first--;
    const tail = passages.splice(Math.max(0, first - 1));
    const expanded = new Set(tail.filter(group => group.details.open).map(key));
    const focused = tail.find(group => group.details.contains(document.activeElement));
    const entries = tail.flatMap(group => group.entries.filter(entry => !replaced.has(entry.track)));
    for (const group of tail) group.details.parentElement.remove();
    for (const group of groupPassages(entries.concat(additions))) {
      group.details = drawPassage(list, group, expanded.has(key(group)));
      passages.push(group);
      if (focused && key(focused) === key(group)) group.details.firstElementChild.focus({preventScroll: true});
    }
  };
}

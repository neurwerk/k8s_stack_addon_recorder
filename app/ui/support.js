import {t} from "./i18n.js";

const invoke = window.__TAURI__.core.invoke;
const el = id => document.getElementById(id);
const dialog = el("supportDialog"), status = el("supportStatus"), report = el("reportText");
const fallback = "If no draft opens, copy the report and email it to support@neurwerk.com.";
let loading = false;

async function showReport(previous, reason = "") {
  if (dialog.open || loading) return;
  loading = true;
  try {
    const text = await invoke("report", {previous});
    if (previous && !text) return;
    if (previous) el("lastReport").hidden = false;
    el("supportReason").hidden = !reason;
    el("supportReason").textContent = t(reason);
    el("reportDetails").open = false;
    report.value = text || "";
    status.textContent = text ? "" : t("Diagnostics unavailable.");
    el("copyReport").disabled = el("emailReport").disabled = !text;
    dialog.showModal();
  } catch {
    el("loggingStatus").textContent = t("Diagnostics unavailable.");
  } finally {
    loading = false;
  }
}

el("reportProblem").onclick = () => showReport(false);
const previous = () => showReport(true, "The previous session ended unexpectedly.");
el("lastReport").onclick = previous;
el("closeReport").onclick = () => dialog.close();
el("emailReport").onclick = async () => {
  status.textContent = t(fallback);
  try {
    if (await invoke("open_draft")) {
      status.textContent = t("The draft contains a summary. Copy the full report and paste it into the email.");
    }
  } catch {
    status.textContent = t("Could not open a draft. Copy the report and email it to support@neurwerk.com.");
  }
};
el("copyReport").onclick = async () => {
  try {
    await navigator.clipboard.writeText(report.value);
    status.textContent = t("Copied to clipboard.");
  } catch {
    el("reportDetails").open = true;
    report.focus();
    report.select();
    status.textContent = t("Copy the selected text manually.");
  }
};

// Never forward the error message, stack, filename or rejected value.
async function failure(event) {
  try {
    await invoke("ui_failure", {
      line: event.lineno || 0, column: event.colno || 0, rejection: event.type === "unhandledrejection",
    });
    await showReport(false, "An unexpected error occurred.");
  } catch {
    el("loggingStatus").textContent = t("Diagnostics unavailable.");
  }
}
window.addEventListener("error", failure);
window.addEventListener("unhandledrejection", failure);
void previous();

// The standalone Windows package embeds its license notices with the UI.
if (navigator.userAgent.includes("Windows")) {
  fetch("notices.txt").then(async response => {
    if (response.ok && response.headers.get("content-type")?.startsWith("text/plain")) {
      el("notices").hidden = false;
      el("notices").ontoggle = async () => {
        if (el("notices").open && !response.bodyUsed) el("notices").querySelector("pre").textContent = await response.text();
      };
    }
  }).catch(() => {});
}

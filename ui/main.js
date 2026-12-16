"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const isWindows = navigator.userAgent.includes("Windows");
const isLinux = !isWindows && navigator.userAgent.includes("Linux");
// svc.sh kræver root på Linux og i WSL (systemd), men ikke på macOS (launchd).
const svcPrefix = (wsl) => (isLinux || wsl ? "sudo " : "");

let status = null;
let statusReceivedAt = 0;
let lastEventId = -1;
let confirmUntil = 0;

// ---------------------------------------------------------------------------
// Hjælpere
// ---------------------------------------------------------------------------

function fmtTime(ms) {
  if (!ms) return "–";
  const d = new Date(ms);
  const today = new Date();
  const time = d.toLocaleTimeString("da-DK", { hour: "2-digit", minute: "2-digit", second: "2-digit" });
  if (d.toDateString() === today.toDateString()) return time;
  return d.toLocaleDateString("da-DK", { day: "numeric", month: "short" }) + " " + time;
}

function fmtAgo(ms) {
  if (!ms) return "";
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 10) return "lige nu";
  if (s < 60) return `${s} sek. siden`;
  if (s < 3600) return `${Math.floor(s / 60)} min. siden`;
  if (s < 86400) return `${Math.floor(s / 3600)} t. ${Math.floor((s % 3600) / 60)} min. siden`;
  return `${Math.floor(s / 86400)} døgn siden`;
}

function fmtSecs(s) {
  if (s < 60) return `${s} sek.`;
  const m = Math.floor(s / 60);
  const r = s % 60;
  return r ? `${m} min. ${r} sek.` : `${m} min.`;
}

function setText(id, text) {
  const el = $(id);
  if (el.textContent !== text) el.textContent = text;
}

// ---------------------------------------------------------------------------
// Statusvisning
// ---------------------------------------------------------------------------

function render(s) {
  status = s;
  statusReceivedAt = Date.now();

  $("status-card").dataset.health = s.health;
  setText("st-title", s.title || "");
  setText("st-detail", s.detail || "");

  // Knapper
  const toggle = $("btn-toggle");
  toggle.textContent = s.paused ? "Start" : "Stop";
  toggle.classList.toggle("primary", false);
  const reconnect = $("btn-reconnect");
  const configured = s.health !== "notConfigured";
  reconnect.disabled = !configured;
  toggle.disabled = !configured;
  if (Date.now() > confirmUntil) {
    reconnect.textContent = "Genopret forbindelse";
    reconnect.classList.remove("warn");
  }

  // Info
  setText("i-name", s.runnerName || "–");
  setText("i-scope", s.scope || "–");
  setText("i-mode", s.mode || "–");
  setText(
    "i-proc",
    s.listenerPids && s.listenerPids.length
      ? `Kører (pid ${s.listenerPids.join(", ")})${s.busy ? " · udfører job" : ""}`
      : "Kører ikke"
  );
  setText(
    "i-online",
    s.health === "online" || s.health === "busy"
      ? "Nu"
      : s.lastOnline
        ? `${fmtTime(s.lastOnline)} (${fmtAgo(s.lastOnline)})`
        : "Ikke set online siden appen startede"
  );
  setText(
    "i-restarts",
    s.restarts
      ? `${s.restarts} · seneste ${fmtTime(s.lastRestart)}${s.lastRestartReason ? ` – ${s.lastRestartReason}` : ""}`
      : "Ingen endnu"
  );
  setText("i-api", s.apiEnabled ? s.api || "venter på første tjek…" : "Ikke slået til");

  renderHelp(s);
  renderUpdateState();
  renderCountdown();
  renderLog(s.events || []);
  setText("foot", `Sidst tjekket ${fmtTime(s.updated)} · tjekker hvert 5. sekund${s.autoRestart ? "" : " · automatisk genopretning er slået fra"}`);
}

function renderCountdown() {
  const el = $("st-countdown");
  const s = status;
  if (!s || s.actionInSecs == null || !s.autoRestart || s.paused) {
    el.hidden = true;
    return;
  }
  const left = Math.max(0, s.actionInSecs - Math.floor((Date.now() - statusReceivedAt) / 1000));
  let text;
  if (s.health === "stopped" || s.health === "error") {
    text = left > 0 ? `Prøver at starte runneren igen om ${fmtSecs(left)}` : "Starter runneren…";
  } else {
    text = left > 0 ? `Genopretter forbindelsen automatisk om ${fmtSecs(left)}` : "Genopretter forbindelsen…";
  }
  el.textContent = text;
  el.hidden = false;
}

function renderHelp(s) {
  const box = $("reconfigure-help");
  box.hidden = s.health !== "needsReconfigure";
  if (box.hidden) return;
  setText("help-scope", s.scope || "organisationen/repoet");
  // En runner i WSL er Linux-udgaven: kommandoerne køres i Ubuntu, ikke i Windows.
  const wsl = !!s.wslDistro;
  const dir = (wsl ? s.wslDir : s.runnerDir) || "<runner-mappe>";
  const url = s.githubUrl || "<https://github.com/ORG>";
  const name = s.runnerName || "<navn>";
  const sudo = svcPrefix(wsl);
  let cmds;
  if (isWindows && !wsl) {
    cmds = [
      `cd "${dir}"`,
      `.\\config.cmd remove --token <TOKEN>`,
      `.\\config.cmd --url ${url} --token <TOKEN> --name "${name}" --unattended --replace`,
    ];
  } else {
    cmds = wsl ? [`# Åbn ${s.wslDistro} fra Windows med: wsl -d ${s.wslDistro}`, `cd "${dir}"`] : [`cd "${dir}"`];
    if (s.serviceInstalled) cmds.push(`${sudo}./svc.sh uninstall`);
    cmds.push(
      "./config.sh remove --token <TOKEN>",
      "# Fejler 'remove' fordi runneren allerede er slettet på GitHub:",
      "# rm .runner .credentials .credentials_rsaparams",
      `./config.sh --url ${url} --token <TOKEN> --name "${name}" --unattended --replace`
    );
    if (s.serviceInstalled) cmds.push(`${sudo}./svc.sh install && ${sudo}./svc.sh start`);
  }
  setText("help-cmds", cmds.join("\n"));
}

function renderLog(events) {
  const newest = events.length ? events[events.length - 1].id : -1;
  if (newest === lastEventId) return;
  lastEventId = newest;
  const log = $("log");
  const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 30;
  log.replaceChildren(
    ...events.map((e) => {
      const li = document.createElement("li");
      li.className = e.level;
      const t = document.createElement("time");
      t.textContent = fmtTime(e.ts);
      const span = document.createElement("span");
      span.textContent = e.text;
      li.append(t, span);
      return li;
    })
  );
  if (atBottom) log.scrollTop = log.scrollHeight;
}

// ---------------------------------------------------------------------------
// Handlinger
// ---------------------------------------------------------------------------

$("btn-reconnect").addEventListener("click", async () => {
  const btn = $("btn-reconnect");
  // Kører der et job, så bed om bekræftelse – en genstart afbryder jobbet.
  if (status && status.busy && Date.now() > confirmUntil) {
    confirmUntil = Date.now() + 5000;
    btn.textContent = "Et job kører – klik igen for at afbryde det";
    btn.classList.add("warn");
    setTimeout(() => status && render(status), 5100);
    return;
  }
  confirmUntil = 0;
  btn.disabled = true;
  btn.textContent = "Genopretter…";
  btn.classList.remove("warn");
  await invoke("reconnect_runner");
});

$("btn-toggle").addEventListener("click", async () => {
  $("btn-toggle").disabled = true;
  await invoke(status && status.paused ? "start_runner" : "stop_runner");
});

$("btn-open-log").addEventListener("click", () => invoke("open_log_file"));

// ---------------------------------------------------------------------------
// Indstillinger
// ---------------------------------------------------------------------------

let settings = null;

async function openSettings() {
  settings = await invoke("get_settings");
  const c = settings.config;
  $("s-dir").value = c.runnerDir || "";
  $("s-mode").value = c.controlMode;
  $("s-auto").checked = c.autoRestart;
  $("s-grace").value = c.reconnectGraceSecs;
  $("s-retry").value = c.retryIntervalSecs;
  $("s-start").value = c.startTimeoutSecs;
  $("s-wake").checked = c.restartAfterWake;
  $("s-login").checked = settings.autostart;
  $("s-notify").checked = c.notifications;
  $("s-updates").checked = c.checkUpdates;
  setMsg("s-update-msg", "");
  $("s-api").checked = c.apiCheck;
  $("s-api-grace").value = c.apiOfflineGraceSecs;
  $("s-token").value = "";
  setTokenState(settings.hasToken);
  setMsg("s-token-msg", "");
  setMsg("s-save-msg", "");
  setText("s-version", `Runner Watchdog ${settings.version}`);
  await validateDir();
  updateModeHint();
  $("view-status").hidden = true;
  $("view-settings").hidden = false;
  window.scrollTo(0, 0);
}

function closeSettings() {
  $("view-settings").hidden = true;
  $("view-status").hidden = false;
}

function setMsg(id, text, kind) {
  const el = $(id);
  el.textContent = text;
  el.classList.toggle("ok", kind === "ok");
  el.classList.toggle("bad", kind === "bad");
}

function setTokenState(has) {
  setText("s-token-state", has ? "· et token er gemt" : "· intet token gemt");
}

async function validateDir() {
  const path = $("s-dir").value.trim();
  if (!path) {
    setMsg("s-dir-hint", "Vælg mappen hvor runneren er installeret (den med run.sh / run.cmd).", "bad");
    return;
  }
  const [valid, configured, wsl] = await invoke("check_runner_dir", { path });
  if (!valid) {
    if (isWindows && path.startsWith("/") && !path.startsWith("//")) {
      // En Linux-sti fra WSL kan Windows ikke åbne direkte.
      setMsg(
        "s-dir-hint",
        String.raw`Ligger runneren i WSL, så skriv stien, som Windows ser den: \\wsl.localhost\<distribution>` +
          path.replaceAll("/", "\\") +
          String.raw` (fx \\wsl.localhost\Ubuntu\home\dig\actions-runner).`,
        "bad"
      );
    } else {
      setMsg("s-dir-hint", `Mappen indeholder ikke en GitHub Actions runner${wsl ? " (run.sh mangler)" : ""}.`, "bad");
    }
  } else if (!configured) setMsg("s-dir-hint", "Runneren findes, men er ikke konfigureret (kør config først).", "bad");
  else setMsg("s-dir-hint", wsl ? `Runneren er fundet i WSL (${wsl}) ✓` : "Runneren er fundet ✓", "ok");
}

function updateModeHint() {
  const mode = $("s-mode").value;
  const svc = settings && settings.service;
  const wsl = settings && settings.wslDistro;
  let text = "";
  if (wsl && svc && mode !== "app") {
    // Styres med wsl.exe -u root systemctl: kræver hverken administrator eller adgangskode.
    text = `Bruger servicen "${svc}" i WSL (${wsl}). Den styres med systemctl via wsl.exe og kræver ingen adgangskode, men systemd skal være slået til i WSL.`;
  } else if (wsl && !svc && mode !== "app") {
    text = `Der er ingen service installeret – appen kører selv run.sh i WSL (${wsl}).`;
  } else if (wsl && mode === "app") {
    text = svc
      ? `Appen kører selv run.sh i WSL (${wsl}). Bemærk: servicen "${svc}" er installeret. Afinstallér den, så den ikke kører samtidig med appen.`
      : `Appen kører selv run.sh i WSL (${wsl}).`;
  } else if (mode === "auto") {
    text = svc ? `Bruger servicen "${svc}".` : "Der er ingen service installeret – appen kører selv runneren.";
  } else if (mode === "service" && !svc) {
    text = "Der er ingen service installeret i denne mappe – appen kører selv runneren.";
  } else if (mode === "app" && svc) {
    text = `Bemærk: servicen "${svc}" er installeret. Afinstallér den, så den ikke kører samtidig med appen.`;
  } else if (mode === "service" && isWindows) {
    text = "Windows kræver normalt administrator-rettigheder for at genstarte en service. App-styret er ofte mere pålideligt.";
  }
  if (isLinux && svc && mode !== "app") {
    text += " Linux kræver root for at genstarte en systemd-service (polkit eller sudo uden adgangskode). App-styret er ofte mere pålideligt.";
  }
  setText("s-mode-hint", text);
}

$("btn-settings").addEventListener("click", openSettings);
$("btn-back").addEventListener("click", closeSettings);
$("btn-cancel").addEventListener("click", closeSettings);
$("s-dir").addEventListener("change", validateDir);
$("s-mode").addEventListener("change", updateModeHint);
$("btn-open-dir").addEventListener("click", () => invoke("open_runner_dir").catch((e) => setMsg("s-dir-hint", String(e), "bad")));

$("btn-pick").addEventListener("click", async () => {
  const path = await invoke("pick_runner_dir");
  if (path) {
    $("s-dir").value = path;
    await validateDir();
  }
});

$("s-login").addEventListener("change", async (e) => {
  try {
    e.target.checked = await invoke("set_autostart", { enabled: e.target.checked });
  } catch (err) {
    e.target.checked = !e.target.checked;
    setMsg("s-save-msg", `Kunne ikke ændre autostart: ${err}`, "bad");
  }
});

$("btn-token-save").addEventListener("click", async () => {
  const token = $("s-token").value.trim();
  if (!token) return setMsg("s-token-msg", "Indsæt et token først.", "bad");
  try {
    await invoke("save_token", { token });
    $("s-token").value = "";
    setTokenState(true);
    setMsg("s-token-msg", "Tokenet er gemt.", "ok");
  } catch (e) {
    setMsg("s-token-msg", String(e), "bad");
  }
});

$("btn-token-test").addEventListener("click", async () => {
  setMsg("s-token-msg", "Tester…");
  try {
    const token = $("s-token").value.trim() || null;
    setMsg("s-token-msg", await invoke("test_token", { token }), "ok");
  } catch (e) {
    setMsg("s-token-msg", String(e), "bad");
  }
});

$("btn-token-delete").addEventListener("click", async () => {
  try {
    await invoke("delete_token");
    setTokenState(false);
    setMsg("s-token-msg", "Tokenet er fjernet.", "ok");
  } catch (e) {
    setMsg("s-token-msg", String(e), "bad");
  }
});

$("btn-save").addEventListener("click", async () => {
  const num = (id) => parseInt($(id).value, 10) || 0;
  const config = {
    ...settings.config,
    runnerDir: $("s-dir").value.trim() || null,
    controlMode: $("s-mode").value,
    autoRestart: $("s-auto").checked,
    reconnectGraceSecs: num("s-grace"),
    retryIntervalSecs: num("s-retry"),
    startTimeoutSecs: num("s-start"),
    restartAfterWake: $("s-wake").checked,
    notifications: $("s-notify").checked,
    checkUpdates: $("s-updates").checked,
    apiCheck: $("s-api").checked,
    apiOfflineGraceSecs: num("s-api-grace"),
  };
  try {
    await invoke("save_settings", { config });
    closeSettings();
  } catch (e) {
    setMsg("s-save-msg", `Kunne ikke gemme: ${e}`, "bad");
  }
});

// ---------------------------------------------------------------------------
// Opdateringer
// ---------------------------------------------------------------------------

let update = null; // fundet opdatering: { version, currentVersion, notes }
let updateDismissed = null; // version, brugeren har sagt "Senere" til
let installing = false;

// Release-noterne er Markdown fra changeloggen. Vis dem som ren tekst.
function plainNotes(md) {
  return md
    .replace(/\*\*(.+?)\*\*/g, "$1")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/^#+\s*/gm, "")
    .replace(/^- /gm, "• ")
    .trim();
}

function openUpdateModal(info) {
  const box = $("update-modal");
  if (info) {
    // Ingen opdatering: en kort besked (fx efter "Søg efter opdateringer").
    setText("up-title", "Runner Watchdog");
    setText("up-text", info);
    $("up-notes").hidden = true;
    $("btn-up-install").hidden = true;
    $("btn-up-later").textContent = "Luk";
  } else {
    setText("up-title", "Ny version af Runner Watchdog");
    setText("up-text", `Version ${update.version} er klar til at blive installeret. Du har version ${update.currentVersion}.`);
    const notes = update.notes ? plainNotes(update.notes) : "";
    setText("up-notes", notes);
    $("up-notes").hidden = !notes;
    $("btn-up-install").hidden = false;
    $("btn-up-later").textContent = "Senere";
  }
  box.hidden = false;
  renderUpdateState();
}

function closeUpdateModal() {
  if (installing) return;
  if (update && !$("btn-up-install").hidden) updateDismissed = update.version;
  $("update-modal").hidden = true;
}

// Mens et job kører, kan opdateringen ikke installeres (appen genstarter, og en
// app-styret runner stoppes kortvarigt).
function renderUpdateState() {
  if (installing || $("update-modal").hidden || $("btn-up-install").hidden) return;
  const busy = !!(status && status.busy);
  $("btn-up-install").disabled = !update || busy;
  if (busy) {
    setMsg("up-msg", "Et job kører på runneren. Du kan installere opdateringen, når jobbet er færdigt.", "bad");
  } else {
    setMsg(
      "up-msg",
      "Appen lukker og starter igen med den nye version. Kører appen selv runneren, stoppes den kortvarigt og startes igen bagefter."
    );
  }
}

listen("update", (e) => {
  const { update: found, manual, error } = e.payload;
  update = found;
  if (installing) return;
  const inSettings = !$("view-settings").hidden;
  if (inSettings && manual) {
    // Søgt fra indstillingerne: svaret vises dér. En ny version vises også som popup.
    setMsg("s-update-msg", error || (found ? `Version ${found.version} er klar.` : "Du har den nyeste version."), error ? "bad" : "ok");
    if (error || !found) return;
  }
  if (found && (manual || found.version !== updateDismissed)) openUpdateModal();
  else if (manual) openUpdateModal(error || "Du har den nyeste version.");
});

listen("update-progress", (e) => {
  const [done, total] = e.payload;
  if (!installing) return;
  if (total) {
    const pct = Math.min(100, Math.round((done / total) * 100));
    $("up-bar").style.width = `${pct}%`;
    setMsg("up-msg", pct < 100 ? `Henter den nye version… ${pct} %` : "Installerer…");
  } else {
    setMsg("up-msg", `Henter den nye version… ${(done / 1048576).toFixed(1)} MB`);
  }
});

$("btn-up-install").addEventListener("click", async () => {
  installing = true;
  $("btn-up-install").disabled = true;
  $("btn-up-later").disabled = true;
  $("up-bar").style.width = "0";
  $("up-progress").hidden = false;
  setMsg("up-msg", "Henter den nye version…");
  try {
    // Lykkes det, genstarter appen, og dette vindue lukkes.
    await invoke("install_update");
    setMsg("up-msg", "Genstarter…");
  } catch (err) {
    installing = false;
    $("up-progress").hidden = true;
    $("btn-up-later").disabled = false;
    renderUpdateState();
    setMsg("up-msg", String(err), "bad");
  }
});

$("btn-up-later").addEventListener("click", closeUpdateModal);
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("update-modal").hidden) closeUpdateModal();
});

$("btn-check-update").addEventListener("click", () => {
  setMsg("s-update-msg", "Søger…");
  // Svaret kommer som hændelsen "update" (se ovenfor).
  invoke("check_update").catch(() => {});
});

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

if (isWindows) $("s-dir").placeholder = "C:\\actions-runner eller \\\\wsl.localhost\\Ubuntu\\home\\dig\\actions-runner";

listen("status", (e) => render(e.payload));
invoke("get_status").then((s) => s && s.updated && render(s));
invoke("get_update").then((u) => {
  if (u && !update) {
    update = u;
    openUpdateModal();
  }
});
setInterval(() => {
  renderCountdown();
  if (status) {
    // Opdatér "x min. siden" løbende.
    if (status.lastOnline && status.health !== "online" && status.health !== "busy") {
      setText("i-online", `${fmtTime(status.lastOnline)} (${fmtAgo(status.lastOnline)})`);
    }
  }
}, 1000);

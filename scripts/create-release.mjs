// Udgiver en GitHub-release med installerne. Bruges af workflowet i to trin:
//
//   node scripts/create-release.mjs --plan              # skal der udgives? (skriver publish/tag til GITHUB_OUTPUT)
//   node scripts/create-release.mjs <mappe-med-installere>
//
// Hvilken version:
//   - Bygget fra et tag (fx v1.2.0): den version. Findes releasen allerede, opdateres den.
//   - Bygget fra main: versionen i package.json som tag (v1.2.0). Er den allerede udgivet,
//     sker der intet. Ellers oprettes tagget på det byggede commit, og releasen udgives.
//     Så er det nok at hæve versionen (npm run set-version) og pushe til main.
//
// Release-teksten er versionens afsnit i CHANGELOG.md. Desuden uploades latest.json, som
// appen henter for at se, om der er en ny version (se plugins.updater i tauri.conf.json).
// Den bygges ud fra installerne og deres signaturer (*.sig), som tauri build laver, når
// TAURI_SIGNING_PRIVATE_KEY er sat.
//
// Kræver GITHUB_TOKEN, GITHUB_REPOSITORY, GITHUB_SHA og GITHUB_REF_TYPE/GITHUB_REF_NAME
// (sættes af GitHub Actions, GITHUB_TOKEN via env i workflowet).

import { appendFileSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join, basename } from "node:path";

const arg = process.argv[2];
const token = process.env.GITHUB_TOKEN;
const repo = process.env.GITHUB_REPOSITORY;
const sha = process.env.GITHUB_SHA;
const api = process.env.GITHUB_API_URL || "https://api.github.com";
const fromTag = process.env.GITHUB_REF_TYPE === "tag";

if (!arg || !token || !repo) {
  console.error("Brug: create-release.mjs --plan | <mappe>. Kræver GITHUB_TOKEN og GITHUB_REPOSITORY.");
  process.exit(1);
}

const version = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")).version;
const tag = fromTag ? process.env.GITHUB_REF_NAME : `v${version}`;

const headers = {
  Authorization: `Bearer ${token}`,
  Accept: "application/vnd.github+json",
  "X-GitHub-Api-Version": "2022-11-28",
  "User-Agent": "runner-watchdog-release",
};

async function gh(method, url, body) {
  const res = await fetch(url.startsWith("http") ? url : `${api}${url}`, {
    method,
    headers: body instanceof Uint8Array
      ? { ...headers, "Content-Type": "application/octet-stream" }
      : { ...headers, "Content-Type": "application/json" },
    body: body === undefined ? undefined : body instanceof Uint8Array ? body : JSON.stringify(body),
  });
  if (res.status === 404 && method === "GET") return null;
  if (!res.ok) {
    const err = new Error(`${method} ${url}: ${res.status} ${await res.text()}`);
    err.status = res.status;
    throw err;
  }
  return res.status === 204 ? null : res.json();
}

const getRelease = () => gh("GET", `/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`);

// ---- Trin 1: skal der udgives? ----
if (arg === "--plan") {
  const existing = await getRelease();
  let publish;
  if (fromTag) {
    publish = true;
    console.log(existing ? `Release ${tag} findes og opdateres.` : `Udgiver ${tag}.`);
  } else if (existing) {
    publish = false;
    console.log(`Version ${version} er allerede udgivet (${existing.html_url}).`);
    console.log(`Hæv versionen med "npm run set-version <ny version>" for at udgive en ny.`);
  } else {
    publish = true;
    console.log(`Version ${version} er ikke udgivet endnu: udgiver ${tag} fra ${sha}.`);
  }
  if (process.env.GITHUB_OUTPUT) {
    appendFileSync(process.env.GITHUB_OUTPUT, `publish=${publish}\ntag=${tag}\n`);
  }
  process.exit(0);
}

// ---- Trin 2: udgiv ----
const dir = arg;
// Installerne kan ligge i undermapper (fx deb/ og appimage/ fra Linux-artefaktet).
const walk = (d) =>
  readdirSync(d).flatMap((f) => {
    const p = join(d, f);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
const all = walk(dir);
const sigs = all.filter((f) => f.endsWith(".sig"));
const files = all.filter((f) => !f.endsWith(".sig"));
if (files.length === 0) {
  console.error(`Ingen installere fundet i ${dir}`);
  process.exit(1);
}
const notes = changelogNotes(version);

async function createOrGet() {
  const existing = await getRelease();
  if (existing) {
    console.log(`Release ${tag} findes allerede – opdaterer den.`);
    return gh("PATCH", `/repos/${repo}/releases/${existing.id}`, { draft: false });
  }
  try {
    const created = await gh("POST", `/repos/${repo}/releases`, {
      tag_name: tag,
      // Findes tagget ikke, opretter GitHub det på det commit, der er bygget og testet.
      target_commitish: sha,
      name: `Runner Watchdog ${tag}`,
      ...(notes ? { body: notes } : { generate_release_notes: true }),
      draft: false,
      prerelease: tag.includes("-"),
    });
    console.log(`Oprettede release ${tag}`);
    return created;
  } catch (e) {
    // En anden kørsel (fx tagget og main på samme commit) nåede at oprette den først.
    const again = e.status === 422 ? await getRelease() : null;
    if (!again) throw e;
    console.log(`Release ${tag} blev oprettet samtidig af en anden kørsel – opdaterer den.`);
    return again;
  }
}

const release = await createOrGet();

async function upload(name, bytes) {
  const existing = release.assets.find((a) => a.name === name);
  if (existing) await gh("DELETE", `/repos/${repo}/releases/assets/${existing.id}`);
  const uploadUrl = release.upload_url.replace(/\{.*\}$/, "") + `?name=${encodeURIComponent(name)}`;
  const asset = await gh("POST", uploadUrl, bytes);
  console.log(`  uploadet ${name}`);
  return asset;
}

const uploaded = new Map(); // lokal fil → asset-navn
for (const file of files) {
  const name = assetName(file);
  await upload(name, new Uint8Array(readFileSync(file)));
  uploaded.set(file, name);
}

// ---- latest.json til opdateringer i appen ----
const platforms = {};
for (const sig of sigs) {
  const file = sig.slice(0, -".sig".length);
  const name = uploaded.get(file);
  const keys = updaterKeys(basename(file));
  if (!name || !keys) {
    console.warn(`  ::warning::Ved ikke, hvilken platform ${basename(sig)} hører til – springes over i latest.json`);
    continue;
  }
  const entry = {
    signature: readFileSync(sig, "utf8").trim(),
    url: `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(name)}`,
  };
  for (const key of keys) platforms[key] = entry;
}
if (Object.keys(platforms).length === 0) {
  console.error(
    "::error::Ingen signerede installere (*.sig) fundet, så appen kan ikke opdatere sig selv til denne version.\n" +
      "Er GitHub-secret'en TAURI_SIGNING_PRIVATE_KEY sat? Se README."
  );
  process.exit(1);
}
const manifest = { version, notes: notes || `Runner Watchdog ${tag}`, pub_date: new Date().toISOString(), platforms };
await upload("latest.json", new TextEncoder().encode(JSON.stringify(manifest, null, 2)));
console.log(`  platforme i latest.json: ${Object.keys(platforms).sort().join(", ")}`);

console.log(`\nRelease: ${release.html_url}`);

// ---- Hjælpere ----

// Navnet filen får i releasen. GitHub udskifter mellemrum i filnavne – brug bindestreg i stedet.
// macOS-opdateringen (Runner Watchdog.app.tar.gz) har hverken version eller arkitektur i navnet.
function assetName(file) {
  let name = basename(file).replace(/\s+/g, "-");
  if (name.endsWith(".app.tar.gz") && !name.includes(version)) {
    name = name.replace(/\.app\.tar\.gz$/, `_${version}_aarch64.app.tar.gz`);
  }
  return name;
}

// Nøglerne i latest.json, som appen leder efter: "{os}-{arch}-{installer}" og derefter "{os}-{arch}".
// Linux har ingen fælles nøgle, så en .deb-installation aldrig får en AppImage (og omvendt).
function updaterKeys(name) {
  const arch = /(_x64|_amd64|x86_64)/.test(name) ? "x86_64" : "aarch64";
  if (name.endsWith(".app.tar.gz")) return [`darwin-${arch}-app`, `darwin-${arch}`];
  if (name.endsWith("-setup.exe")) return [`windows-${arch}-nsis`, `windows-${arch}`];
  if (name.endsWith(".msi")) return [`windows-${arch}-msi`];
  if (name.endsWith(".AppImage")) return [`linux-${arch}-appimage`];
  if (name.endsWith(".deb")) return [`linux-${arch}-deb`];
  if (name.endsWith(".rpm")) return [`linux-${arch}-rpm`];
  return null;
}

// Versionens afsnit i CHANGELOG.md ("## 1.3.0 – 2026-12-16" til næste "## ").
function changelogNotes(v) {
  let text;
  try {
    text = readFileSync(new URL("../CHANGELOG.md", import.meta.url), "utf8");
  } catch {
    return null;
  }
  const lines = text.split(/\r?\n/);
  const start = lines.findIndex((l) => new RegExp(`^##\\s+v?${v.replace(/\./g, "\\.")}(\\s|$)`).test(l));
  if (start < 0) return null;
  let end = lines.findIndex((l, i) => i > start && /^##\s/.test(l));
  if (end < 0) end = lines.length;
  return lines.slice(start + 1, end).join("\n").trim() || null;
}

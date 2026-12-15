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
const files = readdirSync(dir)
  .map((f) => join(dir, f))
  .filter((f) => statSync(f).isFile());
if (files.length === 0) {
  console.error(`Ingen installere fundet i ${dir}`);
  process.exit(1);
}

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
      generate_release_notes: true,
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

for (const file of files) {
  // GitHub udskifter mellemrum i filnavne – brug bindestreg i stedet.
  const name = basename(file).replace(/\s+/g, "-");
  const existing = release.assets.find((a) => a.name === name);
  if (existing) await gh("DELETE", `/repos/${repo}/releases/assets/${existing.id}`);
  const uploadUrl = release.upload_url.replace(/\{.*\}$/, "") + `?name=${encodeURIComponent(name)}`;
  await gh("POST", uploadUrl, new Uint8Array(readFileSync(file)));
  console.log(`  uploadet ${name}`);
}

console.log(`\nRelease: ${release.html_url}`);

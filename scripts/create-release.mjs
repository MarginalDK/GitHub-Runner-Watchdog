// Opretter (eller opdaterer) en GitHub-release for det aktuelle tag og uploader installerne.
// Bruges af workflowet: node scripts/create-release.mjs <mappe-med-installere>
//
// Kræver miljøvariablerne GITHUB_TOKEN, GITHUB_REPOSITORY og GITHUB_REF_NAME
// (de to sidste sætter GitHub Actions selv).

import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, basename } from "node:path";

const dir = process.argv[2];
const token = process.env.GITHUB_TOKEN;
const repo = process.env.GITHUB_REPOSITORY;
const tag = process.env.GITHUB_REF_NAME;
const api = process.env.GITHUB_API_URL || "https://api.github.com";

if (!dir || !token || !repo || !tag) {
  console.error("Mangler mappe, GITHUB_TOKEN, GITHUB_REPOSITORY eller GITHUB_REF_NAME");
  process.exit(1);
}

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
  if (!res.ok) throw new Error(`${method} ${url}: ${res.status} ${await res.text()}`);
  return res.status === 204 ? null : res.json();
}

const files = readdirSync(dir)
  .map((f) => join(dir, f))
  .filter((f) => statSync(f).isFile());
if (files.length === 0) {
  console.error(`Ingen installere fundet i ${dir}`);
  process.exit(1);
}

let release = await gh("GET", `/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`);
if (release) {
  console.log(`Release ${tag} findes allerede – opdaterer den.`);
  release = await gh("PATCH", `/repos/${repo}/releases/${release.id}`, { draft: false });
} else {
  release = await gh("POST", `/repos/${repo}/releases`, {
    tag_name: tag,
    name: `Runner Watchdog ${tag}`,
    generate_release_notes: true,
    draft: false,
    prerelease: tag.includes("-"),
  });
  console.log(`Oprettede release ${tag}`);
}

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

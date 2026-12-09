// Tjekker at versionen er den samme i package.json, tauri.conf.json og Cargo.toml,
// og (hvis et tag er angivet) at den passer med tagget, fx v1.2.0.
//
//   node scripts/check-version.mjs            # tjek kun at filerne er enige
//   node scripts/check-version.mjs v1.2.0     # tjek også mod tagget
//
// I GitHub Actions bruges GITHUB_REF_NAME automatisk, når der bygges fra et tag.

import { readFileSync } from "node:fs";

const read = (p) => readFileSync(new URL(`../${p}`, import.meta.url), "utf8");

const versions = {
  "package.json": JSON.parse(read("package.json")).version,
  "src-tauri/tauri.conf.json": JSON.parse(read("src-tauri/tauri.conf.json")).version,
  "src-tauri/Cargo.toml": (read("src-tauri/Cargo.toml").match(/^version\s*=\s*"([^"]+)"/m) || [])[1],
};

let tag = process.argv[2];
if (!tag && process.env.GITHUB_REF_TYPE === "tag") tag = process.env.GITHUB_REF_NAME;

let ok = true;
const unique = new Set(Object.values(versions));
if (unique.size !== 1) {
  ok = false;
  console.error("Versionen er ikke den samme i alle filer:");
}
for (const [file, v] of Object.entries(versions)) console.log(`  ${file}: ${v}`);

if (tag) {
  const expected = tag.replace(/^v/, "");
  console.log(`  tag: ${tag}`);
  if ([...unique].some((v) => v !== expected)) {
    ok = false;
    console.error(
      `\nTagget ${tag} passer ikke med versionen i filerne.\n` +
        `Kør "npm run set-version ${expected}", commit, og push tagget igen.`
    );
  }
}

if (!ok) process.exit(1);
console.log("Versionen er i orden.");

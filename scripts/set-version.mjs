// Sætter versionen i package.json, package-lock.json, tauri.conf.json, Cargo.toml og Cargo.lock.
//
//   npm run set-version 1.2.0

import { readFileSync, writeFileSync } from "node:fs";

const version = (process.argv[2] || "").replace(/^v/, "");
if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(version)) {
  console.error('Angiv en version som "1.2.0":  npm run set-version 1.2.0');
  process.exit(1);
}

const path = (p) => new URL(`../${p}`, import.meta.url);
const edit = (file, fn) => {
  const before = readFileSync(path(file), "utf8");
  const after = fn(before);
  if (after === before && !before.includes(`"${version}"`)) {
    console.error(`Fandt ikke versionen i ${file}`);
    process.exit(1);
  }
  writeFileSync(path(file), after);
  console.log(`  ${file}`);
};

// Kun den første "version" i JSON-filerne (projektets egen).
const firstJsonVersion = (s) => s.replace(/"version":\s*"[^"]*"/, `"version": "${version}"`);

edit("package.json", firstJsonVersion);
edit("src-tauri/tauri.conf.json", firstJsonVersion);
edit("package-lock.json", (s) =>
  firstJsonVersion(s).replace(/("packages":\s*\{\s*"":\s*\{[^}]*?"version":\s*)"[^"]*"/, `$1"${version}"`)
);
edit("src-tauri/Cargo.toml", (s) => s.replace(/^version\s*=\s*"[^"]*"/m, `version = "${version}"`));
edit("src-tauri/Cargo.lock", (s) =>
  s.replace(/(name = "runner-watchdog"\r?\nversion = )"[^"]*"/, `$1"${version}"`)
);

console.log(`\nVersionen er sat til ${version}. Udgiv den med:\n`);
console.log(`  git commit -am "Version ${version}"`);
console.log(`  git push`);
console.log(`\nNår test og build lykkes på main, opretter workflowet selv tagget v${version} og releasen.`);

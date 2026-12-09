// Sørger for at Rust (stable) er installeret på runneren – virker ens på Windows og macOS
// og kræver hverken PowerShell eller bash.
//
//   node scripts/ensure-rust.mjs
//
// Findes rustup ikke, hentes og installeres det i brugerens ~/.cargo uden at ændre
// shell-profiler. I GitHub Actions lægges ~/.cargo/bin i PATH for de efterfølgende trin.

import { spawnSync } from "node:child_process";
import { appendFileSync, existsSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";

const win = process.platform === "win32";
const ext = win ? ".exe" : "";
const cargoHome = process.env.CARGO_HOME || join(homedir(), ".cargo");

function run(cmd, args) {
  console.log(`> ${cmd} ${args.join(" ")}`);
  const r = spawnSync(cmd, args, { stdio: "inherit" });
  if (r.error) throw r.error;
  if (r.status !== 0) process.exit(r.status ?? 1);
}

function findOnPath(cmd) {
  const r = spawnSync(win ? "where" : "which", [cmd], { encoding: "utf8" });
  if (r.status !== 0) return null;
  return r.stdout.split(/\r?\n/).map((s) => s.trim()).find(Boolean) || null;
}

let rustup = findOnPath("rustup");
if (!rustup && existsSync(join(cargoHome, "bin", `rustup${ext}`))) {
  rustup = join(cargoHome, "bin", `rustup${ext}`);
}

if (!rustup) {
  console.log("Rust er ikke installeret – henter rustup …");
  const url = win ? "https://win.rustup.rs/x86_64" : "https://sh.rustup.rs";
  const res = await fetch(url);
  if (!res.ok) throw new Error(`Kunne ikke hente ${url}: HTTP ${res.status}`);
  const file = join(process.env.RUNNER_TEMP || tmpdir(), win ? "rustup-init.exe" : "rustup-init.sh");
  writeFileSync(file, Buffer.from(await res.arrayBuffer()), { mode: 0o755 });
  const args = ["-y", "--profile", "minimal", "--default-toolchain", "stable", "--no-modify-path"];
  if (win) run(file, args);
  else run("sh", [file, ...args]);
  rustup = join(cargoHome, "bin", `rustup${ext}`);
}

run(rustup, ["toolchain", "install", "stable", "--profile", "minimal", "--no-self-update"]);
run(rustup, ["default", "stable"]);

const bin = dirname(rustup);
if (process.env.GITHUB_PATH) appendFileSync(process.env.GITHUB_PATH, `${bin}\n`);
run(join(bin, `cargo${ext}`), ["--version"]);
run(join(bin, `rustc${ext}`), ["--version"]);

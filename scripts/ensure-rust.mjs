// Sørger for at Rust (stable) er installeret på runneren – virker ens på Windows, macOS og Linux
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

if (win) checkMsvc();

// Rust på Windows kræver Microsofts C++-linker (link.exe) og Windows SDK.
// Tjek det her, så fejlen er tydelig i stedet for "linker `link.exe` not found" midt i buildet.
function checkMsvc() {
  const pf86 = process.env["ProgramFiles(x86)"] || "C:\\Program Files (x86)";
  const vswhere = join(pf86, "Microsoft Visual Studio", "Installer", "vswhere.exe");
  let vc = null;
  if (existsSync(vswhere)) {
    const r = spawnSync(
      vswhere,
      ["-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath"],
      { encoding: "utf8" }
    );
    vc = (r.stdout || "").trim() || null;
  }
  const sdk = existsSync(join(pf86, "Windows Kits", "10", "Lib"));

  if (vc && sdk) {
    console.log(`Microsoft C++ Build Tools fundet: ${vc}`);
    return;
  }
  const missing = [!vc && "C++ Build Tools (MSVC)", !sdk && "Windows SDK"].filter(Boolean).join(" og ");
  console.error(
    `\n::error::${missing} mangler på Windows-runneren. Rust kan ikke bygge uden.\n\n` +
      "Installér det én gang på maskinen – åbn PowerShell som administrator og kør:\n\n" +
      '  winget install --id Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --norestart ' +
      '--add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"\n\n' +
      "eller hent \"Build Tools for Visual Studio\" fra https://visualstudio.microsoft.com/visual-cpp-build-tools/\n" +
      "og vælg \"Desktop development with C++\". Kør derefter jobbet igen (Re-run failed jobs).\n"
  );
  process.exit(1);
}

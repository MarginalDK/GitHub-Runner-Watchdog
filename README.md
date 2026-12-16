# Runner Watchdog

Et lille Tauri 2-program til macOS (Apple Silicon), Windows og Ubuntu/Linux. Det holder din GitHub Actions self-hosted runner online:

- **Starter automatisk ved login** og lægger sig i menulinjen (macOS) eller systembakken (Windows og Linux).
- **Viser status** med farvet ikon: 🟢 online · 🔵 kører job · 🟡 forbinder/mistet forbindelse · 🔴 nede · ⚪ stoppet.
- **Genopretter forbindelsen automatisk**, når runneren er nede, har mistet forbindelsen, eller computeren har været i dvale. Den giver aldrig op: så længe der ikke er forbindelse, prøver den igen med et fast interval (standard hvert minut).
- **Knappen "Genopret forbindelse"** genopretter forbindelsen manuelt. Den findes i vinduet og i tray-menuen.
- **Starter runneren efter genstart** af computeren.
- **Opdaterer sig selv:** findes der en ny version under [Releases](https://github.com/MarginalDK/GitHub-Runner-Watchdog/releases), vises en popup, og den kan installeres med ét klik.

## Sådan finder den ud af, om runneren er forbundet

Watchdog'en tjekker hvert 5. sekund:

1. **Runnerens egen log** (`<runner-mappe>/_diag/Runner_*.log`). Runneren skriver bl.a. `Listening for Jobs`, `Runner connect error … Retrying until reconnected`, `Runner reconnected` og `Running job: …`. Loggen skrives både når runneren kører som service og når den er startet manuelt.
2. **Processerne** `Runner.Listener` og `Runner.Worker` fra runner-mappen.
3. **GitHub's API** (valgfrit, kræver token). Dermed fanges runnere, der *tror* de er forbundet, men som GitHub ser som offline.

| Situation | Hvad watchdog'en gør |
|---|---|
| Runner-processen kører ikke | Starter den |
| `Runner connect error` uden `reconnected` i 60 sek. | Genstarter runneren |
| Ingen `Listening for Jobs` 180 sek. efter start | Genstarter runneren |
| GitHub API melder offline i 180 sek. | Genstarter runneren |
| Computeren er vågnet fra dvale | Genstarter runneren efter 20 sek. |
| Lykkes det ikke | Prøver igen hvert 60. sekund, uden tidsgrænse |
| Et job kører | Venter. Den afbryder aldrig selv et job |
| GitHub har **slettet registreringen** | Genstarter ikke (det hjælper ikke). Viser i stedet en vejledning og opdager selv, når runneren er konfigureret igen |

Alle tider kan ændres under ⚙️ Indstillinger.

## Styring: service eller app-styret

| Tilstand | Hvordan | Hvornår |
|---|---|---|
| **Automatisk** (standard) | Bruger servicen, hvis der findes en `.service`-fil i runner-mappen, ellers app-styret | Passer til de fleste |
| **Service** | macOS: `launchctl kickstart -k gui/<uid>/actions.runner.…`. Windows: `Restart-Service`. Linux: `systemctl restart actions.runner.…` | Runneren er installeret med `./svc.sh install` (macOS/Linux) eller `--runasservice` (Windows) |
| **App-styret** | Appen kører selv `run.sh` / `run.cmd` i baggrunden uden konsolvindue | Runneren er ikke installeret som service |

**Windows:** En Windows-service kan kun genstartes med administrator-rettigheder. Er runneren installeret som service på Windows, er det mest pålidelige at fjerne servicen og bruge **App-styret**. Kør som administrator:

```powershell
sc.exe stop  "actions.runner.<ORG>.<NAVN>"
sc.exe delete "actions.runner.<ORG>.<NAVN>"
del "C:\actions-runner\.service"
```

Appen starter derefter runneren selv ved login.

**Linux:** `sudo ./svc.sh install` opretter en systemd-service, og den kan kun genstartes som root. Appen prøver `systemctl` (virker, hvis polkit tillader det) og derefter `sudo -n systemctl` (virker med en regel uden adgangskode i sudoers). Det mest pålidelige er at fjerne servicen og bruge **App-styret**:

```bash
cd ~/actions-runner
sudo ./svc.sh stop
sudo ./svc.sh uninstall
```

**WSL (Windows):** Ligger runneren i Ubuntu (eller en anden distribution) under WSL, bruges Windows-versionen af appen. Vælg runner-mappen, som Windows ser den, fx `\\wsl.localhost\Ubuntu\home\<bruger>\actions-runner` (eller `\\wsl$\Ubuntu\…`). En Linux-sti som `/home/<bruger>/actions-runner` kan Windows ikke åbne. Appen styrer så runneren gennem `wsl.exe`:

- Processerne (`Runner.Listener`, `Runner.Worker`) findes inde i WSL. Windows kan ikke selv se dem.
- **App-styret:** appen starter `run.sh` i WSL som den bruger, der ejer runner-mappen, og stopper den pænt med SIGINT, så runneren afmelder sig hos GitHub.
- **Service:** er runneren installeret med `sudo ./svc.sh install`, styres den med `wsl.exe -u root systemctl …`. Det kræver ingen adgangskode, men systemd skal være slået til i WSL (`[boot]` `systemd=true` i `/etc/wsl.conf`, standard i nyere Ubuntu).
- WSL lukker en distribution ned kort tid efter, at intet Windows-program bruger den, også selv om en service kører. Appen holder derfor WSL i gang, så længe den overvåger en runner der.
- Efter en genstart af Windows starter appen ved login og starter dermed også WSL og runneren.
- Kan appen ikke få svar fra WSL, griber den ikke ind (den kunne ellers starte en runner mere), men viser fejlen.

Tray-ikonet kræver AppIndicator-understøttelse. Den er med i Ubuntu som standard. På andre GNOME-systemer skal udvidelsen *AppIndicator and KStatusNotifierItem Support* måske installeres. GitHub-token gemmes i systemets nøglering (GNOME Keyring/KWallet).

## Byg

Krav: [Rust](https://rustup.rs) og Node.js. På Windows skal der også være Microsoft C++ Build Tools og WebView2 (findes allerede i Windows 10/11). På Ubuntu skal disse pakker være installeret:

```bash
sudo apt-get install build-essential pkg-config file libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev libssl-dev libdbus-1-dev
```

```bash
npm install
npm run dev      # kør i udviklingstilstand
npm run build:unsigned   # byg installer lokalt (uden opdaterings-signatur)
npm run build    # byg signeret installer (kræver TAURI_SIGNING_PRIVATE_KEY, se "Opdateringer")
npm test         # kør tests (køres også automatisk ved hvert push)
```

Testene dækker især watchdog'ens beslutninger (hvornår runneren startes eller genstartes, og at et kørende job aldrig afbrydes), samt indlæsning af runner-mappe, indstillinger og runnerens log. Nogle tests kører kun på det system, de handler om (launchd, Windows-service, systemd), og derfor køres de på alle tre platforme i GitHub Actions.

Byggeresultater:

- macOS: `src-tauri/target/release/bundle/dmg/Runner Watchdog_1.3.0_aarch64.dmg` (og `.app` i `bundle/macos/`)
- Windows: `src-tauri/target/release/bundle/nsis/Runner Watchdog_1.3.0_x64-setup.exe`
- Ubuntu: `src-tauri/target/release/bundle/deb/Runner Watchdog_1.3.0_amd64.deb` og `bundle/appimage/Runner Watchdog_1.3.0_amd64.AppImage`

På Ubuntu installeres `.deb`-filen med `sudo apt install ./Runner-Watchdog_1.3.0_amd64.deb`. `.AppImage` kan køres direkte efter `chmod +x`.

### Byg og udgiv via GitHub Actions

Workflowet `.github/workflows/build.yml` bygger alle tre platforme på GitHub's egne runnere. Repoet er public, så der bruges ingen self-hosted runnere.

| Platform | Runner |
|---|---|
| Windows (x64) | `windows-latest` |
| macOS (Apple Silicon) | `macos-latest` |
| Ubuntu (x64) | `ubuntu-24.04` |

Ubuntu-pakken virker på Ubuntu 24.04 og nyere (den version, der bygges på), men ikke på ældre.

**Ved hvert push** (ændringer, der kun rører `.md`-filer, springes over) køres `cargo test`, hvorefter appen bygges og signeres på alle tre platforme. Installerne kan hentes under *Artifacts* på kørslen.

**Release:** Lykkes test og build på **alle** platforme ved et push til `main`, og er versionen i `package.json` ikke udgivet endnu, opretter workflowet selv tagget (fx `v1.3.0`) på det byggede commit og udgiver releasen med `.exe`, `.dmg`, `.deb`, `.AppImage`, macOS-opdateringen (`.app.tar.gz`) og `latest.json`. Release-teksten er versionens afsnit i `CHANGELOG.md`. Er versionen allerede udgivet, springes trinnet "Udgiv release" over. Fejler noget, bliver der ingen release. Pushes et tag selv, sker det samme, og det tjekkes først, at tagget passer med versionen i filerne.

Sådan udgiver du en ny version:

```bash
npm run set-version 1.3.0        # sætter versionen i alle filer
# skriv ændringerne under "## 1.3.0 – <dato>" i CHANGELOG.md
git commit -am "Version 1.3.0"
git push
```

Den nyeste udgivne version ligger altid på https://github.com/MarginalDK/GitHub-Runner-Watchdog/releases/latest.

## Opdateringer

Appen søger efter en ny version 30 sekunder efter start og derefter ca. hver 6. time. Den henter `latest.json` fra den nyeste release. Findes der en nyere version, vises en popup i vinduet med ændringerne, menupunktet i menulinjen/systembakken skifter til *Installér version …*, og er vinduet lukket, kommer der en notifikation. Man kan også søge selv under Indstillinger → Opdateringer, hvor det automatiske tjek kan slås fra.

- **Installér og genstart** henter den nye version, installerer den og starter appen igen.
- Mens et job kører på runneren, kan opdateringen ikke installeres. Et job afbrydes aldrig.
- Kører appen selv runneren (App-styret), stoppes den pænt lige før installationen, og den nye version starter den igen. En runner, der kører som service, røres ikke.
- macOS: `.app` i *Programmer* udskiftes. Windows: installeren kører uden spørgsmål. Linux: `.AppImage` udskiftes. En `.deb`-installation opdateres med `dpkg` og beder om adgangskoden.

**Signering:** Installerne signeres, og appen installerer kun filer med en gyldig signatur. Det sikrer, at en opdatering kommer fra jer, også selv om nogen fik adgang til en release. Den offentlige nøgle ligger i `src-tauri/tauri.conf.json` (`plugins.updater.pubkey`). Den private nøgle må **aldrig** ligge i repoet: den ligger kun som GitHub-secret `TAURI_SIGNING_PRIVATE_KEY` (og evt. `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, hvis nøglen har en adgangskode) under *Settings → Secrets and variables → Actions*. Uden secret'en fejler buildet.

Gem en sikkerhedskopi af den private nøgle (fx i en password manager). Mistes den, kan allerede installerede apps ikke opdatere sig selv. Så skal der laves en ny nøgle (`npx tauri signer generate -w ~/.tauri/runner-watchdog.key`), den nye offentlige nøgle skal i `tauri.conf.json`, og alle skal installere den nye version manuelt én gang.

## Installation

Hent installeren til dit system under [Releases](https://github.com/MarginalDK/GitHub-Runner-Watchdog/releases/latest). Senere versioner kan installeres direkte fra appen.

**macOS:** Åbn `.dmg`-filen og træk appen til *Programmer*. Appen er ikke signeret, så første gang skal du højreklikke på den og vælge *Åbn*. Alternativt:
`xattr -dr com.apple.quarantine "/Applications/Runner Watchdog.app"`

**Windows:** Kør `…-setup.exe`. SmartScreen advarer, fordi appen ikke er signeret: vælg *Flere oplysninger → Kør alligevel*.

"Start ved login" slås automatisk til første gang appen startes. Det kan ændres under Indstillinger.

## GitHub API (valgfrit)

Opret et **fine-grained personal access token** på GitHub → Settings → Developer settings:

- **Organisations-runner:** *Organization permissions → Self-hosted runners: Read-only*
- **Repository-runner:** *Repository permissions → Administration: Read-only*

Indsæt tokenet under Indstillinger → GitHub API, tryk **Test** og derefter **Gem token**. Tokenet gemmes i macOS Nøglering / Windows Credential Manager, aldrig i en fil.

## Filer

| | macOS | Windows |
|---|---|---|
| Indstillinger | `~/Library/Application Support/com.runner-watchdog.desktop/config.json` | `%APPDATA%\com.runner-watchdog.desktop\config.json` |
| Hændelseslog | `~/Library/Logs/com.runner-watchdog.desktop/watchdog.log` | `%LOCALAPPDATA%\com.runner-watchdog.desktop\logs\watchdog.log` |

## Projektstruktur

```
ui/                  Vinduet (HTML/CSS/JS, uden build-step)
src-tauri/src/
  monitor.rs         Watchdog-løkken: status, beslutninger, genstart
  diag.rs            Læser runnerens _diag-log og genkender beskeder
  runner.rs          .runner/.service, processer, start/stop (app og service)
  github.rs          GitHub REST API og token i nøgleringen
  tray.rs            Ikon og menu i menulinjen/systembakken
  commands.rs        Kommandoer som vinduet kalder
  updater.rs         Søger efter og installerer nye versioner
  config.rs          Indstillinger
  events.rs          Hændelseslog (vindue og fil)
```

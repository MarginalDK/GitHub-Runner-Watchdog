# Changelog

## 1.3.0 – 2026-12-16

### Nyt
- **Opdateringer i appen.** Appen søger selv efter en ny version under GitHub Releases (30 sekunder efter start og derefter ca. hver 6. time). Findes der en, vises en popup med ændringerne, og den installeres med **Installér og genstart**. Er vinduet lukket, kommer der en notifikation, og tray-menuen viser *Installér version …*.
- Mens et job kører, kan opdateringen ikke installeres. Kører appen selv runneren, stoppes den pænt lige før installationen og startes igen af den nye version. En service røres ikke.
- Opdateringerne er signerede, og appen installerer kun filer med en gyldig signatur.
- Ny sektion **Opdateringer** under Indstillinger: søg nu, eller slå det automatiske tjek fra.

### Ændret
- Test og build kører nu på GitHub's egne runnere (`windows-latest`, `macos-latest` og `ubuntu-24.04`) i stedet for self-hosted runnere, da repoet bliver public. Linux-pakken virker på Ubuntu 24.04 og nyere.
- Releasen får teksten fra changeloggen og indeholder `latest.json` og macOS-opdateringen (`.app.tar.gz`).
- Workflowet har kun læseadgang til repoet. Kun jobbet, der udgiver releasen, har skriveadgang.
- `npm run build` signerer installerne og kræver derfor den private nøgle. Brug `npm run build:unsigned` til lokale builds.

### Rettet
- Linux-pakkerne (`.deb` og `.AppImage`) kom ikke med i releasen, fordi de lå i undermapper i build-artefaktet.

> Version 1.2.0 og ældre har ikke opdateringsfunktionen. Installér 1.3.0 manuelt én gang. Derefter opdaterer appen sig selv.

## 1.2.0 – 2026-12-15

### Nyt
- **Runnere i WSL.** Windows-versionen kan nu overvåge en runner, der ligger i Ubuntu (eller en anden distribution) under WSL. Vælg mappen som `\\wsl.localhost\Ubuntu\home\<bruger>\actions-runner`. Appen finder, starter, stopper og genstarter runneren gennem `wsl.exe`, også en systemd-service (`wsl.exe -u root systemctl`, ingen adgangskode). WSL holdes i gang, så længe runneren overvåges, og efter en genstart af Windows starter appen både WSL og runneren.
- Skriver man en Linux-sti (`/home/…`) i Windows-versionen, forklarer appen, hvordan stien skal skrives.
- **Automatisk release fra main.** Når versionen er hævet (`npm run set-version`) og test og build lykkes på alle platforme, opretter workflowet selv tagget og releasen. Før skete det kun, når et tag blev pushet, og ellers blev "Udgiv release" altid sprunget over.
- Ubuntu/Linux bygges nu på jeres egen runner (`self-hosted, Linux, X64` i runner-gruppen `Default`) i stedet for GitHub's `ubuntu-22.04`. Linux-pakkerne installeres kun, hvis de mangler og `sudo` virker uden adgangskode. Ellers fejler jobbet med den kommando, der skal køres på maskinen.

### Rettet
- Watchdog'en griber ikke længere ind, hvis den ikke kan se, om runneren kører (fx når WSL ikke svarer). Før kunne den starte en ekstra runner.
- En genstart starter ikke en ny runner, hvis den gamle ikke kunne stoppes.

### Tests
- Nye tests af WSL-understøttelsen: fortolkning af `\\wsl.localhost\…`- og `\\wsl$\…`-stier, kommandolinjerne til `wsl.exe`, wsl.exe's UTF-16-beskeder, genkendelse af Linux-runneren og systemd-servicen i WSL, og at watchdog'en ikke griber ind uden at kunne se processerne.
- Scriptet, der kører inde i WSL, testes på rigtig Linux (i CI på Linux-runneren): det finder kun processer fra runner-mappen (ikke fra `actions-runner-2`), følger en symlinket mappe og en runner, der har opdateret sig selv, og stopper runneren og dens `run.sh` uden at røre andre processer.

## 1.1.0 – 2026-12-10

### Nyt
- **Ubuntu/Linux-version.** Appen bygges nu også til Ubuntu (x64) som `.deb` og `.AppImage` på GitHub's `ubuntu-22.04`-runner og kommer med i releasen.
- Runnere installeret som systemd-service (`sudo ./svc.sh install`) genkendes og kan genstartes via `systemctl` (kræver polkit eller sudo uden adgangskode, ellers anbefales App-styret).
- GitHub-token gemmes i systemets nøglering på Linux (GNOME Keyring/KWallet).
- Runner-mappen findes automatisk også i `/opt/actions-runner*` på Linux.
- Vejledningen i appen viser `sudo ./svc.sh …` på Linux.

### Tests
- 38 nye tests, der køres ved hvert push på Windows, macOS og Ubuntu. De dækker især watchdog'ens beslutninger: hvornår runneren startes eller genstartes, og at et kørende job aldrig afbrydes. Desuden indstillinger, runner-mappen og runnerens log.
- Watchdog'ens beslutningslogik er flyttet ud i en ren funktion, så den kan testes. Appens opførsel er uændret.

### Rettet
- Windows: en runner i `C:\actions-runner-2` blev regnet som en del af `C:\actions-runner`, så to runnere på samme maskine kunne få deres processer forvekslet.

## 1.0.1

- Bygges på egne runnere, og release udgives automatisk ved nyt tag.
- Windows-build bruger cmd i stedet for PowerShell, og der tjekkes for Microsoft C++ Build Tools.

## 1.0.0

- Første version.

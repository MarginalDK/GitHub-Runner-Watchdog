# Changelog

## Ikke udgivet

- Ubuntu/Linux bygges nu på jeres egen runner (`self-hosted, Linux, X64` i runner-gruppen `Default`) i stedet for GitHub's `ubuntu-22.04`. Linux-pakkerne installeres kun, hvis de mangler og `sudo` virker uden adgangskode. Ellers fejler jobbet med den kommando, der skal køres på maskinen.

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

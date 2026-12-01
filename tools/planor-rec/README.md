# planor-rec — desktop recorder and frame-exact visual verifier

`planor-rec` captures every monitor of a Windows 11 desktop with DXGI desktop duplication on the shared `QueryPerformanceCounter` (QPC µs) clock, verifies compositions live on the GPU (`verify`) or against scenario visual contracts (`watch`), records/dumps rolling clips (`record`, `ring`, `dump`), and joins all streams into a single SQLite database (`rundb`). It never calls an LLM.

- Crate: `tools/planor-rec` (workspace member of the Planor repo). Binary: `planor-rec`.
- Windows 11, physical pixels, per-monitor DPI aware.
- FFmpeg is used only by `record`/`ring` video encoding; found via `PLANOR_FFMPEG`, `PATH`, or Winget Gyan builds.
- Everyday binary copy: `tools/planor-rec-bin/planor-rec.exe` (updated by `scripts/rebuild-daemon.ps1`).

## Build and test

```powershell
cargo build --release -p planor-rec
cargo test  --release -p planor-rec
```

## Subcommands

```text
planor-rec verify      --out <dir> [--seconds 15] [--windows 3] [--planor <exe>] [--drive] [--privileged] [--inject <fault>]
planor-rec watch       --out <dir> [--pipe <name>] [--planor <exe>] [--max-seconds 600]
planor-rec rundb       <dir> [--obs <obs.jsonl>] [--correlate] [--window-ms 50]
planor-rec record      --out <dir> [--mic] [--monitors all|N] [--fps N] [--preset ultrafast] [--lossless] [--pipe <name>] [--no-hotkeys]
planor-rec ring        [--seconds 10] [--fps N] [--monitors all|N] [--pipe ring] [--source dxgi|synthetic]
planor-rec dump        --out <dir> [--reason <text>] [--pipe ring]
planor-rec ring-status [--pipe ring]
planor-rec mark        [--pipe <name>] [text]
planor-rec stop        [--pipe <name>]
planor-rec prune       <dir-of-recordings> --keep N [--dry-run]
```

## Architecture & design notes

See [docs/VISUAL_VERIFICATION_PLAN.md](../../docs/VISUAL_VERIFICATION_PLAN.md) and [docs/FEASIBILITY.md](../../docs/FEASIBILITY.md) for the GPU compute classifier (`verify`), live scenario contract checker (`watch`), P6 exact border verification, P10 environment guards, `obs.jsonl` stream format, and `run.db` schema.

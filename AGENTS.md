# Planor Agent Contract

Read `CLAUDE.md` and `docs/LLM_DIAGNOSTICS_GUIDE.md` before changing code.

## Non-Negotiable Architecture Rules

1. **Two languages only**:
   - **App**: Rust (`src/`, `tools/planor-rec/`).
   - **Scripting**: Node.js native TypeScript (`.mts`, executed directly by Node without compiling: `node scripts/planor.mts <cmd>`).
   - **Never add `.ps1`, `.bat`, `.cmd`, `.py`, or `npm`/`node_modules` scripts.** Extend `scripts/planor.mts` / `scripts/lib/*.mts` using Node built-ins only (`node:sqlite`, `node:fs`, `node:path`, `node:child_process`).
2. **Single SQLite database (`planor.db`)**:
   - All settings, rules, recovery, OS backups, sessions, screen topology (`screens`), observed windows (`windows_seen`), panics/errors (`exceptions`), traces, spans, marks, counters, render/video frames, Win+W notes, 2-minute continuous-trace incidents, and gestures belong in `planor.db` (`docs/DB_SCHEMA.sql`).
   - Do not introduce new loose runtime files (`.toml`, `.json`, `.log`, bundle directories).
3. **Use premade queries & digests**:
   - Start triage with `node scripts/planor.mts doctor` or `node scripts/planor.mts q <preset>` (or `target\release\planor.exe db q <preset>`).
   - Never dump raw logs or entire tables into context.
4. **Build, test, journal & pre-commit**:
   - Run `node scripts/planor.mts journal show` on resume and `journal log` per batch.
   - Always test through `node scripts/planor.mts verify --tier unit --parallel` (rebuilds & restarts `planor.exe` first per owner rule).
   - Keep `cargo fmt --all -- --check` and `node scripts/planor.mts notes check` green before committing.

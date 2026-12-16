#!/usr/bin/env node
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  PREMADE_QUERIES,
  resolveDbPath,
  runDoctor,
  runPremadeQuery,
  runReadOnlySql,
} from "./lib/db.mts";
import { extractFrames } from "./lib/frames.mts";
import { cleanSessions, compareRuns, rebuildDaemon, runVerify } from "./lib/verify.mts";
import { desktopGuardWarning } from "./lib/desktop_guard.mts";
import { installGitHooks, journalLog, journalShow, runDigest, runNotes } from "./lib/workflow.mts";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

interface ParsedArgs {
  positionals: string[];
  flags: Map<string, string | boolean>;
}

function parseArgs(argv: string[]): ParsedArgs {
  const positionals: string[] = [];
  const flags = new Map<string, string | boolean>();
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a.startsWith("--")) {
      const eq = a.indexOf("=");
      if (eq !== -1) {
        flags.set(a.slice(2, eq), a.slice(eq + 1));
      } else {
        const key = a.slice(2);
        const next = argv[i + 1];
        if (next !== undefined && !next.startsWith("--")) {
          flags.set(key, next);
          i++;
        } else {
          flags.set(key, true);
        }
      }
    } else {
      positionals.push(a);
    }
  }
  return { positionals, flags };
}

function strFlag(flags: Map<string, string | boolean>, name: string): string | undefined {
  const v = flags.get(name);
  return typeof v === "string" ? v : undefined;
}

function boolFlag(flags: Map<string, string | boolean>, name: string): boolean {
  const v = flags.get(name);
  return v === true || v === "true" || v === "1";
}

function numFlag(flags: Map<string, string | boolean>, name: string, fallback?: number): number | undefined {
  const s = strFlag(flags, name);
  if (s === undefined) return fallback;
  const n = Number(s);
  return Number.isFinite(n) ? n : fallback;
}

function printHelp(): void {
  const presets = PREMADE_QUERIES.map((p) => `    ${p.name.padEnd(10)} ${p.description}`).join("\n");
  console.log(`Planor unified Node.js TypeScript CLI (runs directly on Node without compiling)

Usage: node scripts/planor.mts <command> [options]

Build & Test:
  rebuild                                Stop daemon, build release planor.exe, restart hidden, wait ready
  verify [--tier unit|fast|live]         Rebuild daemon (owner rule) and run tests
         [--only <tok1,tok2>] [--changed] [--parallel] [--max-jobs 4] [--no-restart] [--retries 1]
  compare [runA] [runB]                  Compare two build/verify/*/results.json runs
  frames --rec <dir> [--out <dir>]       Extract every frame of a planor-rec record run as PNGs named after the action
                                         (marker) they belong to; "_dup" frames are repeats of an unchanged screen

Portable SQLite Tracing & Premade Agent Queries (reads planor.db directly via node:sqlite):
  doctor [--db <path>]                   One-shot health check: DB integrity, daemon, screens, crashes, stalls, spans
  q <preset> [--db <path>] [--incident <id>] [--limit 50]
${presets}
  sql "<SELECT ...>" [--db <path>] [--limit 100]
  digest [--db [path]] [--verify <dir>] [--perf <file>] [--log <file>] [--max 60]

Workflow & Maintenance:
  journal show [--limit 8]               Inspect AI work journal (build/ai-journal/CURRENT.md)
  journal log --step <s> --status <working|done|blocked|handoff> [--agent pi] [--details ...] [--verified ...] [--next ...]
  notes check                            Verify SQLite note schema and absence of the old JSON tracker
  desktop-guard                          Warn if a unit test may create or show a real desktop window
  clean [--keep-verify 3] [--dry-run] [--include-target]
  hooks install                          Install .git/hooks/pre-commit (enforces fmt, Rust/Node policy, tests, notes)
`);
}

async function main(): Promise<void> {
  const { positionals, flags } = parseArgs(process.argv.slice(2));
  const cmd = positionals[0] ?? "help";

  if (cmd === "help" || cmd === "--help" || cmd === "-h" || boolFlag(flags, "help")) {
    printHelp();
    return;
  }

  switch (cmd) {
    case "rebuild": {
      rebuildDaemon(ROOT);
      return;
    }
    case "verify": {
      const report = await runVerify(ROOT, {
        tier: strFlag(flags, "tier") ?? "unit",
        only: strFlag(flags, "only"),
        changed: boolFlag(flags, "changed"),
        parallel: boolFlag(flags, "parallel"),
        noRestart: boolFlag(flags, "no-restart"),
        retries: numFlag(flags, "retries", 1),
        maxJobs: numFlag(flags, "max-jobs", 4),
      });
      if (report.failed > 0) process.exitCode = 1;
      return;
    }
    case "frames": {
      const rec = strFlag(flags, "rec");
      if (!rec) throw new Error("Usage: node scripts/planor.mts frames --rec <planor-rec record dir> [--out <dir>]");
      console.log(extractFrames({ rec, out: strFlag(flags, "out"), monitor: numFlag(flags, "monitor", 0) }));
      return;
    }
    case "compare": {
      console.log(compareRuns(ROOT, positionals[1], positionals[2]));
      return;
    }
    case "doctor": {
      const dbPath = resolveDbPath(ROOT, strFlag(flags, "db"));
      console.log(JSON.stringify(runDoctor(ROOT, dbPath), null, 2));
      return;
    }
    case "q": {
      const preset = positionals[1] ?? "list";
      const dbPath = resolveDbPath(ROOT, strFlag(flags, "db"));
      const inc = numFlag(flags, "incident");
      const sessionId = numFlag(flags, "session");
      const limit = numFlag(flags, "limit", 50) ?? 50;
      const res = runPremadeQuery(ROOT, dbPath, preset, inc, limit, sessionId);
      console.log(JSON.stringify(res, null, 2));
      return;
    }
    case "sql": {
      const query = positionals[1];
      if (!query) throw new Error('Usage: node scripts/planor.mts sql "SELECT ..." [--db <path>]');
      const dbPath = resolveDbPath(ROOT, strFlag(flags, "db"));
      const limit = numFlag(flags, "limit", 100) ?? 100;
      console.log(JSON.stringify(runReadOnlySql(dbPath, query, limit), null, 2));
      return;
    }
    case "digest": {
      console.log(
        runDigest(ROOT, {
          db: strFlag(flags, "db"),
          useDb: boolFlag(flags, "db"),
          verify: strFlag(flags, "verify"),
          log: strFlag(flags, "log"),
          perf: strFlag(flags, "perf"),
          max: numFlag(flags, "max", 60),
        }),
      );
      return;
    }
    case "journal": {
      const sub = positionals[1] ?? "show";
      if (sub === "show") {
        console.log(journalShow(ROOT, numFlag(flags, "limit", 8) ?? 8));
      } else if (sub === "log") {
        const step = strFlag(flags, "step");
        if (!step) throw new Error("journal log requires --step <title>");
        console.log(
          journalLog(ROOT, {
            step,
            status: strFlag(flags, "status") ?? "working",
            agent: strFlag(flags, "agent") ?? "pi",
            details: strFlag(flags, "details"),
            next: strFlag(flags, "next"),
            verified: strFlag(flags, "verified"),
          }),
        );
      } else {
        throw new Error(`Unknown journal subcommand: ${sub}`);
      }
      return;
    }
    case "notes": {
      console.log(runNotes(ROOT, positionals[1] ?? "check"));
      return;
    }
    case "desktop-guard": {
      const warning = desktopGuardWarning(ROOT);
      console.log(
        warning
          ? `WARNING: ${warning}`
          : "desktop guard ok: no visible-window tests in the unit tier",
      );
      return;
    }
    case "clean": {
      console.log(
        cleanSessions(ROOT, {
          keepVerify: numFlag(flags, "keep-verify", 3) ?? 3,
          dryRun: boolFlag(flags, "dry-run"),
          includeTarget: boolFlag(flags, "include-target"),
        }),
      );
      return;
    }
    case "hooks": {
      const sub = positionals[1] ?? "install";
      if (sub !== "install") throw new Error("Usage: node scripts/planor.mts hooks install");
      console.log(installGitHooks(ROOT));
      return;
    }
    default: {
      throw new Error(`Unknown command "${cmd}". Run: node scripts/planor.mts help`);
    }
  }
}

main().catch((err: unknown) => {
  const msg = err instanceof Error ? err.message : String(err);
  console.error(`planor.mts error: ${msg}`);
  process.exit(1);
});

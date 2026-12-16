import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { formatDbDigest, resolveDbPath } from "./db.mts";

export interface JournalEntry {
  ts: string;
  branch: string;
  commit: string;
  agent: string;
  status: string;
  step: string;
  details?: string;
  next?: string;
  verified?: string;
  files?: string[];
}

function gitText(root: string, args: string[], fallback = "unknown"): string {
  try {
    return execFileSync("git", args, {
      cwd: root,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim() || fallback;
  } catch {
    return fallback;
  }
}

export function journalShow(root: string, limit = 8): string {
  const dir = path.join(root, "build", "ai-journal");
  const jsonl = path.join(dir, "journal.jsonl");
  const branch = gitText(root, ["rev-parse", "--abbrev-ref", "HEAD"]);
  const commit = gitText(root, ["rev-parse", "--short", "HEAD"]);
  if (!fs.existsSync(jsonl)) {
    return `== AI Journal (empty; branch ${branch}@${commit}) ==`;
  }
  const raw = fs.readFileSync(jsonl, "utf8").split(/\r?\n/).filter(Boolean);
  const entries: JournalEntry[] = [];
  for (const line of raw) {
    try {
      entries.push(JSON.parse(line) as JournalEntry);
    } catch {
      // skip malformed historical lines
    }
  }
  const tail = entries.slice(-limit).reverse();
  const out: string[] = [];
  out.push(`== AI Journal (showing last ${tail.length} of ${entries.length}; branch ${branch}@${commit}) ==`);
  for (let i = 0; i < tail.length; i++) {
    const e = tail[i];
    if (i === 0) {
      out.push(`ACTIVE [${e.status}] (${e.agent}) ${e.step}`);
      if (e.details) out.push(`  details : ${e.details}`);
      if (e.verified) out.push(`  verified: ${e.verified}`);
      if (e.next) out.push(`  next    : ${e.next}`);
      if (tail.length > 1) out.push("-- previous --");
    } else {
      const ver = e.verified ? ` | ${e.verified}` : "";
      out.push(`  ${e.ts} [${e.status}] (${e.agent}) ${e.step}${ver}`);
    }
  }
  out.push(`Journal: ${path.join(dir, "CURRENT.md")}`);
  return out.join("\n");
}

export function journalLog(
  root: string,
  opts: {
    step: string;
    status: string;
    agent: string;
    details?: string;
    next?: string;
    verified?: string;
  },
): string {
  const dir = path.join(root, "build", "ai-journal");
  fs.mkdirSync(dir, { recursive: true });
  const jsonl = path.join(dir, "journal.jsonl");
  const md = path.join(dir, "CURRENT.md");

  const entry: JournalEntry = {
    ts: new Date().toISOString(),
    branch: gitText(root, ["rev-parse", "--abbrev-ref", "HEAD"]),
    commit: gitText(root, ["rev-parse", "--short", "HEAD"]),
    agent: opts.agent,
    status: opts.status,
    step: opts.step,
    details: opts.details,
    next: opts.next,
    verified: opts.verified,
  };
  fs.appendFileSync(jsonl, `${JSON.stringify(entry)}\n`, "utf8");

  const summary = journalShow(root, 12);
  fs.writeFileSync(md, `# Planor AI Work Journal\n\n\`\`\`text\n${summary}\n\`\`\`\n`, "utf8");
  return `Logged [${entry.status}] (${entry.agent}) ${entry.step}`;
}

// Keep the old command as a pre-commit compatibility check. Local Win+W reports live
// only in SQLite; GitHub issues track engineering work. No JSON mirror is recreated.
export function runNotes(root: string, action: string): string {
  if (action !== "check") {
    throw new Error("JSON note tracking is retired. Use Win+W for local reports or a GitHub issue for engineering work.");
  }
  for (const name of ["notes.json", "NOTES_OPEN.md"]) {
    if (fs.existsSync(path.join(root, "docs", name))) {
      throw new Error(`Legacy tracker docs/${name} still exists; Win+W reports belong only in planor.db`);
    }
  }
  const schema = fs.readFileSync(path.join(root, "docs", "DB_SCHEMA.sql"), "utf8");
  for (const table of ["notes", "incidents"]) {
    if (!new RegExp(`CREATE TABLE IF NOT EXISTS ${table}\\s*\\(`, "i").test(schema)) {
      throw new Error(`Missing SQLite ${table} table in docs/DB_SCHEMA.sql`);
    }
  }
  return "notes ok: Win+W reports use planor.db; no JSON tracker";
}

export function runDigest(
  root: string,
  opts: { db?: string; useDb?: boolean; verify?: string; log?: string; perf?: string; max?: number },
): string {
  const max = Math.max(5, opts.max ?? 60);

  if (opts.useDb || opts.db) {
    const dbPath = resolveDbPath(root, opts.db);
    return formatDbDigest(root, dbPath).slice(0, max).join("\n");
  }

  if (opts.log) {
    if (!fs.existsSync(opts.log)) throw new Error(`Log not found: ${opts.log}`);
    const lines: string[] = fs.readFileSync(opts.log, "utf8").split(/\r?\n/);
    const hits = lines.filter((l: string) => /FAILED|panicked at|assertion|error\[|ERROR/i.test(l));
    const out = hits.length > 0 ? hits.slice(0, max) : lines.slice(-Math.min(max, 30));
    return out.join("\n");
  }

  if (opts.perf) {
    const perfPath =
      opts.perf === "latest" ? path.join(root, "build", "verify", "latest-perf.json") : opts.perf;
    if (!fs.existsSync(perfPath)) throw new Error(`Perf JSON not found: ${perfPath}`);
    const p = JSON.parse(fs.readFileSync(perfPath, "utf8")) as Record<string, unknown>;
    const budgets = (p.budgets ?? {}) as Record<string, unknown>;
    const proc = (p.process ?? {}) as Record<string, unknown>;
    const spans = Array.isArray(p.spans) ? (p.spans as Record<string, unknown>[]) : [];
    const lines = [
      `perf: ${perfPath} (pid=${proc.pid ?? "?"} stalls=${p.stalls ?? 0})`,
      `budgets: all_pass=${budgets.all_pass} startup=${budgets.startup_first_place_ms}ms render_p99=${budgets.render_scene_warm_p99_ms}ms gesture_p99=${budgets.gesture_to_place_p99_ms}ms`,
    ];
    for (const sp of [...spans].sort((a, b) => Number(b.p99_us ?? 0) - Number(a.p99_us ?? 0)).slice(0, 8)) {
      lines.push(
        `  span ${sp.name} n=${sp.count} p50=${(Number(sp.p50_us ?? 0) / 1000).toFixed(2)}ms p99=${(Number(sp.p99_us ?? 0) / 1000).toFixed(2)}ms max=${(Number(sp.max_us ?? 0) / 1000).toFixed(2)}ms`,
      );
    }
    return lines.slice(0, max).join("\n");
  }

  if (opts.verify) {
    const vf = fs.statSync(opts.verify).isDirectory()
      ? path.join(opts.verify, "results.md")
      : opts.verify;
    if (!fs.existsSync(vf)) throw new Error(`Verify report not found: ${vf}`);
    return fs.readFileSync(vf, "utf8").split(/\r?\n/).slice(0, max).join("\n");
  }

  const latestMd = path.join(root, "build", "verify", "latest.md");
  if (fs.existsSync(latestMd)) {
    return fs.readFileSync(latestMd, "utf8").split(/\r?\n/).slice(0, max).join("\n");
  }
  const dbPath = resolveDbPath(root);
  return formatDbDigest(root, dbPath).slice(0, max).join("\n");
}

export function installGitHooks(root: string): string {
  const hooksDir = path.join(root, ".git", "hooks");
  fs.mkdirSync(hooksDir, { recursive: true });
  const preCommit = path.join(hooksDir, "pre-commit");
  const script = `#!/bin/sh
set -e

echo "[pre-commit] checking formatting (cargo fmt --all -- --check)..."
if ! cargo fmt --all -- --check >/dev/null 2>&1; then
  echo "[pre-commit] ERROR: code is not rustfmt-formatted. Run: cargo fmt --all"
  exit 1
fi

echo "[pre-commit] checking scripting language policy (Node.js TypeScript only, no new .ps1)..."
STAGED_PS1=$(git diff --cached --name-only --diff-filter=AM | grep -E '\\.ps1$' || true)
if [ -n "$STAGED_PS1" ]; then
  echo "[pre-commit] ERROR: PowerShell scripts are retired. Add Node.js TypeScript under scripts/ instead:"
  echo "$STAGED_PS1"
  exit 1
fi

echo "[pre-commit] checking for println! in daemon/runtime modules..."
for f in src/backend.rs src/daemon.rs src/render.rs src/win32.rs src/perf.rs src/watchdog.rs src/tray.rs src/db.rs src/recorder.rs; do
  if [ -f "$f" ]; then
    if awk '/#\\[cfg\\(test\\)\\]/{exit} /(^|[^a-zA-Z0-9_])println!/{print FILENAME ":" NR ": " $0; found=1} END{if(found) exit 1}' "$f"; then
      :
    else
      echo "[pre-commit] ERROR: println! outside tests in $f (use diag::trace)"
      exit 1
    fi
  fi
done

# The unit tier must not create, show or focus real desktop windows.
export PLANOR_UNIT_NO_DESKTOP=1
echo "[pre-commit] checking for visible-window tests in the unit tier..."
node scripts/planor.mts desktop-guard

echo "[pre-commit] running core, property & simulated daemon unit tests..."
PLANOR_UNIT_NO_DESKTOP=1 cargo test --test core --quiet
PLANOR_UNIT_NO_DESKTOP=1 cargo test --test prop_core --quiet
PLANOR_UNIT_NO_DESKTOP=1 cargo test --test anim --quiet
PLANOR_UNIT_NO_DESKTOP=1 cargo test --bin planor sim_tests --quiet

echo "[pre-commit] running Node script tests (node --test scripts/lib/workflow.test.mts)..."
node --test --test-reporter=dot scripts/lib/workflow.test.mts

echo "[pre-commit] checking local SQLite notes and no JSON tracker..."
node scripts/planor.mts notes check
`;
  fs.writeFileSync(preCommit, script, { encoding: "utf8", mode: 0o755 });
  return `Installed pre-commit hook at ${preCommit}`;
}

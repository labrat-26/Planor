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

export interface TrackedNote {
  id: string;
  time_utc: string;
  text: string;
  status: string;
  test?: string;
  commit?: string;
  note?: string;
}

export interface NotesDoc {
  notes: TrackedNote[];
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

function buildNotesMarkdown(doc: NotesDoc): string {
  const open = doc.notes.filter((n) => n.status !== "fixed");
  const fixed = doc.notes.filter((n) => n.status === "fixed");
  const esc = (s: string): string => s.replace(/\|/g, "/");
  const lines: string[] = [
    "# Open Win+W notes",
    "",
    "Generated from [notes.json](notes.json) via `node scripts/planor.mts notes generate`. Live Win+W notes and 2-minute evidence windows live in `planor.db` (`notes` + `incidents` tables).",
    "",
    "| ID | Time (UTC) | Note | State |",
    "|---|---|---|---|",
  ];
  for (const n of open) {
    let state = n.note ? `${n.status}: ${n.note}` : n.status;
    if (n.test) state += ` (\`${n.test}\`)`;
    lines.push(`| ${n.id} | ${n.time_utc} | ${esc(n.text)} | ${esc(state)} |`);
  }
  lines.push("", "## Fixed (guarded by regression tests)", "", "| ID | Time (UTC) | Note | Test / Commit |", "|---|---|---|---|");
  for (const n of fixed) {
    const proof = n.commit ? `\`${n.test ?? ""}\` (${n.commit})` : `\`${n.test ?? ""}\``;
    lines.push(`| ${n.id} | ${n.time_utc} | ${esc(n.text)} | ${proof} |`);
  }
  return `${lines.join("\n")}\n`;
}

export function runNotes(
  root: string,
  action: string,
  opts: { id?: string; time?: string; text?: string; test?: string; commit?: string; note?: string },
): string {
  const jsonPath = path.join(root, "docs", "notes.json");
  const mdPath = path.join(root, "docs", "NOTES_OPEN.md");
  if (!fs.existsSync(jsonPath)) {
    throw new Error(`Missing ${jsonPath}`);
  }
  const doc = JSON.parse(fs.readFileSync(jsonPath, "utf8")) as NotesDoc;

  if (action === "add") {
    if (!opts.text) throw new Error("notes add requires --text <text>");
    let maxNum = 0;
    for (const n of doc.notes) {
      const m = /^N-(\d+)$/.exec(n.id);
      if (m) maxNum = Math.max(maxNum, Number(m[1]));
    }
    const id = opts.id || `N-${String(maxNum + 1).padStart(3, "0")}`;
    const nowUtc = new Date().toISOString().slice(11, 19);
    doc.notes.push({
      id,
      time_utc: opts.time || nowUtc,
      text: opts.text,
      status: "open",
      note: opts.note || "",
    });
    fs.writeFileSync(jsonPath, `${JSON.stringify(doc, null, 2)}\n`, "utf8");
    fs.writeFileSync(mdPath, buildNotesMarkdown(doc), "utf8");
    return `Added ${id} and regenerated docs/NOTES_OPEN.md`;
  }

  if (action === "close") {
    if (!opts.id || !opts.test) throw new Error("notes close requires --id <N-xxx> --test <file::fn>");
    const target = doc.notes.find((n) => n.id === opts.id);
    if (!target) throw new Error(`Note ${opts.id} not found`);
    target.status = "fixed";
    target.test = opts.test;
    if (opts.commit) target.commit = opts.commit;
    if (opts.note) target.note = opts.note;
    fs.writeFileSync(jsonPath, `${JSON.stringify(doc, null, 2)}\n`, "utf8");
    fs.writeFileSync(mdPath, buildNotesMarkdown(doc), "utf8");
    return `Closed ${opts.id} and regenerated docs/NOTES_OPEN.md`;
  }

  if (action === "generate") {
    fs.writeFileSync(mdPath, buildNotesMarkdown(doc), "utf8");
    return `Generated docs/NOTES_OPEN.md (${doc.notes.length} notes)`;
  }

  // Default: check
  const expected = buildNotesMarkdown(doc).replace(/\r\n/g, "\n").trim();
  const actual = fs.existsSync(mdPath)
    ? fs.readFileSync(mdPath, "utf8").replace(/\r\n/g, "\n").trim()
    : "";
  if (expected !== actual) {
    throw new Error(
      "docs/NOTES_OPEN.md is out of date with docs/notes.json. Run: node scripts/planor.mts notes generate",
    );
  }
  const missingTests: string[] = [];
  for (const n of doc.notes) {
    if (n.status !== "fixed") continue;
    if (!n.test) {
      missingTests.push(`${n.id}: fixed note missing test reference`);
      continue;
    }
    const [filePart, fnPart] = n.test.split("::");
    const fullPath = path.join(root, filePart);
    if (!fs.existsSync(fullPath)) {
      missingTests.push(`${n.id}: missing test file ${filePart}`);
      continue;
    }
    if (fnPart) {
      const content = fs.readFileSync(fullPath, "utf8");
      if (!content.includes(fnPart)) {
        missingTests.push(`${n.id}: test symbol ${fnPart} not found in ${filePart}`);
      }
    }
  }
  if (missingTests.length > 0) {
    throw new Error(`notes check failed:\n  ${missingTests.join("\n  ")}`);
  }
  return `notes ok: ${doc.notes.length} tracked note(s), all fixed notes linked to valid regression tests`;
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

echo "[pre-commit] running core, property & simulated daemon unit tests..."
cargo test --test core --quiet
cargo test --test prop_core --quiet
cargo test --test anim --quiet
cargo test --bin planor sim_tests --quiet

echo "[pre-commit] checking tracked notes (docs/notes.json <-> docs/NOTES_OPEN.md)..."
node scripts/planor.mts notes check
`;
  fs.writeFileSync(preCommit, script, { encoding: "utf8", mode: 0o755 });
  return `Installed pre-commit hook at ${preCommit}`;
}

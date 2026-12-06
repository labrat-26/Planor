import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync, spawn, spawnSync } from "node:child_process";

export interface RebuildResult {
  pid: number;
  buildSec: number;
  monitors: number;
  tiles: number;
}

export interface VerifyTestResult {
  name: string;
  tier: string;
  status: "PASS" | "FAIL";
  duration_ms: number;
  runs: number;
  log: string;
}

export interface VerifyRunReport {
  timestamp: string;
  commit: string;
  tier: string;
  passed: number;
  failed: number;
  duration_ms: number;
  tests: VerifyTestResult[];
}

interface TestMapRule {
  pattern: string;
  unit?: string[];
  live?: string[];
}

interface TestMapDoc {
  rules: TestMapRule[];
}

interface UnitSpec {
  name: string;
  args: string[];
}

const ALL_UNIT_SPECS: UnitSpec[] = [
  { name: "--lib planor", args: ["test", "--lib"] },
  { name: "--test core", args: ["test", "--test", "core"] },
  { name: "--test prop_core", args: ["test", "--test", "prop_core"] },
  { name: "--bin planor (other)", args: ["test", "--bin", "planor", "--", "--skip", "sim_tests"] },
  { name: "--bin planor (sim_tests)", args: ["test", "--bin", "planor", "sim_tests"] },
  { name: "-p planor-rec", args: ["test", "-p", "planor-rec"] },
];

const FAST_LIVE_TESTS = [
  "live::state_json_matches_real_windows",
  "live::stop_restores_exact_rect",
  "live::perf_spans_and_budgets",
  "scn_focus::focus_walk_right_then_left_n3",
];

function sleepMs(ms: number): void {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function nowStamp(): string {
  const d = new Date();
  const pad = (n: number): string => String(n).padStart(2, "0");
  return `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}`;
}

function listPlanorPids(): number[] {
  const res = spawnSync("tasklist", ["/FI", "IMAGENAME eq planor.exe", "/FO", "CSV", "/NH"], {
    encoding: "utf8",
    windowsHide: true,
  });
  const out = res.stdout ?? "";
  const pids: number[] = [];
  for (const line of out.split(/\r?\n/)) {
    const m = /^"planor\.exe","(\d+)"/i.exec(line.trim());
    if (m) pids.push(Number(m[1]));
  }
  return pids;
}

function killPids(pids: number[]): void {
  for (const pid of pids) {
    spawnSync("taskkill", ["/PID", String(pid), "/F"], { windowsHide: true, stdio: "ignore" });
  }
}

export function rebuildDaemon(root: string): RebuildResult {
  const release = path.join(root, "target", "release", "planor.exe");

  // Compile-check first so a build error never leaves the user without a running daemon.
  const chk = spawnSync("cargo", ["check", "--release", "--bin", "planor"], {
    cwd: root,
    stdio: "inherit",
    windowsHide: true,
  });
  if (chk.status !== 0) {
    throw new Error("cargo check failed; the running daemon was left alone");
  }

  const existing = listPlanorPids();
  if (existing.length > 0) {
    console.log(`Stopping existing planor.exe pid(s): ${existing.join(", ")}`);
    if (fs.existsSync(release)) {
      spawnSync(release, ["stop"], { cwd: root, windowsHide: true, stdio: "ignore" });
    }
    const deadline = Date.now() + 6000;
    while (Date.now() < deadline && listPlanorPids().length > 0) {
      sleepMs(100);
    }
    const stuck = listPlanorPids();
    if (stuck.length > 0) {
      console.log(`Forcing remaining planor.exe exit: ${stuck.join(", ")}`);
      killPids(stuck);
      sleepMs(300);
    }
  }

  console.log("Building release target\\release\\planor.exe...");
  const t0 = Date.now();
  const bld = spawnSync("cargo", ["build", "--release", "--bin", "planor"], {
    cwd: root,
    stdio: "inherit",
    windowsHide: true,
  });
  if (bld.status !== 0) {
    throw new Error("cargo build --release --bin planor failed");
  }
  const buildSec = (Date.now() - t0) / 1000;

  console.log("Starting updated daemon...");
  const child = spawn(release, ["start"], {
    cwd: root,
    detached: true,
    windowsHide: true,
    stdio: "ignore",
  });
  child.unref();

  const deadline = Date.now() + 8000;
  let state: { pid?: number; monitors?: unknown[]; tiles?: unknown[]; schema_version?: number } | null = null;
  while (Date.now() < deadline) {
    try {
      const raw = execFileSync(release, ["state", "--json"], {
        cwd: root,
        encoding: "utf8",
        timeout: 1500,
        windowsHide: true,
        stdio: ["ignore", "pipe", "ignore"],
      });
      const parsed = JSON.parse(raw) as {
        pid?: number;
        monitors?: unknown[];
        tiles?: unknown[];
        schema_version?: number;
      };
      if ((parsed.schema_version ?? 0) >= 1) {
        state = parsed;
        break;
      }
    } catch {
      // retry until daemon pipe opens
    }
    sleepMs(100);
  }
  if (!state) {
    throw new Error("updated daemon did not answer state --json within 8s");
  }

  const pid = Number(state.pid ?? listPlanorPids()[0] ?? 0);
  const monitors = Array.isArray(state.monitors) ? state.monitors.length : 0;
  const tiles = Array.isArray(state.tiles) ? state.tiles.length : 0;
  console.log(
    `Ready: pid=${pid} build=${buildSec.toFixed(2)}s monitors=${monitors} tiles=${tiles}`,
  );
  return { pid, buildSec, monitors, tiles };
}

function runCargoAsync(
  root: string,
  args: string[],
  logPath: string,
  extraEnv?: Record<string, string>,
): Promise<{ ok: boolean; durationMs: number }> {
  return new Promise((resolve) => {
    const t0 = Date.now();
    const outStream = fs.createWriteStream(logPath, { encoding: "utf8" });
    const child = spawn("cargo", args, {
      cwd: root,
      windowsHide: true,
      env: { ...process.env, ...(extraEnv ?? {}) },
      stdio: ["ignore", "pipe", "pipe"],
    });
    child.stdout?.pipe(outStream);
    child.stderr?.pipe(outStream);
    child.on("close", (code) => {
      outStream.end(() => {
        resolve({ ok: code === 0, durationMs: Date.now() - t0 });
      });
    });
  });
}

function selectChangedTests(root: string): { unit: Set<string>; live: Set<string> } {
  const unit = new Set<string>();
  const live = new Set<string>();
  const mapPath = path.join(root, "scripts", "test-map.json");
  if (!fs.existsSync(mapPath)) return { unit, live };
  const doc = JSON.parse(fs.readFileSync(mapPath, "utf8")) as TestMapDoc;
  let files: string[] = [];
  try {
    const out = execFileSync("git", ["status", "--porcelain"], {
      cwd: root,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    });
    files = out
      .split(/\r?\n/)
      .filter(Boolean)
      .map((l) => l.slice(3).trim().replace(/\\/g, "/"));
  } catch {
    return { unit, live };
  }
  for (const f of files) {
    for (const rule of doc.rules) {
      if (new RegExp(rule.pattern).test(f)) {
        for (const u of rule.unit ?? []) unit.add(u);
        for (const lv of rule.live ?? []) live.add(lv);
      }
    }
  }
  return { unit, live };
}

export async function runVerify(
  root: string,
  opts: {
    tier: string;
    only?: string;
    changed?: boolean;
    parallel?: boolean;
    noRestart?: boolean;
    retries?: number;
    maxJobs?: number;
  },
): Promise<VerifyRunReport> {
  const runStart = Date.now();
  const stamp = nowStamp();
  const outDir = path.join(root, "build", "verify", stamp);
  fs.mkdirSync(outDir, { recursive: true });

  if (!opts.noRestart) {
    console.log("== rebuilding and restarting planor.exe (owner rule; --no-restart to skip)");
    rebuildDaemon(root);
  }

  const onlyTokens = (opts.only ?? "")
    .split(",")
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
  const changedSet = opts.changed ? selectChangedTests(root) : null;

  let unitSpecs = [...ALL_UNIT_SPECS];
  if (changedSet && changedSet.unit.size > 0) {
    unitSpecs = unitSpecs.filter((u) => changedSet.unit.has(u.name));
  }
  if (onlyTokens.length > 0 && opts.tier === "unit") {
    unitSpecs = unitSpecs.filter((u) =>
      onlyTokens.some((tok) => u.name.toLowerCase().includes(tok)),
    );
  }

  const results: VerifyTestResult[] = [];
  if (opts.tier !== "live") {
    console.log("== building workspace test executables");
    const pre = spawnSync("cargo", ["test", "--no-run", "--workspace"], {
      cwd: root,
      stdio: "inherit",
      windowsHide: true,
    });
    if (pre.status !== 0) {
      throw new Error("cargo test --no-run --workspace failed");
    }

    const concurrency = opts.parallel ? Math.max(1, opts.maxJobs ?? 4) : 1;
    console.log(`== unit tests (${opts.parallel ? `parallel max=${concurrency}` : "serial"})`);
    let idx = 0;
    const worker = async (): Promise<void> => {
      while (idx < unitSpecs.length) {
        const spec = unitSpecs[idx++];
        const slug = spec.name.replace(/[^a-zA-Z0-9_-]+/g, "_");
        const logPath = path.join(outDir, `unit_${slug}.log`);
        const r = await runCargoAsync(root, spec.args, logPath);
        const status = r.ok ? "PASS" : "FAIL";
        console.log(`${status.padEnd(6)} unit :: ${spec.name} (${(r.durationMs / 1000).toFixed(2)}s)`);
        results.push({
          name: `unit :: ${spec.name}`,
          tier: "unit",
          status,
          duration_ms: r.durationMs,
          runs: 1,
          log: logPath,
        });
      }
    };
    await Promise.all(Array.from({ length: Math.min(concurrency, unitSpecs.length) }, () => worker()));
  }

  if (opts.tier === "fast" || opts.tier === "live") {
    let liveList = opts.tier === "fast" ? [...FAST_LIVE_TESTS] : [];
    if (onlyTokens.length > 0) {
      liveList = onlyTokens;
    } else if (changedSet && changedSet.live.size > 0) {
      liveList = [...changedSet.live];
    }
    const maxRetries = Math.max(0, opts.retries ?? 1);
    for (const target of liveList) {
      const [filePart, fnPart] = target.includes("::")
        ? target.split("::", 2)
        : fs.existsSync(path.join(root, "tests", target + ".rs"))
          ? [target, ""]
          : ["live", target];
      const logPath = path.join(outDir, `live_${target.replace(/[^a-zA-Z0-9_-]+/g, "_")}.log`);
      let passed = false;
      let runs = 0;
      let dur = 0;
      for (let attempt = 0; attempt <= maxRetries; attempt++) {
        runs++;
        const r = await runCargoAsync(
          root,
          ["test", "--test", filePart, ...(fnPart ? [fnPart] : []), "--", "--ignored", "--test-threads=1"],
          logPath,
        );
        dur += r.durationMs;
        if (r.ok) {
          passed = true;
          break;
        }
      }
      const status = passed ? "PASS" : "FAIL";
      console.log(`${status.padEnd(6)} live :: ${target} (${(dur / 1000).toFixed(2)}s, ${runs} run(s))`);
      results.push({
        name: `live :: ${target}`,
        tier: "live",
        status,
        duration_ms: dur,
        runs,
        log: logPath,
      });
    }
  }

  let commit = "unknown";
  try {
    commit = execFileSync("git", ["rev-parse", "--short", "HEAD"], {
      cwd: root,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  } catch {
    // keep unknown
  }

  const passed = results.filter((r) => r.status === "PASS").length;
  const failed = results.filter((r) => r.status === "FAIL").length;
  const totalMs = Date.now() - runStart;
  const report: VerifyRunReport = {
    timestamp: stamp,
    commit,
    tier: opts.tier,
    passed,
    failed,
    duration_ms: totalMs,
    tests: results,
  };

  fs.writeFileSync(path.join(outDir, "results.json"), `${JSON.stringify(report, null, 2)}\n`, "utf8");
  const mdLines = [
    `# Planor Verify (${stamp}, ${commit}, tier=${opts.tier})`,
    "",
    `Summary: **${passed} pass, ${failed} fail** in ${(totalMs / 1000).toFixed(2)}s`,
    "",
    "| Test | Status | Duration | Runs |",
    "|---|---|---|---|",
    ...results.map((r) => `| ${r.name} | ${r.status} | ${(r.duration_ms / 1000).toFixed(2)}s | ${r.runs} |`),
    "",
  ];
  const mdText = mdLines.join("\n");
  fs.writeFileSync(path.join(outDir, "results.md"), mdText, "utf8");
  fs.writeFileSync(path.join(root, "build", "verify", "latest.md"), mdText, "utf8");

  console.log(
    `\n${passed} pass, ${failed} fail in ${(totalMs / 1000).toFixed(2)}s. Report: ${path.join(outDir, "results.md")}`,
  );
  return report;
}

export function compareRuns(root: string, runA?: string, runB?: string): string {
  const verifyDir = path.join(root, "build", "verify");
  const findJson = (p?: string): string => {
    if (!p) return "";
    return fs.statSync(p).isDirectory() ? path.join(p, "results.json") : p;
  };
  let fileA = findJson(runA);
  let fileB = findJson(runB);
  if (!fileA || !fileB) {
    const dirs = fs.existsSync(verifyDir)
      ? fs
          .readdirSync(verifyDir)
          .map((d) => path.join(verifyDir, d, "results.json"))
          .filter((f) => fs.existsSync(f))
          .sort()
      : [];
    if (dirs.length < 2) {
      throw new Error("Need at least two build/verify/*/results.json runs to compare");
    }
    fileA = fileA || dirs[dirs.length - 2];
    fileB = fileB || dirs[dirs.length - 1];
  }
  const a = JSON.parse(fs.readFileSync(fileA, "utf8")) as VerifyRunReport;
  const b = JSON.parse(fs.readFileSync(fileB, "utf8")) as VerifyRunReport;
  const lines: string[] = [
    `Compare: ${a.timestamp} (${a.commit}) -> ${b.timestamp} (${b.commit})`,
    `Total: ${(a.duration_ms / 1000).toFixed(2)}s -> ${(b.duration_ms / 1000).toFixed(2)}s (delta ${((b.duration_ms - a.duration_ms) / 1000).toFixed(2)}s)`,
    `Verdict: pass ${a.passed}->${b.passed}, fail ${a.failed}->${b.failed}`,
  ];
  const mapA = new Map(a.tests.map((t) => [t.name, t]));
  for (const tb of b.tests) {
    const ta = mapA.get(tb.name);
    if (!ta) {
      lines.push(`  + NEW  ${tb.name}: ${tb.status} (${(tb.duration_ms / 1000).toFixed(2)}s)`);
    } else if (ta.status !== tb.status) {
      lines.push(`  ! FLIP ${tb.name}: ${ta.status} -> ${tb.status}`);
    } else {
      const delta = tb.duration_ms - ta.duration_ms;
      if (Math.abs(delta) >= 500) {
        lines.push(
          `  ~ TIME ${tb.name}: ${(ta.duration_ms / 1000).toFixed(2)}s -> ${(tb.duration_ms / 1000).toFixed(2)}s (${delta > 0 ? "+" : ""}${(delta / 1000).toFixed(2)}s)`,
        );
      }
    }
  }
  return lines.join("\n");
}

function dirSizeBytes(p: string): number {
  if (!fs.existsSync(p)) return 0;
  const st = fs.statSync(p);
  if (!st.isDirectory()) return st.size;
  let total = 0;
  for (const entry of fs.readdirSync(p)) {
    total += dirSizeBytes(path.join(p, entry));
  }
  return total;
}

export function cleanSessions(
  root: string,
  opts: { keepVerify: number; dryRun?: boolean; includeTarget?: boolean },
): string {
  let removed = 0;
  let reclaimed = 0;
  const removePath = (p: string, label: string): void => {
    const bytes = dirSizeBytes(p);
    removed++;
    reclaimed += bytes;
    if (opts.dryRun) {
      console.log(`[dry-run] would remove ${label}: ${p} (${(bytes / (1024 * 1024)).toFixed(2)} MB)`);
    } else {
      fs.rmSync(p, { recursive: true, force: true });
    }
  };

  const verifyRoot = path.join(root, "build", "verify");
  if (fs.existsSync(verifyRoot)) {
    const runs = fs
      .readdirSync(verifyRoot)
      .filter((n) => /^\d{8}-\d{6}$/.test(n))
      .sort()
      .reverse();
    for (const stale of runs.slice(opts.keepVerify)) {
      removePath(path.join(verifyRoot, stale), "verify-run");
    }
  }

  const tmpDir = os.tmpdir();
  for (const name of fs.readdirSync(tmpDir)) {
    if (/^planor-(test|sim|db-test|log|note-bundle|obs-perf|anim-fallback)-/i.test(name)) {
      removePath(path.join(tmpDir, name), "temp");
    }
  }

  if (opts.includeTarget) {
    const targetDir = path.join(root, "target");
    if (fs.existsSync(targetDir)) {
      const bytes = dirSizeBytes(targetDir);
      removed++;
      reclaimed += bytes;
      if (!opts.dryRun) {
        spawnSync("cargo", ["clean"], { cwd: root, stdio: "inherit", windowsHide: true });
      }
    }
  }

  const active = listPlanorPids();
  return `clean summary: items=${removed}, reclaimed=${(reclaimed / (1024 * 1024)).toFixed(2)} MB, active_planor_pids=[${active.join(", ")}]`;
}

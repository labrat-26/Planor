import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { DESKTOP_GUARD_MARKER, UNIT_NO_DESKTOP_ENV, desktopGuardWarning } from "./desktop_guard.mts";

export interface RebuildResult {
  pid: number;
  buildSec: number;
  monitors: number;
  tiles: number;
}

/** Tests counted from the `test result:` lines of one or more cargo test runs. */
export interface TestCounts {
  passed: number;
  failed: number;
  ignored: number;
  /** Names of the tests that printed `... FAILED`. */
  failed_tests: string[];
}

export interface VerifyTestResult {
  name: string;
  tier: string;
  status: "PASS" | "FAIL";
  duration_ms: number;
  /** Attempts used by the busiest job: 1 is a clean first pass, more means a retry was needed. */
  runs: number;
  log: string;
  counts?: TestCounts;
  /** Tests that failed once and passed on a retry (flaky). */
  retried?: string[];
}

export interface VerifyRunReport {
  timestamp: string;
  commit: string;
  tier: string;
  passed: number;
  failed: number;
  duration_ms: number;
  tests: VerifyTestResult[];
  /** Sum of the individual tests behind the per-target PASS/FAIL rows. */
  test_counts?: { passed: number; failed: number; ignored: number };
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
  { name: "--test anim", args: ["test", "--test", "anim"] },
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

/**
 * Stops every running planor.exe. `planor stop` first, because it restores every managed window before the process
 * exits and that can take several seconds (#133); a process still alive after `graceMs` is ended.
 */
function stopPlanor(root: string, graceMs = 15000): void {
  const existing = listPlanorPids();
  if (existing.length === 0) return;
  console.log(`Stopping existing planor.exe pid(s): ${existing.join(", ")}`);
  const release = path.join(root, "target", "release", "planor.exe");
  if (fs.existsSync(release)) {
    spawnSync(release, ["stop"], { cwd: root, windowsHide: true, stdio: "ignore" });
  }
  const deadline = Date.now() + graceMs;
  while (Date.now() < deadline && listPlanorPids().length > 0) {
    sleepMs(100);
  }
  const stuck = listPlanorPids();
  if (stuck.length > 0) {
    console.log(`Forcing remaining planor.exe exit: ${stuck.join(", ")}`);
    killPids(stuck);
    sleepMs(500);
  }
}

/** Starts `target\release\planor.exe` hidden and waits (8 s) until it answers `state --json`. */
function startPlanor(root: string): { pid: number; monitors: number; tiles: number } {
  const release = path.join(root, "target", "release", "planor.exe");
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
  return {
    pid: Number(state.pid ?? listPlanorPids()[0] ?? 0),
    monitors: Array.isArray(state.monitors) ? state.monitors.length : 0,
    tiles: Array.isArray(state.tiles) ? state.tiles.length : 0,
  };
}

export function rebuildDaemon(root: string): RebuildResult {
  // Compile-check first so a build error never leaves the user without a running daemon.
  const chk = spawnSync("cargo", ["check", "--release", "--bin", "planor"], {
    cwd: root,
    stdio: "inherit",
    windowsHide: true,
  });
  if (chk.status !== 0) {
    throw new Error("cargo check failed; the running daemon was left alone");
  }

  stopPlanor(root);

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
  const { pid, monitors, tiles } = startPlanor(root);
  console.log(
    `Ready: pid=${pid} build=${buildSec.toFixed(2)}s monitors=${monitors} tiles=${tiles}`,
  );
  return { pid, buildSec, monitors, tiles };
}

/**
 * Live tests that cannot share the desktop with a running planor.exe: they register real global hotkeys
 * (`Daemon::new_with_hooks`), launch a browser that the owner's daemon would tile too and drag back on screen, or
 * measure pixels of their own test video window on the real desktop (a running planor.exe competes for the desktop
 * and its overlay/real windows cover a fullscreen video check).
 * The retired verify.ps1 stopped the owner's daemon for this set and started it again afterwards. `verify` must do the
 * same: without it these tests fail with "another planor.exe is running" (scn_video, build/verify/20261214-063435).
 */
export const EXCLUSIVE_LIVE_TESTS: Readonly<Record<string, readonly string[]>> = {
  scn_multiscreen: [
    "every_monitor_tiles_and_animates_its_own_windows",
    "hotplug_removal_and_readd_restores_every_monitor_and_window",
    "hotplug_while_an_open_animation_is_in_flight_loses_no_window",
  ],
  scn_apps: [
    "android_emulator_window_matches_its_tile_and_survives_hotplug",
    "browser_disposable_windows_are_tiled_animated_and_closed_cleanly",
    "browser_tab_tear_out_reparents_without_blanking_or_neighbour_jump",
    "vscode_electron_window_tiles_animates_and_survives_hotplug",
    "intellij_idea_window_tiles_animates_and_survives_hotplug",
    "native_explorer_window_opens_tiled_and_closes_cleanly",
  ],
  scn_taskbar: ["clicking_a_peek_reveals_that_window"],
  scn_exit: ["panic_hotkey", "ctrl_break_restores_before_exit"],
  scn_video: [
    "chrome_keeps_painting_while_parked",
    "edge_keeps_painting_while_parked",
    "chrome_keeps_painting_on_work_area_park_edge",
    "edge_keeps_painting_on_work_area_park_edge",
    "firefox_keeps_painting_while_parked",
    "hidden_chrome_window_stays_hidden_across_clean_stop",
    "d3d11_flip_video_window_scroll_no_resize_or_cover",
    "fullscreen_borderless_d3d11_video_window_scroll_preserves_frame",
  ],
};

/** One `cargo test --test <file>` invocation: the whole file, its non-exclusive part, or only its exclusive part. */
export interface LiveJob {
  target: string;
  file: string;
  /** Test-name filter placed before `--` (one test), or empty. */
  filter: string;
  /** libtest arguments placed after `--ignored --test-threads=1`. */
  extra: string[];
  exclusive: boolean;
}

/**
 * Splits a live target (`scn_video`, `scn_video::edge_keeps_painting_while_parked`, `live::stop_restores_exact_rect`)
 * into jobs, so the tests that need the desktop to themselves run with no daemon and everything else runs beside it.
 */
export function planLiveJobs(target: string, file: string, filter: string): LiveJob[] {
  const exclusive = EXCLUSIVE_LIVE_TESTS[file] ?? [];
  if (filter) {
    const hit = exclusive.some((name) => name.includes(filter));
    return [{ target, file, filter, extra: [], exclusive: hit }];
  }
  if (exclusive.length === 0) {
    return [{ target, file, filter: "", extra: [], exclusive: false }];
  }
  return [
    {
      target,
      file,
      filter: "",
      extra: exclusive.flatMap((name) => ["--skip", name]),
      exclusive: false,
    },
    { target, file, filter: "", extra: ["--exact", ...exclusive], exclusive: true },
  ];
}

/**
 * Counts the tests in cargo test output: the `test result:` lines (one per test binary) give the totals, the
 * `test <name> ... FAILED` lines give the names.
 */
export function parseTestCounts(text: string): TestCounts {
  const counts: TestCounts = { passed: 0, failed: 0, ignored: 0, failed_tests: [] };
  for (const line of text.split(/\r?\n/)) {
    const res = /^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;/.exec(line);
    if (res) {
      counts.passed += Number(res[1]);
      counts.failed += Number(res[2]);
      counts.ignored += Number(res[3]);
      continue;
    }
    const bad = /^test (\S+) \.\.\. FAILED$/.exec(line);
    if (bad) counts.failed_tests.push(bad[1]);
  }
  return counts;
}

function emptyCounts(): TestCounts {
  return { passed: 0, failed: 0, ignored: 0, failed_tests: [] };
}

/** What the jobs of one live target add up to. */
interface LiveAcc {
  ms: number;
  runs: number;
  ok: boolean;
  counts: TestCounts;
  /** Tests that failed on an earlier attempt of a job that passed in the end. */
  retried: string[];
}

/** Every test file that holds `#[ignore]` live tests (all of them, when `--tier live` has no filter). */
function allLiveFiles(root: string): string[] {
  const dir = path.join(root, "tests");
  return fs
    .readdirSync(dir)
    .filter((f) => f.endsWith(".rs") && f !== "native_switch_probe.rs")
    .filter((f) => /^#\[ignore/m.test(fs.readFileSync(path.join(dir, f), "utf8")))
    .map((f) => f.slice(0, -3))
    .sort();
}

function addCounts(a: TestCounts, b: TestCounts): TestCounts {
  return {
    passed: a.passed + b.passed,
    failed: a.failed + b.failed,
    ignored: a.ignored + b.ignored,
    failed_tests: [...a.failed_tests, ...b.failed_tests],
  };
}

function countsLabel(c: TestCounts): string {
  return `${c.passed} passed, ${c.failed} failed${c.ignored > 0 ? `, ${c.ignored} ignored` : ""}`;
}

/**
 * Runs `cargo <args>` and writes its output to `logPath` (appended when `append` is set, so one log can hold the
 * phases of a target). The text is also returned, to count the tests in it.
 */
function runCargoAsync(
  root: string,
  args: string[],
  logPath: string,
  extraEnv?: Record<string, string>,
  append = false,
): Promise<{ ok: boolean; durationMs: number; text: string }> {
  return new Promise((resolve) => {
    const t0 = Date.now();
    const outStream = fs.createWriteStream(logPath, { encoding: "utf8", flags: append ? "a" : "w" });
    const chunks: Buffer[] = [];
    const child = spawn("cargo", args, {
      cwd: root,
      windowsHide: true,
      env: { ...process.env, ...(extraEnv ?? {}) },
      stdio: ["ignore", "pipe", "pipe"],
    });
    const keep = (chunk: Buffer): void => {
      chunks.push(chunk);
      outStream.write(chunk);
    };
    child.stdout?.on("data", keep);
    child.stderr?.on("data", keep);
    child.on("close", (code) => {
      outStream.end(() => {
        resolve({
          ok: code === 0,
          durationMs: Date.now() - t0,
          text: Buffer.concat(chunks).toString("utf8"),
        });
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
    const guardEnv: Record<string, string> = { [UNIT_NO_DESKTOP_ENV]: "1" };
    const guardWarning = desktopGuardWarning(root);
    if (guardWarning) console.log(`WARNING: ${guardWarning}`);
    console.log("== building workspace test executables");
    const pre = spawnSync("cargo", ["test", "--no-run", "--workspace"], {
      cwd: root,
      stdio: "inherit",
      windowsHide: true,
      env: { ...process.env, ...guardEnv },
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
        const r = await runCargoAsync(root, spec.args, logPath, guardEnv);
        const status = r.ok ? "PASS" : "FAIL";
        const counts = parseTestCounts(r.text);
        console.log(
          `${status.padEnd(6)} unit :: ${spec.name} (${(r.durationMs / 1000).toFixed(2)}s, ${countsLabel(counts)})`,
        );
        if (r.text.includes(DESKTOP_GUARD_MARKER)) {
          console.log(
            `WARNING: unit :: ${spec.name} reported a desktop-touching test (${DESKTOP_GUARD_MARKER}); see ${logPath}`,
          );
        }
        results.push({
          name: `unit :: ${spec.name}`,
          tier: "unit",
          status,
          duration_ms: r.durationMs,
          runs: 1,
          log: logPath,
          counts,
        });
      }
    };
    await Promise.all(Array.from({ length: Math.min(concurrency, unitSpecs.length) }, () => worker()));

    // Node built-in tests for scripts/lib (node --test, no npm, no node_modules).
    const nodeSpecName = "node --test scripts/lib/workflow.test.mts";
    const runNode = onlyTokens.length === 0 || onlyTokens.some((tok) => nodeSpecName.includes(tok));
    if (runNode && fs.existsSync(path.join(root, "scripts", "lib", "workflow.test.mts"))) {
      const nodeLog = path.join(outDir, "unit_node_workflow.log");
      const t0 = Date.now();
      const res = spawnSync(process.execPath, ["--test", "scripts/lib/workflow.test.mts"], {
        cwd: root,
        encoding: "utf8",
        windowsHide: true,
        env: { ...process.env, ...guardEnv },
      });
      const text = `${res.stdout ?? ""}${res.stderr ?? ""}`;
      fs.writeFileSync(nodeLog, text, "utf8");
      const passed = Number(/^\s*ℹ pass (\d+)\s*$/m.exec(text)?.[1] ?? 0);
      const failed = Number(/^\s*ℹ fail (\d+)\s*$/m.exec(text)?.[1] ?? 0);
      const failedTests = [...text.matchAll(/^\s*✖ (.+?) \(/gm)].map((m) => m[1]);
      const counts: TestCounts = { passed, failed, ignored: 0, failed_tests: failedTests };
      const ok = res.status === 0 && passed + failed > 0;
      const status = ok ? "PASS" : "FAIL";
      const durationMs = Date.now() - t0;
      console.log(
        `${status.padEnd(6)} unit :: ${nodeSpecName} (${(durationMs / 1000).toFixed(2)}s, ${countsLabel(counts)})`,
      );
      results.push({
        name: `unit :: ${nodeSpecName}`,
        tier: "unit",
        status,
        duration_ms: durationMs,
        runs: 1,
        log: nodeLog,
        counts,
      });
    }
  }

  if (opts.tier === "fast" || opts.tier === "live") {
    let liveList = opts.tier === "fast" ? [...FAST_LIVE_TESTS] : [];
    if (onlyTokens.length > 0) {
      liveList = onlyTokens;
    } else if (changedSet && changedSet.live.size > 0) {
      liveList = [...changedSet.live];
    } else if (opts.tier === "live") {
      liveList = allLiveFiles(root);
    }
    const maxRetries = Math.max(0, opts.retries ?? 1);
    const targets = liveList.map((target) => {
      const [file, filter] = target.includes("::")
        ? target.split("::", 2)
        : fs.existsSync(path.join(root, "tests", target + ".rs"))
          ? [target, ""]
          : ["live", target];
      const log = path.join(outDir, `live_${target.replace(/[^a-zA-Z0-9_-]+/g, "_")}.log`);
      return { target, file, filter, log };
    });
    const acc = new Map<string, LiveAcc>(
      targets.map((t) => [t.target, { ms: 0, runs: 0, ok: true, counts: emptyCounts(), retried: [] }]),
    );
    const jobs = targets.flatMap((t) => planLiveJobs(t.target, t.file, t.filter));
    const logOf = (target: string): string => targets.find((t) => t.target === target)?.log ?? "";

    // One job = one `cargo test` invocation, retried up to `maxRetries` times; a retry reruns the whole job.
    const runJob = async (job: LiveJob): Promise<void> => {
      const a = acc.get(job.target);
      if (!a) return;
      const logPath = logOf(job.target);
      const args = [
        "test",
        "--test",
        job.file,
        ...(job.filter ? [job.filter] : []),
        "--",
        "--ignored",
        "--test-threads=1",
        ...job.extra,
      ];
      let attempts = 0;
      let ok = false;
      let counts = emptyCounts();
      let jobMs = 0;
      const failedBefore: string[] = [];
      for (let attempt = 0; attempt <= maxRetries; attempt++) {
        attempts++;
        fs.appendFileSync(
          logPath,
          `\n==== ${job.target}${job.exclusive ? " [exclusive: no planor.exe running]" : ""} attempt ${attempts}: cargo ${args.join(" ")}\n`,
        );
        const r = await runCargoAsync(root, args, logPath, undefined, true);
        jobMs += r.durationMs;
        counts = parseTestCounts(r.text);
        // `cargo test` exits 0 when a filter matches nothing; that is a typo, not a pass.
        ok = r.ok && counts.passed + counts.failed > 0;
        if (ok) break;
        failedBefore.push(...counts.failed_tests);
      }
      a.ms += jobMs;
      a.runs = Math.max(a.runs, attempts);
      a.ok = a.ok && ok;
      a.counts = addCounts(a.counts, counts);
      if (ok) a.retried.push(...failedBefore);
      console.log(
        `  ${ok ? "ok  " : "FAIL"} ${job.target}${job.exclusive ? " (exclusive)" : ""}: ${countsLabel(counts)} in ${(jobMs / 1000).toFixed(2)}s, ${attempts} run(s)`,
      );
    };

    for (const job of jobs.filter((j) => !j.exclusive)) await runJob(job);
    const exclusiveJobs = jobs.filter((j) => j.exclusive);
    if (exclusiveJobs.length > 0) {
      const wasRunning = listPlanorPids().length > 0;
      console.log(
        `== exclusive live tests (${exclusiveJobs.map((j) => j.target).join(", ")}): planor.exe is stopped for them${wasRunning ? " and started again afterwards" : ""}`,
      );
      stopPlanor(root);
      try {
        for (const job of exclusiveJobs) await runJob(job);
      } finally {
        if (wasRunning) {
          try {
            const { pid } = startPlanor(root);
            console.log(`restarted planor.exe: pid ${pid}`);
          } catch (err) {
            const msg = err instanceof Error ? err.message : String(err);
            console.error(`WARNING: planor.exe was stopped for the exclusive tests and did not start again: ${msg}`);
          }
        }
      }
    }

    for (const t of targets) {
      const a = acc.get(t.target);
      if (!a) continue;
      const status = a.ok ? "PASS" : "FAIL";
      console.log(
        `${status.padEnd(6)} live :: ${t.target} (${(a.ms / 1000).toFixed(2)}s, ${countsLabel(a.counts)}, ${a.runs} run(s)${a.retried.length > 0 ? `, retried: ${a.retried.join(" ")}` : ""})`,
      );
      results.push({
        name: `live :: ${t.target}`,
        tier: "live",
        status,
        duration_ms: a.ms,
        runs: a.runs,
        log: t.log,
        counts: a.counts,
        ...(a.retried.length > 0 ? { retried: a.retried } : {}),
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
  const sum = results.reduce((acc, r) => (r.counts ? addCounts(acc, r.counts) : acc), emptyCounts());
  const report: VerifyRunReport = {
    timestamp: stamp,
    commit,
    tier: opts.tier,
    passed,
    failed,
    duration_ms: totalMs,
    tests: results,
    test_counts: { passed: sum.passed, failed: sum.failed, ignored: sum.ignored },
  };

  fs.writeFileSync(path.join(outDir, "results.json"), `${JSON.stringify(report, null, 2)}\n`, "utf8");
  const mdLines = [
    `# Planor Verify (${stamp}, ${commit}, tier=${opts.tier})`,
    "",
    `Summary: **${passed} pass, ${failed} fail** in ${(totalMs / 1000).toFixed(2)}s (${countsLabel(sum)} individual tests)`,
    "",
    "| Test | Status | Duration | Runs | Tests |",
    "|---|---|---|---|---|",
    ...results.map(
      (r) =>
        `| ${r.name} | ${r.status} | ${(r.duration_ms / 1000).toFixed(2)}s | ${r.runs} | ${r.counts ? `${r.counts.passed}p ${r.counts.failed}f` : ""}${r.counts && r.counts.failed_tests.length > 0 ? ` (${r.counts.failed_tests.join(", ")})` : ""} |`,
    ),
    "",
  ];
  const mdText = mdLines.join("\n");
  fs.writeFileSync(path.join(outDir, "results.md"), mdText, "utf8");
  fs.writeFileSync(path.join(root, "build", "verify", "latest.md"), mdText, "utf8");

  console.log(
    `\n${passed} pass, ${failed} fail in ${(totalMs / 1000).toFixed(2)}s (${countsLabel(sum)} individual tests). Report: ${path.join(outDir, "results.md")}`,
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

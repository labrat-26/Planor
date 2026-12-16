import fs from "node:fs";
import path from "node:path";

/** The unit tier sets this so test window wrappers refuse visible/topmost windows. */
export const UNIT_NO_DESKTOP_ENV = "PLANOR_UNIT_NO_DESKTOP";
/** Test helpers print this marker when a window request violates the unit desktop guard. */
export const DESKTOP_GUARD_MARKER = "PLANOR_UNIT_NO_DESKTOP_VIOLATION";

interface ForbiddenPattern {
  re: RegExp;
  label: string;
}

// Calls and styles that can show, focus or move a real window on the owner's desktop. Tests in
// the default unit tier must use the guarded hidden/off-screen test window helpers instead.
// The guard's own test intentionally passes WS_VISIBLE/WS_EX_TOPMOST to prove they are refused.
const ALLOWED_TESTS = new Set(["src/win32.rs:desktop_guard_refuses_visible_and_topmost_test_windows"]);

const FORBIDDEN: ForbiddenPattern[] = [
  { re: /\bCreateWindowExW\s*\(/g, label: "CreateWindowExW" },
  { re: /\bCreateWindowW\s*\(/g, label: "CreateWindowW" },
  { re: /\bShowWindow\s*\(/g, label: "ShowWindow" },
  { re: /\bSetForegroundWindow\s*\(/g, label: "SetForegroundWindow" },
  { re: /\bSetCursorPos\s*\(/g, label: "SetCursorPos" },
  { re: /\bSendInput\s*\(/g, label: "SendInput" },
  { re: /\bkeybd_event\s*\(/g, label: "keybd_event" },
  { re: /\bmouse_event\s*\(/g, label: "mouse_event" },
  { re: /\bRegisterHotKey\s*\(/g, label: "RegisterHotKey" },
  { re: /\bSetWinEventHook\s*\(/g, label: "SetWinEventHook" },
  { re: /\bSetWindowsHookExW?\s*\(/g, label: "SetWindowsHookEx" },
  { re: /\bSystemParametersInfoW?\s*\(/g, label: "SystemParametersInfo" },
  { re: /\bRegSetValueExW?\s*\(/g, label: "RegSetValueEx" },
  { re: /\bRegSetKeyValueW?\s*\(/g, label: "RegSetKeyValue" },
  { re: /\bRegCreateKeyExW?\s*\(/g, label: "RegCreateKeyEx" },
  { re: /\bRegDeleteValueW?\s*\(/g, label: "RegDeleteValue" },
  { re: /\bEnumWindows\s*\(/g, label: "EnumWindows" },
  { re: /\bSWP_SHOWWINDOW\b/g, label: "SWP_SHOWWINDOW" },
  { re: /\bWS_VISIBLE\b/g, label: "WS_VISIBLE" },
  { re: /\bHWND_TOPMOST\b/g, label: "HWND_TOPMOST" },
];

/** Replaces comments, string literals and char literals with spaces, keeping newlines and offsets. */
function maskRust(source: string): string {
  const out = source.split("");
  const n = source.length;
  const blank = (from: number, to: number): void => {
    for (let k = from; k < to && k < n; k++) {
      if (out[k] !== "\n" && out[k] !== "\r") out[k] = " ";
    }
  };
  let i = 0;
  while (i < n) {
    const c = source[i];
    const d = source[i + 1];
    if (c === "/" && d === "/") {
      const start = i;
      while (i < n && source[i] !== "\n") i++;
      blank(start, i);
      continue;
    }
    if (c === "/" && d === "*") {
      const start = i;
      i += 2;
      let depth = 1;
      while (i < n && depth > 0) {
        if (source[i] === "/" && source[i + 1] === "*") {
          depth++;
          i += 2;
        } else if (source[i] === "*" && source[i + 1] === "/") {
          depth--;
          i += 2;
        } else {
          i++;
        }
      }
      blank(start, i);
      continue;
    }
    // Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#.
    let rawStart = -1;
    if (c === "r" && (d === '"' || d === "#")) {
      rawStart = i;
    } else if ((c === "b" || c === "c") && d === "r" && (source[i + 2] === '"' || source[i + 2] === "#")) {
      rawStart = i;
    }
    if (rawStart >= 0) {
      let p = rawStart + (c === "r" ? 1 : 2);
      let hashes = 0;
      while (source[p] === "#") {
        hashes++;
        p++;
      }
      if (source[p] === '"') {
        p++;
        const endNeedle = `"${"#".repeat(hashes)}`;
        const end = source.indexOf(endNeedle, p);
        const stop = end < 0 ? n : end + endNeedle.length;
        blank(rawStart, stop);
        i = stop;
        continue;
      }
      // Not actually a raw string (e.g. `r#ident`): fall through.
    }
    if (c === '"') {
      const start = i;
      i++;
      while (i < n) {
        if (source[i] === "\\") {
          i += 2;
          continue;
        }
        if (source[i] === '"') {
          i++;
          break;
        }
        i++;
      }
      blank(start, i);
      continue;
    }
    if (c === "'") {
      // Char literal (not a lifetime): '\n', '\u{...}', 'x'.
      if (source[i + 1] === "\\") {
        const start = i;
        i += 2;
        while (i < n && source[i] !== "'" && source[i] !== "\n") i++;
        if (source[i] === "'") i++;
        blank(start, i);
        continue;
      }
      if (source[i + 1] !== undefined && source[i + 2] === "'") {
        blank(i, i + 3);
        i += 3;
        continue;
      }
    }
    i++;
  }
  return out.join("");
}

function lineOf(source: string, offset: number): number {
  let line = 1;
  for (let i = 0; i < offset && i < source.length; i++) {
    if (source[i] === "\n") line++;
  }
  return line;
}

function matchBrace(masked: string, open: number): number[] {
  let depth = 0;
  for (let i = open; i < masked.length; i++) {
    if (masked[i] === "{") depth++;
    else if (masked[i] === "}") {
      depth--;
      if (depth === 0) return [open, i];
    }
  }
  return [open, masked.length - 1];
}

interface TestFn {
  name: string;
  line: number;
  attrStart: number;
  bodyStart: number;
  bodyEnd: number;
  ignored: boolean;
}

function findTestFunctions(masked: string, original: string): TestFn[] {
  const out: TestFn[] = [];
  const attr = /#\s*\[\s*test\s*\]/g;
  let m: RegExpExecArray | null;
  while ((m = attr.exec(masked)) !== null) {
    const after = masked.slice(m.index + m[0].length);
    const fnMatch = /\bfn\s+([A-Za-z_][A-Za-z0-9_]*)/.exec(after);
    if (!fnMatch) continue;
    const fnStart = m.index + m[0].length + fnMatch.index;
    const between = masked.slice(m.index + m[0].length, fnStart);
    if (between.length > 400) continue;
    const open = masked.indexOf("{", fnStart + fnMatch[0].length);
    if (open < 0) continue;
    const [bodyStart, bodyEnd] = matchBrace(masked, open);
    // Attributes may be before or after #[test]; check the lines just around #[test].
    const lineStart = masked.lastIndexOf("\n", m.index) + 1;
    const prefix = masked.slice(Math.max(0, lineStart - 200), lineStart);
    const ignored = /#\s*\[\s*ignore\b/.test(between) || /#\s*\[\s*ignore\b/.test(prefix);
    out.push({
      name: fnMatch[1],
      line: lineOf(original, m.index),
      attrStart: m.index,
      bodyStart,
      bodyEnd,
      ignored,
    });
    attr.lastIndex = Math.max(attr.lastIndex, bodyEnd + 1);
  }
  return out;
}

interface ScanRange {
  name: string;
  start: number;
  end: number;
}

function findTestModules(masked: string, file: string): ScanRange[] {
  const out: ScanRange[] = [];
  const attr =
    /#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*(?:#\s*\[[^\]]*\]\s*)*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{/g;
  let m: RegExpExecArray | null;
  while ((m = attr.exec(masked)) !== null) {
    const name = m[1];
    const open = m.index + m[0].length - 1;
    const [start, end] = matchBrace(masked, open);
    const allowedGuardHelper =
      file.replace(/\\/g, "/").endsWith("/src/win32.rs") && name === "test_windows";
    if (!allowedGuardHelper) out.push({ name, start, end });
  }
  // Test-only modules declared with `#[cfg(test)] mod name;` live in their own files.
  const normalized = file.replace(/\\/g, "/");
  if (
    normalized.endsWith("/src/sim_tests.rs") ||
    normalized.includes("/src/sim_tests/") ||
    normalized.endsWith("/src/flagger/scenario_tests.rs")
  ) {
    out.push({ name: path.basename(file, ".rs"), start: 0, end: masked.length });
  }
  return out;
}

function forbiddenIn(text: string): string[] {
  const hits: string[] = [];
  for (const p of FORBIDDEN) {
    p.re.lastIndex = 0;
    if (p.re.test(text) && !hits.includes(p.label)) hits.push(p.label);
  }
  return hits;
}

function blankRanges(text: string, ranges: Array<[number, number]>): string {
  const out = text.split("");
  for (const [start, end] of ranges) {
    for (let i = start; i <= end && i < out.length; i++) {
      if (out[i] !== "\n" && out[i] !== "\r") out[i] = " ";
    }
  }
  return out.join("");
}

function collectFiles(root: string): string[] {
  const files: string[] = [];
  const walk = (dir: string): void => {
    if (!fs.existsSync(dir)) return;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (entry.name === "target" || entry.name === "node_modules" || entry.name === ".git") continue;
        walk(p);
      } else if (entry.name.endsWith(".rs")) {
        files.push(p);
      }
    }
  };
  walk(path.join(root, "src"));
  walk(path.join(root, "tools", "planor-rec", "src"));
  for (const f of ["core.rs", "prop_core.rs", "anim.rs"]) {
    const p = path.join(root, "tests", f);
    if (fs.existsSync(p)) files.push(p);
  }
  return files.sort();
}

/**
 * Scans the default unit-tier Rust sources for non-ignored tests that create, show, focus or
 * otherwise touch real desktop windows outside the guarded test-window helper. Returns one short
 * warning line, or null when no suspicious test is found.
 */
export function desktopGuardWarning(root: string): string | null {
  const offenders: string[] = [];
  for (const file of collectFiles(root)) {
    const original = fs.readFileSync(file, "utf8");
    const masked = maskRust(original);
    const rel = path.relative(root, file).replace(/\\/g, "/");
    const tests = findTestFunctions(masked, original);
    const allTestBodies: Array<[number, number]> = tests.map((t) => [t.attrStart, t.bodyEnd]);
    for (const t of tests) {
      if (t.ignored) continue;
      if (ALLOWED_TESTS.has(`${rel}:${t.name}`)) continue;
      const body = masked.slice(t.bodyStart, t.bodyEnd + 1);
      const hits = forbiddenIn(body);
      if (hits.length > 0) {
        offenders.push(`${rel}:${t.line} ${t.name} (${hits.join(", ")})`);
      }
    }
    const helperMasked = blankRanges(masked, allTestBodies);
    for (const mod of findTestModules(helperMasked, file)) {
      const body = helperMasked.slice(mod.start, mod.end + 1);
      const hits = forbiddenIn(body);
      if (hits.length > 0) {
        offenders.push(`${rel}:${lineOf(original, mod.start)} ${mod.name} helper (${hits.join(", ")})`);
      }
    }
  }
  if (offenders.length === 0) return null;
  const shown = offenders.slice(0, 6).join("; ");
  const more = offenders.length > 6 ? ` (+${offenders.length - 6} more)` : "";
  return `visible-window test guard: ${offenders.length} unit-test site(s) may touch the desktop: ${shown}${more}`;
}

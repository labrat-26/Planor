import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

/** One row of `frames-N.csv`: video frame `index` was presented at `present_qpc_us`. */
interface FrameRow {
  index: number;
  presentQpcUs: number;
  changed: boolean;
}

interface Mark {
  tQpcUs: number;
  text: string;
}

function findFfmpeg(): string {
  const probe = spawnSync("ffmpeg", ["-version"], { windowsHide: true, stdio: "ignore" });
  if (!probe.error && probe.status === 0) return "ffmpeg";
  // winget installs ffmpeg under the user's package folder and may not put it on this process's PATH.
  const pkgs = path.join(os.homedir(), "AppData", "Local", "Microsoft", "WinGet", "Packages");
  if (fs.existsSync(pkgs)) {
    for (const pkg of fs.readdirSync(pkgs)) {
      if (!/ffmpeg/i.test(pkg)) continue;
      for (const sub of fs.readdirSync(path.join(pkgs, pkg))) {
        const exe = path.join(pkgs, pkg, sub, "bin", "ffmpeg.exe");
        if (fs.existsSync(exe)) return exe;
      }
    }
  }
  throw new Error("ffmpeg not found: install it (winget install Gyan.FFmpeg) or put it on PATH");
}

function readFrames(csvPath: string): FrameRow[] {
  const rows: FrameRow[] = [];
  const lines = fs.readFileSync(csvPath, "utf8").split(/\r?\n/).filter(Boolean);
  for (const line of lines.slice(1)) {
    const c = line.split(",");
    rows.push({ index: Number(c[0]), presentQpcUs: Number(c[1]), changed: c[2] === "1" || c[2] === "true" });
  }
  return rows;
}

function readMarks(eventsPath: string): Mark[] {
  const marks: Mark[] = [];
  for (const line of fs.readFileSync(eventsPath, "utf8").split(/\r?\n/)) {
    if (!line.includes('"mark"')) continue;
    try {
      const e = JSON.parse(line) as { kind?: string; t?: number; text?: string };
      if (e.kind === "mark" && typeof e.t === "number" && e.text) marks.push({ tQpcUs: e.t, text: e.text });
    } catch {
      // a half-written last line
    }
  }
  return marks.sort((a, b) => a.tQpcUs - b.tQpcUs);
}

function slug(text: string): string {
  return text
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
}

/**
 * Writes every frame of a `planor-rec record` run as a PNG named
 * `<index>_t<seconds>_<action>_+<ms since the action>[_dup].png`, plus `index.csv`. A `_dup` frame is one the
 * recorder repeated because the screen did not change (safe to delete first). The action is the latest marker
 * (`planor-rec mark`) at or before the frame, so a person can keep only the frames that look wrong.
 */
export function extractFrames(opts: { rec: string; out?: string; monitor?: number }): string {
  const rec = path.resolve(opts.rec);
  const monitor = opts.monitor ?? 0;
  const video = path.join(rec, `video-${monitor}.mp4`);
  const csv = path.join(rec, `frames-${monitor}.csv`);
  const events = path.join(rec, "events.jsonl");
  for (const f of [video, csv, events]) {
    if (!fs.existsSync(f)) throw new Error(`missing ${f}: is ${rec} a finished planor-rec record run?`);
  }
  const out = path.resolve(opts.out ?? path.join(rec, "..", "frames"));
  fs.rmSync(out, { recursive: true, force: true });
  fs.mkdirSync(out, { recursive: true });

  const frames = readFrames(csv);
  const marks = readMarks(events);
  const ffmpeg = findFfmpeg();
  const res = spawnSync(
    ffmpeg,
    ["-v", "error", "-i", video, "-fps_mode", "passthrough", "-start_number", "0", path.join(out, "raw-%05d.png")],
    { windowsHide: true, stdio: ["ignore", "inherit", "inherit"] },
  );
  if (res.status !== 0) throw new Error(`ffmpeg failed (${res.status})`);

  const t0 = frames.length > 0 ? frames[0].presentQpcUs : 0;
  const index: string[] = ["file,index,seconds,action,ms_since_action,changed"];
  let written = 0;
  for (const f of frames) {
    const raw = path.join(out, `raw-${String(f.index).padStart(5, "0")}.png`);
    if (!fs.existsSync(raw)) continue; // the recorder wrote a row for a frame the encoder never got
    let mark: Mark | undefined;
    for (const m of marks) {
      if (m.tQpcUs <= f.presentQpcUs) mark = m;
      else break;
    }
    const secs = (f.presentQpcUs - t0) / 1e6;
    const since = mark ? Math.round((f.presentQpcUs - mark.tQpcUs) / 1000) : 0;
    const name = `${String(f.index).padStart(4, "0")}_t${secs.toFixed(3).padStart(6, "0")}_${slug(mark?.text ?? "before-first-action")}_+${String(since).padStart(4, "0")}ms${f.changed ? "" : "_dup"}.png`;
    fs.renameSync(raw, path.join(out, name));
    index.push(`${name},${f.index},${secs.toFixed(3)},"${mark?.text ?? ""}",${since},${f.changed ? 1 : 0}`);
    written++;
  }
  fs.writeFileSync(path.join(out, "index.csv"), `${index.join("\n")}\n`, "utf8");
  const dups = frames.filter((f) => !f.changed).length;
  return `${written} frame(s) in ${out} (${dups} marked _dup: the screen did not change); index.csv lists every frame with its action`;
}

#!/usr/bin/env node
// Stream-analyze a planor-rec recording for sentinel boxes, placeholder cards, unpainted white frames, and border edges.
// Usage:
//   node scripts/scan-frames.mjs <rec-dir> [--monitor 0] [--max-frames N] [--extract f1,f2,...]
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const args = process.argv.slice(2);
const dir = args[0];
if (!dir) {
  console.error("Usage: node scripts/scan-frames.mjs <rec-dir> [--monitor 0] [--max-frames N] [--extract 10,20]");
  process.exit(2);
}
let mon = 0;
let maxFrames = 0;
let extract = null;
for (let i = 1; i < args.length; i++) {
  if (args[i] === "--monitor") mon = Number(args[++i]);
  else if (args[i] === "--max-frames") maxFrames = Number(args[++i]);
  else if (args[i] === "--extract") extract = args[++i].split(",").map(s => Number(s.trim())).filter(n => !Number.isNaN(n));
}

const video = path.join(dir, `video-${mon}.mp4`);
if (!fs.existsSync(video)) {
  console.error("Missing video:", video);
  process.exit(1);
}

if (extract && extract.length) {
  const outDir = path.join(dir, "frames");
  fs.mkdirSync(outDir, { recursive: true });
  const sel = extract.map(n => `eq(n,${n})`).join("+");
  execFileSync("ffmpeg", [
    "-v", "error", "-y", "-i", video,
    "-vf", `select='${sel}'`,
    "-fps_mode", "passthrough", "-frame_pts", "1",
    path.join(outDir, "f-%04d.png"),
  ], { stdio: "inherit" });
  console.log("Extracted frames to", outDir, fs.readdirSync(outDir).sort());
  process.exit(0);
}

const probe = execFileSync("ffprobe", [
  "-v", "error", "-select_streams", "v:0",
  "-show_entries", "stream=width,height",
  "-of", "csv=s=x:p=0", video,
], { encoding: "utf8" }).trim();
const [W, H] = probe.split("x").map(Number);
const workH = H - 60;
const frameBytes = W * H * 3;
const colors = [
  ["M", 255, 0, 255],
  ["C", 0, 255, 255],
  ["Y", 255, 255, 0],
];
const near = (r, g, b, cr, cg, cb, tol = 40) =>
  Math.abs(r - cr) <= tol && Math.abs(g - cg) <= tol && Math.abs(b - cb) <= tol;

const ffArgs = ["-v", "error", "-i", video];
if (maxFrames > 0) ffArgs.push("-vframes", String(maxFrames));
ffArgs.push("-f", "rawvideo", "-pix_fmt", "rgb24", "-");
const ff = spawn("ffmpeg", ffArgs);

const frame = Buffer.allocUnsafe(frameBytes);
let filled = 0;
let f = 0;
let prevSig = "";
let darkFrames = 0;
let whiteFrames = 0;
function analyzeFrame() {
  const boxes = colors.map(() => [1e9, 1e9, -1, -1, 0]);
  let dark = 0;
  let white = 0;
  for (let y = 0; y < workH; y += 8) {
    const row = y * W * 3;
    for (let x = 0; x < W; x += 8) {
      const idx = row + x * 3;
      const r = frame[idx], g = frame[idx + 1], b = frame[idx + 2];
      for (let k = 0; k < colors.length; k++) {
        if (near(r, g, b, colors[k][1], colors[k][2], colors[k][3], 40)) {
          const bx = boxes[k];
          if (x < bx[0]) bx[0] = x;
          if (y < bx[1]) bx[1] = y;
          if (x > bx[2]) bx[2] = x;
          if (y > bx[3]) bx[3] = y;
          bx[4]++;
          break;
        }
      }
      if (near(r, g, b, 0x16, 0x1b, 0x26, 10)) dark++;
      if (r > 245 && g > 245 && b > 245) white++;
    }
  }
  const active = boxes
    .map((bx, k) => (bx[4] > 5 ? `${colors[k][0]}(${bx[0]},${bx[1]},${bx[2] - bx[0]}x${bx[3] - bx[1]})` : null))
    .filter(Boolean);
  if (active.length > 0) {
    if (dark > 40) darkFrames++;
    if (white > 500) whiteFrames++;
    const hEdges = [];
    for (let y = 0; y < workH; y += 2) {
      const row = y * W * 3;
      let hits = 0, lx = 1e9, rx = -1;
      for (let x = 0; x < W; x += 8) {
        const idx = row + x * 3;
        if (near(frame[idx], frame[idx + 1], frame[idx + 2], 59, 130, 246, 35)) {
          hits++;
          if (x < lx) lx = x;
          if (x > rx) rx = x;
        }
      }
      if (hits >= 30) hEdges.push(`${y}[${lx}..${rx}]`);
    }
    const sig =
      active.join(" ") +
      (dark > 40 ? ` DARK=${dark}` : "") +
      (white > 500 ? ` WHITE=${white}` : "") +
      (hEdges.length ? ` B=${hEdges.slice(0, 4).join(",")}` : " NO_B");
    if (sig !== prevSig) {
      console.log(`${String(f).padStart(4, "0")}: ${sig}`);
      prevSig = sig;
    }
  }
  f++;
}
ff.stdout.on("data", chunk => {
  let off = 0;
  while (off < chunk.length) {
    const take = Math.min(frameBytes - filled, chunk.length - off);
    chunk.copy(frame, filled, off, off + take);
    filled += take;
    off += take;
    if (filled === frameBytes) {
      analyzeFrame();
      filled = 0;
    }
  }
});
ff.on("close", () => {
  console.log(`Scanned ${f} frames (${W}x${H}), darkFrames=${darkFrames}, whiteFrames=${whiteFrames}`);
});

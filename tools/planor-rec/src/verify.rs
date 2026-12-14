//! `planor-rec verify`: frame-exact visual verification (docs/VISUAL_VERIFICATION_PLAN.md).
//!
//! Pattern windows (see `pattern`) are tiled by an isolated Planor instance over a wallpaper-coloured backdrop.
//! Every captured frame of every monitor goes through one compute pass that classifies each pixel:
//! - masked (cursor box, taskbars): not checked, counted;
//! - border zone (the ring and rounded corners Planor paints over each pattern window): not certified, counted;
//! - pattern pixel of an open window: its decoded window-local position must equal its position relative to the
//!   window's OS rect at capture time; mismatches record the origin they imply instead (min..max), so a window
//!   shown elsewhere in one piece is told apart from shifted, scaled or mixed content;
//! - counter pixel of an open window: counter min..max (min != max: torn);
//! - wallpaper RGB(0,0,90): expected;
//! - anything else (including pattern colours of windows that are not open): unexpected, with a bounding box.
//!
//! Each GPU thread classifies an 8x8 block and keeps private totals, so shared-memory atomics happen once per
//! block, not per pixel (the per-pixel version cost 16-27 ms a frame; see docs/FEASIBILITY.md).
//! After the run, each frame is judged against Planor's plan from its observation stream (`obs.jsonl`).
//! A composition the recorder did not see (`AccumulatedFrames > 1`) makes the run unverified, never passed.

use crate::capture;
use crate::pattern;
use crate::util;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, s};

pub const WALLPAPER: [u8; 3] = [0, 0, 90];
/// Planor's default border colours (focused, stacked, pinned) as RGB: none may appear on the taskbar.
pub const BORDER_COLOURS: [[u8; 3]; 3] =
    [[0x3B, 0x82, 0xF6], [0xA8, 0x55, 0xF7], [0xF5, 0x9E, 0x0B]];
const GEN: usize = 16;
const STRIDE: usize = 21;
/// Most stand-ins (one per window per candidate Planor frame) the shader takes per captured frame.
const MAX_PROXIES: usize = 24;
/// Most candidate Planor frames per captured frame (slot bits in the shader).
const MAX_SLOTS: usize = 3;
/// Most expected borders (per monitor across the candidate frames) the shader verifies per captured frame (#124).
const MAX_BORDERS: usize = 12;
/// Rects of foreign Planor overlay content (the user's daemon) masked per frame.
const MAX_FOREIGN: usize = 12;
const SLOTS: usize = GEN + 8 * STRIDE;
/// Most 64x64 pixel groups per monitor (up to 7680x7680); one dirty bit each in `Params::gd`.
const MAX_GROUPS: usize = 2304;
/// `Params::gd` as uint4 words: MAX_GROUPS bits / 128.
const GDW4: usize = MAX_GROUPS / 128;
const COORD_BIAS: i32 = 16384;
const BLK: u32 = 8;
const RING: usize = 8;

const SHADER: &str = r#"
cbuffer P : register(b0) {
  uint rot; uint nw; uint nh; uint openmask;
  int mx; int my; uint wall; uint ntask;
  int4 cur;
  int4 task[4];
  int4 wr[8];
  int4 ring;
  int4 pc[24];
  int4 po[24];
  uint npx; uint slotmask; uint ncue; uint privid;
  uint4 cue;
  int4 pr;
  uint ngx; uint gpad0; uint gpad1; uint gpad2;
  uint4 gd[18];
  int4 wp[8];
  uint nfm; uint fpad0; uint fpad1; uint fpad2;
  int4 fm[12];
  uint nbdr; uint bpad0; uint bpad1; uint bpad2;
  int4 br[12];
  int4 bcl[12];
  uint4 bc[12];
};
Texture2D<float4> F : register(t0);
RWByteAddressBuffer O : register(u0);
#define GEN 16
#define STRIDE 21
#define SLOTS (GEN + 8 * STRIDE)
#define BIAS 16384
#define BLK 8
groupshared uint g[SLOTS];
void gmin(uint s, uint v) { uint o; InterlockedMax(g[s], 0xFFFFFFFF - v, o); }
void gmax(uint s, uint v) { uint o; InterlockedMax(g[s], v, o); }
void gadd(uint s, uint v) { uint o; if (v > 0) InterlockedAdd(g[s], v, o); }
bool inr(int x, int y, int4 r) { return x >= r.x && y >= r.y && x < r.z && y < r.w; }
bool inring(int x, int y, int4 r) {
  if (!inr(x, y, int4(r.x - 2, r.y - 2, r.z + 2, r.w + 2))) return false;
  bool band = !inr(x, y, int4(r.x + ring.x, r.y + ring.x, r.z - ring.x, r.w - ring.x));
  bool corner = (x < r.x + ring.y || x >= r.z - ring.y) && (y < r.y + ring.y || y >= r.w - ring.y);
  return band || corner;
}
bool in_solid_border(int x, int y, int4 r, int4 cl, int sw, int inset) {
  if (!inr(x, y, cl) || !inr(x, y, r)) return false;
  bool h_mid = x >= r.x + inset && x < r.z - inset;
  bool v_mid = y >= r.y + inset && y < r.w - inset;
  if (h_mid && (y < r.y + sw || y >= r.w - sw)) return true;
  if (v_mid && (x < r.x + sw || x >= r.z - sw)) return true;
  return false;
}
// Rounded corner arcs: the stroke is centred on a circle of radius (inset - sw - 2) whose centre sits sw/2 + radius in from
// both edges. Pixels within sw/2 - 0.75 of that circle are fully covered, so they are exact; the anti-aliased fringe on
// either side stays uncertified.
bool in_solid_corner(int x, int y, int4 r, int4 cl, int sw, int inset) {
  if (sw < 2 || !inr(x, y, cl) || !inr(x, y, r)) return false;
  float rad = float(inset - sw - 2);
  if (rad < 1.0) return false;
  bool left = x < r.x + inset, right = x >= r.z - inset, top = y < r.y + inset, bot = y >= r.w - inset;
  if (!((left || right) && (top || bot))) return false;
  float hw = 0.5 * float(sw);
  float2 c = float2(left ? float(r.x) + hw + rad : float(r.z) - hw - rad, top ? float(r.y) + hw + rad : float(r.w) - hw - rad);
  float2 p = float2(float(x) + 0.5, float(y) + 0.5);
  bool in_quad = (left ? p.x <= c.x : p.x >= c.x) && (top ? p.y <= c.y : p.y >= c.y);
  if (!in_quad) return false;
  return abs(length(p - c) - rad) <= hw - 0.75;
}
uint m1024(int v) { return uint((v % 1024 + 1024) % 1024); }
int2 tomon(uint nx, uint ny) {
  int lx = int(nx), ly = int(ny);
  if (rot == 2) { lx = int(nh) - 1 - int(ny); ly = int(nx); }
  else if (rot == 3) { lx = int(nw) - 1 - int(nx); ly = int(nh) - 1 - int(ny); }
  else if (rot == 4) { lx = int(ny); ly = int(nw) - 1 - int(nx); }
  return int2(mx + lx, my + ly);
}
struct Acc { uint n, nm, nc, np, npm, npc; uint3 ms; uint4 mo; uint4 bb; uint2 cr; uint2 pcr; };
Acc fresh() {
  Acc a; a.n = 0; a.nm = 0; a.nc = 0; a.np = 0; a.npm = 0; a.npc = 0; a.ms = uint3(0, 0, 0);
  a.mo = uint4(0xFFFFFFFF, 0, 0xFFFFFFFF, 0); a.bb = uint4(0xFFFFFFFF, 0xFFFFFFFF, 0, 0); a.cr = uint2(0xFFFFFFFF, 0);
  a.pcr = uint2(0xFFFFFFFF, 0);
  return a;
}
// Per-window slots: 0 pixels, 1 mismatched (outside stand-ins), 2-5 their implied origin range, 6-9 bbox,
// 10 counter pixels (outside stand-ins), 11-12 their counter range, 13 pixels inside stand-ins, 14 of those matching
// no candidate stand-in, 15-17 of those matching candidate slot 0/1/2, 18-19 counter range inside stand-ins, 20 counter
// pixels inside stand-ins.
void flushw(uint w, Acc a) {
  if (a.n == 0) return;
  uint b = GEN + w * STRIDE;
  gadd(b + 0, a.n);
  if (a.nm > 0) { gadd(b + 1, a.nm); gmin(b + 2, a.mo.x); gmax(b + 3, a.mo.y); gmin(b + 4, a.mo.z); gmax(b + 5, a.mo.w); }
  gmin(b + 6, a.bb.x); gmin(b + 7, a.bb.y); gmax(b + 8, a.bb.z); gmax(b + 9, a.bb.w);
  if (a.nc > 0) { gadd(b + 10, a.nc); gmin(b + 11, a.cr.x); gmax(b + 12, a.cr.y); }
  gadd(b + 13, a.np); gadd(b + 14, a.npm); gadd(b + 15, a.ms.x); gadd(b + 16, a.ms.y); gadd(b + 17, a.ms.z);
  if (a.npc > 0) { gadd(b + 20, a.npc); gmin(b + 18, a.pcr.x); gmax(b + 19, a.pcr.y); }
}
[numthreads(8,8,1)]
void main(uint3 tid : SV_DispatchThreadID, uint3 grp : SV_GroupID, uint gi : SV_GroupIndex) {
  // This group covers one 64x64 px tile. A group whose dirty bit is clear has not changed since the frame
  // that last classified it: keep that frame's cached per-group result and do nothing.
  uint gid = grp.y * ((nw + 63) / 64) + grp.x;
  uint gw = gid >> 5;
  if (((gd[gw >> 2][gw & 3] >> (gid & 31)) & 1u) == 0u) return;
  for (uint i = gi; i < SLOTS; i += 64) g[i] = 0;
  GroupMemoryBarrierWithGroupSync();
  uint nchk = 0, nmask = 0, nbord = 0, nwall = 0, nun = 0, nhid = 0, ntb = 0, npriv = 0, nmiss = 0, nbok = 0, nbbad = 0, nbstray = 0;
  uint4 ub = uint4(0xFFFFFFFF, 0xFFFFFFFF, 0, 0);
  uint cw = 99;
  Acc a = fresh();
  // Cull per block: only stand-ins (and their border rings) touching this 8x8 block are tested per pixel.
  int2 c0 = tomon(tid.x * BLK, tid.y * BLK), c1 = tomon(tid.x * BLK + BLK - 1, tid.y * BLK + BLK - 1);
  int4 blk = int4(min(c0.x, c1.x), min(c0.y, c1.y), max(c0.x, c1.x) + 1, max(c0.y, c1.y) + 1);
  uint near = 0;
  // have[w]: candidate slots that drew a stand-in for window w (constant per dispatch).
  uint have[8] = { 0, 0, 0, 0, 0, 0, 0, 0 };
  for (uint q0 = 0; q0 < npx; q0++) {
    int4 r = pc[q0];
    have[po[q0].z & 7] |= 1u << uint(po[q0].w);
    if (r.x - 2 < blk.z && blk.x < r.z + 2 && r.y - 2 < blk.w && blk.y < r.w + 2) near |= 1u << q0;
  }
  uint near_b = 0;
  for (uint b0 = 0; b0 < nbdr; b0++) {
    int4 r = br[b0];
    if (r.x - 2 < blk.z && blk.x < r.z + 2 && r.y - 2 < blk.w && blk.y < r.w + 2) {
      int4 inner = int4(r.x + ring.y, r.y + ring.y, r.z - ring.y, r.w - ring.y);
      bool all_inner = blk.x >= inner.x && blk.z <= inner.z && blk.y >= inner.y && blk.w <= inner.w;
      if (!all_inner) near_b |= 1u << b0;
    }
  }
  for (uint k = 0; k < BLK * BLK; k++) {
    uint nx = tid.x * BLK + (k % BLK), ny = tid.y * BLK + (k / BLK);
    if (nx >= nw || ny >= nh) continue;
    int2 s2 = tomon(nx, ny);
    int sx = s2.x, sy = s2.y;
    bool masked = inr(sx, sy, cur);
    bool ontask = false;
    for (uint t = 0; t < ntask; t++) ontask = ontask || inr(sx, sy, task[t]);
    masked = masked || ontask;
    for (uint q = 0; q < nfm; q++) masked = masked || inr(sx, sy, fm[q]);
    if (masked) {
      nmask++;
      // The taskbar is masked, but a Planor border or cue colour on it is still a finding.
      if (ontask && !inr(sx, sy, cur)) {
        uint3 tc = uint3(round(saturate(F.Load(int3(nx, ny, 0)).rgb) * 255.0));
        uint tv = tc.r | (tc.g << 8) | (tc.b << 16);
        for (uint u = 0; u < ncue; u++) if (tv == cue[u]) ntb++;
      }
      continue;
    }
    nchk++;
    // Inside the always-on-top (privileged) window nothing may cover it: no border zone, every pixel its pattern.
    bool in_priv = privid != 0 && inr(sx, sy, pr);
    if (in_priv) {
      uint3 pc3 = uint3(round(saturate(F.Load(int3(nx, ny, 0)).rgb) * 255.0));
      bool own = ((pc3.b & 0xF8) == 0x40 && (pc3.b & 7) == privid) || ((pc3.b & 0x80) != 0 && ((pc3.b >> 4) & 7) == privid);
      if (!own) { npriv++; continue; }
    }
    bool border = false;
    if (!in_priv) {
      for (uint w = 1; w <= 6 && !border; w++) {
        if (w != privid && ((openmask >> w) & 1) != 0 && inring(sx, sy, wr[w])) border = true;
      }
      for (uint m = near; m != 0 && !border; m &= m - 1) { uint q = firstbitlow(m);
        if (inring(sx, sy, pc[q])) border = true;
      }
      for (uint bm = near_b; bm != 0 && !border; bm &= bm - 1) { uint bq = firstbitlow(bm);
        if (inr(sx, sy, bcl[bq]) && inring(sx, sy, br[bq])) border = true;
      }
    }
    if (border) {
      if (slotmask != 0) {
        uint3 bc3 = uint3(round(saturate(F.Load(int3(nx, ny, 0)).rgb) * 255.0));
        uint bv = bc3.r | (bc3.g << 8) | (bc3.b << 16);
        uint exp_slots = 0;
        bool bmatch = false;
        bool near_exp = false;
        for (uint bm = near_b; bm != 0; bm &= bm - 1) {
          uint bq = firstbitlow(bm);
          int bsw = int(bc[bq].z), bin = int(bc[bq].w);
          if (in_solid_border(sx, sy, br[bq], bcl[bq], bsw, bin) || in_solid_corner(sx, sy, br[bq], bcl[bq], bsw, bin)) {
            exp_slots |= 1u << bc[bq].y;
            if (bv == bc[bq].x) bmatch = true;
          }
          if (inr(sx, sy, bcl[bq]) && inring(sx, sy, br[bq])) near_exp = true;
        }
        if (exp_slots == slotmask) {
          if (bmatch) nbok++;
          else nbbad++;
        } else {
          nbord++;
          if (!near_exp) {
            for (uint u = 0; u < ncue; u++) if (bv == cue[u]) nbstray++;
          }
        }
      } else {
        nbord++;
      }
      continue;
    }
    uint3 c = uint3(round(saturate(F.Load(int3(nx, ny, 0)).rgb) * 255.0));
    uint w2 = 99; bool counter = false;
    if ((c.b & 0xF8) == 0x40) { w2 = c.b & 7; counter = true; }
    else if ((c.b & 0x80) != 0) { w2 = (c.b >> 4) & 7; }
    if (w2 != 99 && ((openmask >> w2) & 1) == 0) w2 = 99;
    if (w2 == 99) {
      if ((c.r | (c.g << 8) | (c.b << 16)) == wall) {
        nwall++;
        // Wallpaper inside an on-screen window's own rect, outside every stand-in: the window is missing.
        bool instand = false;
        for (uint m = near; m != 0 && !instand; m &= m - 1) { uint q = firstbitlow(m); instand = inr(sx, sy, pc[q]); }
        if (!instand) {
          bool inwin = false;
          for (uint w = 1; w <= 6 && !inwin; w++) inwin = w != privid && ((openmask >> w) & 1) != 0 && inr(sx, sy, wr[w]);
          if (inwin) nmiss++;
        }
        // Wallpaper inside a window's stand-in in every candidate Planor frame: a hole in the picture.
        if (near != 0) {
          uint inside[8] = { 0, 0, 0, 0, 0, 0, 0, 0 };
          for (uint m = near; m != 0; m &= m - 1) {
            uint q = firstbitlow(m);
            if (inr(sx, sy, pc[q])) inside[po[q].z & 7] |= 1u << uint(po[q].w);
          }
          bool hid = false;
          for (uint w = 1; w <= 6; w++) hid = hid || (have[w] != 0 && have[w] == slotmask && inside[w] == have[w]);
          if (hid) nhid++;
        }
      } else {
        nun++;
        uint ux = uint(sx + BIAS), uy = uint(sy + BIAS);
        ub = uint4(min(ub.x, ux), min(ub.y, uy), max(ub.z, ux + 1), max(ub.w, uy + 1));
      }
      continue;
    }
    if (w2 != cw) {
      if (cw != 99) flushw(cw, a);
      cw = w2; a = fresh();
    }
    a.n++;
    uint vx = uint(sx + BIAS), vy = uint(sy + BIAS);
    a.bb = uint4(min(a.bb.x, vx), min(a.bb.y, vy), max(a.bb.z, vx + 1), max(a.bb.w, vy + 1));
    if (counter) {
      uint cv = c.r | (c.g << 8);
      // A counter inside one of this window's stand-ins is captured content (it may lag): tracked apart.
      bool cin = false;
      for (uint m = near; m != 0 && !cin; m &= m - 1) { uint q = firstbitlow(m); cin = uint(po[q].z) == w2 && inr(sx, sy, pc[q]); }
      if (cin) { a.npc++; a.pcr = uint2(min(a.pcr.x, cv), max(a.pcr.y, cv)); }
      else { a.nc++; a.cr = uint2(min(a.cr.x, cv), max(a.cr.y, cv)); }
      continue;
    }
    uint px = (((c.b >> 2) & 3) << 8) | c.r, py = ((c.b & 3) << 8) | c.g;
    // Inside a stand-in Planor drew for this window: the pixel must sit where one of those stand-ins puts it.
    bool inpx = false; uint okmask = 0;
    for (uint m = near; m != 0; m &= m - 1) { uint q = firstbitlow(m);
      if (uint(po[q].z) != w2 || !inr(sx, sy, pc[q])) continue;
      inpx = true;
      if (m1024(sx - po[q].x) == px && m1024(sy - po[q].y) == py) okmask |= 1u << uint(po[q].w);
    }
    bool at_os = m1024(sx - wr[w2].x) == px && m1024(sy - wr[w2].y) == py;
    // The window itself, at its OS rect, showing where a stand-in was planned: the window already landed (it is
    // judged as the window, against Planor's placements), not a misplaced stand-in.
    // A pixel exactly where the window itself is (its OS rect) is the window: it shows through gaps between stand-ins
    // or has already landed. It is judged as the window, against Planor's placements.
    if (inpx && at_os) inpx = false;
    // Outside its stand-ins, the window still composed at its previous rect for one composition after it moved.
    if (!inpx && !at_os && inr(sx, sy, wp[w2]) && m1024(sx - wp[w2].x) == px && m1024(sy - wp[w2].y) == py) at_os = true;
    bool bad;
    if (inpx) {
      a.np++;
      bad = okmask == 0;
      if (bad) a.npm++;
      a.ms += uint3(okmask & 1, (okmask >> 1) & 1, (okmask >> 2) & 1);
    } else {
      bad = !at_os;
      if (bad) a.nm++;
    }
    if (bad && !inpx) {
      uint ox = m1024(sx - int(px)), oy = m1024(sy - int(py));
      a.mo = uint4(min(a.mo.x, ox), max(a.mo.y, ox), min(a.mo.z, oy), max(a.mo.w, oy));
    }
  }
  if (cw != 99) flushw(cw, a);
  gadd(0, nchk); gadd(1, nmask); gadd(2, nbord); gadd(3, nwall); gadd(9, nhid); gadd(10, ntb); gadd(11, npriv); gadd(12, nmiss); gadd(13, nbok); gadd(14, nbbad); gadd(15, nbstray);
  if (nun > 0) { gadd(4, nun); gmin(5, ub.x); gmin(6, ub.y); gmax(7, ub.z); gmax(8, ub.w); }
  GroupMemoryBarrierWithGroupSync();
  // Per-group result into the persistent output buffer: the CPU merges groups (sum slots add, min/max slots
  // take the max of the stored values; min slots hold 0xFFFFFFFF - min) into the frame totals.
  uint base = gid * SLOTS;
  for (uint j = gi; j < SLOTS; j += 64) O.Store((base + j) * 4, g[j]);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    rot: u32,
    nw: u32,
    nh: u32,
    openmask: u32,
    mx: i32,
    my: i32,
    wall: u32,
    ntask: u32,
    cur: [i32; 4],
    task: [[i32; 4]; 4],
    wr: [[i32; 4]; 8],
    ring: [i32; 4],
    /// Stand-in rects `[x0, y0, x1, y1)` Planor drew in the candidate frames.
    pc: [[i32; 4]; MAX_PROXIES],
    /// Per stand-in: content origin `(x, y)` (where window pixel (0, 0) would land), pattern id, candidate slot.
    po: [[i32; 4]; MAX_PROXIES],
    npx: u32,
    /// Bit k set: candidate slot k exists (a Planor frame that may be on screen).
    slotmask: u32,
    ncue: u32,
    /// Pattern id of the always-on-top (privileged) test window, 0 if none.
    privid: u32,
    /// Planor border/cue colours (0x00BBGGRR as read from the frame), searched for on the masked taskbar.
    cue: [u32; 4],
    /// Its rect `[x0, y0, x1, y1)`.
    pr: [i32; 4],
    /// 64x64 groups per row; group `gid = gy * ngx + gx` is classified only when its bit in `gd` is set,
    /// otherwise its previous per-group result stays cached in the output buffer (#125).
    ngx: u32,
    gpad: [u32; 3],
    gd: [[u32; 4]; GDW4],
    /// Per window: its previous rect `[x0, y0, x1, y1)` for 25 ms after it moved, else empty.
    wp: [[i32; 4]; 8],
    /// Rects another Planor instance (the user's own daemon) draws its overlay in: peeks and borders. Masked.
    nfm: u32,
    fpad: [u32; 3],
    fm: [[i32; 4]; MAX_FOREIGN],
    /// Expected Planor borders on this monitor across the candidate frames (#124).
    nbdr: u32,
    bpad: [u32; 3],
    br: [[i32; 4]; MAX_BORDERS],
    bcl: [[i32; 4]; MAX_BORDERS],
    /// `[rgb_packed, slot, solid_w_px, corner_inset_px]`.
    bc: [[u32; 4]; MAX_BORDERS],
}

/// Whether output slot `j` merges across groups by addition (else by max; min slots store `0xFFFFFFFF - min`).
fn slot_is_add(j: usize) -> bool {
    if j < GEN {
        j <= 4 || j >= 9
    } else {
        let s = (j - GEN) % STRIDE;
        s <= 1 || s == 10 || (13..=17).contains(&s) || s == 20
    }
}

/// Mark the groups a native-space rect `[x0, y0, x1, y1)` covers as dirty.
fn mark_rect(p: &mut Params, ngx: u32, ngy: u32, r: [i32; 4]) {
    let gx0 = (r[0].max(0) as u32 / 64).min(ngx.saturating_sub(1));
    let gy0 = (r[1].max(0) as u32 / 64).min(ngy.saturating_sub(1));
    let gx1 = ((r[2] - 1).max(0) as u32 / 64).min(ngx.saturating_sub(1));
    let gy1 = ((r[3] - 1).max(0) as u32 / 64).min(ngy.saturating_sub(1));
    let mut gy = gy0;
    while gy <= gy1 {
        let mut gx = gx0;
        while gx <= gx1 {
            let gid = (gy * ngx + gx) as usize;
            if gid < MAX_GROUPS {
                p.gd[gid >> 7][(gid >> 5) & 3] |= 1 << (gid & 31);
            }
            gx += 1;
        }
        gy += 1;
    }
}

/// Inverse of the shader's `tomon`: a desktop point to the native (unrotated) texture point.
fn desk_to_native(rot: u32, nw: u32, nh: u32, mx: i32, my: i32, d: [i32; 2]) -> [i32; 2] {
    let (dx, dy) = (d[0] - mx, d[1] - my);
    match rot {
        2 => [dy, nh as i32 - 1 - dx],
        3 => [nw as i32 - 1 - dx, nh as i32 - 1 - dy],
        4 => [nw as i32 - 1 - dy, dx],
        _ => [dx, dy],
    }
}

/// Mark the groups a desktop rect `[x0, y0, x1, y1)` covers (grown by `pad` px for border rings) as dirty.
fn mark_desk(p: &mut Params, pad: i32, r: [i32; 4]) {
    if r[2] <= r[0] || r[3] <= r[1] {
        return;
    }
    let ngx = p.nw.div_ceil(64);
    let ngy = p.nh.div_ceil(64);
    let a = desk_to_native(p.rot, p.nw, p.nh, p.mx, p.my, [r[0] - pad, r[1] - pad]);
    let b = desk_to_native(
        p.rot,
        p.nw,
        p.nh,
        p.mx,
        p.my,
        [r[2] - 1 + pad, r[3] - 1 + pad],
    );
    let (x0, x1) = (a[0].min(b[0]), a[0].max(b[0]) + 1);
    let (y0, y1) = (a[1].min(b[1]), a[1].max(b[1]) + 1);
    if x1 <= 0 || y1 <= 0 || x0 >= p.nw as i32 || y0 >= p.nh as i32 {
        return;
    }
    mark_rect(p, ngx, ngy, [x0, y0, x1, y1]);
}

/// A cached group result is only valid while what the group is judged against is unchanged. Where the plan
/// differs from the previous dispatch (a window moved/opened/closed, a stand-in changed, the cursor box,
/// taskbar or privileged rect moved), mark both the old and the new area dirty; a change to a global
/// setting marks everything.
fn mark_plan_changes(p: &mut Params, prev: &Params) {
    const PAD: i32 = 16;
    if p.rot != prev.rot
        || p.nw != prev.nw
        || p.nh != prev.nh
        || p.mx != prev.mx
        || p.my != prev.my
        || p.wall != prev.wall
        || p.ring != prev.ring
        || p.ncue != prev.ncue
        || p.cue != prev.cue
        || p.privid != prev.privid
    {
        p.gd = [[u32::MAX; 4]; GDW4];
        return;
    }
    for w in 0..8 {
        let (on, was) = ((p.openmask >> w) & 1, (prev.openmask >> w) & 1);
        if on != was || (on == 1 && p.wr[w] != prev.wr[w]) {
            let (a, b) = (p.wr[w], prev.wr[w]);
            if on == 1 {
                mark_desk(p, PAD, a);
            }
            if was == 1 {
                mark_desk(p, PAD, b);
            }
        }
        if p.wp[w] != prev.wp[w] {
            let (c, d) = (p.wp[w], prev.wp[w]);
            mark_desk(p, PAD, c);
            mark_desk(p, PAD, d);
        }
    }
    let n = (p.npx as usize).min(MAX_PROXIES);
    let m = (prev.npx as usize).min(MAX_PROXIES);
    if n != m
        || p.slotmask != prev.slotmask
        || p.pc[..n] != prev.pc[..m]
        || p.po[..n] != prev.po[..m]
    {
        for q in 0..n {
            let r = p.pc[q];
            mark_desk(p, PAD, r);
        }
        for r in prev.pc.iter().take(m) {
            mark_desk(p, PAD, *r);
        }
    }
    if p.cur != prev.cur {
        let (a, b) = (p.cur, prev.cur);
        mark_desk(p, 0, a);
        mark_desk(p, 0, b);
    }
    if p.nfm != prev.nfm || p.fm != prev.fm {
        for q in 0..MAX_FOREIGN {
            let (a, b) = (p.fm[q], prev.fm[q]);
            mark_desk(p, 0, a);
            mark_desk(p, 0, b);
        }
    }
    if p.pr != prev.pr {
        let (a, b) = (p.pr, prev.pr);
        mark_desk(p, PAD, a);
        mark_desk(p, PAD, b);
    }
    if p.ntask != prev.ntask || p.task != prev.task {
        for t in 0..4 {
            let (a, b) = (p.task[t], prev.task[t]);
            mark_desk(p, 0, a);
            mark_desk(p, 0, b);
        }
    }
    let bn = (p.nbdr as usize).min(MAX_BORDERS);
    let bm = (prev.nbdr as usize).min(MAX_BORDERS);
    if bn != bm
        || p.slotmask != prev.slotmask
        || p.br[..bn] != prev.br[..bm]
        || p.bcl[..bn] != prev.bcl[..bm]
        || p.bc[..bn] != prev.bc[..bm]
    {
        for q in 0..bn {
            let r = p.br[q];
            mark_desk(p, PAD, r);
        }
        for r in prev.br.iter().take(bm) {
            mark_desk(p, PAD, *r);
        }
        // If borders changed, unfocused window rings may also change stray-border classification.
        for w in 0..8 {
            if ((p.openmask >> w) & 1) != 0 {
                let r = p.wr[w];
                mark_desk(p, PAD, r);
            }
        }
    }
}

/// Count the groups whose dirty bit is set.
fn count_dirty(p: &Params) -> u32 {
    let n = (p.nw.div_ceil(64) * p.nh.div_ceil(64)) as usize;
    (0..n.min(MAX_GROUPS))
        .map(|g| (p.gd[g >> 7][(g >> 5) & 3] >> (g & 31)) & 1)
        .sum()
}

/// Inputs for one dirty-region pass: the duplication, the frame params, the native geometry, the cursor
/// box, the rect buffers and whether every group must be marked.
struct DirtyPass<'a> {
    dupl: &'a IDXGIOutputDuplication,
    p: &'a mut Params,
    rot: u32,
    w: u32,
    h: u32,
    cur: Option<[i32; 4]>,
    drects: &'a mut [windows::Win32::Foundation::RECT],
    mrects: &'a mut [DXGI_OUTDUPL_MOVE_RECT],
    full: bool,
}

/// Fill `p.gd` from DXGI's dirty/move rects (everything that changed since the previous acquired frame).
/// Falls back to marking every group when the rects overflow, on error, or when `full` is set. The cursor
/// mask box is always marked so a region the cursor left is re-checked even if DWM under-reports.
/// Returns (dirty groups, all groups).
unsafe fn collect_dirty(pass: DirtyPass<'_>) -> (u32, u32) {
    let DirtyPass {
        dupl,
        p,
        rot,
        w,
        h,
        cur,
        drects,
        mrects,
        full,
    } = pass;
    unsafe {
        let ngx = w.div_ceil(64);
        let ngy = h.div_ceil(64);
        let ngroups = (ngx * ngy) as usize;
        p.ngx = ngx;
        p.gd = [[0; 4]; GDW4];
        let mut all = full || ngroups > MAX_GROUPS;
        if !all {
            let mut need = 0u32;
            match dupl.GetFrameDirtyRects(
                std::mem::size_of_val(drects) as u32,
                drects.as_mut_ptr(),
                &mut need,
            ) {
                Ok(()) => {
                    let n = (need as usize
                        / std::mem::size_of::<windows::Win32::Foundation::RECT>())
                    .min(drects.len());
                    for r in &drects[..n] {
                        mark_rect(p, ngx, ngy, [r.left, r.top, r.right, r.bottom]);
                    }
                }
                Err(_) => all = true,
            }
        }
        if !all {
            let mut need = 0u32;
            match dupl.GetFrameMoveRects(
                std::mem::size_of_val(mrects) as u32,
                mrects.as_mut_ptr(),
                &mut need,
            ) {
                Ok(()) => {
                    let n = (need as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>())
                        .min(mrects.len());
                    for mr in &mrects[..n] {
                        let d = mr.DestinationRect;
                        mark_rect(p, ngx, ngy, [d.left, d.top, d.right, d.bottom]);
                        mark_rect(
                            p,
                            ngx,
                            ngy,
                            [
                                mr.SourcePoint.x,
                                mr.SourcePoint.y,
                                mr.SourcePoint.x + (d.right - d.left),
                                mr.SourcePoint.y + (d.bottom - d.top),
                            ],
                        );
                    }
                }
                Err(_) => all = true,
            }
        }
        if let Some(c) = cur {
            let n0 = desk_to_native(rot, w, h, p.mx, p.my, [c[0], c[1]]);
            let n1 = desk_to_native(rot, w, h, p.mx, p.my, [c[2], c[3]]);
            mark_rect(
                p,
                ngx,
                ngy,
                [
                    n0[0].min(n1[0]),
                    n0[1].min(n1[1]),
                    n0[0].max(n1[0]),
                    n0[1].max(n1[1]),
                ],
            );
        }
        if all {
            for gid in 0..ngroups.min(MAX_GROUPS) {
                p.gd[gid >> 7][(gid >> 5) & 3] |= 1 << (gid & 31);
            }
        }
        let mut dirty = 0u32;
        for gid in 0..ngroups.min(MAX_GROUPS) {
            dirty += (p.gd[gid >> 7][(gid >> 5) & 3] >> (gid & 31)) & 1;
        }
        (dirty, ngroups.min(MAX_GROUPS) as u32)
    }
}

/// Per-window aggregate of one captured frame.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct WindowAgg {
    pub id: u32,
    /// Pattern + counter pixels of this window seen in the frame.
    pub pixels: u32,
    /// Pattern pixels that do not sit where the window's OS rect puts them.
    pub mismatched: u32,
    /// The origin (mod 1024) the mismatched pixels imply, `[x_min, x_max, y_min, y_max]`.
    pub mismatch_origin: Option<[u32; 4]>,
    /// Screen bounding box of the window's pixels `[x0, y0, x1, y1)`.
    pub bbox: Option<[i32; 4]>,
    pub counter_pixels: u32,
    /// Counter min..max over its counter pixels outside stand-ins; min != max: torn.
    pub counter: Option<[u32; 2]>,
    /// Pattern pixels inside a stand-in Planor drew for this window, how many sit where no candidate stand-in puts
    /// them, and how many match candidate slot 0 / 1 / 2.
    pub proxy_pixels: u32,
    pub proxy_mismatched: u32,
    pub proxy_slot_hits: [u32; 3],
    /// Counter range inside stand-ins (captured content; may lag the window).
    pub proxy_counter: Option<[u32; 2]>,
    pub proxy_counter_pixels: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FrameAgg {
    pub checked: u32,
    pub masked: u32,
    pub border_zone: u32,
    pub wallpaper: u32,
    pub unexpected: u32,
    pub unexpected_box: Option<[i32; 4]>,
    /// Wallpaper pixels where a window must show: inside an open window's OS rect, or inside its stand-in in every
    /// candidate frame (a hole in the picture).
    pub hidden: u32,
    /// Planor border/cue-coloured pixels on the (masked) taskbar.
    pub border_on_taskbar: u32,
    /// Pixels inside the always-on-top test window that are not its own content (something drew over it).
    pub privileged_covered: u32,
    /// Wallpaper pixels inside an on-screen window's rect, outside every stand-in (the window is not shown).
    pub window_missing: u32,
    /// Straight solid border pixels matching the planned border colour (certified, #124).
    #[serde(default)]
    pub border_ok: u32,
    /// Straight solid border pixels where every candidate frame expected a border but the colour did not match (#124).
    #[serde(default)]
    pub border_bad: u32,
    /// Planor border-coloured pixels inside a window ring where no candidate frame drew a border (#124).
    #[serde(default)]
    pub border_stray: u32,
    pub windows: Vec<WindowAgg>,
}

fn inv(v: u32) -> u32 {
    0xFFFF_FFFF - v
}

/// Decode the shader's output slots.
pub fn decode_slots(s: &[u32; SLOTS]) -> FrameAgg {
    let bx = |b: usize| -> Option<[i32; 4]> {
        (s[b + 2] != 0).then(|| {
            [
                inv(s[b]) as i32 - COORD_BIAS,
                inv(s[b + 1]) as i32 - COORD_BIAS,
                s[b + 2] as i32 - COORD_BIAS,
                s[b + 3] as i32 - COORD_BIAS,
            ]
        })
    };
    let mut windows = Vec::new();
    for id in pattern::IDS {
        let b = GEN + id as usize * STRIDE;
        if s[b] == 0 {
            continue;
        }
        windows.push(WindowAgg {
            id,
            pixels: s[b],
            mismatched: s[b + 1],
            mismatch_origin: (s[b + 1] > 0)
                .then(|| [inv(s[b + 2]), s[b + 3], inv(s[b + 4]), s[b + 5]]),
            bbox: bx(b + 6),
            counter_pixels: s[b + 10],
            counter: (s[b + 10] > 0).then(|| [inv(s[b + 11]), s[b + 12]]),
            proxy_pixels: s[b + 13],
            proxy_mismatched: s[b + 14],
            proxy_slot_hits: [s[b + 15], s[b + 16], s[b + 17]],
            proxy_counter_pixels: s[b + 20],
            proxy_counter: (s[b + 20] > 0).then(|| [inv(s[b + 18]), s[b + 19]]),
        });
    }
    FrameAgg {
        checked: s[0],
        masked: s[1],
        border_zone: s[2],
        wallpaper: s[3],
        unexpected: s[4],
        unexpected_box: bx(5),
        hidden: s[9],
        border_on_taskbar: s[10],
        privileged_covered: s[11],
        window_missing: s[12],
        border_ok: s[13],
        border_bad: s[14],
        border_stray: s[15],
        windows,
    }
}

/// The coordinate congruent to `v_mod` (mod 1024) nearest to `hint`.
pub fn nearest_mod(v_mod: u32, hint: i32) -> i32 {
    let d = (v_mod as i32 - hint).rem_euclid(pattern::PERIOD);
    if d >= pattern::PERIOD / 2 {
        hint + d - pattern::PERIOD
    } else {
        hint + d
    }
}

// ------------------------------------------------------------------------------------------- pattern windows

/// A live pattern window: tileable (resizable, not tool/topmost), borderless client, no rounded corners, no DWM
/// border, flip-model swap chain presenting every vblank. Its rect is published for the border zones.
pub struct PatternWindow {
    pub id: u32,
    pub hwnd: AtomicI32,
    /// Screen rect `[x, y, w, h]` after the last WM_WINDOWPOSCHANGED.
    pub rect: Mutex<[i32; 4]>,
    /// The rect before the last change and the QPC µs of the change: DWM may compose the window there for one more
    /// composition after GetWindowRect already reports the new rect.
    pub prev_rect: Mutex<([i32; 4], i64)>,
    pub presents: AtomicU32,
    /// (counter, PresentRefreshCount) per present, for attributing repeats to the window itself.
    pub stats: Mutex<Vec<(u32, u32)>>,
    /// QPC µs after each Present returned, index = counter - 1.
    pub present_times: Mutex<Vec<i64>>,
    /// Always-on-top, not tiled, class `PRIVILEGED_CLASS`: stands in for a third-party privileged window (PiP,
    /// Always On Top, Task Manager) that Planor must never paint over.
    pub privileged: bool,
}

/// Class of the privileged test window. Deliberately not `Planor*`: Planor exempts its own classes from holes.
pub const PRIVILEGED_CLASS: &str = "VVPrivilegedPattern";

impl PatternWindow {
    pub fn new(id: u32) -> Self {
        Self {
            privileged: false,
            id,
            hwnd: AtomicI32::new(0),
            rect: Mutex::new([0; 4]),
            prev_rect: Mutex::new(([0; 4], 0)),
            presents: AtomicU32::new(0),
            stats: Mutex::new(Vec::new()),
            present_times: Mutex::new(Vec::new()),
        }
    }
}

/// Whether this process runs elevated (high integrity token).
pub fn self_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut n = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut e as *mut _ as _,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        );
        CloseHandle(tok);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// `planor-rec priv-window`: hosts only the always-on-top privileged pattern window in this (elevated) process so the
/// non-elevated verifier and isolated Planor face a real elevated window (P11). Writes `<info>` once the window exists
/// and exits when `<info>.stop` appears or after `seconds`.
pub fn run_priv_window(info: &Path, id: u32, at: [i32; 4], seconds: u64) -> std::io::Result<()> {
    capture::dpi_aware();
    let mut p = PatternWindow::new(id);
    p.privileged = true;
    let w = Arc::new(p);
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(2));
    let t = {
        let (w2, r, s) = (w.clone(), ready.clone(), stop.clone());
        std::thread::spawn(move || run_pattern_window(w2, at, r, s))
    };
    ready.wait();
    let hwnd = w.hwnd.load(Ordering::Relaxed);
    let _ = std::fs::remove_file(info);
    let tmp = info.with_extension("tmp");
    std::fs::write(
        &tmp,
        serde_json::json!({"hwnd": hwnd, "pid": std::process::id(), "elevated": self_elevated(), "id": id}).to_string(),
    )?;
    std::fs::rename(&tmp, info)?;
    let stop_file = info.with_extension("stop");
    let t0 = Instant::now();
    while !stop_file.exists() && t0.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = t.join();
    Ok(())
}

/// Launch the elevated helper through `sudo` (inline mode) and mirror its window as a remote privileged pattern window.
fn spawn_elevated_priv(
    out: &Path,
    id: u32,
    at: [i32; 4],
    seconds: u64,
) -> std::io::Result<(std::process::Child, Arc<PatternWindow>, [i32; 2])> {
    let info = out.join("priv-window.json");
    let exe = std::env::current_exe()?;
    let child = std::process::Command::new("sudo")
        .arg(exe)
        .arg("priv-window")
        .args(["--info".as_ref(), info.as_os_str()])
        .args(["--id", &id.to_string()])
        .args([
            "--rect",
            &format!("{},{},{},{}", at[0], at[1], at[2], at[3]),
        ])
        .args(["--seconds", &seconds.to_string()])
        .stdin(std::process::Stdio::null())
        .spawn()?;
    let t0 = Instant::now();
    let v = loop {
        if let Ok(s) = std::fs::read_to_string(&info)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&s)
        {
            break v;
        }
        if t0.elapsed() > Duration::from_secs(20) {
            return Err(std::io::Error::other(
                "elevated priv-window did not start (sudo failed or UAC refused)",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut p = PatternWindow::new(id);
    p.privileged = true;
    p.hwnd
        .store(v["hwnd"].as_i64().unwrap_or(0) as i32, Ordering::Relaxed);
    let elevated = v["elevated"].as_bool().unwrap_or(false);
    Ok((
        child,
        Arc::new(p),
        [elevated as i32, v["pid"].as_i64().unwrap_or(0) as i32],
    ))
}

/// Follow a remote window's rect with `GetWindowRect` (the owning process is elevated; reading a rect is allowed).
fn mirror_remote_rect(w: Arc<PatternWindow>, stop: Arc<AtomicBool>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
    while !stop.load(Ordering::Relaxed) {
        let h = w.hwnd.load(Ordering::Relaxed) as isize as *mut core::ffi::c_void;
        let mut rc = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(h, &mut rc) } != 0 {
            let mut r = w.rect.lock().unwrap();
            let nr = [rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top];
            if *r != nr {
                *w.prev_rect.lock().unwrap() = (*r, util::qpc_us());
                *r = nr;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub fn pattern_class() -> String {
    format!("PlanorSentinelVerify_p{}", std::process::id())
}

mod wnd {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    pub unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match m {
                // Client area = whole window: no caption, no frame pixels that are not pattern.
                WM_NCCALCSIZE if w != 0 => 0,
                WM_ERASEBKGND => 1,
                WM_CLOSE => 0,
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }
}

fn d3d() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let (mut d, mut c) = (None, None);
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            Some(&mut c),
        )?;
        Ok((d.unwrap(), c.unwrap()))
    }
}

/// Injected fault bar: a topmost focus-blue strip shown 500 ms every 2 s at `bar` (x, y, w, h).
fn run_fault_bar(bar: [i32; 4], stop: Arc<AtomicBool>) {
    use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = format!("PlanorSentinelVerifyFault_p{}", std::process::id())
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let [r, g, b] = BORDER_COLOURS[0];
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinst,
            hbrBackground: CreateSolidBrush(r as u32 | (g as u32) << 8 | (b as u32) << 16),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            bar[0],
            bar[1],
            bar[2],
            bar[3],
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        let mut msg: MSG = std::mem::zeroed();
        let t0 = Instant::now();
        let mut shown = false;
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
            let phase = t0.elapsed().as_millis() % 2000;
            let want = (1000..1500).contains(&phase);
            if want != shown {
                ShowWindow(h, if want { SW_SHOWNOACTIVATE } else { SW_HIDE });
                shown = want;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        DestroyWindow(h);
    }
}

/// Verifier-side injected fault `skip_step` (set by `--inject skip_step`).
static SKIP_STEP: AtomicBool = AtomicBool::new(false);

fn run_pattern_window(
    w: Arc<PatternWindow>,
    at: [i32; 4],
    ready: Arc<Barrier>,
    stop: Arc<AtomicBool>,
) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    let mut ready = Some(ready);
    let r: windows::core::Result<()> = (|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let name = if w.privileged {
            PRIVILEGED_CLASS.to_string()
        } else {
            pattern_class()
        };
        let class: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd::proc),
            hInstance: hinst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | if w.privileged { WS_EX_TOPMOST } else { 0 },
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_THICKFRAME | WS_VISIBLE,
            at[0],
            at[1],
            at[2],
            at[3],
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        let pref: u32 = 1; // DWMWCP_DONOTROUND
        DwmSetWindowAttribute(h, 33, &pref as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        DwmSetWindowAttribute(h, 34, &none as *const _ as _, 4);
        w.hwnd.store(h as i32, Ordering::Relaxed);
        let (dev, ctx) = d3d()?;
        let factory: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let mut size = (0i32, 0i32);
        let mut sc: Option<IDXGISwapChain1> = None;
        let mut pat: Option<ID3D11Texture2D> = None;
        let mut col = Vec::new();
        let mut counter: u32 = 0;
        let mut msg: MSG = std::mem::zeroed();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let mut rc = std::mem::zeroed();
            GetWindowRect(h, &mut rc);
            let now = (rc.right - rc.left, rc.bottom - rc.top);
            {
                let mut r = w.rect.lock().unwrap();
                let nr = [rc.left, rc.top, now.0, now.1];
                if *r != nr {
                    *w.prev_rect.lock().unwrap() = (*r, util::qpc_us());
                    *r = nr;
                }
            }
            let now = (
                now.0.clamp(16, pattern::MAX_SIZE),
                now.1.clamp(16, pattern::MAX_SIZE),
            );
            if now != size {
                size = now;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.0 as u32,
                    Height: size.1 as u32,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_NONE,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                };
                match &sc {
                    Some(s) => s.ResizeBuffers(
                        2,
                        size.0 as u32,
                        size.1 as u32,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )?,
                    None => {
                        sc = Some(factory.CreateSwapChainForHwnd(
                            &dev,
                            HWND(h as _),
                            &desc,
                            None,
                            None,
                        )?)
                    }
                }
                let mut px = vec![0u8; (size.0 * size.1 * 4) as usize];
                pattern::fill_bgra(w.id, size.0, size.1, 0, &mut px);
                let td = D3D11_TEXTURE2D_DESC {
                    Width: size.0 as u32,
                    Height: size.1 as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: px.as_ptr() as _,
                    SysMemPitch: (size.0 * 4) as u32,
                    SysMemSlicePitch: 0,
                };
                let mut t = None;
                dev.CreateTexture2D(&td, Some(&init), Some(&mut t))?;
                pat = t;
                col = vec![0u8; (pattern::COUNTER_COLUMN * size.1 * 4) as usize];
            }
            let sc = sc.as_ref().unwrap();
            counter = counter.wrapping_add(1);
            // Injected fault `skip_step`: every window skips one counter value every 120 presents (a lost step).
            if SKIP_STEP.load(Ordering::Relaxed) && counter.is_multiple_of(120) {
                counter = counter.wrapping_add(1);
                // The skipped value was never presented: a sentinel time far in the past (never "superseded").
                w.present_times.lock().unwrap().push(i64::MIN / 4);
            }
            pattern::fill_counter_bgra(w.id, size.1, counter, &mut col);
            let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
            ctx.CopyResource(&bb, pat.as_ref().unwrap());
            ctx.UpdateSubresource(
                &bb,
                0,
                Some(&D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: pattern::COUNTER_COLUMN as u32,
                    bottom: size.1 as u32,
                    back: 1,
                }),
                col.as_ptr() as _,
                (pattern::COUNTER_COLUMN * 4) as u32,
                0,
            );
            drop(bb);
            sc.Present(1, DXGI_PRESENT(0)).ok()?;
            w.present_times.lock().unwrap().push(util::qpc_us());
            w.presents.fetch_add(1, Ordering::Relaxed);
            let mut st = DXGI_FRAME_STATISTICS::default();
            if sc.GetFrameStatistics(&mut st).is_ok() {
                w.stats
                    .lock()
                    .unwrap()
                    .push((counter, st.PresentRefreshCount));
            }
            // The case holes exist for (#106): the always-on-top app sits *below* Planor's topmost overlay hosts, so
            // only a hole keeps borders off it. Keep the privileged window directly under the lowest
            // `Planor.Composition` host (still above every normal window).
            if w.privileged && counter % 30 == 1 {
                let mut cur = GetTopWindow(std::ptr::null_mut());
                let mut lowest_host = std::ptr::null_mut();
                let host: Vec<u16> = "Planor.Composition".encode_utf16().collect();
                while !cur.is_null() {
                    if GetWindowLongW(cur, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0 {
                        break;
                    }
                    let mut c = [0u16; 64];
                    let n = GetClassNameW(cur, c.as_mut_ptr(), 64).max(0) as usize;
                    if c[..n] == host[..] {
                        lowest_host = cur;
                    }
                    cur = GetWindow(cur, GW_HWNDNEXT);
                }
                if !lowest_host.is_null() {
                    SetWindowPos(
                        h,
                        lowest_host,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            if let Some(r) = ready.take() {
                r.wait();
            }
        }
        DestroyWindow(h);
        Ok(())
    })();
    if let Some(r) = ready.take() {
        r.wait();
    }
    if let Err(e) = r {
        eprintln!("pattern window {}: {e}", w.id);
    }
}

/// Plain wallpaper-coloured windows over every monitor's work area, below the pattern windows. Planor never tiles
/// them (no WS_THICKFRAME, NOACTIVATE); the class keeps the user's real daemon off them.
/// Keep each backdrop directly below the lowest pattern window, above every other app: a window activated during
/// the run (seen live: a 6 px gap between tiles showed another app) must not show through as unexpected pixels.
/// `Z_OK` says the order was found correct on the last check; capture starts only once it is. `Z_BROKEN` holds the
/// QPC µs (found, fixed) of every check that found a foreign window above the backdrop.
static Z_OK: AtomicBool = AtomicBool::new(false);
static Z_BROKEN: Mutex<Vec<(i64, [i32; 4])>> = Mutex::new(Vec::new());
/// Class and rect of the foreign windows found above the backdrop (first 20), for the report.
static Z_WHO: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// QPC µs and kind (0 = pattern windows raised, 1 = backdrops re-inserted) of every z-order change the guard made.
static Z_FIX: Mutex<Vec<(i64, u8)>> = Mutex::new(Vec::new());
fn keep_below_patterns(
    backdrops: &[windows_sys::Win32::Foundation::HWND],
    windows: &[Arc<PatternWindow>],
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    // The privileged window is topmost: it sits above every normal window by itself, and re-inserting a topmost
    // window into the normal band from another thread deadlocked its thread at shutdown.
    let ids: Vec<isize> = windows
        .iter()
        .filter(|w| !w.privileged)
        .map(|w| w.hwnd.load(Ordering::Relaxed) as isize)
        .filter(|&h| h != 0)
        .collect();
    if ids.is_empty() {
        return;
    }
    unsafe {
        // Walk the z-order top-down: the last pattern window seen is the lowest; a backdrop must come right after it.
        // Walk the z-order top-down over normal (non-topmost) visible windows: only pattern windows may come before
        // the backdrops. Topmost windows (taskbar, Planor's overlay) are above every normal window anyway.
        let mut h = GetTopWindow(std::ptr::null_mut());
        let mut lowest = std::ptr::null_mut();
        let mut misplaced = false;
        // A backdrop above a pattern window (it was inserted below a window that stopped being the lowest): fixed by
        // moving the backdrops (this thread's own windows, instant), never by raising the pattern windows.
        let mut backdrop_high = false;
        let mut reached_backdrop = false;
        while !h.is_null() {
            if ids.contains(&(h as isize)) {
                lowest = h;
                if reached_backdrop {
                    backdrop_high = true;
                    // The harness's own backdrop covered a pattern window: an environment event, never Planor's fault.
                    if let Ok(mut b) = Z_BROKEN.lock() {
                        let mut r: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
                        GetWindowRect(h, &mut r);
                        b.push((util::qpc_us(), [r.left, r.top, r.right, r.bottom]));
                    }
                    if let Ok(mut s) = Z_WHO.lock()
                        && s.len() < 20
                    {
                        s.push("verifier backdrop above a pattern window".into());
                    }
                    if let Ok(mut z) = Z_FIX.lock() {
                        z.push((util::qpc_us(), 2));
                    }
                }
            } else if backdrops.contains(&h) {
                reached_backdrop = true;
            } else if !reached_backdrop
                && IsWindowVisible(h) != 0
                && IsIconic(h) == 0
                && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0
                && {
                    // Zero-area helpers (IME) show nothing.
                    let mut r = std::mem::zeroed();
                    GetWindowRect(h, &mut r);
                    r.right > r.left && r.bottom > r.top
                }
                && {
                    // Our own windows (a pattern window not registered yet) are not foreign.
                    let mut c = [0u16; 64];
                    let n = GetClassNameW(h, c.as_mut_ptr(), 64).max(0) as usize;
                    !String::from_utf16_lossy(&c[..n]).starts_with("PlanorSentinelVerify")
                }
            {
                let mut cloaked = 0u32;
                windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                    h,
                    14, // DWMWA_CLOAKED
                    &mut cloaked as *mut _ as _,
                    4,
                );
                if cloaked == 0 {
                    misplaced = true; // a foreign window above the backdrop
                    // Visible bounds (DWMWA_EXTENDED_FRAME_BOUNDS): GetWindowRect includes the invisible resize border,
                    // which reaches ~7 px into a neighbouring monitor.
                    let mut r: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
                    if windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                        h,
                        9,
                        &mut r as *mut _ as _,
                        std::mem::size_of::<windows_sys::Win32::Foundation::RECT>() as u32,
                    ) != 0
                    {
                        GetWindowRect(h, &mut r);
                    }
                    if let Ok(mut b) = Z_BROKEN.lock() {
                        b.push((util::qpc_us(), [r.left, r.top, r.right, r.bottom]));
                    }
                    if let Ok(mut s) = Z_WHO.lock()
                        && s.len() < 20
                    {
                        let mut c = [0u16; 128];
                        let n = GetClassNameW(h, c.as_mut_ptr(), 128).max(0) as usize;
                        s.push(format!(
                            "{} [{},{},{},{}]",
                            String::from_utf16_lossy(&c[..n]),
                            r.left,
                            r.top,
                            r.right,
                            r.bottom
                        ));
                    }
                }
            }
            h = GetWindow(h, GW_HWNDNEXT);
        }
        if lowest.is_null() {
            return;
        }
        if misplaced {
            // Raise the pattern windows (keeping their order) above every normal window, without activating them.
            let mut after = HWND_TOP;
            for &id in &ids {
                SetWindowPos(
                    id as _,
                    after,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
                after = id as _;
            }
            lowest = after;
            if let Ok(mut z) = Z_FIX.lock() {
                z.push((util::qpc_us(), 0));
            }
        }
        let below = GetWindow(lowest, GW_HWNDNEXT);
        if !misplaced && !backdrop_high && backdrops.contains(&below) {
            Z_OK.store(true, Ordering::Release);
            return;
        }
        Z_OK.store(false, Ordering::Release);
        if let Ok(mut z) = Z_FIX.lock() {
            z.push((util::qpc_us(), 1));
        }
        for &b in backdrops {
            SetWindowPos(
                b,
                lowest,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        // Repaired: confirm the order now, so a foreign window that keeps rising (seen: a full-screen app re-raising
        // itself every 50 ms) does not leave the start-of-capture check unconfirmed. Frames it reaches are re-labelled.
        if backdrops.contains(&GetWindow(lowest, GW_HWNDNEXT)) {
            Z_OK.store(true, Ordering::Release);
        }
    }
}

fn run_backdrop(
    areas: Vec<crate::Rect>,
    windows: Vec<Arc<PatternWindow>>,
    ready: Arc<Barrier>,
    stop: Arc<AtomicBool>,
) {
    use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    capture::dpi_aware();
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class: Vec<u16> = format!("PlanorSentinelVerifyBackdrop_p{}\0", std::process::id())
            .encode_utf16()
            .collect();
        let brush = CreateSolidBrush(
            WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16,
        );
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinst,
            hbrBackground: brush,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let mut hs = Vec::new();
        for a in &areas {
            let h = CreateWindowExW(
                WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                a.x,
                a.y,
                a.w,
                a.h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            let none: u32 = 0xFFFF_FFFE;
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                h,
                34,
                &none as *const _ as _,
                4,
            );
            let pref: u32 = 1;
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                h,
                33,
                &pref as *const _ as _,
                4,
            );
            ShowWindow(h, SW_SHOWNOACTIVATE);
            hs.push(h);
        }
        ready.wait();
        let mut msg: MSG = std::mem::zeroed();
        while !stop.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
            keep_below_patterns(&hs, &windows);
            std::thread::sleep(Duration::from_millis(10));
        }
        for h in hs {
            DestroyWindow(h);
        }
    }
}

// ------------------------------------------------------------------------------------------- capture + classify

#[derive(Clone, Debug, Default, Serialize)]
pub struct FrameRow {
    pub monitor: u32,
    pub seq: u64,
    pub present_us: i64,
    pub accumulated: u32,
    pub cursor: [i32; 2],
    /// The OS rect `[x0, y0, x1, y1)` of each open pattern window the frame was checked against (index = id).
    pub rects: Vec<(u32, [i32; 4])>,
    pub gpu_us: Option<f64>,
    /// Candidate Planor frames this frame was checked against (stand-ins), and whether the live plan was late.
    pub plan_frames: u32,
    pub plan_late: bool,
    pub proxy_overflow: bool,
    /// 64x64 groups re-classified this frame vs all groups (dirty-rect classification, #125): groups that did
    /// not change keep the verified result of the frame that last touched them.
    pub dirty_groups: u32,
    pub total_groups: u32,
    /// Native frame size (for evidence PNGs).
    #[serde(skip)]
    pub size: [u32; 2],
    pub agg: FrameAgg,
}

pub struct Shared {
    pub out: PathBuf,
    pub windows: Vec<Arc<PatternWindow>>,
    pub border_px: i32,
    pub radius_px: i32,
    pub taskbars: Vec<crate::Rect>,
    pub include_pointer: bool,
    pub include_taskbar: bool,
    /// Planor's frame records read live (stand-ins); `None` without an observation stream.
    pub plan: Option<Arc<LivePlan>>,
    /// Pattern window hwnd -> id.
    pub id_of: BTreeMap<isize, u32>,
    /// Planor border colours as 0x00BBGGRR.
    pub cue: Vec<u32>,
    /// Overlay rects of the user's own Planor daemon (read from its state, never changed), masked.
    pub foreign: Mutex<Vec<[i32; 4]>>,
}

fn cursor_pos() -> [i32; 2] {
    unsafe {
        let mut ci = windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO {
            cbSize: std::mem::size_of::<windows_sys::Win32::UI::WindowsAndMessaging::CURSORINFO>()
                as u32,
            ..std::mem::zeroed()
        };
        windows_sys::Win32::UI::WindowsAndMessaging::GetCursorInfo(&mut ci);
        [ci.ptScreenPos.x, ci.ptScreenPos.y]
    }
}

/// The masked cursor box: the arrow (up to 48x56 at 200 %) and its shadow (a few px left/above the hotspot),
/// covering both the previous and the current sampled position because the sample lags the composed frame (P3).
pub fn cursor_box(now: [i32; 2], prev: [i32; 2]) -> [i32; 4] {
    [
        now[0].min(prev[0]) - 16,
        now[1].min(prev[1]) - 16,
        now[0].max(prev[0]) + 64,
        now[1].max(prev[1]) + 72,
    ]
}

fn params(
    sh: &Shared,
    info: &capture::MonitorInfo,
    rot: u32,
    nw: u32,
    nh: u32,
    cur: Option<[i32; 4]>,
) -> (Params, Vec<(u32, [i32; 4])>) {
    let mut p = Params {
        rot,
        nw,
        nh,
        mx: info.rect.x,
        my: info.rect.y,
        wall: WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16,
        cur: cur.unwrap_or([0; 4]),
        ring: [sh.border_px + 2, sh.radius_px + sh.border_px + 2, 0, 0],
        ncue: sh.cue.len().min(4) as u32,
        cue: {
            let mut c = [0u32; 4];
            for (i, v) in sh.cue.iter().take(4).enumerate() {
                c[i] = *v;
            }
            c
        },
        ..Default::default()
    };
    if let Some(w) = sh.windows.iter().find(|w| w.privileged) {
        let [x, y, ww, hh] = *w.rect.lock().unwrap();
        if ww > 0 && hh > 0 {
            p.privid = w.id;
            p.pr = [x, y, x + ww, y + hh];
        }
    }
    {
        let fr = sh.foreign.lock().unwrap();
        for r in fr.iter().take(MAX_FOREIGN) {
            p.fm[p.nfm as usize] = *r;
            p.nfm += 1;
        }
    }
    if !sh.include_taskbar {
        for t in sh.taskbars.iter().take(4) {
            p.task[p.ntask as usize] = [t.x, t.y, t.x + t.w, t.y + t.h];
            p.ntask += 1;
        }
    }
    let mut rects = Vec::new();
    for w in &sh.windows {
        let [x, y, ww, hh] = *w.rect.lock().unwrap();
        if ww > 0 && hh > 0 && w.hwnd.load(Ordering::Relaxed) != 0 {
            p.openmask |= 1 << w.id;
            p.wr[w.id as usize] = [x, y, x + ww, y + hh];
            let (pr, at) = *w.prev_rect.lock().unwrap();
            if pr[2] > 0 && util::qpc_us() - at < 25_000 {
                p.wp[w.id as usize] = [pr[0], pr[1], pr[0] + pr[2], pr[1] + pr[3]];
            }
            rects.push((w.id, [x, y, x + ww, y + hh]));
        }
    }
    (p, rects)
}

// ------------------------------------------------------------------------------------------- live plan (stand-ins)

/// One Planor render frame as the verifier needs it: when DWM may first show it and the stand-ins it drew.
/// One border Planor drew in a render frame (desktop coordinates, #124).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanBorder {
    /// `[x0, y0, x1, y1)`.
    pub rect: [i32; 4],
    /// Clip rect `[x0, y0, x1, y1)` (monitor work area).
    pub clip: [i32; 4],
    /// Expected RGB packed as `R | (G << 8) | (B << 16)` (matches shader `F.Load().rgb`).
    pub color: u32,
    /// Number of 100%-opaque straight-edge pixels in the stroke.
    pub solid_w: u32,
    /// Distance from each corner excluded from straight-edge exact checking.
    pub inset: u32,
}

#[derive(Clone, Debug, Default)]
pub struct PlanFrame {
    /// QPC µs when DwmFlush returned: the frame's content is committed; the next composition can show it.
    pub flushed: i64,
    /// Stand-ins `(hwnd, rect [x0, y0, x1, y1), content origin [x, y])`.
    pub proxies: Vec<(isize, [i32; 4], [i32; 2])>,
    /// Borders drawn on the overlay in this frame (#124).
    pub borders: Vec<PlanBorder>,
}

/// Planor's frame records, read live from the growing `obs.jsonl` (the writer flushes every 5 ms drain).
#[derive(Default)]
pub struct LivePlan {
    frames: Mutex<Vec<PlanFrame>>,
    /// QPC µs of the newest record of any kind read so far: everything flushed before it has been read.
    seen_us: AtomicI64,
}

impl LivePlan {
    /// Parse one frame record line.
    pub fn parse_frame(v: &serde_json::Value) -> PlanFrame {
        let mut f = PlanFrame {
            flushed: v["flushed"].as_i64().unwrap_or(0),
            ..Default::default()
        };
        for p in v["proxies"].as_array().into_iter().flatten() {
            let Some(p) = p.as_array() else { continue };
            let g = |i: usize| p.get(i).and_then(|x| x.as_i64()).unwrap_or(0) as i32;
            let (x, y, w, h, sx, sy) = (g(1), g(2), g(3), g(4), g(5), g(6));
            f.proxies
                .push((g(0) as isize, [x, y, x + w, y + h], [x - sx, y - sy]));
        }
        for b in v["borders"].as_array().into_iter().flatten() {
            let Some(b) = b.as_array() else { continue };
            let g = |i: usize| b.get(i).and_then(|x| x.as_i64()).unwrap_or(0) as i32;
            let (x, y, w, h) = (g(0), g(1), g(2), g(3));
            let (cx, cy, cw, ch) = (g(4), g(5), g(6), g(7));
            let rgb = b.get(8).and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            let solid_w = b.get(9).and_then(|x| x.as_u64()).unwrap_or(2).clamp(1, 16) as u32;
            let rad_px = b.get(10).and_then(|x| x.as_u64()).unwrap_or(8).min(64) as u32;
            let r = (rgb >> 16) & 0xFF;
            let g_ch = (rgb >> 8) & 0xFF;
            let b_ch = rgb & 0xFF;
            f.borders.push(PlanBorder {
                rect: [x, y, x + w, y + h],
                clip: [cx, cy, cx + cw, cy + ch],
                color: r | (g_ch << 8) | (b_ch << 16),
                solid_w,
                inset: rad_px + solid_w + 2,
            });
        }
        f
    }

    /// Tail `path` until `stop`: append frame records, advance `seen_us`.
    pub fn tail(
        self: &Arc<Self>,
        path: PathBuf,
        stop: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        let me = self.clone();
        std::thread::spawn(move || {
            use std::io::{BufRead, Seek};
            let mut pos = 0u64;
            let mut partial = String::new();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(mut file) = std::fs::File::open(&path)
                    && file.seek(std::io::SeekFrom::Start(pos)).is_ok()
                {
                    let mut r = std::io::BufReader::new(file);
                    let mut line = String::new();
                    while let Ok(n) = r.read_line(&mut line) {
                        if n == 0 {
                            break;
                        }
                        pos += n as u64;
                        if !line.ends_with('\n') {
                            partial.push_str(&line);
                            line.clear();
                            continue;
                        }
                        let full = std::mem::take(&mut partial) + &line;
                        line.clear();
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&full) else {
                            continue;
                        };
                        if v["k"].as_str() == Some("frame") {
                            me.frames.lock().unwrap().push(Self::parse_frame(&v));
                        }
                        // Only the writer's heartbeat proves completeness: other records (spans) can be written after
                        // later-stamped ones.
                        if v["k"].as_str() == Some("tick")
                            && let Some(t) = v["t"].as_i64()
                        {
                            me.seen_us.fetch_max(t, Ordering::Relaxed);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    }

    /// Whether every frame Planor flushed before `t` has been read (records arrive in time order per writer drain;
    /// the watchdog's counter samples keep `seen_us` moving while Planor is idle).
    pub fn covers(&self, t: i64) -> bool {
        self.seen_us.load(Ordering::Relaxed) >= t
    }

    /// The Planor frames a composition may show; see `candidates_in`.
    pub fn candidates(&self, present: i64, period_us: i64) -> Vec<PlanFrame> {
        let frames = self.frames.lock().unwrap();
        candidates_in(&frames, present, period_us)
    }
}

/// The Planor frames the composition carrying `present` may show. `LastPresentTime` is the last present DWM took
/// into the image, not the composition: the composition follows within a refresh, and a Planor frame flushed in
/// between can still make it (seen live: the image showed a frame flushed 2 ms after `LastPresentTime`). So: the
/// newest frame flushed at least one refresh before `present` (certainly committed), and every frame flushed up to
/// one refresh after it. At most `MAX_SLOTS`, newest kept.
pub fn candidates_in(frames: &[PlanFrame], present: i64, period_us: i64) -> Vec<PlanFrame> {
    let end = frames.partition_point(|f| f.flushed <= present + period_us);
    let settled = frames[..end]
        .iter()
        .rposition(|f| f.flushed <= present - period_us);
    let from = settled.unwrap_or(0);
    let mut out: Vec<PlanFrame> = frames[from..end].to_vec();
    while out.len() > MAX_SLOTS {
        out.remove(0);
    }
    out
}

/// Fill the shader's stand-in table from the candidate frames. Returns false when the table overflowed (the frame is
/// then judged without stand-ins and reported).
fn fill_proxies(p: &mut Params, cands: &[PlanFrame], id_of: &BTreeMap<isize, u32>) -> bool {
    let mut n = 0usize;
    for (slot, f) in cands.iter().enumerate() {
        p.slotmask |= 1 << slot;
        for &(hwnd, rect, origin) in &f.proxies {
            let Some(&id) = id_of.get(&hwnd) else {
                continue;
            };
            if n == MAX_PROXIES {
                p.npx = n as u32;
                return false;
            }
            p.pc[n] = rect;
            p.po[n] = [origin[0], origin[1], id as i32, slot as i32];
            n += 1;
        }
    }
    p.npx = n as u32;
    let (mw, mh) = if p.rot == 2 || p.rot == 4 {
        (p.nh as i32, p.nw as i32)
    } else {
        (p.nw as i32, p.nh as i32)
    };
    let (mx1, my1) = (p.mx + mw, p.my + mh);
    let mut bn = 0usize;
    for (slot, f) in cands.iter().enumerate() {
        for b in &f.borders {
            if b.rect[2] <= p.mx || b.rect[0] >= mx1 || b.rect[3] <= p.my || b.rect[1] >= my1 {
                continue;
            }
            if bn == MAX_BORDERS {
                break;
            }
            p.br[bn] = b.rect;
            p.bcl[bn] = b.clip;
            p.bc[bn] = [b.color, slot as u32, b.solid_w, b.inset];
            bn += 1;
        }
    }
    p.nbdr = bn as u32;
    true
}

/// Copy a monitor-sized texture to the CPU and write it as PNG (native orientation).
fn dump_png(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    w: u32,
    h: u32,
    path: &Path,
) -> windows::core::Result<()> {
    unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        src.GetDesc(&mut d);
        let sd = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..d
        };
        let mut t = None;
        dev.CreateTexture2D(&sd, None, Some(&mut t))?;
        let t = t.unwrap();
        ctx.CopyResource(&t, src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(
                (m.pData as *const u8).add(y * m.RowPitch as usize),
                bgra.as_mut_ptr().add(y * w as usize * 4),
                w as usize * 4,
            );
        }
        ctx.Unmap(&t, 0);
        // Encode off the capture thread: PNG compression of a 4 MP frame takes tens of ms.
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let _ = crate::image::write_png(
                &path,
                &crate::image::Image {
                    w: w as i32,
                    h: h as i32,
                    bgra,
                },
            );
        });
        Ok(())
    }
}

fn hr_ready(
    ctx: &ID3D11DeviceContext,
    q: &ID3D11Query,
    out: *mut core::ffi::c_void,
    size: u32,
) -> bool {
    unsafe { (Interface::vtable(ctx).GetData)(ctx.as_raw(), q.as_raw(), out, size, 1).0 == 0 }
}

struct Slot {
    dj: ID3D11Query,
    t0: ID3D11Query,
    t1: ID3D11Query,
    result: ID3D11Buffer,
    /// Groups (`ngx * ngy`) the last dispatch on this slot covered.
    groups: std::cell::Cell<u32>,
}

fn compile(src: &str) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        if let Err(e) = D3DCompile(
            src.as_ptr() as _,
            src.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            Some(&mut err),
        ) {
            let msg = err
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .to_string()
                })
                .unwrap_or_default();
            return Err(windows::core::Error::new(e.code(), msg));
        }
        let blob = blob.unwrap();
        Ok(
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
                .to_vec(),
        )
    }
}

/// GPU classifier for one device: compute shader, output buffer, readback ring.
#[allow(dead_code)] // `dev` is used by the test-only `classify_image`
struct Classifier {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    cs: ID3D11ComputeShader,
    cb: ID3D11Buffer,
    uav_buf: ID3D11Buffer,
    uav: ID3D11UnorderedAccessView,
    slots: Vec<Slot>,
}

impl Classifier {
    fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> windows::core::Result<Self> {
        unsafe {
            let code = compile(SHADER)?;
            let mut cs = None;
            dev.CreateComputeShader(&code, None, Some(&mut cs))?;
            let mk_buf = |bytes: u32,
                          usage: D3D11_USAGE,
                          bind: u32,
                          cpu: u32,
                          misc: u32|
             -> windows::core::Result<ID3D11Buffer> {
                let mut b = None;
                dev.CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: bytes,
                        Usage: usage,
                        BindFlags: bind,
                        CPUAccessFlags: cpu,
                        MiscFlags: misc,
                        StructureByteStride: 0,
                    },
                    None,
                    Some(&mut b),
                )?;
                Ok(b.unwrap())
            };
            let out_bytes = (MAX_GROUPS * SLOTS * 4) as u32;
            let uav_buf = mk_buf(
                out_bytes,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                0,
                D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            )?;
            let mut uav = None;
            dev.CreateUnorderedAccessView(
                &uav_buf,
                Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D11_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: (MAX_GROUPS * SLOTS) as u32,
                            Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                        },
                    },
                }),
                Some(&mut uav),
            )?;
            let cb = mk_buf(
                std::mem::size_of::<Params>().next_multiple_of(16) as u32,
                D3D11_USAGE_DYNAMIC,
                D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                D3D11_CPU_ACCESS_WRITE.0 as u32,
                0,
            )?;
            let q = |k: D3D11_QUERY| -> windows::core::Result<ID3D11Query> {
                let mut o = None;
                dev.CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: k,
                        MiscFlags: 0,
                    },
                    Some(&mut o),
                )?;
                Ok(o.unwrap())
            };
            let mut slots = Vec::new();
            for _ in 0..RING {
                slots.push(Slot {
                    dj: q(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                    t0: q(D3D11_QUERY_TIMESTAMP)?,
                    t1: q(D3D11_QUERY_TIMESTAMP)?,
                    groups: std::cell::Cell::new(0),
                    result: mk_buf(
                        out_bytes,
                        D3D11_USAGE_STAGING,
                        0,
                        D3D11_CPU_ACCESS_READ.0 as u32,
                        0,
                    )?,
                });
            }
            Ok(Self {
                dev: dev.clone(),
                ctx: ctx.clone(),
                cs: cs.unwrap(),
                cb,
                uav_buf,
                uav: uav.unwrap(),
                slots,
            })
        }
    }

    /// Queue the classification of `srv` (a monitor-sized texture already holding the frame) into slot `k`.
    fn dispatch(
        &self,
        k: usize,
        p: &Params,
        srv: &ID3D11ShaderResourceView,
        nw: u32,
        nh: u32,
    ) -> windows::core::Result<()> {
        unsafe {
            let ctx = &self.ctx;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(
                p as *const Params as *const u8,
                m.pData as *mut u8,
                std::mem::size_of::<Params>(),
            );
            ctx.Unmap(&self.cb, 0);
            let slot = &self.slots[k];
            ctx.End(&slot.t0);
            slot.groups.set(nw.div_ceil(BLK * 8) * nh.div_ceil(BLK * 8));
            ctx.CSSetShader(&self.cs, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.CSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(self.uav.clone())), None);
            ctx.Dispatch(nw.div_ceil(BLK * 8), nh.div_ceil(BLK * 8), 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            ctx.CopyResource(&slot.result, &self.uav_buf);
            ctx.End(&slot.t1);
            ctx.End(&slot.dj);
            ctx.Flush();
            Ok(())
        }
    }

    /// Read slot `k` back. Returns `None` when the GPU has not finished and `wait` is false.
    fn read(&self, k: usize, wait: bool) -> Option<(FrameAgg, Option<f64>)> {
        unsafe {
            let slot = &self.slots[k];
            let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            let (mut a, mut b) = (0u64, 0u64);
            loop {
                if hr_ready(
                    &self.ctx,
                    &slot.dj,
                    &mut dj as *mut _ as _,
                    std::mem::size_of_val(&dj) as u32,
                ) && hr_ready(&self.ctx, &slot.t0, &mut a as *mut _ as _, 8)
                    && hr_ready(&self.ctx, &slot.t1, &mut b as *mut _ as _, 8)
                {
                    break;
                }
                if !wait {
                    return None;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            let gpu = (!dj.Disjoint.as_bool() && dj.Frequency > 0)
                .then(|| b.saturating_sub(a) as f64 * 1e6 / dj.Frequency as f64);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            let mut s = [0u32; SLOTS];
            if self
                .ctx
                .Map(&slot.result, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .is_ok()
            {
                // Merge the per-group results: sum slots add, the rest take the max (min slots store
                // 0xFFFFFFFF - min, so the max of the complements is the complement of the min).
                let groups = slot.groups.get() as usize;
                let buf = std::slice::from_raw_parts(m.pData as *const u32, groups * SLOTS);
                for g in 0..groups {
                    let base = g * SLOTS;
                    for j in 0..SLOTS {
                        let v = buf[base + j];
                        if v == 0 {
                            continue;
                        }
                        if slot_is_add(j) {
                            s[j] = s[j].saturating_add(v);
                        } else if v > s[j] {
                            s[j] = v;
                        }
                    }
                }
                self.ctx.Unmap(&slot.result, 0);
            }
            Some((decode_slots(&s), gpu))
        }
    }

    /// Classify a CPU-side BGRA image (tests): upload, dispatch, wait.
    #[cfg(test)]
    fn classify_image(
        &mut self,
        p: &Params,
        bgra: &[u8],
        w: u32,
        h: u32,
    ) -> windows::core::Result<FrameAgg> {
        unsafe {
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: bgra.as_ptr() as _,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut t = None;
            self.dev.CreateTexture2D(&td, Some(&init), Some(&mut t))?;
            let mut v = None;
            self.dev
                .CreateShaderResourceView(&t.unwrap(), None, Some(&mut v))?;
            self.ctx.Begin(&self.slots[0].dj);
            self.dispatch(0, p, &v.unwrap(), w, h)?;
            Ok(self.read(0, true).unwrap().0)
        }
    }
}

/// A captured frame copied into a ring texture, waiting for Planor's records of the frames it may show.
struct Held {
    slot: usize,
    row: FrameRow,
    params: Params,
    at: Instant,
}

/// How long a captured frame waits for the live plan before it is judged without it (`plan_late`).
const PLAN_WAIT: Duration = Duration::from_millis(80);

fn monitor_thread(
    info: capture::MonitorInfo,
    sh: Arc<Shared>,
    seconds: u64,
    start: Arc<Barrier>,
    rows: Arc<Mutex<Vec<FrameRow>>>,
) -> Result<(), String> {
    capture::dpi_aware();
    util::raise_current_thread_priority();
    let res: windows::core::Result<()> = (|| unsafe {
        let (dev, ctx) = d3d()?;
        let adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?;
        let mut output = None;
        let mut i = 0;
        while let Ok(o) = adapter.EnumOutputs(i) {
            let d = o.GetDesc()?;
            let n = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
            if String::from_utf16_lossy(&d.DeviceName[..n]) == info.device {
                output = Some(o);
            }
            i += 1;
        }
        let output = output.ok_or_else(|| {
            windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "output not found")
        })?;
        let dupl = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev)?;
        let rot = dupl.GetDesc().Rotation.0 as u32;
        let cls = Classifier::new(&dev, &ctx)?;
        // Ring slot k: a frame texture, and the row whose classification is in flight on it.
        let mut texs: Vec<Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>> = vec![None; RING];
        let mut tex_size = (0u32, 0u32);
        let mut in_flight: Vec<Option<FrameRow>> = vec![None; RING];
        let mut held: std::collections::VecDeque<Held> = std::collections::VecDeque::new();
        // #125: classify only the groups DXGI reports changed; the first frame and every mode change classify all.
        let mut drects = vec![windows::Win32::Foundation::RECT::default(); 64];
        let mut mrects = vec![DXGI_OUTDUPL_MOVE_RECT::default(); 64];
        let mut full = true;
        // Evidence: the first few frames with a hole or many unexpected pixels are saved as PNG (native orientation).
        let dumped = std::cell::Cell::new(0u32);
        let finish = |in_flight: &mut Vec<Option<FrameRow>>,
                      texs: &Vec<Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>>,
                      k: usize,
                      wait: bool|
         -> bool {
            if in_flight[k].is_none() {
                return true;
            }
            match cls.read(k, wait) {
                Some((agg, gpu)) => {
                    let mut row = in_flight[k].take().unwrap();
                    row.agg = agg;
                    row.gpu_us = gpu;
                    if (row.agg.hidden > 1000
                        || row.agg.unexpected > 1000
                        || row.agg.window_missing > 1000
                        || row.agg.border_bad > 0
                        || row.agg.border_stray > 0)
                        && dumped.get() < 3
                        && let Some((t, _)) = texs[k].as_ref()
                    {
                        dumped.set(dumped.get() + 1);
                        let _ = dump_png(
                            &dev,
                            &ctx,
                            t,
                            row.size[0],
                            row.size[1],
                            &sh.out
                                .join(format!("evidence-m{}-s{}.png", row.monitor, row.seq)),
                        );
                    }
                    rows.lock().unwrap().push(row);
                    true
                }
                None => false,
            }
        };
        let period_us = (1e6 / 60.0) as i64;
        // Dispatch held frames in order while the plan covers them (or they waited too long).
        // Params of the last dispatch: a group's cached result is reused only where the plan is unchanged.
        let prev_p = std::cell::RefCell::new(Params::default());
        let release = |held: &mut std::collections::VecDeque<Held>,
                       in_flight: &mut Vec<Option<FrameRow>>,
                       texs: &Vec<Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>>,
                       all: bool|
         -> windows::core::Result<()> {
            while let Some(h) = held.front() {
                let ready = match &sh.plan {
                    None => true,
                    Some(lp) => lp.covers(h.row.present_us + period_us + 2_000),
                };
                if !(ready || all || h.at.elapsed() >= PLAN_WAIT) {
                    break;
                }
                let mut h = held.pop_front().unwrap();
                if let Some(lp) = &sh.plan {
                    if !ready {
                        h.row.plan_late = true;
                    }
                    let cands = lp.candidates(h.row.present_us, period_us);
                    h.row.plan_frames = cands.len() as u32;
                    if !fill_proxies(&mut h.params, &cands, &sh.id_of) {
                        h.row.proxy_overflow = true;
                    }
                }
                // Cached group results stay valid only where the plan did not change since the last dispatch.
                {
                    let mut pp = prev_p.borrow_mut();
                    mark_plan_changes(&mut h.params, &pp);
                    *pp = h.params;
                }
                h.row.dirty_groups = count_dirty(&h.params);
                let (_, sv) = texs[h.slot].as_ref().unwrap();
                ctx.Begin(&cls.slots[h.slot].dj);
                cls.dispatch(h.slot, &h.params, sv, h.params.nw, h.params.nh)?;
                in_flight[h.slot] = Some(h.row);
            }
            Ok(())
        };
        // PLANOR_VV_DUMP="m:seq,m:seq": save those captured frames as PNG (debugging).
        let dump: Vec<(u32, u64)> = std::env::var("PLANOR_VV_DUMP")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| {
                let (m, q) = s.split_once(':')?;
                Some((m.parse().ok()?, q.parse().ok()?))
            })
            .collect();
        let mut prev_cursor = cursor_pos();
        start.wait();
        let t_end = Instant::now() + Duration::from_secs(seconds);
        let mut n = 0usize;
        while Instant::now() < t_end {
            release(&mut held, &mut in_flight, &texs, false)?;
            for k in 0..RING {
                finish(&mut in_flight, &texs, k, false);
            }
            let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match dupl.AcquireNextFrame(5, &mut fi, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) => return Err(e),
            }
            if fi.LastPresentTime == 0 {
                dupl.ReleaseFrame()?;
                continue;
            }
            let cursor = cursor_pos();
            let tex: ID3D11Texture2D = resource.unwrap().cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if tex_size != (desc.Width, desc.Height) {
                // A mode change: judge what is held with the old textures, then rebuild the ring.
                release(&mut held, &mut in_flight, &texs, true)?;
                for k in 0..RING {
                    finish(&mut in_flight, &texs, k, true);
                }
                let d = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                    MipLevels: 1,
                    ArraySize: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..desc
                };
                for t in texs.iter_mut() {
                    let mut tx = None;
                    dev.CreateTexture2D(&d, None, Some(&mut tx))?;
                    let tx = tx.unwrap();
                    let mut v = None;
                    dev.CreateShaderResourceView(&tx, None, Some(&mut v))?;
                    *t = Some((tx, v.unwrap()));
                }
                tex_size = (desc.Width, desc.Height);
                full = true;
            }
            let k = n % RING;
            // The slot is free once its held frame was dispatched and its result read back.
            if held.iter().any(|h| h.slot == k) {
                release(&mut held, &mut in_flight, &texs, true)?;
            }
            finish(&mut in_flight, &texs, k, true);
            let cur = (!sh.include_pointer).then(|| cursor_box(cursor, prev_cursor));
            prev_cursor = cursor;
            let (mut p, rects) = params(&sh, &info, rot, desc.Width, desc.Height, cur);
            let (dirty_groups, total_groups) = collect_dirty(DirtyPass {
                dupl: &dupl,
                p: &mut p,
                rot,
                w: desc.Width,
                h: desc.Height,
                cur,
                drects: &mut drects,
                mrects: &mut mrects,
                full,
            });
            full = false;
            let (st, _) = texs[k].as_ref().unwrap();
            ctx.CopyResource(st, &tex);
            dupl.ReleaseFrame()?;
            if dump.contains(&(info.index, n as u64)) {
                let _ = dump_png(
                    &dev,
                    &ctx,
                    st,
                    desc.Width,
                    desc.Height,
                    &sh.out.join(format!("frame-m{}-s{n}.png", info.index)),
                );
            }
            held.push_back(Held {
                slot: k,
                row: FrameRow {
                    monitor: info.index,
                    seq: n as u64,
                    present_us: util::ticks_to_us(fi.LastPresentTime, util::qpc_frequency()),
                    accumulated: fi.AccumulatedFrames,
                    dirty_groups,
                    total_groups,
                    cursor,
                    rects,
                    size: [desc.Width, desc.Height],
                    ..Default::default()
                },
                params: p,
                at: Instant::now(),
            });
            n += 1;
        }
        // Give the plan its last records before judging the tail.
        let tail_end = Instant::now() + PLAN_WAIT;
        while !held.is_empty() && Instant::now() < tail_end {
            release(&mut held, &mut in_flight, &texs, false)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        release(&mut held, &mut in_flight, &texs, true)?;
        for k in 0..RING {
            finish(&mut in_flight, &texs, k, true);
        }
        Ok(())
    })();
    res.map_err(|e| format!("{}: {e} [0x{:08X}]", info.device, e.code().0 as u32))
}

// ------------------------------------------------------------------------------------------- plan (obs.jsonl)

/// One planned position: Planor decided at `t` that window `hwnd` is at `rect` (`[x, y, w, h]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEvent {
    pub t: i64,
    pub hwnd: isize,
    pub rect: [i32; 4],
    pub source: &'static str,
    pub animate_ms: i64,
}

#[derive(Default)]
pub struct Plan {
    pub events: Vec<PlanEvent>,
    pub frames: usize,
    /// Planor's JANK marks (an animation frame more than 1.5 refresh periods late): (t, detail).
    pub janks: Vec<(i64, String)>,
    pub footer: Option<serde_json::Value>,
}

fn parse_expect(line: &str) -> Option<(isize, [i32; 4], i64)> {
    let rest = line.strip_prefix("EXPECT ")?;
    let mut id = None;
    let mut rect = None;
    let mut anim = 0;
    let mut hidden = false;
    for kv in rest.split(' ') {
        if let Some(v) = kv.strip_prefix("id=") {
            id = v.parse().ok();
        } else if let Some(v) = kv.strip_prefix("rect=") {
            let p: Vec<i32> = v.split(',').filter_map(|x| x.parse().ok()).collect();
            if p.len() == 4 {
                rect = Some([p[0], p[1], p[2], p[3]]);
            }
        } else if let Some(v) = kv.strip_prefix("animate_ms=") {
            anim = v
                .trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse()
                .unwrap_or(0);
        } else if kv == "hidden=1" || kv == "kind=parked" {
            hidden = true;
        }
    }
    if hidden {
        return None;
    }
    Some((id?, rect?, anim))
}

pub fn read_plan(path: &Path) -> Plan {
    let mut plan = Plan::default();
    let Ok(text) = std::fs::read_to_string(path) else {
        return plan;
    };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match v["k"].as_str() {
            Some("frame") => {
                plan.frames += 1;
                let t = v["flushed"].as_i64().unwrap_or(0);
                for p in v["placed"].as_array().into_iter().flatten() {
                    let Some(p) = p.as_array() else { continue };
                    let g = |i: usize| p.get(i).and_then(|x| x.as_i64());
                    if let (Some(h), Some(x), Some(y), Some(w), Some(hh)) =
                        (g(0), g(1), g(2), g(3), g(4))
                    {
                        plan.events.push(PlanEvent {
                            t,
                            hwnd: h as isize,
                            rect: [x as i32, y as i32, w as i32, hh as i32],
                            source: "frame",
                            animate_ms: 0,
                        });
                    }
                }
            }
            Some("trace") => {
                if let Some((h, rect, anim)) = v["line"].as_str().and_then(parse_expect) {
                    plan.events.push(PlanEvent {
                        t: v["t"].as_i64().unwrap_or(0),
                        hwnd: h,
                        rect,
                        source: "expect",
                        animate_ms: anim,
                    });
                }
            }
            Some("mark") if v["name"].as_str() == Some("JANK") => {
                plan.janks.push((
                    v["t"].as_i64().unwrap_or(0),
                    v["detail"].as_str().unwrap_or("").to_string(),
                ));
            }
            Some("obs.end") => plan.footer = Some(v),
            _ => {}
        }
    }
    plan.events.sort_by_key(|e| e.t);
    plan
}

// ------------------------------------------------------------------------------------------- verdicts

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub kind: &'static str,
    pub monitor: u32,
    pub seq: u64,
    pub present_us: i64,
    pub window: Option<u32>,
    pub detail: String,
    /// Screen-space box the finding is about `[x0, y0, x1, y1)` when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<[i32; 4]>,
}

/// Where a window is actually shown in a frame: its OS rect when every pattern pixel agrees with it, else the one
/// origin all mismatched pixels agree on. `None` when its content is mixed (no single origin).
pub fn shown_origin(w: &WindowAgg, os: [i32; 4]) -> Option<[i32; 2]> {
    match w.mismatch_origin {
        None => Some([os[0], os[1]]),
        Some([a, b, c, d]) if a == b && c == d => {
            let bb = w.bbox.unwrap_or(os);
            Some([nearest_mod(a, bb[0]), nearest_mod(c, bb[1])])
        }
        _ => None,
    }
}

/// Judge every captured frame.
/// - `hwnd_of`: pattern id -> hwnd (for plan lookups);
/// - `presents`: per pattern id, QPC µs after each Present returned, indexed by counter - 1 (attributes skips to the
///   test window when it presented twice within one refresh).
pub fn judge(
    rows: &[FrameRow],
    plan: &Plan,
    hwnd_of: &BTreeMap<u32, isize>,
    presents: &BTreeMap<u32, Vec<i64>>,
    period_us: i64,
) -> Vec<Finding> {
    let mut f = Vec::new();
    let mut by_mon: BTreeMap<u32, Vec<&FrameRow>> = BTreeMap::new();
    for r in rows {
        by_mon.entry(r.monitor).or_default().push(r);
    }
    for (mon, mut rs) in by_mon {
        rs.sort_by_key(|r| r.seq);
        let mut last_counter: BTreeMap<u32, u32> = BTreeMap::new();
        for (i, r) in rs.iter().enumerate() {
            let mut push = |kind, window, detail: String| {
                f.push(Finding {
                    kind,
                    monitor: mon,
                    seq: r.seq,
                    present_us: r.present_us,
                    window,
                    detail,
                    area: None,
                })
            };
            if i >= 2 && r.accumulated > 1 {
                push(
                    "missed_frame",
                    None,
                    format!(
                        "{} compositions since the previous captured frame",
                        r.accumulated
                    ),
                );
            }
            if r.agg.unexpected > 0 {
                push(
                    "unexpected_pixels",
                    None,
                    format!("{} px, bbox {:?}", r.agg.unexpected, r.agg.unexpected_box),
                );
            }
            if r.agg.window_missing > 0 {
                push(
                    "window_missing",
                    None,
                    format!(
                        "{} wallpaper px inside on-screen windows' rects",
                        r.agg.window_missing
                    ),
                );
            }
            if r.agg.privileged_covered > 0 {
                push(
                    "privileged_covered",
                    None,
                    format!(
                        "{} px over the always-on-top window are not its content",
                        r.agg.privileged_covered
                    ),
                );
            }
            if r.agg.border_on_taskbar > 0 {
                push(
                    "border_on_taskbar",
                    None,
                    format!(
                        "{} Planor border-coloured px on the taskbar",
                        r.agg.border_on_taskbar
                    ),
                );
            }
            if r.agg.border_bad > 0 {
                push(
                    "border_mismatch",
                    None,
                    format!(
                        "{} expected solid border px did not match the planned border colour ({} ok)",
                        r.agg.border_bad, r.agg.border_ok
                    ),
                );
            }
            if r.agg.border_stray > 0 {
                push(
                    "stray_border",
                    None,
                    format!(
                        "{} Planor border-coloured px inside a window ring where no border was planned",
                        r.agg.border_stray
                    ),
                );
            }
            if r.agg.hidden > 0 {
                push(
                    "stand_in_hole",
                    None,
                    format!(
                        "{} wallpaper px inside a stand-in every candidate frame drew",
                        r.agg.hidden
                    ),
                );
            }
            if r.plan_late {
                push(
                    "plan_late",
                    None,
                    "Planor's frame records arrived too late to judge stand-ins".into(),
                );
            }
            if r.proxy_overflow {
                push(
                    "proxy_overflow",
                    None,
                    format!("more than {MAX_PROXIES} stand-ins in the candidate frames"),
                );
            }
            for w in &r.agg.windows {
                let os = r
                    .rects
                    .iter()
                    .find(|(id, _)| *id == w.id)
                    .map(|(_, rc)| *rc);
                if w.proxy_pixels > 0 {
                    let pattern_px = w.proxy_pixels;
                    if w.proxy_mismatched > 0 {
                        push(
                            "stand_in_misplaced",
                            Some(w.id),
                            format!(
                                "{} of {} px inside its stand-ins sit where no candidate stand-in puts them (slot hits {:?}, {} candidate frames)",
                                w.proxy_mismatched, pattern_px, w.proxy_slot_hits, r.plan_frames
                            ),
                        );
                    } else if !w.proxy_slot_hits.contains(&pattern_px) {
                        // Every pixel matches some candidate, but no single candidate frame explains all of them.
                        push(
                            "stand_in_torn",
                            Some(w.id),
                            format!(
                                "{pattern_px} px inside its stand-ins match candidate frames {:?} but none alone",
                                w.proxy_slot_hits
                            ),
                        );
                    }
                    if let Some([lo, hi]) = w.proxy_counter
                        && lo != hi
                    {
                        push(
                            "stand_in_content_torn",
                            Some(w.id),
                            format!("stand-in counter {lo}..{hi} in one frame"),
                        );
                    }
                    if w.counter.is_none() {
                        // Shown only through a stand-in: the window's own presents are not on screen, so the next
                        // direct sighting starts a new counter run.
                        last_counter.remove(&w.id);
                    }
                }
                let shown = os.and_then(|os| shown_origin(w, os));
                if os.is_some() && shown.is_none() && w.mismatched > 0 {
                    push(
                        "interior_mixed",
                        Some(w.id),
                        format!(
                            "{} of {} pattern px disagree, implied origins (mod 1024) x {:?}",
                            w.mismatched,
                            w.pixels - w.counter_pixels,
                            w.mismatch_origin
                        ),
                    );
                }
                if let Some([lo, hi]) = w.counter {
                    if lo != hi {
                        push(
                            "torn",
                            Some(w.id),
                            format!("counter {lo}..{hi} in one frame"),
                        );
                    }
                    if i >= 2
                        && let Some(&prev) = last_counter.get(&w.id)
                    {
                        let step = (hi as u16).wrapping_sub(prev as u16) as i16;
                        if step < 0 {
                            push(
                                "content_backwards",
                                Some(w.id),
                                format!("counter {prev} -> {hi}"),
                            );
                        } else if step > 1 {
                            // The window superseded its own presents within one refresh: DWM only ever had the last.
                            let own = presents.get(&w.id).and_then(|p| {
                                let a = *p.get(prev as usize)?; // present of counter prev + 1
                                let b = *p.get(hi as usize - 1)?; // present of counter hi
                                Some(b - a < period_us)
                            });
                            // Compositions the capture missed (AccumulatedFrames > 1) carried the skipped presents: the
                            // capture's gap, already making the run unverified, not a Planor fault.
                            let kind = if own == Some(true) {
                                "test_window_skip"
                            } else if r.accumulated as i32 > 1
                                && step as i32 <= r.accumulated as i32
                            {
                                "capture_gap_skip"
                            } else {
                                "content_skipped"
                            };
                            push(
                                kind,
                                Some(w.id),
                                format!("counter {prev} -> {hi} ({} presents not shown)", step - 1),
                            );
                        }
                    }
                    last_counter.insert(w.id, hi);
                }
                // Plan vs result: the shown origin must be one of the positions Planor had decided for this window by
                // the time of the composition (the last one before the previous refresh, or one decided since).
                // Only the pixels outside stand-ins say where the window itself is shown.
                let direct = w.pixels > w.proxy_pixels + w.proxy_counter_pixels;
                if direct
                    && let (Some(os), Some([sx, sy]), Some(&hwnd)) = (os, shown, hwnd_of.get(&w.id))
                {
                    let mine: Vec<&PlanEvent> =
                        plan.events.iter().filter(|e| e.hwnd == hwnd).collect();
                    if mine.is_empty() {
                        continue;
                    }
                    let settled = mine
                        .iter()
                        .rev()
                        .find(|e| e.t <= r.present_us - 2 * period_us);
                    let recent = mine
                        .iter()
                        .filter(|e| e.t > r.present_us - 2 * period_us && e.t <= r.present_us);
                    let mut allowed: Vec<&PlanEvent> = settled.into_iter().copied().collect();
                    allowed.extend(recent.copied());
                    if allowed.is_empty() {
                        continue; // nothing planned yet at this time
                    }
                    // Mid-animation EXPECT targets are destinations, not per-frame positions: frame events carry those.
                    let animating = mine.iter().any(|e| {
                        e.source == "expect"
                            && e.animate_ms > 0
                            && r.present_us >= e.t
                            && r.present_us <= e.t + (e.animate_ms + 100) * 1000
                    });
                    let hit = allowed.iter().any(|e| e.rect[0] == sx && e.rect[1] == sy);
                    if !hit && !animating {
                        let want: Vec<[i32; 2]> =
                            allowed.iter().map(|e| [e.rect[0], e.rect[1]]).collect();
                        push(
                            "off_plan",
                            Some(w.id),
                            format!("shown at {sx},{sy}, planned {want:?} (OS rect {os:?})"),
                        );
                    }
                }
            }
        }
    }
    f
}

pub struct Options {
    pub out: PathBuf,
    pub seconds: u64,
    pub windows: u32,
    pub planor: Option<PathBuf>,
    pub drive: bool,
    pub border_px: i32,
    pub radius_px: i32,
    pub include_pointer: bool,
    pub include_taskbar: bool,
    /// Verifier-side fault to inject: `stray_border` (a focus-blue bar on another monitor), `taskbar_border`
    /// (a focus-blue bar over the taskbar), `skip_step` (pattern window 1 skips one counter value every 2 s).
    pub inject: Option<String>,
    /// Baseline run: no capture (only Planor's own marks and spans are judged).
    pub no_capture: bool,
    /// Add an always-on-top pattern window over the tiles (privileged-app check).
    pub privileged: bool,
    /// Host that window in an elevated helper started through `sudo` (P11); implies `privileged`.
    pub elevated: bool,
}

/// Overlay rects of the user's own Planor daemon (no `PLANOR_INSTANCE`), read from `planor state --json` and never
/// changed. Its peeks (the visible edge of a parked window) and borders sit on top of every window, so on a shared
/// desktop they show up in the capture. They are foreign to the run under test and are masked like the pointer.
/// Returns (tile rects clipped to their monitor and grown by the border band, count found beyond the mask table).
pub(crate) fn foreign_overlay(
    exe: &Path,
    mons: &[capture::MonitorInfo],
    own: &BTreeMap<isize, u32>,
) -> Option<(Vec<[i32; 4]>, usize)> {
    let o = std::process::Command::new(exe)
        .args(["state", "--json"])
        .env_remove("PLANOR_INSTANCE")
        .env_remove("PLANOR_TEST_MODE")
        .output()
        .ok()?;
    if !o.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
    let mut out = Vec::new();
    for t in v["tiles"].as_array().into_iter().flatten() {
        let id = t["id"].as_i64().unwrap_or(0) as isize;
        if own.contains_key(&id) || t["fullscreen"].as_bool() == Some(true) {
            continue;
        }
        let r = &t["expected_rect"];
        let g = |k: &str| r[k].as_i64().unwrap_or(0) as i32;
        let (x, y, w, h) = (g("x"), g("y"), g("w"), g("h"));
        if w <= 0 || h <= 0 {
            continue;
        }
        const PAD: i32 = 4; // border width + its anti-aliased ring
        // A parked tile is drawn by the overlay as a peek: its expected rect clipped to the monitor. A tile with a
        // border colour gets a ring only (the window itself sits below the verifier's backdrop).
        let parts: Vec<[i32; 4]> = if t["parked"].as_bool() == Some(true) {
            vec![[x - PAD, y - PAD, x + w + PAD, y + h + PAD]]
        } else if t["color"].is_string() {
            vec![
                [x - PAD, y - PAD, x + w + PAD, y + PAD],
                [x - PAD, y + h - PAD, x + w + PAD, y + h + PAD],
                [x - PAD, y - PAD, x + PAD, y + h + PAD],
                [x + w - PAD, y - PAD, x + w + PAD, y + h + PAD],
            ]
        } else {
            Vec::new()
        };
        for p in parts {
            for m in mons {
                let b = m.rect;
                let c = [
                    p[0].max(b.x),
                    p[1].max(b.y),
                    p[2].min(b.x + b.w),
                    p[3].min(b.y + b.h),
                ];
                if c[2] > c[0] && c[3] > c[1] {
                    out.push(c);
                }
            }
        }
    }
    // Largest first: if the table overflows, the smallest are the ones left unmasked (and reported).
    out.sort_by_key(|r| -((r[2] - r[0]) as i64 * (r[3] - r[1]) as i64));
    let over = out.len().saturating_sub(MAX_FOREIGN);
    out.truncate(MAX_FOREIGN);
    Some((out, over))
}
fn planor_cmd(exe: &Path, args: &[&str]) -> Result<String, String> {
    let o = std::process::Command::new(exe)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {e}", exe.display()))?;
    let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() {
        Ok(text)
    } else {
        Err(format!(
            "planor {args:?}: {text} {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

#[derive(Serialize, Default)]
pub struct MonitorSummary {
    pub monitor: u32,
    pub device: String,
    pub frames: usize,
    pub missed_frames: u64,
    pub pixels_checked: u64,
    pub pixels_masked: u64,
    pub pixels_border_zone: u64,
    pub gpu_ms_p50: f64,
    pub gpu_ms_p99: f64,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    pub verdict: &'static str,
    pub reasons: Vec<String>,
    /// Environment events that touched no captured frame (reported, not blocking).
    pub notes: Vec<String>,
    pub seconds: u64,
    /// Share of screen pixels checked exactly (not masked, not in a border zone).
    pub certified_share: f64,
    /// Share of 64x64 groups the classifier recomputed (dirty-rect classification, #125); the rest kept
    /// their verified result from the frame that last changed them.
    pub reclassified_share: f64,
    pub monitors: Vec<MonitorSummary>,
    pub findings_by_kind: BTreeMap<&'static str, usize>,
    pub findings: Vec<Finding>,
    pub plan_events: usize,
    pub plan_frames: usize,
    pub obs: Option<serde_json::Value>,
    pub windows: Vec<serde_json::Value>,
}

/// Kinds that are not Planor's fault and do not fail a run (they are still reported).
const NOT_PLANOR: &[&str] = &[
    "test_window_skip",
    "foreign_window",
    "capture_gap_skip",
    "render_stall_minor",
];

/// Shutdown progress on stderr when PLANOR_VV_TRACE is set (diagnosing a hang).
fn stage(s: &str) {
    if std::env::var_os("PLANOR_VV_TRACE").is_some() {
        eprintln!("verify: {s}");
    }
}
/// P10 environment snapshot for one monitor: `(device, rect, dpi, refresh_hz)`.
pub type DisplaySnap = Vec<(String, util::Rect, u32, u32)>;

fn monitor_refresh_hz(device: &str) -> u32 {
    use windows_sys::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
    };
    let wide: Vec<u16> = device.encode_utf16().chain([0]).collect();
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(wide.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) != 0 {
            dm.dmDisplayFrequency
        } else {
            0
        }
    }
}

/// Capture `(device, rect, dpi, refresh_hz)` for every monitor so a topology/DPI/refresh change mid-run is caught (P10).
pub fn display_snapshot(mons: &[capture::MonitorInfo]) -> DisplaySnap {
    mons.iter()
        .map(|m| {
            (
                m.device.clone(),
                m.rect,
                m.dpi,
                monitor_refresh_hz(&m.device),
            )
        })
        .collect()
}

/// Return the device names of any monitors currently outputting HDR (BT.2020 PQ), where SDR pixel exactness does not hold (P10).
pub fn hdr_monitors() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let mut oi = 0u32;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                if let Ok(o6) = output.cast::<IDXGIOutput6>()
                    && let Ok(desc) = o6.GetDesc1()
                    && desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                {
                    let end = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    out.push(String::from_utf16_lossy(&desc.DeviceName[..end]));
                }
                oi += 1;
            }
            ai += 1;
        }
    }
    out
}

/// Parse Windows 10/11 CloudStore `bluelightreductionstate` binary `Data` blob: true when Night light is active (P10).
pub fn parse_night_light_blob(data: &[u8]) -> bool {
    // When Night light has never been toggled on, the blob is 13 bytes; when toggled, byte 18 is 0x15 (ON) vs 0x13 (OFF).
    data.len() >= 25 && data[18] == 0x15
}

/// True when Windows Night light is currently active (shifts desktop colour temperature, breaking pixel-exact RGB, P10).
pub fn night_light_active() -> bool {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\CloudStore\Store\DefaultAccount\Current\default$windows.data.bluelightreduction.bluelightreductionstate\windows.data.bluelightreduction.bluelightreductionstate";
    let Ok(out) = std::process::Command::new("reg")
        .args(["query", key, "/v", "Data"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(hex) = text
        .lines()
        .find_map(|l| l.split("REG_BINARY").nth(1))
        .map(str::trim)
    else {
        return false;
    };
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect();
    parse_night_light_blob(&bytes)
}

pub fn run(o: Options) -> std::io::Result<()> {
    capture::dpi_aware();
    util::run_at_full_speed();
    std::fs::create_dir_all(&o.out)?;
    let mons = capture::monitors().map_err(|e| std::io::Error::other(e.to_string()))?;
    let n = o.windows.clamp(1, if o.privileged { 5 } else { 6 });
    let mut windows: Vec<Arc<PatternWindow>> =
        (1..=n).map(|id| Arc::new(PatternWindow::new(id))).collect();
    let primary0 = mons.iter().find(|m| m.primary).unwrap_or(&mons[0]).work;
    let priv_at = [
        primary0.x + primary0.w / 2 - 160,
        primary0.y + 200,
        320,
        240,
    ];
    let mut elevated_child = None;
    let mut elevated_notes: Vec<String> = Vec::new();
    if o.privileged || o.elevated {
        // One more pattern window, always on top: Planor must hole it, never paint over it.
        if o.elevated {
            let (child, w, info) = spawn_elevated_priv(&o.out, n + 1, priv_at, o.seconds + 60)?;
            if info[0] == 0 {
                return Err(std::io::Error::other(
                    "priv-window is not elevated (is sudo in inline mode?)",
                ));
            }
            elevated_notes.push(format!(
                "privileged window is hosted by an ELEVATED process (pid {}, high integrity)",
                info[1]
            ));
            elevated_child = Some(child);
            windows.push(w);
        } else {
            let mut p = PatternWindow::new(n + 1);
            p.privileged = true;
            windows.push(Arc::new(p));
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let bd_ready = Arc::new(Barrier::new(2));
    let bd = {
        let (areas, ws, r, s) = (
            mons.iter().map(|m| m.work).collect(),
            windows.clone(),
            bd_ready.clone(),
            stop.clone(),
        );
        std::thread::spawn(move || run_backdrop(areas, ws, r, s))
    };
    bd_ready.wait();
    let ready = Arc::new(Barrier::new(windows.len() + 1 - o.elevated as usize));
    let primary = mons.iter().find(|m| m.primary).unwrap_or(&mons[0]).work;
    let mut wins = Vec::new();
    for w in &windows {
        // The privileged window floats over the seam between the first two tiles (where borders are drawn).
        let at = if w.privileged {
            [primary.x + primary.w / 2 - 160, primary.y + 200, 320, 240]
        } else {
            [
                primary.x + 40 * w.id as i32,
                primary.y + 40 * w.id as i32,
                640,
                480,
            ]
        };
        let (w2, r, s) = (w.clone(), ready.clone(), stop.clone());
        if o.elevated && w.privileged {
            wins.push(std::thread::spawn(move || mirror_remote_rect(w2, s)));
            continue;
        }
        wins.push(std::thread::spawn(move || run_pattern_window(w2, at, r, s)));
    }
    ready.wait();
    std::thread::sleep(Duration::from_millis(1500)); // Planor tiles them and settles
    let mut reasons = Vec::new();
    // P10 environment guards: HDR, Night light, and mid-run topology/DPI/refresh changes invalidate pixel-exact claims.
    let env_before = display_snapshot(&mons);
    let hdr = hdr_monitors();
    if !hdr.is_empty() {
        reasons.push(format!(
            "HDR active on {} (pixel values are not SDR)",
            hdr.join(", ")
        ));
    }
    if night_light_active() {
        reasons.push("Windows Night light is active (display colours are shifted)".into());
    }
    let obs_started = match &o.planor {
        Some(exe) => match planor_cmd(exe, &["obs", "start", &o.out.display().to_string()]) {
            Ok(_) => true,
            Err(e) => {
                reasons.push(format!("observation stream not started: {e}"));
                false
            }
        },
        None => {
            reasons.push("no --planor: plan-vs-result checks skipped".into());
            false
        }
    };
    std::thread::sleep(Duration::from_millis(300)); // the re-layout obs start triggers lands in the plan
    let plan_live = obs_started.then(|| Arc::new(LivePlan::default()));
    let tailer = plan_live
        .as_ref()
        .map(|lp| lp.tail(o.out.join("obs.jsonl"), stop.clone()));
    let id_of: BTreeMap<isize, u32> = windows
        .iter()
        .map(|w| (w.hwnd.load(Ordering::Relaxed) as isize, w.id))
        .collect();
    let sh = Arc::new(Shared {
        out: o.out.clone(),
        windows: windows.clone(),
        border_px: o.border_px,
        radius_px: o.radius_px,
        taskbars: capture::taskbar_rects(),
        include_pointer: o.include_pointer,
        include_taskbar: o.include_taskbar,
        plan: plan_live.clone(),
        id_of,
        cue: BORDER_COLOURS
            .iter()
            .map(|&[r, g, b]| r as u32 | (g as u32) << 8 | (b as u32) << 16)
            .collect(),
        foreign: Mutex::new(Vec::new()),
    });
    // The user's own daemon shares the desktop: mask its peeks and borders, refreshed every second.
    let foreign_over = Arc::new(AtomicU32::new(0));
    let foreign_seen = Arc::new(AtomicBool::new(false));
    let foreign_poll = o.planor.clone().map(|exe| {
        let (sh2, s, mons2, over, seen) = (
            sh.clone(),
            stop.clone(),
            mons.clone(),
            foreign_over.clone(),
            foreign_seen.clone(),
        );
        let read = move || {
            if let Some((r, n)) = foreign_overlay(&exe, &mons2, &sh2.id_of) {
                seen.store(true, Ordering::Relaxed);
                over.fetch_max(n as u32, Ordering::Relaxed);
                *sh2.foreign.lock().unwrap() = r;
            }
        };
        read();
        std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                for _ in 0..10 {
                    if s.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                read();
            }
        })
    });
    let rows = Arc::new(Mutex::new(Vec::new()));
    let start = Arc::new(Barrier::new(mons.len() + 1));
    let mut caps = Vec::new();
    for m in &mons {
        let (info, sh2, st, rw, secs) = (
            m.clone(),
            sh.clone(),
            start.clone(),
            rows.clone(),
            o.seconds,
        );
        let baseline = o.no_capture;
        caps.push(std::thread::spawn(move || {
            if baseline {
                // Baseline: same scene and driving, no duplication or GPU compare (isolates the verifier's load).
                st.wait();
                std::thread::sleep(Duration::from_secs(secs));
                return Ok(());
            }
            monitor_thread(info, sh2, secs, st, rw)
        }));
    }
    let injector = match o.inject.as_deref() {
        None => None,
        Some("skip_step") => {
            SKIP_STEP.store(true, Ordering::Relaxed);
            None
        }
        Some(k @ ("stray_border" | "taskbar_border")) => {
            // A focus-blue bar: on another monitor than the tiles, or over the primary taskbar.
            let bar = if k == "stray_border" {
                let m = mons.iter().find(|m| !m.primary).unwrap_or(&mons[0]).work;
                [m.x + 100, m.y + 100, 400, 2]
            } else {
                let t = sh.taskbars.first().copied().unwrap_or(primary);
                [t.x + 200, t.y + t.h / 2, 300, 2]
            };
            let s = stop.clone();
            Some(std::thread::spawn(move || run_fault_bar(bar, s)))
        }
        Some(k) => {
            reasons.push(format!("unknown --inject {k}"));
            None
        }
    };
    let driver = (o.drive && o.planor.is_some()).then(|| {
        let (exe, s) = (o.planor.clone().unwrap(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0u32;
            while !s.load(Ordering::Relaxed) {
                let key = if (i / 3).is_multiple_of(2) {
                    "focus_right"
                } else {
                    "focus_left"
                };
                let _ = planor_cmd(&exe, &["key", key]);
                i += 1;
                std::thread::sleep(Duration::from_millis(400));
            }
        })
    });
    // The backdrop must sit right below the pattern windows before the first checked frame (a foreign window in a
    // gap is not Planor's fault). 30 ms lets one more composition carry the corrected order.
    let z_wait = Instant::now();
    while !Z_OK.load(Ordering::Acquire) && z_wait.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !Z_OK.load(Ordering::Acquire) {
        reasons.push("backdrop z-order not confirmed below the pattern windows".into());
    }
    std::thread::sleep(Duration::from_millis(30));
    start.wait();
    let mut errors: BTreeMap<u32, String> = BTreeMap::new();
    for (m, c) in mons.iter().zip(caps) {
        if let Err(e) = c
            .join()
            .unwrap_or_else(|_| Err("capture thread panicked".into()))
        {
            errors.insert(m.index, e);
        }
    }
    stage("captures joined");
    stop.store(true, Ordering::Relaxed);
    if let Some(d) = driver {
        let _ = d.join();
    }
    if let Some(p) = foreign_poll {
        let _ = p.join();
    }
    let over = foreign_over.load(Ordering::Relaxed);
    if over > 0 {
        reasons.push(format!(
            "the user's own Planor daemon drew {over} overlay rects beyond the mask table: not all masked"
        ));
    }
    if obs_started && let Err(e) = planor_cmd(o.planor.as_ref().unwrap(), &["obs", "stop"]) {
        reasons.push(format!("observation stream stop failed: {e}"));
    }
    stage("obs stopped");
    if let Some(mut c) = elevated_child.take() {
        let _ = std::fs::write(o.out.join("priv-window.stop"), b"1");
        let _ = c.wait();
    }
    for w in wins {
        let _ = w.join();
    }
    stage("pattern windows joined");
    let _ = bd.join();
    stage("backdrop joined");
    if let Some(t) = tailer {
        let _ = t.join();
    }
    if let Some(t) = injector {
        let _ = t.join();
    }

    let rows = std::mem::take(&mut *rows.lock().unwrap());
    let plan = read_plan(&o.out.join("obs.jsonl"));
    if obs_started {
        match plan.footer.as_ref().and_then(|f| f["dropped"].as_u64()) {
            Some(0) => {}
            Some(d) => reasons.push(format!("observation stream dropped {d} records")),
            None => reasons.push("observation stream has no end record".into()),
        }
        if plan.events.is_empty() {
            reasons
                .push("observation stream holds no placements: plan-vs-result not checked".into());
        }
    }
    let hwnd_of: BTreeMap<u32, isize> = windows
        .iter()
        .map(|w| (w.id, w.hwnd.load(Ordering::Relaxed) as isize))
        .collect();
    let presents: BTreeMap<u32, Vec<i64>> = windows
        .iter()
        .map(|w| (w.id, w.present_times.lock().unwrap().clone()))
        .collect();
    let period_us = (1e6 / 60.0) as i64;
    let mut findings = judge(&rows, &plan, &hwnd_of, &presents, period_us);
    // A render frame Planor itself measured as late (JANK: > 1.5 refresh periods between animation frames) is a visible
    // stall of the animation even when every frame that did reach the screen was exact.
    // Capture load itself costs Planor ~1 missed refresh now and then (measured: 2-4 per 8 s driven run with capture,
    // 0 without, #122), so a stall of up to 2.5 refresh periods is reported apart and does not fail the run; a longer
    // one (the injected 40 ms stall lands at ~56 ms) does.
    for (t, detail) in &plan.janks {
        let ms: f64 = detail
            .split(' ')
            .find_map(|kv| kv.strip_prefix("interval_ms="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(f64::MAX);
        let limit = 2.5 * period_us as f64 / 1000.0;
        findings.push(Finding {
            kind: if ms > limit {
                "render_stall"
            } else {
                "render_stall_minor"
            },
            monitor: 0,
            seq: 0,
            present_us: *t,
            window: None,
            detail: detail.clone(),
            area: None,
        });
    }
    // Areas: where in desktop space each finding is (unexpected box, or the window's bbox in that frame).
    let row_of: BTreeMap<(u32, u64), &FrameRow> =
        rows.iter().map(|r| ((r.monitor, r.seq), r)).collect();
    for f in findings.iter_mut() {
        let Some(r) = row_of.get(&(f.monitor, f.seq)) else {
            continue;
        };
        f.area = match f.window {
            None if f.kind == "unexpected_pixels" => r.agg.unexpected_box,
            None if f.kind == "stand_in_hole" => {
                Some([i32::MIN / 2, i32::MIN / 2, i32::MAX / 2, i32::MAX / 2])
            }
            Some(id) => r
                .agg
                .windows
                .iter()
                .find(|w| w.id == id)
                .and_then(|w| w.bbox),
            _ => None,
        };
    }
    // A foreign window raised above the test scene (the user or a notification activating an app) is the environment,
    // not Planor: findings from a refresh before it was seen until 100 ms after it was pushed back are re-labelled, and
    // the run is unverified (never a pass) when it happened.
    let broken = Z_BROKEN.lock().unwrap().clone();
    let mut notes = elevated_notes;
    if foreign_seen.load(Ordering::Relaxed) {
        notes.push(
            "the user's own Planor daemon was running: its peeks and borders were masked"
                .to_string(),
        );
    }
    {
        let z = Z_FIX.lock().unwrap().clone();
        if !z.is_empty() {
            notes.push(format!(
                "z-order guard acted {} times (0 = patterns raised, 1 = backdrops re-inserted, 2 = a backdrop was above a pattern window): {}",
                z.len(),
                z.iter()
                    .take(40)
                    .map(|(t, k)| format!("{t}:{k}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
    }
    if !broken.is_empty() {
        let who = Z_WHO.lock().unwrap().clone();
        let mut hit = 0;
        for f in findings.iter_mut() {
            // Only a finding whose pixels overlap the foreign window, within 200 ms before to 100 ms after it was seen.
            let near = |r: &[i32; 4]| match f.area {
                Some(a) => a[0] < r[2] && r[0] < a[2] && a[1] < r[3] && r[1] < a[3],
                None => false,
            };
            if broken
                .iter()
                .any(|(t, r)| f.present_us >= t - 200_000 && f.present_us <= t + 100_000 && near(r))
            {
                f.detail = format!("{} ({})", f.kind, f.detail);
                f.kind = "foreign_window";
                hit += 1;
            }
        }
        // Every pixel of every frame is checked: a foreign window that never reached a captured frame changed
        // nothing on screen. Only one that did (its frames re-labelled above) makes the run unverified.
        let line = format!(
            "a foreign window rose above the test scene {} times ({} findings in its window): {}",
            broken.len(),
            hit,
            who.join("; ")
        );
        if hit > 0 {
            reasons.push(line);
        } else {
            notes.push(line);
        }
        if who.iter().any(|w| {
            w.starts_with("Windows.UI.Core.CoreWindow") || w.starts_with("NotifyIconOverflowWindow")
        }) {
            reasons.push(format!(
                "Windows notification/flyout appeared during run: {}",
                who.join("; ")
            ));
        }
    }
    if let Ok(mons_after) = capture::monitors() {
        let env_after = display_snapshot(&mons_after);
        if env_after != env_before {
            reasons.push(format!(
                "display topology, DPI, or refresh rate changed during run ({env_before:?} -> {env_after:?})"
            ));
        }
    }
    let mut by_kind = BTreeMap::new();
    for f in &findings {
        *by_kind.entry(f.kind).or_insert(0) += 1;
    }
    let mut monitors = Vec::new();
    let (mut total, mut certified) = (0u64, 0u64);
    let (mut gdirty, mut gall) = (0u64, 0u64);
    for m in &mons {
        let rs: Vec<&FrameRow> = rows.iter().filter(|r| r.monitor == m.index).collect();
        let mut gpu: Vec<f64> = rs.iter().filter_map(|r| r.gpu_us).collect();
        gpu.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |p: f64| {
            gpu.get(((gpu.len().max(1) - 1) as f64 * p) as usize)
                .copied()
                .unwrap_or(0.0)
                / 1000.0
        };
        let s = MonitorSummary {
            monitor: m.index,
            device: m.device.clone(),
            frames: rs.len(),
            missed_frames: rs
                .iter()
                .skip(2)
                .map(|r| r.accumulated.saturating_sub(1) as u64)
                .sum(),
            pixels_checked: rs.iter().map(|r| r.agg.checked as u64).sum(),
            pixels_masked: rs.iter().map(|r| r.agg.masked as u64).sum(),
            pixels_border_zone: rs.iter().map(|r| r.agg.border_zone as u64).sum(),
            gpu_ms_p50: at(0.5),
            gpu_ms_p99: at(0.99),
            error: errors.get(&m.index).cloned(),
        };
        total += s.pixels_checked + s.pixels_masked;
        certified += s.pixels_checked - s.pixels_border_zone;
        gdirty += rs.iter().map(|r| r.dirty_groups as u64).sum::<u64>();
        gall += rs.iter().map(|r| r.total_groups as u64).sum::<u64>();
        if s.frames == 0 && !o.no_capture {
            reasons.push(format!("{}: no frames captured", m.device));
        }
        if s.missed_frames > 0 {
            reasons.push(format!(
                "{}: {} compositions not captured",
                m.device, s.missed_frames
            ));
        }
        if let Some(e) = &s.error {
            reasons.push(format!("capture error {e}"));
        }
        monitors.push(s);
    }
    let failing = findings
        .iter()
        .any(|f| f.kind != "missed_frame" && !NOT_PLANOR.contains(&f.kind));
    let blocking = reasons.iter().any(|r| !r.starts_with("no --planor"));
    let verdict = if failing {
        "fail"
    } else if blocking {
        "unverified"
    } else {
        "pass"
    };
    let report = Report {
        verdict,
        reasons,
        notes,
        seconds: o.seconds,
        certified_share: if total > 0 { certified as f64 / total as f64 } else { 0.0 },
        reclassified_share: if gall > 0 { gdirty as f64 / gall as f64 } else { 1.0 },
        monitors,
        findings_by_kind: by_kind,
        findings: findings.iter().take(2000).cloned().collect(),
        plan_events: plan.events.len(),
        plan_frames: plan.frames,
        obs: plan.footer.clone(),
        windows: windows
            .iter()
            .map(|w| serde_json::json!({"id": w.id, "hwnd": w.hwnd.load(Ordering::Relaxed), "presents": w.presents.load(Ordering::Relaxed)}))
            .collect(),
    };
    std::fs::write(
        o.out.join("verify.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    let mut lines = String::new();
    for r in &rows {
        lines.push_str(&serde_json::to_string(r)?);
        lines.push('\n');
    }
    std::fs::write(o.out.join("frames.jsonl"), lines)?;
    match crate::rundb::build(&o.out) {
        Ok(c) => println!(
            "run.db: {}",
            c.iter()
                .map(|(t, n)| format!("{t}={n}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Err(e) => eprintln!("run.db: {e}"),
    }
    println!(
        "{}: verdict {} · certified {:.1}% · {} frames · plan {} events / {} frames · findings {:?}{}",
        o.out.display(),
        report.verdict,
        report.certified_share * 100.0,
        rows.len(),
        report.plan_events,
        report.plan_frames,
        report.findings_by_kind,
        if report.reasons.is_empty() {
            String::new()
        } else {
            format!(" · {}", report.reasons.join("; "))
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 320;
    const H: u32 = 200;

    /// A synthetic monitor image: wallpaper with pattern windows painted at their rects (BGRA).
    fn image(wins: &[(u32, [i32; 4], u32)]) -> Vec<u8> {
        let mut img = vec![0u8; (W * H * 4) as usize];
        for p in img.as_chunks_mut::<4>().0 {
            p.copy_from_slice(&[WALLPAPER[2], WALLPAPER[1], WALLPAPER[0], 255]);
        }
        for &(id, r, c) in wins {
            for y in r[1].max(0)..r[3].min(H as i32) {
                for x in r[0].max(0)..r[2].min(W as i32) {
                    let e = pattern::expected(id, x - r[0], y - r[1], c);
                    let i = ((y as u32 * W + x as u32) * 4) as usize;
                    img[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
                }
            }
        }
        img
    }

    fn p_for(wins: &[(u32, [i32; 4])]) -> Params {
        let mut p = Params {
            rot: 1,
            nw: W,
            nh: H,
            wall: WALLPAPER[0] as u32 | (WALLPAPER[1] as u32) << 8 | (WALLPAPER[2] as u32) << 16,
            ring: [0, 0, 0, 0],
            ..Default::default()
        };
        for &(id, r) in wins {
            p.openmask |= 1 << id;
            p.wr[id as usize] = r;
        }
        p.ngx = W.div_ceil(64);
        p.gd = [[u32::MAX; 4]; GDW4];
        p
    }

    fn classifier() -> Classifier {
        let (d, c) = d3d().expect("d3d device");
        Classifier::new(&d, &c).expect("classifier")
    }

    #[test]
    fn gpu_clean_groups_keep_their_cached_result() {
        let mut c = classifier();
        let r1 = [10, 20, 150, 180];
        let mut p = p_for(&[(1, r1)]);
        let img = image(&[(1, r1, 41)]);
        let a = c.classify_image(&p, &img, W, H).unwrap();
        assert_eq!(a.unexpected, 0);
        // Corrupt one pixel inside the window (left half, groups gx < 3), but classify with only the
        // right-hand groups dirty: the left groups must keep their cached (clean) result.
        let mut bad = img.clone();
        let i = ((100u32 * W + 50) * 4) as usize;
        bad[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
        let ngx = W.div_ceil(64);
        p.gd = [[0; 4]; GDW4];
        for gx in 3..ngx {
            for gy in 0..H.div_ceil(64) {
                let gid = (gy * ngx + gx) as usize;
                p.gd[gid >> 7][(gid >> 5) & 3] |= 1 << (gid & 31);
            }
        }
        let a2 = c.classify_image(&p, &bad, W, H).unwrap();
        assert_eq!(
            a2.unexpected, 0,
            "cached groups must not see the corruption"
        );
        assert_eq!(
            a2.checked, a.checked,
            "clean groups keep counting with their cached result"
        );
        // With every group dirty again, the same corruption is caught.
        p.gd = [[u32::MAX; 4]; GDW4];
        let a3 = c.classify_image(&p, &bad, W, H).unwrap();
        assert_eq!(a3.unexpected, 1);
    }

    #[test]
    fn gpu_clean_frame_is_exact() {
        let mut c = classifier();
        let r1 = [10, 20, 150, 180];
        let r2 = [170, 20, 300, 180];
        let a = c
            .classify_image(
                &p_for(&[(1, r1), (2, r2)]),
                &image(&[(1, r1, 41), (2, r2, 41)]),
                W,
                H,
            )
            .unwrap();
        assert_eq!(a.unexpected, 0);
        assert_eq!(a.checked, W * H);
        // The 2 px just outside each window is border zone even with a zero ring (anti-aliased border edge).
        assert_eq!(a.wallpaper + a.border_zone, W * H - 140 * 160 - 130 * 160);
        assert_eq!(
            a.border_zone,
            (144 * 164 - 140 * 160) + (134 * 164 - 130 * 160)
        );
        assert_eq!(a.windows.len(), 2);
        for w in &a.windows {
            assert_eq!(w.mismatched, 0, "{w:?}");
            assert_eq!(w.counter, Some([41, 41]));
        }
        assert_eq!(a.windows[0].bbox, Some(r1));
    }

    #[test]
    fn gpu_shifted_window_has_one_origin() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let shown = [13, 20, 153, 180]; // drawn 3 px right of its OS rect
        let a = c
            .classify_image(&p_for(&[(1, os)]), &image(&[(1, shown, 5)]), W, H)
            .unwrap();
        let w = &a.windows[0];
        assert!(w.mismatched > 0);
        assert_eq!(w.mismatch_origin, Some([13, 13, 20, 20]));
        assert_eq!(shown_origin(w, os), Some([13, 20]));
    }

    #[test]
    fn gpu_mixed_content_and_stray_pixels() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let mut img = image(&[(1, os, 5)]);
        // Lower half (pattern part) drawn from a stale copy 3 px to the left; one stray red pixel on the wallpaper.
        for y in 100..180i32 {
            for x in 18..150i32 {
                let e = pattern::expected(1, x - 10 + 3, y - 20, 5);
                let i = ((y as u32 * W + x as u32) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
            }
        }
        let i = ((5 * W + 300) * 4) as usize;
        img[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
        let a = c.classify_image(&p_for(&[(1, os)]), &img, W, H).unwrap();
        assert_eq!(a.unexpected, 1);
        assert_eq!(a.unexpected_box, Some([300, 5, 301, 6]));
        let w = &a.windows[0];
        assert!(w.mismatched > 0);
        assert_eq!(w.mismatch_origin, Some([7, 7, 20, 20]));
        assert!(
            shown_origin(w, os).is_some(),
            "the stale half alone implies one origin: {w:?}"
        );
    }

    #[test]
    fn gpu_torn_counter_and_masks() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let mut img = image(&[(1, os, 9)]);
        let lower = image(&[(1, os, 10)]);
        let half = ((100 * W) * 4) as usize;
        img[half..].copy_from_slice(&lower[half..]);
        // Garbage under the cursor box and in a taskbar: masked, not unexpected.
        for y in 0..10u32 {
            for x in 0..10u32 {
                let i = ((y * W + x) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                let j = (((H - 1 - y) * W + x) * 4) as usize;
                img[j..j + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mut p = p_for(&[(1, os)]);
        p.cur = [0, 0, 10, 10];
        p.task[0] = [0, H as i32 - 10, W as i32, H as i32];
        p.ntask = 1;
        let a = c.classify_image(&p, &img, W, H).unwrap();
        assert_eq!(a.unexpected, 0, "{a:?}");
        assert_eq!(a.masked, 100 + W * 10);
        assert_eq!(a.windows[0].counter, Some([9, 10]));
    }

    #[test]
    fn gpu_closed_window_colours_are_unexpected_and_border_zone_counts() {
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        // Window 3 is painted but not open (a ghost of a closed window): its pixels are unexpected.
        let a = c
            .classify_image(
                &p_for(&[(1, os)]),
                &image(&[(1, os, 1), (3, [200, 20, 260, 80], 1)]),
                W,
                H,
            )
            .unwrap();
        assert_eq!(a.unexpected, 60 * 60);
        let mut p = p_for(&[(1, os)]);
        p.ring = [4, 12, 0, 0];
        let a = c.classify_image(&p, &image(&[(1, os, 1)]), W, H).unwrap();
        assert!(a.border_zone > 0 && a.unexpected == 0);
    }

    #[test]
    fn gpu_rotated_monitor_maps_to_desktop() {
        // A portrait monitor (rotation 90°, DXGI_MODE_ROTATION_ROTATE90 = 2): the native image is the desktop
        // rotated; the shader must map it back so window rects stay in desktop coordinates.
        let mut c = classifier();
        let os = [10, 20, 150, 180];
        let desk = image(&[(1, os, 3)]); // W x H desktop
        let (nw, nh) = (H, W);
        let mut native = vec![0u8; (nw * nh * 4) as usize];
        for ny in 0..nh {
            for nx in 0..nw {
                let (lx, ly) = (nh - 1 - ny, nx); // inverse of the shader's rot == 2 mapping
                let s = ((ly * W + lx) * 4) as usize;
                let d = ((ny * nw + nx) * 4) as usize;
                native[d..d + 4].copy_from_slice(&desk[s..s + 4]);
            }
        }
        let mut p = p_for(&[(1, os)]);
        p.rot = 2;
        p.nw = nw;
        p.nh = nh;
        let a = c.classify_image(&p, &native, nw, nh).unwrap();
        assert_eq!(a.unexpected, 0);
        assert_eq!(a.windows[0].mismatched, 0, "{:?}", a.windows[0]);
        assert_eq!(a.windows[0].bbox, Some(os));
    }

    /// Paint window `id`'s content as a stand-in: screen rect `r`, content origin `o` (window pixel (0, 0) lands at
    /// `o`), counter `c` (the stand-in shows the counter column where it falls inside `r`).
    fn paint_stand_in(img: &mut [u8], id: u32, r: [i32; 4], o: [i32; 2], c: u32) {
        for y in r[1].max(0)..r[3].min(H as i32) {
            for x in r[0].max(0)..r[2].min(W as i32) {
                let e = pattern::expected(id, x - o[0], y - o[1], c);
                let i = ((y as u32 * W + x as u32) * 4) as usize;
                img[i..i + 4].copy_from_slice(&[e[2], e[1], e[0], 255]);
            }
        }
    }

    fn with_proxies(mut p: Params, cands: &[PlanFrame], ids: &[(isize, u32)]) -> Params {
        let id_of: BTreeMap<isize, u32> = ids.iter().copied().collect();
        assert!(fill_proxies(&mut p, cands, &id_of));
        p
    }

    fn frame(flushed: i64, proxies: &[(isize, [i32; 4], [i32; 2])]) -> PlanFrame {
        PlanFrame {
            flushed,
            proxies: proxies.to_vec(),
            borders: Vec::new(),
        }
    }

    #[test]
    fn gpu_stand_in_where_drawn_is_exact_and_drift_or_holes_are_caught() {
        let mut c = classifier();
        // The window itself is parked off screen (OS rect outside the image); Planor drew a stand-in at x 40..160
        // showing the window's columns 30.. (content origin x = 10).
        let os = [3584, 1712, 3584 + 200, 1712 + 160];
        let rect = [40, 20, 160, 180];
        let origin = [10, 20];
        let base = p_for(&[(1, os)]);
        let mut img = image(&[]);
        paint_stand_in(&mut img, 1, rect, origin, 7);
        let p = with_proxies(base, &[frame(0, &[(77, rect, origin)])], &[(77, 1)]);
        let a = c.classify_image(&p, &img, W, H).unwrap();
        let w = &a.windows[0];
        assert_eq!((a.unexpected, a.hidden), (0, 0), "{a:?}");
        assert_eq!(w.proxy_mismatched, 0, "{w:?}");
        assert_eq!(w.proxy_slot_hits[0], w.proxy_pixels);
        assert_eq!(w.mismatched, 0);
        assert!(
            w.counter.is_none(),
            "the counter column is outside this stand-in's source span"
        );

        // Drawn 3 px left of where Planor says: every stand-in pixel is misplaced.
        let mut drift = image(&[]);
        paint_stand_in(&mut drift, 1, rect, [origin[0] - 3, origin[1]], 7);
        let a = c.classify_image(&p, &drift, W, H).unwrap();
        assert!(a.windows[0].proxy_mismatched > 0);
        let f = judge(
            &[FrameRow {
                plan_frames: 1,
                agg: a,
                ..Default::default()
            }],
            &Plan::default(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            16_667,
        );
        assert!(f.iter().any(|x| x.kind == "stand_in_misplaced"), "{f:?}");

        // A 20 px wallpaper strip inside the stand-in: a hole.
        let mut holed = img.clone();
        for y in 50..60u32 {
            for x in 60..62u32 {
                let i = ((y * W + x) * 4) as usize;
                holed[i..i + 4].copy_from_slice(&[WALLPAPER[2], WALLPAPER[1], WALLPAPER[0], 255]);
            }
        }
        let a = c.classify_image(&p, &holed, W, H).unwrap();
        assert_eq!(a.hidden, 20);
    }

    #[test]
    fn gpu_stand_in_between_two_candidate_frames() {
        let mut c = classifier();
        let os = [3584, 1712, 3784, 1872];
        // Two candidate frames: the stand-in at x 40 (settled) or x 60 (flushed since). Either alone passes; a frame
        // whose top half shows one and bottom half the other is torn.
        let (r0, o0) = ([40, 20, 160, 180], [10, 20]);
        let (r1, o1) = ([60, 20, 180, 180], [30, 20]);
        let cands = [frame(0, &[(77, r0, o0)]), frame(10, &[(77, r1, o1)])];
        let p = with_proxies(p_for(&[(1, os)]), &cands, &[(77, 1)]);
        for (r, o, slot) in [(r0, o0, 0), (r1, o1, 1)] {
            let mut img = image(&[]);
            paint_stand_in(&mut img, 1, r, o, 3);
            let a = c.classify_image(&p, &img, W, H).unwrap();
            let w = &a.windows[0];
            assert_eq!(w.proxy_mismatched, 0, "{w:?}");
            assert_eq!(w.proxy_slot_hits[slot], w.proxy_pixels, "{w:?}");
        }
        let mut torn = image(&[]);
        paint_stand_in(&mut torn, 1, [40, 20, 160, 100], o0, 3);
        paint_stand_in(&mut torn, 1, [60, 100, 180, 180], o1, 3);
        let a = c.classify_image(&p, &torn, W, H).unwrap();
        let f = judge(
            &[FrameRow {
                plan_frames: 2,
                agg: a,
                ..Default::default()
            }],
            &Plan::default(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            16_667,
        );
        let kinds: Vec<_> = f.iter().map(|x| x.kind).collect();
        assert!(
            kinds.contains(&"stand_in_torn") || kinds.contains(&"stand_in_misplaced"),
            "{f:?}"
        );
    }

    #[test]
    fn candidate_frames_are_the_settled_one_and_newer() {
        let fr: Vec<PlanFrame> = [0, 16_000, 30_000, 40_000, 50_000]
            .iter()
            .map(|&t| frame(t, &[]))
            .collect();
        let at = |present| {
            candidates_in(&fr, present, 16_667)
                .iter()
                .map(|f| f.flushed)
                .collect::<Vec<_>>()
        };
        // Settled: the newest flushed by present - 16_667; then all flushed up to present + 16_667 (newest 3 kept).
        assert_eq!(at(45_000), vec![30_000, 40_000, 50_000]);
        assert_eq!(at(70_000), vec![50_000]);
        assert_eq!(at(20_000), vec![0, 16_000, 30_000]);
        assert_eq!(at(-10_000), vec![0]);
        assert!(at(-20_000).is_empty());
    }

    #[test]
    fn decode_round_trip_and_nearest_mod() {
        assert_eq!(nearest_mod(5, 1030), 1029);
        assert_eq!(nearest_mod(1000, -10), -24);
        assert_eq!(nearest_mod(13, 10), 13);
    }

    fn row(seq: u64, present: i64, os: [i32; 4], w: WindowAgg) -> FrameRow {
        FrameRow {
            monitor: 0,
            seq,
            present_us: present,
            accumulated: 1,
            rects: vec![(1, os)],
            agg: FrameAgg {
                windows: vec![w],
                ..Default::default()
            },
            ..Default::default()
        }
    }
    fn agg(counter: u32, origin: Option<[u32; 4]>, bbox: [i32; 4]) -> WindowAgg {
        WindowAgg {
            id: 1,
            pixels: 100,
            mismatched: if origin.is_some() { 90 } else { 0 },
            mismatch_origin: origin,
            bbox: Some(bbox),
            counter_pixels: 10,
            counter: Some([counter, counter]),
            ..Default::default()
        }
    }
    fn plan_at(rect: [i32; 4]) -> Plan {
        Plan {
            events: vec![PlanEvent {
                t: 0,
                hwnd: 77,
                rect,
                source: "expect",
                animate_ms: 0,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn judge_accepts_window_where_planned_and_flags_elsewhere() {
        let os = [-1440, 100, -240, 1000];
        let plan = plan_at([-1440, 100, 1200, 900]);
        let ids = BTreeMap::from([(1, 77)]);
        let ok: Vec<FrameRow> = (0..4)
            .map(|i| {
                row(
                    i,
                    50_000 + i as i64 * 16_667,
                    os,
                    agg(10 + i as u32, None, os),
                )
            })
            .collect();
        assert!(judge(&ok, &plan, &ids, &BTreeMap::new(), 16_667).is_empty());
        let mut bad = ok.clone();
        let shifted = (os[0] + 3).rem_euclid(1024) as u32;
        bad[2].agg.windows[0] = agg(
            12,
            Some([shifted, shifted, 100, 100]),
            [os[0] + 3, os[1], os[2] + 3, os[3]],
        );
        let f = judge(&bad, &plan, &ids, &BTreeMap::new(), 16_667);
        assert_eq!(
            f.iter().filter(|x| x.kind == "off_plan").count(),
            1,
            "{f:?}"
        );
    }

    #[test]
    fn judge_attributes_skips() {
        let os = [0, 0, 100, 100];
        let ids = BTreeMap::from([(1, 77)]);
        let mut rows: Vec<FrameRow> = (0..4)
            .map(|i| row(i, i as i64 * 16_667, os, agg(10 + i as u32, None, os)))
            .collect();
        rows[3].agg.windows[0].counter = Some([14, 14]); // 12 -> 14: counter 13 never shown
        // Presents of counters 13 and 14 2 ms apart: the window superseded its own frame.
        let mut times: Vec<i64> = (0..20).map(|c| c * 16_667).collect();
        times[13] = times[12] + 2_000;
        let f = judge(
            &rows,
            &Plan::default(),
            &ids,
            &BTreeMap::from([(1, times.clone())]),
            16_667,
        );
        assert_eq!(
            f.iter().map(|x| x.kind).collect::<Vec<_>>(),
            vec!["test_window_skip"]
        );
        let even: Vec<i64> = (0..20).map(|c| c * 16_667).collect();
        let f = judge(
            &rows,
            &Plan::default(),
            &ids,
            &BTreeMap::from([(1, even)]),
            16_667,
        );
        assert_eq!(
            f.iter().map(|x| x.kind).collect::<Vec<_>>(),
            vec!["content_skipped"]
        );
    }

    #[test]
    fn expect_lines_parse() {
        let l = "EXPECT id=8523068 rect=-1440,-1859,1440,2512 monitor=\\\\?\\DISPLAY#x kind=tile hidden=0 animate_ms=180";
        assert_eq!(
            parse_expect(l),
            Some((8523068, [-1440, -1859, 1440, 2512], 180))
        );
        assert_eq!(
            parse_expect("EXPECT id=1 rect=0,0,1,1 monitor=m kind=parked hidden=0 animate_ms=0"),
            None
        );
    }

    /// Mirror of the shader's certified solid-border pixel set: straight edges plus the fully covered core of each
    /// rounded corner arc (stroke `sw`, corner `inset` = radius + sw + 2).
    fn solid_border_px(r: [i32; 4], sw: i32, inset: i32, x: i32, y: i32) -> bool {
        let (h_mid, v_mid) = (
            x >= r[0] + inset && x < r[2] - inset,
            y >= r[1] + inset && y < r[3] - inset,
        );
        if (h_mid && (y < r[1] + sw || y >= r[3] - sw))
            || (v_mid && (x < r[0] + sw || x >= r[2] - sw))
        {
            return true;
        }
        let rad = (inset - sw - 2) as f32;
        let hw = sw as f32 / 2.0;
        let (left, right, top, bot) = (
            x < r[0] + inset,
            x >= r[2] - inset,
            y < r[1] + inset,
            y >= r[3] - inset,
        );
        if sw < 2 || rad < 1.0 || !((left || right) && (top || bot)) {
            return false;
        }
        let cx = if left {
            r[0] as f32 + hw + rad
        } else {
            r[2] as f32 - hw - rad
        };
        let cy = if top {
            r[1] as f32 + hw + rad
        } else {
            r[3] as f32 - hw - rad
        };
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        let in_quad =
            (if left { px <= cx } else { px >= cx }) && (if top { py <= cy } else { py >= cy });
        in_quad && (((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - rad).abs() <= hw - 0.75
    }

    #[test]
    fn gpu_border_exact_mismatch_and_stray() {
        let mut c = classifier();
        let w1 = [20, 20, 120, 100];
        let w2 = [140, 20, 240, 100];
        let mut base = p_for(&[(1, w1), (2, w2)]);
        base.ring = [4, 12, 0, 0];
        base.ncue = BORDER_COLOURS.len() as u32;
        for (i, rgb) in BORDER_COLOURS.iter().enumerate() {
            base.cue[i] = rgb[0] as u32 | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16);
        }
        let blue = BORDER_COLOURS[0];
        let blue_packed = blue[0] as u32 | ((blue[1] as u32) << 8) | ((blue[2] as u32) << 16);
        let mut pf = frame(0, &[]);
        pf.borders.push(PlanBorder {
            rect: w1,
            clip: [0, 0, W as i32, H as i32],
            color: blue_packed,
            solid_w: 2,
            inset: 12,
        });
        let p = with_proxies(base, &[pf], &[(11, 1), (22, 2)]);
        let paint_border = |img: &mut [u8], r: [i32; 4], rgb: [u8; 3]| {
            for y in r[1]..r[3] {
                for x in r[0]..r[2] {
                    let edge = solid_border_px(r, 2, 12, x, y);
                    if edge {
                        let o = ((y as u32 * W + x as u32) * 4) as usize;
                        img[o] = rgb[2];
                        img[o + 1] = rgb[1];
                        img[o + 2] = rgb[0];
                        img[o + 3] = 255;
                    }
                }
            }
        };
        // 1. Exact planned border on w1, no border on w2 -> certified ok, 0 bad, 0 stray.
        let mut img = image(&[(1, w1, 5), (2, w2, 5)]);
        paint_border(&mut img, w1, blue);
        let a = c.classify_image(&p, &img, W, H).unwrap();
        assert!(a.border_ok > 400, "expected solid border certified: {a:?}");
        assert_eq!(a.border_bad, 0, "{a:?}");
        assert_eq!(a.border_stray, 0, "{a:?}");
        // 2. Wrong border colour on w1 -> caught as border_bad.
        let mut wrong = image(&[(1, w1, 5), (2, w2, 5)]);
        paint_border(&mut wrong, w1, [0xFF, 0x20, 0x20]);
        let a2 = c.classify_image(&p, &wrong, W, H).unwrap();
        assert!(a2.border_bad > 400, "expected wrong border caught: {a2:?}");
        // 3. Stray border on unfocused w2 -> caught as border_stray.
        let mut stray = img.clone();
        paint_border(&mut stray, w2, BORDER_COLOURS[1]);
        let a3 = c.classify_image(&p, &stray, W, H).unwrap();
        assert!(
            a3.border_stray > 400,
            "expected stray border caught: {a3:?}"
        );
    }

    #[test]
    fn gpu_border_corner_arcs_exact() {
        let mut c = classifier();
        let w1 = [20, 20, 120, 100];
        let w2 = [140, 20, 240, 100];
        let mut base = p_for(&[(1, w1), (2, w2)]);
        base.ring = [6, 6 + 8 + 4 + 2, 0, 0];
        base.ncue = BORDER_COLOURS.len() as u32;
        for (i, rgb) in BORDER_COLOURS.iter().enumerate() {
            base.cue[i] = rgb[0] as u32 | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16);
        }
        let blue = BORDER_COLOURS[0];
        let blue_packed = blue[0] as u32 | ((blue[1] as u32) << 8) | ((blue[2] as u32) << 16);
        let (sw, rad) = (4i32, 8i32);
        let mut pf = frame(0, &[]);
        pf.borders.push(PlanBorder {
            rect: w1,
            clip: [0, 0, W as i32, H as i32],
            color: blue_packed,
            solid_w: sw as u32,
            inset: (rad + sw + 2) as u32,
        });
        let p = with_proxies(base, &[pf], &[(11, 1), (22, 2)]);
        let paint = |img: &mut [u8], rgb: [u8; 3]| {
            for y in w1[1]..w1[3] {
                for x in w1[0]..w1[2] {
                    if solid_border_px(w1, sw, rad + sw + 2, x, y) {
                        let o = ((y as u32 * W + x as u32) * 4) as usize;
                        img[o] = rgb[2];
                        img[o + 1] = rgb[1];
                        img[o + 2] = rgb[0];
                        img[o + 3] = 255;
                    }
                }
            }
        };
        let mut img = image(&[(1, w1, 5), (2, w2, 5)]);
        paint(&mut img, blue);
        let a = c.classify_image(&p, &img, W, H).unwrap();
        assert!(a.border_ok >= 10, "corner arc certified: {a:?}");
        assert_eq!(a.border_bad, 0, "{a:?}");
        let mut wrong = image(&[(1, w1, 5), (2, w2, 5)]);
        paint(&mut wrong, [0xFF, 0x20, 0x20]);
        let a2 = c.classify_image(&p, &wrong, W, H).unwrap();
        assert!(a2.border_bad >= 10, "wrong corner colour caught: {a2:?}");
        // A pixel missing from the arc is caught too.
        let mut hole = img.clone();
        let o = ((w1[1] + 1) as u32 * W + (w1[0] + 8) as u32) as usize * 4;
        hole[o..o + 3].copy_from_slice(&[0, 0, 0]);
        let a3 = c.classify_image(&p, &hole, W, H).unwrap();
        assert!(a3.border_bad >= 1, "missing arc pixel caught: {a3:?}");
    }
    #[test]
    fn p10_night_light_blob_and_display_snapshot() {
        assert!(!parse_night_light_blob(&[]));
        assert!(!parse_night_light_blob(&[0u8; 13]));
        let mut off = vec![0u8; 41];
        off[18] = 0x13;
        assert!(!parse_night_light_blob(&off));
        let mut on = vec![0u8; 43];
        on[18] = 0x15;
        assert!(parse_night_light_blob(&on));
        let mons = capture::monitors().unwrap();
        let snap = display_snapshot(&mons);
        assert_eq!(snap.len(), mons.len());
        assert!(
            snap.iter().all(|(_, _, dpi, hz)| *dpi >= 96 && *hz > 0),
            "{snap:?}"
        );
    }
}

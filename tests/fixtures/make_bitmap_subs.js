// Writes the bitmap subtitle fixtures pgs.sup, vobsub.idx and vobsub.sub:
// hand-built PGS display sets and DVD subpicture units on a 64x48 canvas,
// covering what the decoders must handle (epochs, two objects, an object
// split over two segments, a palette-only update, clears; two
// VobSub languages, an SPU split over two packs, SPUs with and without a
// stop command). PGS cropping is left out: FFmpeg ignores it, so it could
// not serve as the reference (a unit test covers it). FFmpeg decodes the
// files independently; the references come from it:
//
//   node make_bitmap_subs.js .
//   # pgs.ref.rgb: frames 5, 20, 28; vobsub.ref.rgb: en 15, 25, 32 + de 20
//   # of (sub2video shifts the times, so frames are picked per cue):
//   ffmpeg -f lavfi -i color=black:s=64x48:r=10:d=5,format=rgba -i pgs.sup \
//     -filter_complex "[1:s:0]format=rgba[s];[0][s]overlay=format=rgb:eof_action=pass,format=rgb24" \
//     -f rawvideo -pix_fmt rgb24 pgs.all.rgb      # likewise vobsub.idx s:0 / s:1
//   ffmpeg -copyts -f lavfi -i testsrc2=s=64x48:r=5:d=5 -i pgs.sup -i vobsub.idx \
//     -map 0:v -map 1:s -map 2:s:0 -map 2:s:1 -c:v libx264 -preset veryfast \
//     -c:s copy -metadata:s:s:0 language=eng h264-bitmap-subs.mkv
//
// usage: node make_bitmap_subs.js <fixtures dir>
const fs = require('fs');
const path = require('path');
const dir = process.argv[2];

// ---------------------------------------------------------------- PGS
function be16(v) { return [(v >> 8) & 255, v & 255]; }
function seg(type, body) { return [type, ...be16(body.length), ...body]; }
function pgsRle(w, h, f) {
  const out = [];
  for (let y = 0; y < h; y++) {
    let x = 0;
    while (x < w) {
      const c = f(x, y);
      let n = 1;
      while (x + n < w && f(x + n, y) === c) n++;
      if (c !== 0 && n === 1) out.push(c);
      else if (c === 0) {
        if (n < 64) out.push(0, n); else out.push(0, 0x40 | (n >> 8), n & 255);
      } else {
        if (n < 64) out.push(0, 0x80 | n, c); else out.push(0, 0xC0 | (n >> 8), n & 255, c);
      }
      x += n;
    }
    out.push(0, 0);
  }
  return out;
}
function pcs(state, num, paletteUpdate, palette, objs) {
  const b = [...be16(64), ...be16(48), 0x10, ...be16(num), state, paletteUpdate ? 0x80 : 0, palette, objs.length];
  for (const o of objs) {
    b.push(...be16(o.id), o.win, o.crop ? 0x80 : 0, ...be16(o.x), ...be16(o.y));
    if (o.crop) b.push(...be16(o.crop[0]), ...be16(o.crop[1]), ...be16(o.crop[2]), ...be16(o.crop[3]));
  }
  return seg(0x16, b);
}
function wds(wins) {
  const b = [wins.length];
  for (const w of wins) b.push(w.id, ...be16(w.x), ...be16(w.y), ...be16(w.w), ...be16(w.h));
  return seg(0x17, b);
}
function pds(id, version, entries) {
  const b = [id, version];
  for (const e of entries) b.push(...e);
  return seg(0x14, b);
}
// ODS split into `parts` segments.
function ods(id, w, h, rle, parts) {
  const data = [...rle];
  const len = data.length + 4;
  const chunk = Math.ceil(data.length / parts);
  const segs = [];
  for (let p = 0; p < parts; p++) {
    const piece = data.slice(p * chunk, (p + 1) * chunk);
    const flag = (p === 0 ? 0x80 : 0) | (p === parts - 1 ? 0x40 : 0);
    const b = [...be16(id), 0, flag];
    if (p === 0) b.push((len >> 16) & 255, (len >> 8) & 255, len & 255, ...be16(w), ...be16(h));
    b.push(...piece);
    segs.push(seg(0x15, b));
  }
  return segs;
}
const END = seg(0x80, []);
function supSet(t, segments) {
  const pts = Math.round(t * 90000);
  const out = [];
  for (const s of segments) {
    out.push(0x50, 0x47, (pts >>> 24) & 255, (pts >>> 16) & 255, (pts >>> 8) & 255, pts & 255, 0, 0, 0, 0, ...s);
  }
  return out;
}
const WHITE = [235, 128, 128, 255], BLACK = [16, 128, 128, 255], RED50 = [63, 240, 102, 128];
const obj0 = (x, y) => (x === 0 || y === 0 || x === 47 || y === 11) ? 2 : ((x - y * 2 === 10 || x === 30) ? 3 : ((x * 7 + y * 3) % 11 === 0 ? 0 : 1));
const obj0b = (x, y) => ((x + y) % 3 === 0 ? 1 : (x < 5 ? 3 : 0));
const obj1 = (x, y) => (y % 2 === 0 ? (x % 4 === 0 ? 2 : 1) : (x < 15 ? 3 : 1));
const sup = [
  ...supSet(1.0, [pcs(0x80, 0, false, 0, [{ id: 0, win: 0, x: 8, y: 30 }]), wds([{ id: 0, x: 8, y: 30, w: 48, h: 12 }]),
    pds(0, 0, [[1, ...WHITE], [2, ...BLACK], [3, ...RED50]]), ...ods(0, 48, 12, pgsRle(48, 12, obj0), 1), END]),
  ...supSet(2.0, [pcs(0x00, 1, false, 0, []), wds([{ id: 0, x: 8, y: 30, w: 48, h: 12 }]), END]),
  ...supSet(2.5, [pcs(0x80, 2, false, 1, [{ id: 0, win: 0, x: 2, y: 2 }, { id: 1, win: 1, x: 30, y: 36 }]),
    wds([{ id: 0, x: 2, y: 2, w: 20, h: 8 }, { id: 1, x: 30, y: 36, w: 30, h: 10 }]),
    pds(1, 0, [[1, ...WHITE], [2, ...BLACK], [3, ...RED50]]),
    ...ods(0, 20, 8, pgsRle(20, 8, obj0b), 1), ...ods(1, 30, 10, pgsRle(30, 10, obj1), 2), END]),
  ...supSet(3.5, [pcs(0x00, 3, true, 1, [{ id: 0, win: 0, x: 2, y: 2 }, { id: 1, win: 1, x: 30, y: 36 }]),
    pds(1, 1, [[1, 210, 16, 146, 255]]), END]),
  ...supSet(4.0, [pcs(0x00, 4, false, 1, []), wds([{ id: 0, x: 2, y: 2, w: 20, h: 8 }]), END]),
];
fs.writeFileSync(path.join(dir, 'pgs.sup'), Buffer.from(sup));

// ---------------------------------------------------------------- VobSub
class Nib {
  constructor() { this.n = []; }
  put(v, count) { for (let i = count - 1; i >= 0; i--) this.n.push((v >> (4 * i)) & 15); }
  align() { if (this.n.length % 2) this.n.push(0); }
  bytes() { const b = []; for (let i = 0; i < this.n.length; i += 2) b.push((this.n[i] << 4) | this.n[i + 1]); return b; }
}
function dvdLine(nib, w, row, useFill) {
  let x = 0;
  while (x < w) {
    const c = row(x);
    let n = 1;
    while (x + n < w && row(x + n) === c) n++;
    if (useFill && x + n === w) { nib.put(c, 4); x = w; break; }
    while (n > 0) {
      const r = Math.min(n, 255);
      const v = (r << 2) | c;
      if (v < 0x10) nib.put(v, 1); else if (v < 0x40) nib.put(v, 2); else if (v < 0x100) nib.put(v, 3); else nib.put(v, 4);
      n -= r; x += r;
    }
  }
  nib.align();
}
function spu(x1, y1, w, h, f, colors, alpha, stopDelay) {
  const top = new Nib(), bottom = new Nib();
  for (let y = 0; y < h; y++) dvdLine(y % 2 ? bottom : top, w, (x) => f(x, y), y === h - 1);
  const topB = top.bytes(), botB = bottom.bytes();
  const topOff = 4, botOff = 4 + topB.length;
  const c1 = 4 + topB.length + botB.length;
  const x2 = x1 + w - 1, y2 = y1 + h - 1;
  const seq1 = [0, 0, 0, 0, // date, next (patched)
    0x03, (colors[3] << 4) | colors[2], (colors[1] << 4) | colors[0],
    0x04, (alpha[3] << 4) | alpha[2], (alpha[1] << 4) | alpha[0],
    0x05, x1 >> 4, ((x1 & 15) << 4) | (x2 >> 8), x2 & 255, y1 >> 4, ((y1 & 15) << 4) | (y2 >> 8), y2 & 255,
    0x06, ...be16(topOff), ...be16(botOff), 0x01, 0xFF];
  let seq2 = [];
  const c2 = c1 + seq1.length;
  if (stopDelay !== null) { seq2 = [...be16(stopDelay), ...be16(c2), 0x02, 0xFF]; seq1[2] = c2 >> 8; seq1[3] = c2 & 255; }
  else { seq1[2] = c1 >> 8; seq1[3] = c1 & 255; }
  const body = [...topB, ...botB, ...seq1, ...seq2];
  const size = 4 + body.length;
  return [...be16(size), ...be16(c1), ...body];
}
function ptsBytes(pts) {
  return [0x21 | ((pts / 2 ** 29) & 0x0E), (pts >> 22) & 255, ((pts >> 14) & 0xFE) | 1, (pts >> 7) & 255, ((pts << 1) & 0xFE) | 1];
}
const PACK = [0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8];
function pack(payload, stream, pts) {
  const hdr = pts === null ? [0x81, 0x00, 0] : [0x81, 0x80, 5, ...ptsBytes(pts)];
  const pes = [...hdr, 0x20 + stream, ...payload];
  const out = [...PACK, 0, 0, 1, 0xBD, ...be16(pes.length), ...pes];
  const pad = 2048 - out.length - 6;
  if (pad < 0) throw new Error('payload too big');
  out.push(0, 0, 1, 0xBE, ...be16(pad), ...new Array(pad).fill(0xFF));
  return out;
}
const vA = (x, y) => (y === 0 || y === 9) ? 3 : (x % 8 < 4 ? 1 : 2);
const vB = (x, y) => (x + y) % 5 === 0 ? 0 : ((x * y) % 3 === 0 ? 1 : 3);
const vC = (x, y) => (x < 20 ? 2 : 1);
const vD = (x, y) => ((x >> 2) + y) % 2 ? 1 : 3;
const subBytes = [];
const idxLines = [];
const entries = { 0: [], 1: [] };
function add(stream, t, data, split) {
  const pos = subBytes.length;
  entries[stream].push([t, pos]);
  const pts = Math.round(t * 90000);
  if (!split) subBytes.push(...pack(data, stream, pts));
  else {
    const half = Math.ceil(data.length / 2);
    subBytes.push(...pack(data.slice(0, half), stream, pts));
    subBytes.push(...pack(data.slice(half), stream, null));
  }
}
const COL = [0, 1, 2, 4], ALPHA = [0, 15, 15, 8];
add(0, 1.0, spu(10, 28, 32, 10, vA, COL, ALPHA, 88), false);
add(1, 1.5, spu(4, 4, 40, 8, vD, [0, 5, 2, 1], [0, 15, 15, 15], 88), false);
add(0, 2.5, spu(6, 20, 50, 20, vB, COL, ALPHA, null), true);
add(0, 3.0, spu(0, 40, 64, 8, vC, COL, [0, 15, 10, 15], 44), false);
const fmt = (t) => {
  const ms = Math.round(t * 1000);
  const p = (v, n) => String(v).padStart(n, '0');
  return `${p(Math.floor(ms / 3600000), 2)}:${p(Math.floor(ms / 60000) % 60, 2)}:${p(Math.floor(ms / 1000) % 60, 2)}:${p(ms % 1000, 3)}`;
};
idxLines.push('# VobSub index file, v7 (do not modify this line!)', 'size: 64x48', 'org: 0, 0', 'scale: 100%, 100%', 'alpha: 100%', 'smooth: OFF', 'fadein/out: 0, 0', 'align: OFF at LEFT TOP', 'time offset: 0', 'forced subs: OFF',
  'palette: 000000, ffffff, ff0000, 00ff00, 0000ff, ffff00, 00ffff, ff00ff, 808080, 404040, c0c0c0, 800000, 008000, 000080, 808000, 008080',
  'custom colors: OFF, tridx: 0000, colors: 000000, 000000, 000000, 000000', 'langidx: 0', '');
for (const [s, lang] of [[0, 'en'], [1, 'de']]) {
  idxLines.push(`id: ${lang}, index: ${s}`);
  for (const [t, pos] of entries[s]) idxLines.push(`timestamp: ${fmt(t)}, filepos: ${pos.toString(16).padStart(9, '0')}`);
  idxLines.push('');
}
fs.writeFileSync(path.join(dir, 'vobsub.idx'), idxLines.join('\n'));
fs.writeFileSync(path.join(dir, 'vobsub.sub'), Buffer.from(subBytes));
console.log('ok', sup.length, subBytes.length);

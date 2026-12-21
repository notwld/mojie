//! Pixel work: inverse transforms, intra prediction and motion compensation.

use super::{Mv, Picture};

#[inline(always)]
fn clip(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

// ---------------------------------------------------------------- transforms

pub fn hadamard4(d: &mut [i32; 16]) {
    for i in 0..4 {
        let r = &mut d[i * 4..i * 4 + 4];
        let (a, b, c, e) = (r[0] + r[1], r[0] - r[1], r[2] + r[3], r[2] - r[3]);
        (r[0], r[1], r[2], r[3]) = (a + c, a - c, b - e, b + e);
    }
    for i in 0..4 {
        let (p, q, r, s) = (d[i], d[i + 4], d[i + 8], d[i + 12]);
        let (a, b, c, e) = (p + q, p - q, r + s, r - s);
        (d[i], d[i + 4], d[i + 8], d[i + 12]) = (a + c, a - c, b - e, b + e);
    }
}

/// Adds the inverse transform of `b` to the picture and clears `b`.
pub fn idct4(dst: &mut [u8], stride: usize, o: usize, b: &mut [i32; 16]) {
    for i in 0..4 {
        let r = &mut b[i * 4..i * 4 + 4];
        let (e, f) = (r[0] + r[2], r[0] - r[2]);
        let (g, h) = ((r[1] >> 1) - r[3], r[1] + (r[3] >> 1));
        (r[0], r[1], r[2], r[3]) = (e + h, f + g, f - g, e - h);
    }
    let mut out = [0i32; 16];
    for i in 0..4 {
        let (e, f) = (b[i] + b[i + 8], b[i] - b[i + 8]);
        let (g, h) = ((b[i + 4] >> 1) - b[i + 12], b[i + 4] + (b[i + 12] >> 1));
        (out[i], out[i + 4], out[i + 8], out[i + 12]) = (e + h, f + g, f - g, e - h);
    }
    for y in 0..4 {
        let row = &mut dst[o + y * stride..][..4];
        for x in 0..4 {
            row[x] = clip(row[x] as i32 + ((out[y * 4 + x] + 32) >> 6));
        }
    }
    b.fill(0);
}

pub fn idct8(dst: &mut [u8], stride: usize, o: usize, b: &mut [i32; 64]) {
    #[inline(always)]
    fn pass(b: &mut [i32; 64], i: usize, s: usize) {
        let v: [i32; 8] = std::array::from_fn(|k| b[i + k * s]);
        let (a0, a2) = (v[0] + v[4], v[0] - v[4]);
        let (a4, a6) = ((v[2] >> 1) - v[6], v[2] + (v[6] >> 1));
        let (b0, b2, b4, b6) = (a0 + a6, a2 + a4, a2 - a4, a0 - a6);
        let a1 = v[5] - v[3] - v[7] - (v[7] >> 1);
        let a3 = v[1] + v[7] - v[3] - (v[3] >> 1);
        let a5 = v[7] - v[1] + v[5] + (v[5] >> 1);
        let a7 = v[3] + v[5] + v[1] + (v[1] >> 1);
        let (b1, b7) = (a1 + (a7 >> 2), a7 - (a1 >> 2));
        let (b3, b5) = (a3 + (a5 >> 2), (a3 >> 2) - a5);
        let r = [b0 + b7, b2 + b5, b4 + b3, b6 + b1, b6 - b1, b4 - b3, b2 - b5, b0 - b7];
        for k in 0..8 {
            b[i + k * s] = r[k];
        }
    }
    for i in 0..8 {
        pass(b, i * 8, 1);
    }
    for i in 0..8 {
        pass(b, i, 8);
    }
    for y in 0..8 {
        let row = &mut dst[o + y * stride..][..8];
        for x in 0..8 {
            row[x] = clip(row[x] as i32 + ((b[y * 8 + x] + 32) >> 6));
        }
    }
    b.fill(0);
}

// ---------------------------------------------------------------- intra prediction
// Every function returns None if the mode needs pixels that are not available.
// Availability is [left, top, top right, top left].

/// The directional modes shared by 4x4 and 8x8 blocks. `e` holds the N left pixels
/// bottom-up, the corner, then 2N top pixels, so the corner is e[N].
fn directional<const N: usize>(dst: &mut [u8], stride: usize, o: usize, mode: usize, e: &[i32]) {
    let f3 = |i: usize| (e[i - 1] + 2 * e[i] + e[i + 1] + 2) >> 2;
    let f2 = |i: usize| (e[i] + e[i + 1] + 1) >> 1;
    let top = |i: usize| N + 1 + i;
    for y in 0..N {
        for x in 0..N {
            let v = match mode {
                // Diagonal down left
                3 => {
                    if x + y == 2 * N - 2 {
                        (e[top(2 * N - 2)] + 3 * e[top(2 * N - 1)] + 2) >> 2
                    } else {
                        f3(top(x + y + 1))
                    }
                }
                // Diagonal down right
                4 => f3(N + x - y),
                // Vertical right
                5 => {
                    let z = 2 * x as i32 - y as i32;
                    if z < -1 {
                        f3(N + 1 - y + 2 * x)
                    } else if z & 1 == 0 {
                        f2(N + x - y / 2)
                    } else {
                        f3(N + x - y / 2)
                    }
                }
                // Horizontal down
                6 => {
                    let z = 2 * y as i32 - x as i32;
                    if z < -1 {
                        f3(N - 1 + x - 2 * y)
                    } else if z & 1 == 0 {
                        f2(N - 1 - (y - x / 2))
                    } else {
                        f3(N + x / 2 - y)
                    }
                }
                // Vertical left
                7 => {
                    if y & 1 == 0 {
                        f2(top(x + y / 2))
                    } else {
                        f3(top(x + y / 2 + 1))
                    }
                }
                // Horizontal up
                _ => {
                    let z = x + 2 * y;
                    let left = |i: usize| N - 1 - i;
                    if z > 2 * N - 3 {
                        e[left(N - 1)]
                    } else if z == 2 * N - 3 {
                        (e[left(N - 2)] + 3 * e[left(N - 1)] + 2) >> 2
                    } else if z & 1 == 0 {
                        f2(left(y + x / 2 + 1))
                    } else {
                        f3(left(y + x / 2 + 1))
                    }
                }
            };
            dst[o + y * stride + x] = v as u8;
        }
    }
}

/// Predicts one NxN block from its edge pixels (layout as in `directional`).
fn small_block<const N: usize>(
    dst: &mut [u8],
    stride: usize,
    o: usize,
    mode: usize,
    e: &[i32],
    av: [bool; 4],
) -> Option<()> {
    let [left, top, _, corner] = av;
    let ok = match mode {
        0 | 3 | 7 => top,
        1 | 8 => left,
        2 => true,
        4..=6 => left && top && corner,
        _ => false,
    };
    if !ok {
        return None;
    }
    if mode > 2 {
        directional::<N>(dst, stride, o, mode, e);
        return Some(());
    }
    let n = N as i32;
    let sum = |r: std::ops::Range<usize>| e[r].iter().sum::<i32>();
    let dc = match (left, top) {
        (true, true) => (sum(0..N) + sum(N + 1..2 * N + 1) + n) / (2 * n),
        (true, false) => (sum(0..N) + n / 2) / n,
        (false, true) => (sum(N + 1..2 * N + 1) + n / 2) / n,
        _ => 128,
    };
    for y in 0..N {
        for x in 0..N {
            dst[o + y * stride + x] = match mode {
                0 => e[N + 1 + x],
                1 => e[N - 1 - y],
                _ => dc,
            } as u8;
        }
    }
    Some(())
}

fn edges<const N: usize>(p: &[u8], stride: usize, o: usize, av: [bool; 4], e: &mut [i32]) {
    let [left, top, right, corner] = av;
    if left {
        for i in 0..N {
            e[N - 1 - i] = p[o + i * stride - 1] as i32;
        }
    }
    if corner {
        e[N] = p[o - stride - 1] as i32;
    }
    if top {
        for i in 0..N {
            e[N + 1 + i] = p[o - stride + i] as i32;
        }
        for i in N..2 * N {
            e[N + 1 + i] = if right { p[o - stride + i] as i32 } else { e[2 * N] };
        }
    }
}

pub fn intra4(p: &mut [u8], stride: usize, o: usize, mode: usize, av: [bool; 4]) -> Option<()> {
    let mut e = [128i32; 13];
    edges::<4>(p, stride, o, av, &mut e);
    small_block::<4>(p, stride, o, mode, &e, av)
}

pub fn intra8(p: &mut [u8], stride: usize, o: usize, mode: usize, av: [bool; 4]) -> Option<()> {
    let [left, top, _, corner] = av;
    let mut e = [128i32; 25];
    edges::<8>(p, stride, o, av, &mut e);
    // Smooth the edge pixels.
    let mut f = e;
    let f3 = |i: usize| (e[i - 1] + 2 * e[i] + e[i + 1] + 2) >> 2;
    if top {
        f[9] = if corner { f3(9) } else { (3 * e[9] + e[10] + 2) >> 2 };
        for i in 10..24 {
            f[i] = f3(i);
        }
        f[24] = (e[23] + 3 * e[24] + 2) >> 2;
    }
    if left {
        f[7] = if corner { f3(7) } else { (3 * e[7] + e[6] + 2) >> 2 };
        for i in 1..7 {
            f[i] = f3(i);
        }
        f[0] = (e[1] + 3 * e[0] + 2) >> 2;
    }
    if corner {
        f[8] = match (left, top) {
            (true, true) => f3(8),
            (true, false) => (3 * e[8] + e[7] + 2) >> 2,
            (false, true) => (3 * e[8] + e[9] + 2) >> 2,
            _ => e[8],
        };
    }
    small_block::<8>(p, stride, o, mode, &f, av)
}

/// Plane prediction for 16x16 luma and 8x8 chroma.
fn plane<const N: usize>(p: &mut [u8], stride: usize, o: usize) {
    let half = N / 2;
    let up = o - stride;
    let at = |i: usize| p[i] as i32;
    let (mut h, mut v) = (0, 0);
    for i in 1..=half {
        h += i as i32 * (at(up + half - 1 + i) - at(up + half - 1 - i));
        v += i as i32 * (at(o + (half - 1 + i) * stride - 1) - at(o + half * stride - 1 - (i + 1) * stride));
    }
    let (b, c) =
        if N == 16 { ((5 * h + 32) >> 6, (5 * v + 32) >> 6) } else { ((34 * h + 32) >> 6, (34 * v + 32) >> 6) };
    let a = 16 * (at(o + (N - 1) * stride - 1) + at(up + N - 1));
    let m = half as i32 - 1;
    for y in 0..N {
        for x in 0..N {
            p[o + y * stride + x] = clip((a + b * (x as i32 - m) + c * (y as i32 - m) + 16) >> 5);
        }
    }
}

fn vertical<const N: usize>(p: &mut [u8], stride: usize, o: usize) {
    for y in 0..N {
        p.copy_within(o - stride..o - stride + N, o + y * stride);
    }
}

fn horizontal<const N: usize>(p: &mut [u8], stride: usize, o: usize) {
    for y in 0..N {
        let s = o + y * stride;
        let v = p[s - 1];
        p[s..s + N].fill(v);
    }
}

pub fn intra16(p: &mut [u8], stride: usize, o: usize, mode: usize, left: bool, top: bool, corner: bool) -> Option<()> {
    match mode {
        0 if top => vertical::<16>(p, stride, o),
        1 if left => horizontal::<16>(p, stride, o),
        2 => {
            let l = || (0..16).map(|y| p[o + y * stride - 1] as u32).sum::<u32>();
            let t = || p[o - stride..o - stride + 16].iter().map(|&v| v as u32).sum::<u32>();
            let dc = match (left, top) {
                (true, true) => (l() + t() + 16) >> 5,
                (true, false) => (l() + 8) >> 4,
                (false, true) => (t() + 8) >> 4,
                _ => 128,
            } as u8;
            for y in 0..16 {
                p[o + y * stride..][..16].fill(dc);
            }
        }
        3 if left && top && corner => plane::<16>(p, stride, o),
        _ => return None,
    }
    Some(())
}

pub fn intra_chroma(
    p: &mut [u8],
    stride: usize,
    o: usize,
    mode: u8,
    left: bool,
    top: bool,
    corner: bool,
) -> Option<()> {
    match mode {
        0 => {
            let l = |y0: usize| (y0..y0 + 4).map(|y| p[o + y * stride - 1] as u32).sum::<u32>();
            let t = |x0: usize| p[o - stride + x0..][..4].iter().map(|&v| v as u32).sum::<u32>();
            let mut dc = [0u8; 4];
            for (i, d) in dc.iter_mut().enumerate() {
                let (x, y) = ((i & 1) * 4, (i >> 1) * 4);
                // Off-diagonal blocks prefer the edge they touch.
                let (use_l, use_t) = match i {
                    1 if top => (false, true),
                    2 if left => (true, false),
                    _ => (left, top),
                };
                *d = match (use_l, use_t) {
                    (true, true) => (l(y) + t(x) + 4) >> 3,
                    (true, false) => (l(y) + 2) >> 2,
                    (false, true) => (t(x) + 2) >> 2,
                    _ => 128,
                } as u8;
            }
            for y in 0..8 {
                for x in 0..2 {
                    p[o + y * stride + x * 4..][..4].fill(dc[y / 4 * 2 + x]);
                }
            }
        }
        1 if left => horizontal::<8>(p, stride, o),
        2 if top => vertical::<8>(p, stride, o),
        3 if left && top && corner => plane::<8>(p, stride, o),
        _ => return None,
    }
    Some(())
}

// ---------------------------------------------------------------- motion compensation

/// A predicted block; every plane uses a stride of 16.
pub struct Block {
    pub planes: [[u8; 256]; 3],
}

impl Block {
    pub fn new() -> Block {
        Block { planes: [[0; 256]; 3] }
    }
}

/// Copies a w x h window at (x, y) into `tmp`, repeating the picture's edge pixels.
fn padded(src: &[u8], stride: usize, x: i32, y: i32, w: usize, h: usize, tmp: &mut [u8; 21 * 24]) {
    let rows = (src.len() / stride) as i32;
    for j in 0..h {
        let row = &src[(y + j as i32).clamp(0, rows - 1) as usize * stride..][..stride];
        for i in 0..w {
            tmp[j * 24 + i] = row[(x + i as i32).clamp(0, stride as i32 - 1) as usize];
        }
    }
}

#[inline(always)]
fn tap(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32) -> i32 {
    a - 5 * b + 20 * c + 20 * d - 5 * e + f
}

/// Half-pixel filters. `o` is the block's full-pixel position in `s`.
#[inline(always)]
fn half_h<const N: usize>(s: &[u8], st: usize, o: usize, out: &mut [u8; 256]) {
    for y in 0..N {
        let r = &s[o + y * st - 2..][..N + 5];
        let d = &mut out[y * 16..][..N];
        for x in 0..N {
            let v = |i: usize| r[x + i] as i16;
            d[x] = ((v(0) - 5 * v(1) + 20 * v(2) + 20 * v(3) - 5 * v(4) + v(5) + 16) >> 5).clamp(0, 255) as u8;
        }
    }
}

#[inline(always)]
fn half_v<const N: usize>(s: &[u8], st: usize, o: usize, out: &mut [u8; 256]) {
    for y in 0..N {
        let r: [&[u8]; 6] = std::array::from_fn(|i| &s[o + (y + i) * st - 2 * st..][..N]);
        let d = &mut out[y * 16..][..N];
        for x in 0..N {
            let v = |i: usize| r[i][x] as i16;
            d[x] = ((v(0) - 5 * v(1) + 20 * v(2) + 20 * v(3) - 5 * v(4) + v(5) + 16) >> 5).clamp(0, 255) as u8;
        }
    }
}

#[inline(always)]
fn half_hv<const N: usize>(s: &[u8], st: usize, o: usize, out: &mut [u8; 256]) {
    let mut t = [[0i16; 16]; 21];
    for y in 0..N + 5 {
        let r = &s[o + y * st - 2 * st - 2..][..N + 5];
        for x in 0..N {
            let v = |i: usize| r[x + i] as i16;
            t[y][x] = v(0) - 5 * v(1) + 20 * v(2) + 20 * v(3) - 5 * v(4) + v(5);
        }
    }
    for y in 0..N {
        let d = &mut out[y * 16..][..N];
        for x in 0..N {
            let v = |i: usize| t[y + i][x] as i32;
            d[x] = clip((tap(v(0), v(1), v(2), v(3), v(4), v(5)) + 512) >> 10);
        }
    }
}

#[inline(always)]
fn blend<const N: usize>(out: &mut [u8; 256], s: &[u8], st: usize, o: usize) {
    for y in 0..N {
        let r = &s[o + y * st..][..N];
        for (d, &v) in out[y * 16..][..N].iter_mut().zip(r) {
            *d = ((*d as u16 + v as u16 + 1) >> 1) as u8;
        }
    }
}

fn luma<const N: usize>(s: &[u8], st: usize, o: usize, fx: usize, fy: usize, out: &mut [u8; 256]) {
    let mut t = [0u8; 256];
    match (fx, fy) {
        (0, 0) => {
            for y in 0..N {
                out[y * 16..][..N].copy_from_slice(&s[o + y * st..][..N]);
            }
        }
        (_, 0) => {
            half_h::<N>(s, st, o, out);
            if fx != 2 {
                blend::<N>(out, s, st, o + fx / 2);
            }
        }
        (0, _) => {
            half_v::<N>(s, st, o, out);
            if fy != 2 {
                blend::<N>(out, s, st, o + fy / 2 * st);
            }
        }
        (2, _) => {
            half_hv::<N>(s, st, o, out);
            if fy != 2 {
                half_h::<N>(s, st, o + fy / 2 * st, &mut t);
                blend::<N>(out, &t, 16, 0);
            }
        }
        (_, 2) => {
            half_hv::<N>(s, st, o, out);
            half_v::<N>(s, st, o + fx / 2, &mut t);
            blend::<N>(out, &t, 16, 0);
        }
        _ => {
            half_h::<N>(s, st, o + fy / 2 * st, out);
            half_v::<N>(s, st, o + fx / 2, &mut t);
            blend::<N>(out, &t, 16, 0);
        }
    }
}

fn chroma<const N: usize>(s: &[u8], st: usize, o: usize, fx: u16, fy: u16, out: &mut [u8; 256]) {
    let w = [(8 - fx) * (8 - fy), fx * (8 - fy), (8 - fx) * fy, fx * fy];
    for y in 0..N {
        let (a, b) = (&s[o + y * st..][..N + 1], &s[o + (y + 1) * st..][..N + 1]);
        let d = &mut out[y * 16..][..N];
        for x in 0..N {
            let v = w[0] * a[x] as u16 + w[1] * a[x + 1] as u16 + w[2] * b[x] as u16 + w[3] * b[x + 1] as u16;
            d[x] = ((v + 32) >> 6) as u8;
        }
    }
}

/// Predicts an n x n luma block at (px, py) and its chroma from a reference picture.
pub fn motion(pic: &Picture, px: usize, py: usize, n: usize, mv: Mv, out: &mut Block) {
    let mut tmp = [0u8; 21 * 24];
    let (w, h) = (pic.width as i32, pic.height as i32);
    let (x, y) = (px as i32 + (mv[0] as i32 >> 2), py as i32 + (mv[1] as i32 >> 2));
    let (fx, fy) = ((mv[0] & 3) as usize, (mv[1] & 3) as usize);
    let size = n as i32;
    let inside = x >= 2 && y >= 2 && x + size + 3 <= w && y + size + 3 <= h;
    let (s, st, o) = if inside {
        (&pic.planes[0][..], pic.width, y as usize * pic.width + x as usize)
    } else {
        padded(&pic.planes[0], pic.width, x - 2, y - 2, n + 5, n + 5, &mut tmp);
        (&tmp[..], 24, 2 * 24 + 2)
    };
    match n {
        16 => luma::<16>(s, st, o, fx, fy, &mut out.planes[0]),
        8 => luma::<8>(s, st, o, fx, fy, &mut out.planes[0]),
        _ => luma::<4>(s, st, o, fx, fy, &mut out.planes[0]),
    }
    let (cw, ch, cn) = (pic.width / 2, pic.height / 2, n / 2);
    let (x, y) = ((px / 2) as i32 + (mv[0] as i32 >> 3), (py / 2) as i32 + (mv[1] as i32 >> 3));
    let (fx, fy) = ((mv[0] & 7) as u16, (mv[1] & 7) as u16);
    let inside = x >= 0 && y >= 0 && x + (cn as i32) < cw as i32 && y + (cn as i32) < ch as i32;
    for p in 1..3 {
        let (s, st, o) = if inside {
            (&pic.planes[p][..], cw, y as usize * cw + x as usize)
        } else {
            padded(&pic.planes[p], cw, x, y, cn + 1, cn + 1, &mut tmp);
            (&tmp[..], 24, 0)
        };
        match cn {
            8 => chroma::<8>(s, st, o, fx, fy, &mut out.planes[p]),
            4 => chroma::<4>(s, st, o, fx, fy, &mut out.planes[p]),
            _ => chroma::<2>(s, st, o, fx, fy, &mut out.planes[p]),
        }
    }
}

pub fn put(dst: &mut [u8], stride: usize, o: usize, n: usize, a: &[u8; 256]) {
    for y in 0..n {
        dst[o + y * stride..][..n].copy_from_slice(&a[y * 16..][..n]);
    }
}

pub fn average(dst: &mut [u8], stride: usize, o: usize, n: usize, a: &[u8; 256], b: &[u8; 256]) {
    for y in 0..n {
        let (a, b) = (&a[y * 16..][..n], &b[y * 16..][..n]);
        for (d, (&p, &q)) in dst[o + y * stride..][..n].iter_mut().zip(a.iter().zip(b)) {
            *d = ((p as u16 + q as u16 + 1) >> 1) as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn weight(dst: &mut [u8], stride: usize, o: usize, n: usize, a: &[u8; 256], denom: u32, w: i32, off: i32) {
    let round = if denom > 0 { 1 << (denom - 1) } else { 0 };
    for y in 0..n {
        for (d, &p) in dst[o + y * stride..][..n].iter_mut().zip(&a[y * 16..][..n]) {
            *d = clip(((p as i32 * w + round) >> denom) + off);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn weight2(
    dst: &mut [u8],
    stride: usize,
    o: usize,
    n: usize,
    a: &[u8; 256],
    b: &[u8; 256],
    denom: u32,
    w: [i32; 2],
    off: i32,
) {
    for y in 0..n {
        let (a, b) = (&a[y * 16..][..n], &b[y * 16..][..n]);
        for (d, (&p, &q)) in dst[o + y * stride..][..n].iter_mut().zip(a.iter().zip(b)) {
            *d = clip(((p as i32 * w[0] + q as i32 * w[1] + (1 << denom)) >> (denom + 1)) + off);
        }
    }
}

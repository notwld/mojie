//! Slice data: macroblock parsing, motion vector prediction and reconstruction.

use super::bits::{cavlc_residual, cavlc_tables, BitReader, Cabac, CavlcTables, Coeffs};
use super::params::{Pps, SliceHeader, SliceKind, Sps};
use super::recon::{self, Block};
use super::tables::*;
use super::{Error, MbInfo, MbKind, Mv, Picture, Reference, Res, EMPTY_MB};

/// Motion vector cache: 4x4 blocks of this macroblock plus the row above and the
/// column to the left. Index = 9 + x + y * 8, for x in -1..=4 and y in -1..=3.
const ORIGIN: usize = 9;
/// Reference index meaning "block not available"; -1 means "available, but unused".
const NA: i8 = -2;

struct MvCache {
    mv: [Mv; 48],
    r: [i8; 48],
}

#[derive(Clone, Copy, PartialEq)]
enum Sub {
    Direct,
    /// Uses list 0 / list 1, partition width and height in 4x4 units.
    Part([bool; 2], usize, usize),
}

enum Entropy<'a> {
    Cavlc(BitReader<'a>, &'static CavlcTables),
    Cabac(Box<Cabac<'a>>),
}

struct SliceDecoder<'a> {
    h: &'a SliceHeader,
    sps: &'a Sps,
    pps: &'a Pps,
    pic: &'a mut Picture,
    mbs: &'a mut [MbInfo],
    lists: [Vec<Reference>; 2],
    slice: i32,
    e: Entropy<'a>,
    /// Current macroblock: address, column, row and its data.
    addr: usize,
    x: usize,
    y: usize,
    mb: MbInfo,
    /// Neighbours in the same slice: left, top, top right, top left.
    n: [Option<usize>; 4],
    qp: i32,
    last_dqp: bool,
    cache: [MvCache; 2],
    /// Scratch space for motion compensation from list 0 and list 1.
    pred: Box<[Block; 2]>,
    /// Dequantised coefficients: 16 blocks of 4x4 (or 4 of 8x8), then Cb and Cr.
    luma: Box<[i32; 256]>,
    chroma: Box<[[i32; 64]; 2]>,
    coeffs: Coeffs,
    /// Implicit bi-prediction weights for list 0: [ref0][ref1].
    implicit: Vec<Vec<i32>>,
    /// Temporal direct: per list 0 reference, the distance scale factor.
    scale: Vec<Option<i32>>,
}

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;

pub fn decode(
    mut r: BitReader,
    h: &SliceHeader,
    pic: &mut Picture,
    mbs: &mut [MbInfo],
    lists: [Vec<Reference>; 2],
    slice: i32,
) -> Res<()> {
    let e = if h.pps.cabac {
        r.align();
        Entropy::Cabac(Box::new(Cabac::new(r.data, r.pos / 8, h.cabac_init, h.qp)))
    } else {
        Entropy::Cavlc(BitReader { data: r.data, pos: r.pos }, cavlc_tables())
    };
    let empty = || MvCache { mv: [[0; 2]; 48], r: [NA; 48] };
    let mut d = SliceDecoder {
        h,
        sps: &h.sps,
        pps: &h.pps,
        pic,
        mbs,
        lists,
        slice,
        e,
        addr: h.first_mb,
        x: 0,
        y: 0,
        mb: EMPTY_MB,
        n: [None; 4],
        qp: h.qp,
        last_dqp: false,
        cache: [empty(), empty()],
        pred: Box::new([Block::new(), Block::new()]),
        luma: Box::new([0; 256]),
        chroma: Box::new([[0; 64]; 2]),
        coeffs: Coeffs::new(),
        implicit: vec![],
        scale: vec![],
    };
    if h.kind == SliceKind::B {
        d.distances();
    }
    d.run()
}

/// DistScaleFactor for temporal scaling, None where the spec uses defaults.
fn dist_scale(cur: i32, r0: &Reference, r1: &Reference) -> Option<i32> {
    let td = r1.pic.poc.saturating_sub(r0.pic.poc).clamp(-128, 127);
    if td == 0 || r0.long_term.is_some() {
        return None;
    }
    let tb = cur.saturating_sub(r0.pic.poc).clamp(-128, 127);
    let tx = (16384 + (td / 2).abs()) / td;
    Some(((tb * tx + 32) >> 6).clamp(-1024, 1023))
}

impl SliceDecoder<'_> {
    fn distances(&mut self) {
        let poc = self.pic.poc;
        self.scale = self.lists[0].iter().map(|r| dist_scale(poc, r, &self.lists[1][0])).collect();
        self.implicit = self.lists[0]
            .iter()
            .map(|r0| {
                let weight = |r1: &Reference| match dist_scale(poc, r0, r1) {
                    Some(s) if r1.long_term.is_none() && (-64..=128).contains(&(s >> 2)) => 64 - (s >> 2),
                    _ => 32,
                };
                self.lists[1].iter().map(weight).collect()
            })
            .collect();
    }

    fn run(&mut self) -> Res<()> {
        let inter = self.h.kind != SliceKind::I;
        let mut skip_run = None;
        loop {
            self.start_mb()?;
            let mut skipped = false;
            if inter {
                skipped = match &mut self.e {
                    Entropy::Cavlc(r, _) => {
                        let run = match skip_run {
                            Some(n) => n,
                            None => r.ue()?,
                        };
                        // After a run, one coded macroblock follows (or the slice ends).
                        skip_run = if run > 0 { Some(run - 1) } else { None };
                        run > 0
                    }
                    Entropy::Cabac(c) => {
                        let base = if self.h.kind == SliceKind::P { 11 } else { 24 };
                        let coded = |n: Option<usize>| n.is_some_and(|i| !self.mbs[i].skip) as usize;
                        c.bin(base + coded(self.n[A]) + coded(self.n[B]))
                    }
                };
            }
            if skipped {
                self.skip_mb()?;
            } else {
                self.macroblock()?;
            }
            self.mbs[self.addr] = self.mb.clone();
            let more = match &mut self.e {
                Entropy::Cavlc(r, _) => {
                    if r.overrun() {
                        return Err(Error::Corrupt("slice ended early"));
                    }
                    matches!(skip_run, Some(n) if n > 0) || r.more_data()
                }
                Entropy::Cabac(c) => {
                    if c.overrun() {
                        return Err(Error::Corrupt("slice ended early"));
                    }
                    !c.terminate()
                }
            };
            if !more {
                return Ok(());
            }
            self.addr += 1;
        }
    }

    fn start_mb(&mut self) -> Res<()> {
        let w = self.sps.mb_width;
        if self.addr >= self.mbs.len() {
            return Err(Error::Corrupt("too many macroblocks"));
        }
        let (a, x) = (self.addr, self.addr % w);
        self.x = x;
        self.y = a / w;
        let get = |ok: bool, back: usize| (ok && a >= back && self.mbs[a - back].slice == self.slice).then(|| a - back);
        self.n = [get(x > 0, 1), get(true, w), get(x + 1 < w, w.wrapping_sub(1)), get(x > 0, w + 1)];
        self.mb = MbInfo { slice: self.slice, qp: self.qp as u8, ..EMPTY_MB };
        Ok(())
    }

    fn nb(&self, i: usize) -> Option<&MbInfo> {
        self.n[i].map(|a| &self.mbs[a])
    }

    // ------------------------------------------------------------ syntax

    fn skip_mb(&mut self) -> Res<()> {
        self.mb.skip = true;
        self.last_dqp = false;
        self.load_motion();
        if self.h.kind == SliceKind::B {
            self.mb.direct = true;
            let fine = self.direct([true; 4]);
            self.store_motion();
            self.predict_inter([if fine { 1 } else { 2 }; 4]);
        } else {
            let c = &self.cache[0];
            let zero = |i: usize| c.r[i] == NA || (c.r[i] == 0 && c.mv[i] == [0, 0]);
            let mv = if zero(ORIGIN - 1) || zero(ORIGIN - 8) { [0, 0] } else { self.predict_mv(0, 0, 0, 4, 0) };
            self.fill(0, 0, 0, 4, 4, 0, mv);
            self.fill(1, 0, 0, 4, 4, -1, [0, 0]);
            self.store_motion();
            self.predict_inter([4; 4]);
        }
        Ok(())
    }

    fn macroblock(&mut self) -> Res<()> {
        let kind = self.h.kind;
        let mb_type = match &mut self.e {
            Entropy::Cavlc(r, _) => r.ue()?,
            Entropy::Cabac(_) => self.cabac_mb_type(),
        };
        let intra_from = match kind {
            SliceKind::I => 0,
            SliceKind::P => 5,
            SliceKind::B => 23,
        };
        if mb_type >= intra_from {
            self.intra_mb(mb_type - intra_from)
        } else {
            self.inter_mb(mb_type)
        }
    }

    fn cabac_mb_type(&mut self) -> u32 {
        let (a, b) = (self.nb(A).cloned(), self.nb(B).cloned());
        let Entropy::Cabac(c) = &mut self.e else { unreachable!() };
        fn intra(c: &mut Cabac, base: usize, first: usize, i_slice: bool) -> u32 {
            if !c.bin(first) {
                return 0;
            }
            if c.terminate() {
                return 25;
            }
            let s = i_slice as usize;
            let mut t = 1 + 12 * c.bin(base + 1) as u32;
            if c.bin(base + 2) {
                t += 4 + 4 * c.bin(base + 2 + s) as u32;
            }
            t += 2 * c.bin(base + 3 + s) as u32;
            t + c.bin(base + 3 + 2 * s) as u32
        }
        match self.h.kind {
            SliceKind::I => {
                let f = |m: &Option<MbInfo>| {
                    m.as_ref().is_some_and(|m| !matches!(m.kind, MbKind::I4x4 | MbKind::I8x8)) as usize
                };
                intra(c, 5, 3 + f(&a) + f(&b), true)
            }
            SliceKind::P => {
                if c.bin(14) {
                    5 + intra(c, 17, 17, false)
                } else if !c.bin(15) {
                    3 * c.bin(16) as u32
                } else {
                    2 - c.bin(17) as u32
                }
            }
            SliceKind::B => {
                let f = |m: &Option<MbInfo>| m.as_ref().is_some_and(|m| !m.direct) as usize;
                if !c.bin(27 + f(&a) + f(&b)) {
                    return 0;
                }
                if !c.bin(30) {
                    return 1 + c.bin(32) as u32;
                }
                let mut v = c.bin(31) as u32;
                for _ in 0..3 {
                    v = v << 1 | c.bin(32) as u32;
                }
                match v {
                    0..=7 => v + 3,
                    13 => 23 + intra(c, 32, 32, false),
                    14 => 11,
                    15 => 22,
                    _ => (v << 1 | c.bin(32) as u32) - 4,
                }
            }
        }
    }

    fn intra_mb(&mut self, t: u32) -> Res<()> {
        if self.h.kind != SliceKind::I {
            for l in 0..2 {
                self.cache[l].r = [NA; 48];
                self.fill(l, 0, 0, 4, 4, -1, [0, 0]);
            }
        } else {
            self.cache[0].r = [-1; 48];
            self.cache[1].r = [-1; 48];
        }
        self.store_motion();
        if t == 25 {
            return self.pcm();
        }
        if t > 25 {
            return Err(Error::Corrupt("bad macroblock type"));
        }
        if t == 0 {
            self.mb.kind = MbKind::I4x4;
            if self.pps.transform8 && self.transform_flag() {
                self.mb.kind = MbKind::I8x8;
                self.mb.transform8 = true;
            }
            self.intra_modes()?;
        } else {
            self.mb.kind = MbKind::I16x16;
        }
        self.mb.chroma_mode = match &mut self.e {
            Entropy::Cavlc(r, _) => r.ue()?.min(4) as u8,
            Entropy::Cabac(c) => {
                let f = |n: Option<usize>| n.is_some_and(|i| self.mbs[i].chroma_mode != 0) as usize;
                if !c.bin(64 + f(self.n[A]) + f(self.n[B])) {
                    0
                } else if !c.bin(67) {
                    1
                } else {
                    2 + c.bin(67) as u8
                }
            }
        };
        if self.mb.chroma_mode > 3 {
            return Err(Error::Corrupt("bad chroma mode"));
        }
        if t == 0 {
            self.read_cbp()?;
        } else {
            let t = t - 1;
            self.mb.cbp = ((t / 4 % 3) << 4) as u8 | if t >= 12 { 15 } else { 0 };
        }
        if self.mb.cbp != 0 || t != 0 {
            self.residual()?;
        } else {
            self.last_dqp = false;
        }
        self.reconstruct_intra((t.wrapping_sub(1) & 3) as usize)
    }

    fn pcm(&mut self) -> Res<()> {
        self.mb.kind = MbKind::Pcm;
        self.mb.qp = 0;
        self.mb.cbp = 0x2f;
        self.mb.cbf_dc = 7;
        self.mb.nnz = [16; 24];
        self.last_dqp = false;
        let (data, start) = match &mut self.e {
            Entropy::Cavlc(r, _) => {
                r.align();
                let s = r.pos / 8;
                r.pos += 384 * 8;
                (r.data, s)
            }
            Entropy::Cabac(c) => {
                let s = c.pcm_start();
                c.restart(s + 384);
                (c.data(), s)
            }
        };
        let raw = data.get(start..start + 384).ok_or(Error::Corrupt("slice ended early"))?;
        let w = self.pic.width;
        for y in 0..16 {
            let o = (self.y * 16 + y) * w + self.x * 16;
            self.pic.planes[0][o..o + 16].copy_from_slice(&raw[y * 16..][..16]);
        }
        for c in 0..2 {
            for y in 0..8 {
                let o = (self.y * 8 + y) * (w / 2) + self.x * 8;
                self.pic.planes[1 + c][o..o + 8].copy_from_slice(&raw[256 + c * 64 + y * 8..][..8]);
            }
        }
        Ok(())
    }

    fn transform_flag(&mut self) -> bool {
        let f = |n: Option<usize>| n.is_some_and(|i| self.mbs[i].transform8) as usize;
        let ctx = 399 + f(self.n[A]) + f(self.n[B]);
        match &mut self.e {
            Entropy::Cavlc(r, _) => r.flag(),
            Entropy::Cabac(c) => c.bin(ctx),
        }
    }

    fn intra_modes(&mut self) -> Res<()> {
        let step = if self.mb.transform8 { 4 } else { 1 };
        for blk in (0..16).step_by(step) {
            let (x, y) = (BLK_X[blk], BLK_Y[blk]);
            // Neighbour mode: 2 (DC) unless Intra4x4/8x8; -1 if not available.
            let mode = |inside: bool, n: Option<usize>, own: usize, other: usize| -> i8 {
                if inside {
                    return self.mb.intra_modes[own];
                }
                match n.map(|i| &self.mbs[i]) {
                    None => -1,
                    Some(m) if m.kind == MbKind::Inter && self.pps.constrained_intra => -1,
                    Some(m) => m.intra_modes[other],
                }
            };
            let a = mode(x > 0, self.n[A], (y * 4 + x).wrapping_sub(1), y * 4 + 3);
            let b = mode(y > 0, self.n[B], (y * 4 + x).wrapping_sub(4), 12 + x);
            let pred = if a < 0 || b < 0 { 2 } else { a.min(b) };
            let rem = match &mut self.e {
                Entropy::Cavlc(r, _) => (!r.flag()).then(|| r.bits(3) as i8),
                Entropy::Cabac(c) => {
                    (!c.bin(68)).then(|| c.bin(69) as i8 | (c.bin(69) as i8) << 1 | (c.bin(69) as i8) << 2)
                }
            };
            let m = match rem {
                None => pred,
                Some(r) => r + (r >= pred) as i8,
            };
            let size = if step == 4 { 2 } else { 1 };
            for j in y..y + size {
                for i in x..x + size {
                    self.mb.intra_modes[j * 4 + i] = m;
                }
            }
        }
        Ok(())
    }

    fn read_cbp(&mut self) -> Res<()> {
        let intra = self.mb.kind != MbKind::Inter;
        let (a, b) = (self.nb(A).map(|m| m.cbp), self.nb(B).map(|m| m.cbp));
        self.mb.cbp = match &mut self.e {
            Entropy::Cavlc(r, _) => {
                let v = r.ue()? as usize;
                *(if intra { &CBP_INTRA } else { &CBP_INTER }).get(v).ok_or(Error::Corrupt("bad block pattern"))?
            }
            Entropy::Cabac(c) => {
                let mut cbp = 0u8;
                for i in 0..4 {
                    let zero = |n: Option<u8>, bit: u8| n.is_some_and(|v| v >> bit & 1 == 0) as usize;
                    let ca = if i & 1 == 1 { zero(Some(cbp), i - 1) } else { zero(a, i + 1) };
                    let cb = if i & 2 == 2 { zero(Some(cbp), i - 2) } else { zero(b, i + 2) };
                    cbp |= (c.bin(73 + ca + 2 * cb) as u8) << i;
                }
                let (ca, cb) = (a.unwrap_or(0) >> 4, b.unwrap_or(0) >> 4);
                if c.bin(77 + (ca != 0) as usize + 2 * (cb != 0) as usize) {
                    cbp |= 16 << c.bin(81 + (ca == 2) as usize + 2 * (cb == 2) as usize) as u8;
                }
                cbp
            }
        };
        Ok(())
    }

    // ------------------------------------------------------------ residual

    /// Reads one block into `self.coeffs`. `cat` is the CABAC block category,
    /// `idx` the index into `nnz` (or the plane for DC blocks). False if empty.
    fn block(&mut self, cat: usize, idx: usize, max: usize) -> Res<bool> {
        let dc = cat == 0 || cat == 3;
        // Position of the neighbours in their nnz arrays.
        let (stride, base) = if idx < 16 { (4, 0) } else { (2, 16 + (idx.max(16) - 16) / 4 * 4) };
        let (x, y) = ((idx - base) % stride, (idx - base) / stride);
        let nnz_a = if x > 0 { Some(self.mb.nnz[idx - 1]) } else { self.nb(A).map(|m| m.nnz[idx + stride - 1]) };
        let nnz_b = if y > 0 {
            Some(self.mb.nnz[idx - stride])
        } else {
            let rows = if stride == 4 { 3 } else { 1 };
            self.nb(B).map(|m| m.nnz[idx + rows * stride])
        };
        let intra = self.mb.kind != MbKind::Inter;
        self.coeffs.n = 0;
        match &mut self.e {
            Entropy::Cavlc(r, t) => {
                let nc = match (nnz_a, nnz_b) {
                    _ if cat == 3 => -1,
                    (Some(a), Some(b)) => (a as i32 + b as i32 + 1) >> 1,
                    (Some(n), None) | (None, Some(n)) => n as i32,
                    _ => 0,
                };
                cavlc_residual(r, t, nc, max, &mut self.coeffs)?;
            }
            Entropy::Cabac(c) => {
                if cat != 5 {
                    let bit = |n: Option<bool>| n.unwrap_or(intra) as usize;
                    let (a, b) = if dc {
                        let f = |n: Option<usize>| n.map(|i| self.mbs[i].cbf_dc >> idx & 1 != 0);
                        (f(self.n[A]), f(self.n[B]))
                    } else {
                        (nnz_a.map(|v| v != 0), nnz_b.map(|v| v != 0))
                    };
                    if !c.bin(85 + cat * 4 + bit(a) + 2 * bit(b)) {
                        return Ok(false);
                    }
                }
                c.residual(cat, max, &mut self.coeffs);
            }
        }
        let n = self.coeffs.n;
        if dc {
            self.mb.cbf_dc |= ((n > 0) as u8) << idx;
        } else {
            self.mb.nnz[idx] = n as u8;
        }
        Ok(n > 0)
    }

    fn residual(&mut self) -> Res<()> {
        // mb_qp_delta
        let last = self.last_dqp as usize;
        let dqp = match &mut self.e {
            Entropy::Cavlc(r, _) => r.se()?,
            Entropy::Cabac(c) => {
                let mut v = 0;
                let mut ctx = 60 + last;
                while v < 104 && c.bin(ctx) {
                    ctx = if v == 0 { 62 } else { 63 };
                    v += 1;
                }
                if v & 1 == 1 {
                    (v + 1) / 2
                } else {
                    -(v / 2)
                }
            }
        };
        if dqp.abs() > 26 {
            return Err(Error::Corrupt("bad QP"));
        }
        self.last_dqp = dqp != 0;
        self.qp = (self.qp + dqp + 52) % 52;
        self.mb.qp = self.qp as u8;

        let pps = self.pps;
        let inter = (self.mb.kind == MbKind::Inter) as usize;
        let (per, rem) = (self.qp / 6, (self.qp % 6) as usize);
        let cbp = self.mb.cbp;
        let i16 = self.mb.kind == MbKind::I16x16;
        let scale = &pps.scale4[inter * 3][rem];
        let dequant4 = |v: i32, s: i32, per: i32| {
            if per >= 4 {
                (v * s) << (per - 4)
            } else {
                (v * s + (8 >> per)) >> (4 - per)
            }
        };
        if i16 && self.block(0, 0, 16)? {
            let mut dc = [0i32; 16];
            for k in 0..self.coeffs.n {
                dc[ZIGZAG4[self.coeffs.pos[k] as usize] as usize] = self.coeffs.level[k];
            }
            recon::hadamard4(&mut dc);
            for blk in 0..16 {
                let v = dc[BLK_Y[blk] * 4 + BLK_X[blk]] * scale[0];
                self.luma[blk * 16] = if per >= 6 { v << (per - 6) } else { (v + (32 >> per)) >> (6 - per) };
            }
        }
        for b8 in 0..4 {
            if cbp >> b8 & 1 == 0 {
                continue;
            }
            if self.mb.transform8 {
                let s8 = &pps.scale8[inter][rem];
                let cabac = matches!(self.e, Entropy::Cabac(_));
                let parts = if cabac { 1 } else { 4 };
                for i in 0..parts {
                    let blk = b8 * 4 + i;
                    let idx = BLK_Y[blk] * 4 + BLK_X[blk];
                    let any = if cabac { self.block(5, idx, 64)? } else { self.block(2, idx, 16)? };
                    if any {
                        for k in 0..self.coeffs.n {
                            let p = self.coeffs.pos[k] as usize;
                            let pos = ZIGZAG8[if cabac { p } else { p * 4 + i }] as usize;
                            let v = self.coeffs.level[k] * s8[pos];
                            self.luma[b8 * 64 + pos] =
                                if per >= 6 { v << (per - 6) } else { (v + (32 >> per)) >> (6 - per) };
                        }
                    }
                }
                if cabac {
                    let idx = BLK_Y[b8 * 4] * 4 + BLK_X[b8 * 4];
                    let n = self.mb.nnz[idx].min(16);
                    for i in [0, 1, 4, 5] {
                        self.mb.nnz[idx + i] = n;
                    }
                }
                continue;
            }
            for blk in b8 * 4..b8 * 4 + 4 {
                let idx = BLK_Y[blk] * 4 + BLK_X[blk];
                let (cat, max) = if i16 { (1, 15) } else { (2, 16) };
                if self.block(cat, idx, max)? {
                    for k in 0..self.coeffs.n {
                        let pos = ZIGZAG4[self.coeffs.pos[k] as usize + i16 as usize] as usize;
                        self.luma[blk * 16 + pos] = dequant4(self.coeffs.level[k], scale[pos], per);
                    }
                }
            }
        }
        if cbp >> 4 != 0 {
            for c in 0..2 {
                let qpc = chroma_qp(self.qp, pps.chroma_offset[c]);
                let s = &pps.scale4[inter * 3 + 1 + c][(qpc % 6) as usize];
                // DC blocks of both planes come first, so AC is read in a second pass.
                if self.block(3, 1 + c, 4)? {
                    let mut d = [0i32; 4];
                    for k in 0..self.coeffs.n {
                        d[self.coeffs.pos[k] as usize] = self.coeffs.level[k];
                    }
                    let (p, q, r, t) = (d[0] + d[1], d[0] - d[1], d[2] + d[3], d[2] - d[3]);
                    for (i, v) in [p + r, q + t, p - r, q - t].into_iter().enumerate() {
                        self.chroma[c][i * 16] = ((v * s[0]) << (qpc / 6)) >> 5;
                    }
                }
            }
        }
        if cbp >> 4 == 2 {
            for c in 0..2 {
                let qpc = chroma_qp(self.qp, pps.chroma_offset[c]);
                let s = &pps.scale4[inter * 3 + 1 + c][(qpc % 6) as usize];
                for i in 0..4 {
                    if self.block(4, 16 + c * 4 + i, 15)? {
                        for k in 0..self.coeffs.n {
                            let pos = ZIGZAG4[self.coeffs.pos[k] as usize + 1] as usize;
                            self.chroma[c][i * 16 + pos] = dequant4(self.coeffs.level[k], s[pos], qpc / 6);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ reconstruction

    fn usable(&self, i: usize) -> bool {
        self.nb(i).is_some_and(|m| m.kind != MbKind::Inter || !self.pps.constrained_intra)
    }

    fn reconstruct_intra(&mut self, mode16: usize) -> Res<()> {
        let w = self.pic.width;
        let origin = self.y * 16 * w + self.x * 16;
        let [a, b, c, d] = [A, B, C, D].map(|i| self.usable(i));
        let bad = Error::Corrupt("bad intra prediction");
        match self.mb.kind {
            MbKind::I16x16 => {
                recon::intra16(&mut self.pic.planes[0], w, origin, mode16, a, b, d).ok_or(bad.clone())?;
                self.add_luma(true);
            }
            MbKind::I8x8 => {
                for b8 in 0..4 {
                    let (x, y) = (b8 & 1, b8 >> 1);
                    let av = [
                        x > 0 || a,
                        y > 0 || b,
                        match b8 {
                            0 => b,
                            1 => c,
                            2 => true,
                            _ => false,
                        },
                        match b8 {
                            0 => d,
                            1 => b,
                            2 => a,
                            _ => true,
                        },
                    ];
                    let o = origin + y * 8 * w + x * 8;
                    let mode = self.mb.intra_modes[y * 8 + x * 2] as usize;
                    recon::intra8(&mut self.pic.planes[0], w, o, mode, av).ok_or(bad.clone())?;
                    if self.mb.cbp >> b8 & 1 != 0 {
                        recon::idct8(
                            &mut self.pic.planes[0],
                            w,
                            o,
                            (&mut self.luma[b8 * 64..b8 * 64 + 64]).try_into().unwrap(),
                        );
                    }
                }
            }
            _ => {
                for blk in 0..16 {
                    let (x, y) = (BLK_X[blk], BLK_Y[blk]);
                    let tr = match (x, y) {
                        (3, 0) => c,
                        (_, 0) => b,
                        (3, _) => false,
                        _ => !matches!(blk, 3 | 11 | 7 | 13 | 15 | 5),
                    };
                    let tl = match (x, y) {
                        (0, 0) => d,
                        (_, 0) => b,
                        (0, _) => a,
                        _ => true,
                    };
                    let o = origin + y * 4 * w + x * 4;
                    let mode = self.mb.intra_modes[y * 4 + x] as usize;
                    recon::intra4(&mut self.pic.planes[0], w, o, mode, [x > 0 || a, y > 0 || b, tr, tl])
                        .ok_or(bad.clone())?;
                    if self.mb.nnz[y * 4 + x] != 0 {
                        recon::idct4(
                            &mut self.pic.planes[0],
                            w,
                            o,
                            (&mut self.luma[blk * 16..blk * 16 + 16]).try_into().unwrap(),
                        );
                    }
                }
            }
        }
        let cw = w / 2;
        let co = self.y * 8 * cw + self.x * 8;
        for p in 1..3 {
            recon::intra_chroma(&mut self.pic.planes[p], cw, co, self.mb.chroma_mode, a, b, d).ok_or(bad.clone())?;
        }
        self.add_chroma();
        Ok(())
    }

    fn add_luma(&mut self, with_dc: bool) {
        let w = self.pic.width;
        let origin = self.y * 16 * w + self.x * 16;
        let plane = &mut self.pic.planes[0];
        if self.mb.transform8 {
            for b8 in (0..4).filter(|b| self.mb.cbp >> b & 1 != 0) {
                let o = origin + (b8 >> 1) * 8 * w + (b8 & 1) * 8;
                recon::idct8(plane, w, o, (&mut self.luma[b8 * 64..b8 * 64 + 64]).try_into().unwrap());
            }
            return;
        }
        if self.mb.cbp & 15 == 0 && !with_dc {
            return;
        }
        for blk in 0..16 {
            let (x, y) = (BLK_X[blk], BLK_Y[blk]);
            if self.mb.nnz[y * 4 + x] != 0 || (with_dc && self.luma[blk * 16] != 0) {
                let o = origin + y * 4 * w + x * 4;
                recon::idct4(plane, w, o, (&mut self.luma[blk * 16..blk * 16 + 16]).try_into().unwrap());
            }
        }
    }

    fn add_chroma(&mut self) {
        if self.mb.cbp >> 4 == 0 {
            return;
        }
        let w = self.pic.width / 2;
        let origin = self.y * 8 * w + self.x * 8;
        for c in 0..2 {
            for i in 0..4 {
                if self.mb.nnz[16 + c * 4 + i] != 0 || self.chroma[c][i * 16] != 0 {
                    let o = origin + (i >> 1) * 4 * w + (i & 1) * 4;
                    let block = (&mut self.chroma[c][i * 16..i * 16 + 16]).try_into().unwrap();
                    recon::idct4(&mut self.pic.planes[1 + c], w, o, block);
                }
            }
        }
    }

    // ------------------------------------------------------------ inter

    fn inter_mb(&mut self, t: u32) -> Res<()> {
        let b_slice = self.h.kind == SliceKind::B;
        self.load_motion();
        // Smallest block size per quarter, for motion compensation.
        let mut size = [4usize; 4];
        let mut allow8 = true;
        if b_slice && t == 0 {
            self.mb.direct = true;
            let fine = self.direct([true; 4]);
            size = [if fine { 1 } else { 2 }; 4];
            allow8 = self.sps.direct_8x8;
        } else if (b_slice && t == 22) || (!b_slice && t >= 3) {
            let mut subs = [Sub::Direct; 4];
            for s in &mut subs {
                *s = self.sub_type(b_slice)?;
            }
            let direct = subs.map(|s| s == Sub::Direct);
            // Direct blocks are derived from the neighbours of the whole macroblock.
            let mut derived = None;
            if direct.contains(&true) {
                let fine = self.direct(direct);
                derived = Some([0, 1].map(|l| (self.cache[l].mv, self.cache[l].r)));
                self.load_motion();
                for i in (0..4).filter(|&i| direct[i]) {
                    size[i] = if fine { 1 } else { 2 };
                }
                allow8 = self.sps.direct_8x8;
            }
            let mut refs = [[-1i8; 4]; 2];
            let p8x8_ref0 = !b_slice && t == 4;
            for l in 0..2 {
                for i in 0..4 {
                    if let Sub::Part(uses, ..) = subs[i] {
                        if uses[l] {
                            refs[l][i] = if p8x8_ref0 { 0 } else { self.read_ref(l, (i & 1) * 2, i & 2)? };
                            self.mb.ref_gt0[l] |= ((refs[l][i] > 0) as u8) << i;
                        }
                    }
                }
            }
            for l in 0..2 {
                for i in 0..4 {
                    let (bx, by) = ((i & 1) * 2, i & 2);
                    match subs[i] {
                        Sub::Direct => {
                            let (mv, r) = &derived.as_ref().unwrap()[l];
                            for p in [0, 1, 8, 9] {
                                let p = ORIGIN + bx + by * 8 + p;
                                self.cache[l].mv[p] = mv[p];
                                self.cache[l].r[p] = r[p];
                            }
                        }
                        Sub::Part(uses, w, h) => {
                            if (w, h) != (2, 2) {
                                allow8 = false;
                                size[i] = 1;
                            } else {
                                size[i] = 2;
                            }
                            if !uses[l] {
                                self.fill(l, bx, by, 2, 2, -1, [0, 0]);
                                continue;
                            }
                            for y in (0..2).step_by(h) {
                                for x in (0..2).step_by(w) {
                                    let pred = self.predict_mv(l, bx + x, by + y, w, refs[l][i]);
                                    let mv = self.read_mv(l, bx + x, by + y, w, h, pred)?;
                                    self.fill(l, bx + x, by + y, w, h, refs[l][i], mv);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            // 16x16, 16x8 or 8x16. `uses[part]` = lists used by each partition.
            const L0: [bool; 2] = [true, false];
            const L1: [bool; 2] = [false, true];
            const BI: [bool; 2] = [true, true];
            const PAIRS: [[[bool; 2]; 2]; 9] =
                [[L0, L0], [L1, L1], [L0, L1], [L1, L0], [L0, BI], [L1, BI], [BI, L0], [BI, L1], [BI, BI]];
            let (w, h, uses) = match (b_slice, t) {
                (false, 0) => (4, 4, [L0; 2]),
                (false, 1) => (4, 2, [L0; 2]),
                (false, _) => (2, 4, [L0; 2]),
                (true, 1) => (4, 4, [L0; 2]),
                (true, 2) => (4, 4, [L1; 2]),
                (true, 3) => (4, 4, [BI; 2]),
                (true, _) => {
                    let u = PAIRS[(t as usize - 4) / 2];
                    if t & 1 == 0 {
                        (4, 2, u)
                    } else {
                        (2, 4, u)
                    }
                }
            };
            let parts: &[(usize, usize)] = match (w, h) {
                (4, 4) => &[(0, 0)],
                (4, 2) => &[(0, 0), (0, 2)],
                _ => &[(0, 0), (2, 0)],
            };
            let mut refs = [[-1i8; 2]; 2];
            for l in 0..2 {
                for (i, &(x, y)) in parts.iter().enumerate() {
                    if uses[i][l] {
                        let r = self.read_ref(l, x, y)?;
                        refs[l][i] = r;
                        if r > 0 {
                            for q in 0..4 {
                                let (qx, qy) = ((q & 1) * 2, q & 2);
                                if (x..x + w).contains(&qx) && (y..y + h).contains(&qy) {
                                    self.mb.ref_gt0[l] |= 1 << q;
                                }
                            }
                        }
                    }
                }
            }
            for l in 0..2 {
                for (i, &(x, y)) in parts.iter().enumerate() {
                    let r = refs[l][i];
                    if r < 0 {
                        self.fill(l, x, y, w, h, -1, [0, 0]);
                        continue;
                    }
                    let c = &self.cache[l];
                    let p = ORIGIN + x + y * 8;
                    // Partitions first look at one preferred neighbour.
                    let hint = match (w, h, i) {
                        (4, 2, 0) => Some(p - 8),
                        (4, 2, _) => Some(p - 1),
                        (2, 4, 0) => Some(p - 1),
                        (2, 4, _) => Some(if c.r[p - 8 + 2] != NA { p - 8 + 2 } else { p - 8 - 1 }),
                        _ => None,
                    };
                    let pred = match hint {
                        Some(n) if c.r[n] == r => c.mv[n],
                        _ => self.predict_mv(l, x, y, w, r),
                    };
                    let mv = self.read_mv(l, x, y, w, h, pred)?;
                    self.fill(l, x, y, w, h, r, mv);
                }
            }
            if (w, h) != (4, 4) {
                size = [2; 4];
            }
        }
        self.store_motion();
        self.read_cbp()?;
        if self.mb.cbp & 15 != 0 && self.pps.transform8 && allow8 {
            self.mb.transform8 = self.transform_flag();
        }
        if self.mb.cbp != 0 {
            self.residual()?;
        } else {
            self.last_dqp = false;
        }
        self.predict_inter(size);
        self.add_luma(false);
        self.add_chroma();
        Ok(())
    }

    fn sub_type(&mut self, b_slice: bool) -> Res<Sub> {
        let t = match &mut self.e {
            Entropy::Cavlc(r, _) => r.ue()?,
            Entropy::Cabac(c) if !b_slice => {
                if c.bin(21) {
                    0
                } else if !c.bin(22) {
                    1
                } else {
                    3 - c.bin(23) as u32
                }
            }
            Entropy::Cabac(c) => {
                if !c.bin(36) {
                    0
                } else if !c.bin(37) {
                    1 + c.bin(39) as u32
                } else {
                    let mut t = 3;
                    let mut done = false;
                    if c.bin(38) {
                        if c.bin(39) {
                            t = 11 + c.bin(39) as u32;
                            done = true;
                        } else {
                            t = 7;
                        }
                    }
                    if !done {
                        t += 2 * c.bin(39) as u32;
                        t += c.bin(39) as u32;
                    }
                    t
                }
            }
        };
        const L0: [bool; 2] = [true, false];
        const L1: [bool; 2] = [false, true];
        const BI: [bool; 2] = [true, true];
        Ok(match (b_slice, t) {
            (false, 0) => Sub::Part(L0, 2, 2),
            (false, 1) => Sub::Part(L0, 2, 1),
            (false, 2) => Sub::Part(L0, 1, 2),
            (false, 3) => Sub::Part(L0, 1, 1),
            (true, 0) => Sub::Direct,
            (true, 1) => Sub::Part(L0, 2, 2),
            (true, 2) => Sub::Part(L1, 2, 2),
            (true, 3) => Sub::Part(BI, 2, 2),
            (true, 4) => Sub::Part(L0, 2, 1),
            (true, 5) => Sub::Part(L0, 1, 2),
            (true, 6) => Sub::Part(L1, 2, 1),
            (true, 7) => Sub::Part(L1, 1, 2),
            (true, 8) => Sub::Part(BI, 2, 1),
            (true, 9) => Sub::Part(BI, 1, 2),
            (true, 10) => Sub::Part(L0, 1, 1),
            (true, 11) => Sub::Part(L1, 1, 1),
            (true, 12) => Sub::Part(BI, 1, 1),
            _ => return Err(Error::Corrupt("bad sub-macroblock type")),
        })
    }

    fn read_ref(&mut self, l: usize, x: usize, y: usize) -> Res<i8> {
        let n = self.lists[l].len();
        if n <= 1 {
            return Ok(0);
        }
        let quarter = y / 2 * 2 + x / 2;
        let own = self.mb.ref_gt0[l];
        let gt0 = |i: usize| self.nb(i).map_or(0, |m| m.ref_gt0[l]);
        let a = if x > 0 { own >> (quarter - 1) } else { gt0(A) >> (quarter + 1) } & 1;
        let b = if y > 0 { own >> (quarter - 2) } else { gt0(B) >> (quarter + 2) } & 1;
        let v = match &mut self.e {
            Entropy::Cavlc(r, _) => r.te(n as u32 - 1)?,
            Entropy::Cabac(c) => {
                let mut ctx = (a + 2 * b) as usize;
                let mut v = 0;
                while v < 32 && c.bin(54 + ctx) {
                    v += 1;
                    ctx = (ctx >> 2) + 4;
                }
                v
            }
        };
        if v as usize >= n {
            Err(Error::Corrupt("bad reference index"))
        } else {
            Ok(v as i8)
        }
    }

    fn read_mv(&mut self, l: usize, x: usize, y: usize, w: usize, h: usize, pred: Mv) -> Res<Mv> {
        let p = y * 4 + x;
        let a = if x > 0 { self.mb.mvd[l][p - 1] } else { self.nb(A).map_or([0; 2], |m| m.mvd[l][p + 3]) };
        let b = if y > 0 { self.mb.mvd[l][p - 4] } else { self.nb(B).map_or([0; 2], |m| m.mvd[l][p + 12]) };
        let mut mv = [0i16; 2];
        let mut mvd = [0u8; 2];
        for i in 0..2 {
            let d = match &mut self.e {
                Entropy::Cavlc(r, _) => r.se()?,
                Entropy::Cabac(c) => {
                    let base = [40, 47][i];
                    let sum = a[i] as u32 + b[i] as u32;
                    if !c.bin(base + (sum > 2) as usize + (sum > 32) as usize) {
                        0
                    } else {
                        let mut v = 1i32;
                        let mut ctx = base + 3;
                        while v < 9 && c.bin(ctx) {
                            ctx += (v < 4) as usize;
                            v += 1;
                        }
                        if v == 9 {
                            let mut k = 3;
                            while k < 20 && c.bypass() {
                                v += 1 << k;
                                k += 1;
                            }
                            while k > 0 {
                                k -= 1;
                                v += (c.bypass() as i32) << k;
                            }
                        }
                        if c.bypass() {
                            -v
                        } else {
                            v
                        }
                    }
                }
            };
            mvd[i] = d.unsigned_abs().min(100) as u8;
            mv[i] = pred[i].wrapping_add(d as i16);
        }
        for j in y..y + h {
            for i in x..x + w {
                self.mb.mvd[l][j * 4 + i] = mvd;
            }
        }
        Ok(mv)
    }

    /// Fills the borders of the motion cache from the neighbouring macroblocks.
    fn load_motion(&mut self) {
        let lists = if self.h.kind == SliceKind::B { 2 } else { 1 };
        let (bw, rw) = (self.sps.mb_width * 4, self.sps.mb_width * 2);
        let (bx, by) = (self.x * 4, self.y * 4);
        let n = self.n;
        for l in 0..lists {
            let (pic, c) = (&*self.pic, &mut self.cache[l]);
            c.r = [NA; 48];
            let mut put = |pos: usize, x: usize, y: usize| {
                c.mv[pos] = pic.mv[l][y * bw + x];
                c.r[pos] = pic.ref_idx[l][y / 2 * rw + x / 2];
            };
            if n[A].is_some() {
                (0..4).for_each(|y| put(ORIGIN - 1 + y * 8, bx - 1, by + y));
            }
            if n[B].is_some() {
                (0..4).for_each(|x| put(ORIGIN - 8 + x, bx + x, by - 1));
            }
            if n[C].is_some() {
                put(ORIGIN - 8 + 4, bx + 4, by - 1);
            }
            if n[D].is_some() {
                put(ORIGIN - 9, bx - 1, by - 1);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill(&mut self, l: usize, x: usize, y: usize, w: usize, h: usize, r: i8, mv: Mv) {
        let c = &mut self.cache[l];
        for j in y..y + h {
            let p = ORIGIN + x + j * 8;
            c.mv[p..p + w].fill(mv);
            c.r[p..p + w].fill(r);
        }
    }

    /// Median motion vector prediction for a block `w` units wide.
    fn predict_mv(&self, l: usize, x: usize, y: usize, w: usize, r: i8) -> Mv {
        let c = &self.cache[l];
        let p = ORIGIN + x + y * 8;
        let (a, b) = (p - 1, p - 8);
        let mut cc = p - 8 + w;
        if c.r[cc] == NA {
            cc = p - 9;
        }
        let zero = |i: usize| if c.r[i] < 0 { [0, 0] } else { c.mv[i] };
        if c.r[b] == NA && c.r[cc] == NA && c.r[a] != NA {
            return zero(a);
        }
        match (c.r[a] == r, c.r[b] == r, c.r[cc] == r) {
            (true, false, false) => c.mv[a],
            (false, true, false) => c.mv[b],
            (false, false, true) => c.mv[cc],
            _ => {
                let (a, b, c) = (zero(a), zero(b), zero(cc));
                let median = |a: i16, b: i16, c: i16| a.max(b).min(a.min(b).max(c));
                [median(a[0], b[0], c[0]), median(a[1], b[1], c[1])]
            }
        }
    }

    /// Derives direct-mode motion for the chosen quarters, writing it into the cache.
    /// Returns true if motion can differ between 4x4 blocks.
    fn direct(&mut self, quarters: [bool; 4]) -> bool {
        let bw = self.sps.mb_width * 4;
        let col = self.lists[1][0].clone();
        let corner = self.sps.direct_8x8;
        // Co-located block: (list, mv, 8x8 index) or None if intra coded.
        let colocated = |x: usize, y: usize| {
            let (cx, cy) = if corner { (x / 2 * 3, y / 2 * 3) } else { (x, y) };
            let (px, py) = (self.x * 4 + cx, self.y * 4 + cy);
            let r8 = py / 2 * (bw / 2) + px / 2;
            (0..2).find(|&l| col.pic.ref_idx[l][r8] >= 0).map(|l| (l, col.pic.mv[l][py * bw + px], r8))
        };
        let blocks = (0..16).filter(|i| quarters[(i >> 3) * 2 + (i >> 1 & 1)]).map(|i| (i & 3, i >> 2));
        if self.h.direct_spatial {
            let mut refs = [-1i8; 2];
            let mut mvs = [[0i16; 2]; 2];
            for l in 0..2 {
                let c = &self.cache[l].r;
                let cc = if c[ORIGIN - 4] == NA { c[ORIGIN - 9] } else { c[ORIGIN - 4] };
                let min_pos = |a: i8, b: i8| if a >= 0 && b >= 0 { a.min(b) } else { a.max(b) };
                refs[l] = min_pos(c[ORIGIN - 1], min_pos(c[ORIGIN - 8], cc)).max(-1);
            }
            if refs == [-1, -1] {
                refs = [0, 0];
            } else {
                for l in 0..2 {
                    if refs[l] >= 0 {
                        mvs[l] = self.predict_mv(l, 0, 0, 4, refs[l]);
                    }
                }
            }
            let still = |x, y| {
                col.long_term.is_none()
                    && colocated(x, y)
                        .is_some_and(|(l, mv, r8)| col.pic.ref_idx[l][r8] == 0 && mv[0].abs() <= 1 && mv[1].abs() <= 1)
            };
            let mut out = vec![];
            for (x, y) in blocks {
                let zero = (refs[0] == 0 || refs[1] == 0) && still(x, y);
                for l in 0..2 {
                    let mv = if refs[l] < 0 || (refs[l] == 0 && zero) { [0, 0] } else { mvs[l] };
                    out.push((l, x, y, refs[l], mv));
                }
            }
            for (l, x, y, r, mv) in out {
                self.fill(l, x, y, 1, 1, r, mv);
            }
        } else {
            let mut out = vec![];
            for (x, y) in blocks {
                let (mut r0, mut mv) = (0usize, [0i16; 2]);
                if let Some((l, m, r8)) = colocated(x, y) {
                    let id = col.pic.ref_id[l][r8];
                    r0 = self.lists[0].iter().position(|r| r.pic.id == id).unwrap_or(0);
                    mv = m;
                }
                let (m0, m1) = match self.scale[r0] {
                    Some(s) => {
                        let m0 = mv.map(|v| ((s * v as i32 + 128) >> 8) as i16);
                        (m0, [m0[0].wrapping_sub(mv[0]), m0[1].wrapping_sub(mv[1])])
                    }
                    None => (mv, [0, 0]),
                };
                out.push((x, y, r0 as i8, m0, m1));
            }
            for (x, y, r0, m0, m1) in out {
                self.fill(0, x, y, 1, 1, r0, m0);
                self.fill(1, x, y, 1, 1, 0, m1);
            }
        }
        !corner
    }

    fn store_motion(&mut self) {
        let (bw, rw) = (self.sps.mb_width * 4, self.sps.mb_width * 2);
        let (bx, by) = (self.x * 4, self.y * 4);
        let lists = if self.h.kind == SliceKind::B { 2 } else { 1 };
        for l in 0..2 {
            for y in 0..2 {
                for x in 0..2 {
                    let i = (self.y * 2 + y) * rw + self.x * 2 + x;
                    let r = if l < lists { self.cache[l].r[ORIGIN + x * 2 + y * 16] } else { -1 };
                    self.pic.ref_idx[l][i] = r;
                    self.pic.ref_id[l][i] = if r >= 0 { self.lists[l][r as usize].pic.id } else { -1 };
                }
            }
            if l < lists {
                for y in 0..4 {
                    let (src, dst) = (ORIGIN + y * 8, (by + y) * bw + bx);
                    self.pic.mv[l][dst..dst + 4].copy_from_slice(&self.cache[l].mv[src..src + 4]);
                }
            }
        }
    }

    /// Motion compensation. `size` is the block size (in 4x4 units) for each quarter.
    fn predict_inter(&mut self, size: [usize; 4]) {
        if size[0] == 4 {
            return self.predict_block(0, 0, 4);
        }
        for q in 0..4 {
            for y in (0..2).step_by(size[q]) {
                for x in (0..2).step_by(size[q]) {
                    self.predict_block((q & 1) * 2 + x, (q & 2) + y, size[q]);
                }
            }
        }
    }

    fn predict_block(&mut self, bx: usize, by: usize, size: usize) {
        let p = ORIGIN + bx + by * 8;
        let b_slice = self.h.kind == SliceKind::B;
        let refs = [self.cache[0].r[p], if b_slice { self.cache[1].r[p] } else { -1 }];
        let (px, py) = (self.x * 16 + bx * 4, self.y * 16 + by * 4);
        for l in 0..2 {
            if refs[l] >= 0 {
                let mv = self.cache[l].mv[p];
                recon::motion(&self.lists[l][refs[l] as usize].pic, px, py, size * 4, mv, &mut self.pred[l]);
            }
        }
        let bi = refs[0] >= 0 && refs[1] >= 0;
        let n = size * 4;
        // Weighted prediction, if any: (log2 denominator, w0, o0, w1, o1) per plane.
        let weights = |plane: usize| -> Option<(u32, i32, i32, i32, i32)> {
            if let Some((denom, w)) = &self.h.weights {
                let get = |l: usize| if refs[l] >= 0 { w[l][refs[l] as usize][plane] } else { (0, 0) };
                let (a, b) = (get(0), get(1));
                return Some((denom[(plane > 0) as usize], a.0, a.1, b.0, b.1));
            }
            if bi && self.pps.weighted_bipred == 2 {
                let w0 = self.implicit[refs[0] as usize][refs[1] as usize];
                return (w0 != 32).then_some((5, w0, 0, 64 - w0, 0));
            }
            None
        };
        for plane in 0..3 {
            let (shift, stride) = if plane == 0 { (0, self.pic.width) } else { (1, self.pic.width / 2) };
            let o = (py >> shift) * stride + (px >> shift);
            let dst = &mut self.pic.planes[plane];
            let [a, b] = &*self.pred;
            let (a, b) = (&a.planes[plane], &b.planes[plane]);
            let m = n >> shift;
            match (weights(plane), bi) {
                (None, false) => recon::put(dst, stride, o, m, if refs[0] >= 0 { a } else { b }),
                (None, true) => recon::average(dst, stride, o, m, a, b),
                (Some((d, w0, o0, w1, o1)), false) => {
                    let (src, w, off) = if refs[0] >= 0 { (a, w0, o0) } else { (b, w1, o1) };
                    recon::weight(dst, stride, o, m, src, d, w, off);
                }
                (Some((d, w0, o0, w1, o1)), true) => {
                    recon::weight2(dst, stride, o, m, a, b, d, [w0, w1], (o0 + o1 + 1) >> 1);
                }
            }
        }
    }
}

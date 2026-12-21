//! Bit-level readers: plain bits + Exp-Golomb, CAVLC residuals and the CABAC engine.

use super::cabac_tables::{CTX_INIT, NEXT_LPS, RANGE_LPS};
use super::tables::*;
use super::{Error, Res};
use std::sync::OnceLock;

/// Removes the emulation prevention bytes (00 00 03) from a NAL unit.
pub fn unescape(nal: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(nal.len() + 8);
    let (mut start, mut i) = (0, 2);
    while i < nal.len() {
        if nal[i] > 3 {
            i += 3;
        } else if nal[i] == 3 && nal[i - 1] == 0 && nal[i - 2] == 0 {
            out.extend_from_slice(&nal[start..i]);
            start = i + 1;
            i += 3;
        } else {
            i += 1;
        }
    }
    out.extend_from_slice(&nal[start.min(nal.len())..]);
}

pub struct BitReader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// The next 32 bits without consuming them; zeros past the end.
    #[inline(always)]
    pub fn peek32(&self) -> u32 {
        let byte = self.pos >> 3;
        let v = match self.data.get(byte..byte + 8) {
            Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
            None => {
                let mut b = [0u8; 8];
                if let Some(rest) = self.data.get(byte..) {
                    b[..rest.len()].copy_from_slice(rest);
                }
                u64::from_be_bytes(b)
            }
        };
        ((v << (self.pos & 7)) >> 32) as u32
    }

    #[inline(always)]
    pub fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek32() >> (32 - n);
        self.pos += n as usize;
        v
    }

    #[inline(always)]
    pub fn flag(&mut self) -> bool {
        self.bits(1) != 0
    }

    pub fn ue(&mut self) -> Res<u32> {
        let zeros = self.peek32().leading_zeros();
        if zeros > 31 || self.pos > self.data.len() * 8 {
            return Err(Error::Corrupt("bad Exp-Golomb code"));
        }
        self.pos += zeros as usize + 1;
        Ok(((1u64 << zeros) - 1) as u32 + self.bits(zeros))
    }

    pub fn se(&mut self) -> Res<i32> {
        let v = self.ue()? as i64;
        Ok((if v & 1 == 1 { (v + 1) / 2 } else { -(v / 2) }) as i32)
    }

    /// te(v) with the given maximum value.
    pub fn te(&mut self, max: u32) -> Res<u32> {
        if max > 1 {
            self.ue()
        } else {
            Ok(!self.flag() as u32)
        }
    }

    pub fn align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }

    /// more_rbsp_data(): is there anything before the stop bit?
    pub fn more_data(&self) -> bool {
        let mut end = self.data.len();
        while end > 0 && self.data[end - 1] == 0 {
            end -= 1;
        }
        end > 0 && self.pos < end * 8 - 1 - self.data[end - 1].trailing_zeros() as usize
    }

    pub fn overrun(&self) -> bool {
        self.pos > self.data.len() * 8
    }
}

// ---------------------------------------------------------------- CAVLC

/// Direct lookup table for a prefix code; entries are (value, length).
pub struct Vlc {
    bits: u32,
    table: Vec<(u8, u8)>,
}

impl Vlc {
    pub fn new(lens: &[u8], codes: &[u8]) -> Vlc {
        let bits = *lens.iter().max().unwrap() as u32;
        let mut table = vec![(0, 0); 1 << bits];
        for (v, (&len, &code)) in lens.iter().zip(codes).enumerate() {
            if len > 0 {
                let shift = bits - len as u32;
                for e in &mut table[(code as usize) << shift..(code as usize + 1) << shift] {
                    debug_assert!(e.1 == 0, "codes overlap");
                    *e = (v as u8, len);
                }
            }
        }
        Vlc { bits, table }
    }

    #[inline(always)]
    fn read(&self, r: &mut BitReader) -> Res<usize> {
        let (v, len) = self.table[(r.peek32() >> (32 - self.bits)) as usize];
        if len == 0 {
            return Err(Error::Corrupt("bad CAVLC code"));
        }
        r.pos += len as usize;
        Ok(v as usize)
    }
}

pub struct CavlcTables {
    coeff_token: [Vlc; 3],
    coeff_token_dc: Vlc,
    total_zeros: Vec<Vlc>,
    total_zeros_dc: Vec<Vlc>,
    run_before: Vec<Vlc>,
}

pub fn cavlc_tables() -> &'static CavlcTables {
    static T: OnceLock<CavlcTables> = OnceLock::new();
    let list = |t: &[(&[u8], &[u8])]| t.iter().map(|(l, c)| Vlc::new(l, c)).collect::<Vec<_>>();
    T.get_or_init(|| CavlcTables {
        coeff_token: std::array::from_fn(|i| Vlc::new(&COEFF_TOKEN[i].0, &COEFF_TOKEN[i].1)),
        coeff_token_dc: Vlc::new(&COEFF_TOKEN_CHROMA_DC.0, &COEFF_TOKEN_CHROMA_DC.1),
        total_zeros: list(&TOTAL_ZEROS),
        total_zeros_dc: list(&TOTAL_ZEROS_CHROMA_DC),
        run_before: list(&RUN_BEFORE),
    })
}

/// Coefficients of one block: scan position and level.
pub struct Coeffs {
    pub n: usize,
    pub pos: [u8; 64],
    pub level: [i32; 64],
}

impl Coeffs {
    pub fn new() -> Self {
        Coeffs { n: 0, pos: [0; 64], level: [0; 64] }
    }
}

/// residual_block_cavlc(). `nc` is the context, or -1 for chroma DC.
pub fn cavlc_residual(r: &mut BitReader, t: &CavlcTables, nc: i32, max: usize, out: &mut Coeffs) -> Res<()> {
    let token = match nc {
        -1 => t.coeff_token_dc.read(r)?,
        0..=1 => t.coeff_token[0].read(r)?,
        2..=3 => t.coeff_token[1].read(r)?,
        4..=7 => t.coeff_token[2].read(r)?,
        _ => match r.bits(6) as usize {
            3 => 0,
            v => ((v >> 2) + 1) * 4 + (v & 3),
        },
    };
    let (total, ones) = (token >> 2, token & 3);
    out.n = total;
    if total == 0 {
        return Ok(());
    }
    if total > max || ones > total {
        return Err(Error::Corrupt("too many coefficients"));
    }
    let mut suffix_len = (total > 10 && ones < 3) as u32;
    for i in 0..total {
        if i < ones {
            out.level[i] = 1 - 2 * r.bits(1) as i32;
            continue;
        }
        let prefix = r.peek32().leading_zeros();
        if prefix > 25 {
            return Err(Error::Corrupt("bad level"));
        }
        r.pos += prefix as usize + 1;
        let size = match prefix {
            14 if suffix_len == 0 => 4,
            0..=14 => suffix_len,
            _ => prefix - 3,
        };
        let mut code = ((prefix.min(15) << suffix_len) + r.bits(size)) as i32;
        if prefix >= 15 && suffix_len == 0 {
            code += 15;
        }
        if prefix >= 16 {
            code += (1 << (prefix - 3)) - 4096;
        }
        if i == ones && ones < 3 {
            code += 2;
        }
        let level = if code & 1 == 0 { (code + 2) >> 1 } else { (-code - 1) >> 1 };
        out.level[i] = level;
        suffix_len = suffix_len.max(1);
        if level.abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
            suffix_len += 1;
        }
    }
    let mut zeros = match () {
        _ if total == max => 0,
        _ if nc == -1 => t.total_zeros_dc[total - 1].read(r)?,
        _ => t.total_zeros[total - 1].read(r)?,
    };
    if zeros + total > max {
        return Err(Error::Corrupt("bad total_zeros"));
    }
    let mut pos = zeros + total - 1;
    for i in 0..total {
        out.pos[i] = pos as u8;
        if i + 1 < total {
            let run = if zeros > 0 { t.run_before[zeros.min(7) - 1].read(r)? } else { 0 };
            if run > zeros {
                return Err(Error::Corrupt("bad run_before"));
            }
            zeros -= run;
            pos -= run + 1;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- CABAC

pub struct Cabac<'a> {
    data: &'a [u8],
    next: usize,
    /// codIOffset followed by `extra` bits that were read ahead.
    value: u64,
    extra: u32,
    range: u32,
    /// pStateIdx << 1 | valMPS
    ctx: [u8; 460],
}

impl<'a> Cabac<'a> {
    pub fn new(data: &'a [u8], start: usize, init: usize, qp: i32) -> Self {
        let mut ctx = [0u8; 460];
        for (c, t) in ctx.iter_mut().zip(&CTX_INIT) {
            let (m, n) = t[init];
            let pre = (((m as i32 * qp.clamp(0, 51)) >> 4) + n as i32).clamp(1, 126);
            *c = if pre <= 63 { (63 - pre) << 1 } else { ((pre - 64) << 1) | 1 } as u8;
        }
        let mut c = Cabac { data, next: 0, value: 0, extra: 0, range: 510, ctx };
        c.restart(start);
        c
    }

    /// Starts arithmetic decoding at a byte position.
    pub fn restart(&mut self, start: usize) {
        self.next = start;
        self.value = 0;
        self.range = 510;
        for _ in 0..5 {
            self.value = self.value << 8 | self.byte();
        }
        self.extra = 40 - 9;
    }

    #[inline(always)]
    fn byte(&mut self) -> u64 {
        let b = self.data.get(self.next).copied().unwrap_or(0);
        self.next += 1;
        b as u64
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.extra < 8 {
            match self.data.get(self.next..self.next + 4) {
                Some(b) => {
                    self.value = self.value << 32 | u32::from_be_bytes(b.try_into().unwrap()) as u64;
                    self.next += 4;
                }
                None => {
                    for _ in 0..4 {
                        self.value = self.value << 8 | self.byte();
                    }
                }
            }
            self.extra += 32;
        }
    }

    #[inline(always)]
    pub fn bin(&mut self, ctx: usize) -> bool {
        self.refill();
        let s = self.ctx[ctx];
        let lps = RANGE_LPS[(s >> 1) as usize & 63][(self.range >> 6) as usize & 3] as u32;
        self.range -= lps;
        let scaled = (self.range as u64) << self.extra;
        if self.value < scaled {
            if self.range < 256 {
                self.range <<= 1;
                self.extra -= 1;
            }
            if s < 124 {
                self.ctx[ctx] = s + 2;
            }
            s & 1 != 0
        } else {
            self.value -= scaled;
            let shift = lps.leading_zeros() - 23;
            self.range = lps << shift;
            self.extra -= shift;
            let mps = if s < 2 { s ^ 1 } else { s } & 1;
            self.ctx[ctx] = NEXT_LPS[(s >> 1) as usize & 63] << 1 | mps;
            s & 1 == 0
        }
    }

    #[inline(always)]
    pub fn bypass(&mut self) -> bool {
        self.refill();
        self.extra -= 1;
        let scaled = (self.range as u64) << self.extra;
        let bit = self.value >= scaled;
        if bit {
            self.value -= scaled;
        }
        bit
    }

    pub fn terminate(&mut self) -> bool {
        self.refill();
        self.range -= 2;
        if self.value >= (self.range as u64) << self.extra {
            return true;
        }
        if self.range < 256 {
            self.range <<= 1;
            self.extra -= 1;
        }
        false
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// After `terminate()` returned true: the byte where raw PCM data starts.
    pub fn pcm_start(&self) -> usize {
        (self.next * 8 - self.extra as usize + 7).div_ceil(8)
    }

    pub fn overrun(&self) -> bool {
        self.next > self.data.len() + 16
    }

    /// Significance map and levels of one block. `cat` is ctxBlockCat.
    pub fn residual(&mut self, cat: usize, max: usize, out: &mut Coeffs) {
        const SIG: [usize; 6] = [105, 120, 134, 149, 152, 402];
        const LAST: [usize; 6] = [166, 181, 195, 210, 213, 417];
        const ABS: [usize; 6] = [227, 237, 247, 257, 266, 426];
        let (sig, last) = (SIG[cat], LAST[cat]);
        let mut n = 0;
        let mut i = 0;
        loop {
            if i == max - 1 {
                out.pos[n] = i as u8;
                n += 1;
                break;
            }
            let (si, li) = match cat {
                3 => (i.min(2), i.min(2)),
                5 => (SIG_CTX_8X8[i] as usize, LAST_CTX_8X8[i] as usize),
                _ => (i, i),
            };
            if self.bin(sig + si) {
                out.pos[n] = i as u8;
                n += 1;
                if self.bin(last + li) {
                    break;
                }
            }
            i += 1;
        }
        out.n = n;
        out.pos[..n].reverse(); // highest frequency first, like CAVLC
        let (mut ones, mut big) = (0usize, 0usize);
        let max_big = 4 - (cat == 3) as usize;
        for k in 0..n {
            let mut v = 1i32;
            if self.bin(ABS[cat] + if big > 0 { 0 } else { (1 + ones).min(4) }) {
                let c = ABS[cat] + 5 + big.min(max_big);
                v = 2;
                while v < 15 && self.bin(c) {
                    v += 1;
                }
                if v == 15 {
                    let mut e = 0;
                    while e < 24 && self.bypass() {
                        v += 1 << e;
                        e += 1;
                    }
                    while e > 0 {
                        e -= 1;
                        v += (self.bypass() as i32) << e;
                    }
                }
                big += 1;
            } else {
                ones += 1;
            }
            out.level[k] = if self.bypass() { -v } else { v };
        }
    }
}

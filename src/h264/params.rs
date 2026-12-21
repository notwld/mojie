//! Sequence / picture parameter sets and slice headers.

use super::bits::BitReader;
use super::tables::*;
use super::{Error, Res};
use std::sync::Arc;

pub(super) type Lists = ([[u8; 16]; 6], [[u8; 64]; 2]);

pub struct Sps {
    pub(super) id: usize,
    pub(super) level: u32,
    pub(super) gaps_allowed: bool,
    pub(super) mb_width: usize,
    pub(super) mb_height: usize,
    /// Visible area: left, top, width, height.
    pub crop: (usize, usize, usize, usize),
    pub full_range: bool,
    /// matrix_coefficients; 2 = unspecified.
    pub matrix: u8,
    pub(super) log2_max_frame_num: u32,
    pub(super) poc_type: u32,
    pub(super) log2_max_poc_lsb: u32,
    pub(super) delta_poc_zero: bool,
    pub(super) offset_non_ref: i32,
    pub(super) offset_top_bottom: i32,
    pub(super) ref_frame_offsets: Vec<i32>,
    pub(super) max_refs: usize,
    pub(super) direct_8x8: bool,
    scaling: Option<Lists>,
}

/// Reads scaling lists; missing ones fall back to `fallback` or to an earlier list.
fn scaling_lists(r: &mut BitReader, n8: usize, fallback: &Lists) -> Res<Lists> {
    fn list<const N: usize>(r: &mut BitReader, default: &[u8; N]) -> Res<[u8; N]> {
        let (mut last, mut next) = (8i32, 8i32);
        let mut out = [0u8; N];
        for j in 0..N {
            if next != 0 {
                next = (last + r.se()?) & 255;
                if j == 0 && next == 0 {
                    return Ok(*default);
                }
            }
            if next != 0 {
                last = next;
            }
            out[j] = last as u8;
        }
        Ok(out)
    }
    let mut l = *fallback;
    for i in 0..6 {
        if r.flag() {
            l.0[i] = list(r, &DEFAULT_4X4[i / 3])?;
        } else if i % 3 != 0 {
            l.0[i] = l.0[i - 1];
        }
    }
    for i in 0..n8 {
        if r.flag() {
            l.1[i] = list(r, &DEFAULT_8X8[i])?;
        }
    }
    Ok(l)
}

fn default_lists() -> Lists {
    (std::array::from_fn(|i| DEFAULT_4X4[i / 3]), DEFAULT_8X8)
}

impl Sps {
    /// Unspecified colours: HD video uses BT.709, smaller video BT.601.
    pub fn is_bt601(&self) -> bool {
        matches!(self.matrix, 4..=6) || (self.matrix != 1 && self.crop.3 < 720)
    }

    pub(super) fn parse(r: &mut BitReader) -> Res<Sps> {
        let profile = r.bits(8);
        r.bits(8);
        let level = r.bits(8);
        let id = r.ue()? as usize;
        if id > 31 {
            return Err(Error::Corrupt("bad SPS id"));
        }
        let mut scaling = None;
        if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
            if r.ue()? != 1 {
                return Err(Error::Unsupported("chroma format other than 4:2:0"));
            }
            if r.ue()? != 0 || r.ue()? != 0 {
                return Err(Error::Unsupported("more than 8 bits per sample"));
            }
            if r.flag() {
                return Err(Error::Unsupported("lossless mode"));
            }
            if r.flag() {
                scaling = Some(scaling_lists(r, 2, &default_lists())?);
            }
        }
        let log2_max_frame_num = r.ue()? + 4;
        let poc_type = r.ue()?;
        let mut s = Sps {
            id,
            level,
            gaps_allowed: false,
            mb_width: 0,
            mb_height: 0,
            crop: (0, 0, 0, 0),
            full_range: false,
            matrix: 2,
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb: 0,
            delta_poc_zero: false,
            offset_non_ref: 0,
            offset_top_bottom: 0,
            ref_frame_offsets: vec![],
            max_refs: 0,
            direct_8x8: false,
            scaling,
        };
        match poc_type {
            0 => s.log2_max_poc_lsb = r.ue()? + 4,
            1 => {
                s.delta_poc_zero = r.flag();
                s.offset_non_ref = r.se()?;
                s.offset_top_bottom = r.se()?;
                let n = r.ue()?;
                if n > 255 {
                    return Err(Error::Corrupt("bad SPS"));
                }
                for _ in 0..n {
                    s.ref_frame_offsets.push(r.se()?);
                }
            }
            2 => {}
            _ => return Err(Error::Corrupt("bad SPS")),
        }
        s.max_refs = r.ue()? as usize;
        s.gaps_allowed = r.flag();
        s.mb_width = r.ue()? as usize + 1;
        s.mb_height = r.ue()? as usize + 1;
        if log2_max_frame_num > 16 || s.log2_max_poc_lsb > 16 || s.max_refs > 16 {
            return Err(Error::Corrupt("bad SPS"));
        }
        if s.mb_width > 1024 || s.mb_height > 1024 || s.mb_width * s.mb_height > 139264 {
            return Err(Error::Unsupported("frame size"));
        }
        if !r.flag() {
            return Err(Error::Unsupported("interlaced video"));
        }
        s.direct_8x8 = r.flag();
        let (w, h) = (s.mb_width * 16, s.mb_height * 16);
        s.crop = (0, 0, w, h);
        if r.flag() {
            let c = [r.ue()? as usize * 2, r.ue()? as usize * 2, r.ue()? as usize * 2, r.ue()? as usize * 2];
            if c[0] + c[1] >= w || c[2] + c[3] >= h {
                return Err(Error::Corrupt("bad cropping"));
            }
            s.crop = (c[0], c[2], w - c[0] - c[1], h - c[2] - c[3]);
        }
        if r.flag() {
            if r.flag() && r.bits(8) == 255 {
                r.bits(32); // sample aspect ratio
            }
            if r.flag() {
                r.flag(); // overscan
            }
            if r.flag() {
                r.bits(3);
                s.full_range = r.flag();
                if r.flag() {
                    r.bits(16);
                    s.matrix = r.bits(8) as u8;
                }
            }
        }
        Ok(s)
    }
}

pub struct Pps {
    pub(super) id: usize,
    sps_id: usize,
    pub(super) cabac: bool,
    pub(super) pic_order_present: bool,
    num_refs: [usize; 2],
    pub(super) weighted: bool,
    pub(super) weighted_bipred: u32,
    pub(super) qp: i32,
    pub(super) qs_minus26: i32,
    pub(super) chroma_offset: [i32; 2],
    pub(super) deblock_control: bool,
    pub(super) constrained_intra: bool,
    pub(super) redundant: bool,
    pub(super) transform8: bool,
    /// Scaling lists in zigzag order.
    pub(super) lists: Lists,
    /// Dequantisation factors in raster order: [list][qp % 6][position].
    pub(super) scale4: [[[i32; 16]; 6]; 6],
    pub(super) scale8: [[[i32; 64]; 6]; 2],
}

impl Pps {
    pub(super) fn parse(r: &mut BitReader, spss: &[Option<Arc<Sps>>]) -> Res<Pps> {
        let id = r.ue()? as usize;
        let sps_id = r.ue()? as usize;
        if id > 255 {
            return Err(Error::Corrupt("bad PPS id"));
        }
        let sps = spss.get(sps_id).and_then(|s| s.as_ref()).ok_or(Error::Corrupt("missing SPS"))?;
        let cabac = r.flag();
        let pic_order_present = r.flag();
        if r.ue()? > 0 {
            return Err(Error::Unsupported("slice groups"));
        }
        let num_refs = [r.ue()? as usize + 1, r.ue()? as usize + 1];
        let weighted = r.flag();
        let weighted_bipred = r.bits(2);
        let qp = 26 + r.se()?;
        let qs_minus26 = r.se()?;
        let cb = r.se()?;
        let mut p = Pps {
            id,
            sps_id,
            cabac,
            pic_order_present,
            num_refs,
            weighted,
            weighted_bipred,
            qp,
            qs_minus26,
            chroma_offset: [cb, cb],
            deblock_control: r.flag(),
            constrained_intra: r.flag(),
            redundant: r.flag(),
            transform8: false,
            lists: sps.scaling.unwrap_or(([[16; 16]; 6], [[16; 64]; 2])),
            scale4: [[[0; 16]; 6]; 6],
            scale8: [[[0; 64]; 6]; 2],
        };
        if r.more_data() {
            p.transform8 = r.flag();
            if r.flag() {
                let fallback = sps.scaling.unwrap_or_else(default_lists);
                p.lists = scaling_lists(r, if p.transform8 { 2 } else { 0 }, &fallback)?;
            }
            p.chroma_offset[1] = r.se()?;
        }
        for q in 0..6 {
            for k in 0..16 {
                let pos = ZIGZAG4[k] as usize;
                let class = match (pos & 1, pos >> 2 & 1) {
                    (0, 0) => 0,
                    (1, 1) => 1,
                    _ => 2,
                };
                for l in 0..6 {
                    p.scale4[l][q][pos] = p.lists.0[l][k] as i32 * NORM4[q][class] as i32;
                }
            }
            for k in 0..64 {
                let pos = ZIGZAG8[k] as usize;
                let class = match (pos & 3, pos >> 3 & 3) {
                    (0, 0) => 0,
                    (1 | 3, 1 | 3) => 1,
                    (2, 2) => 2,
                    (0, 1 | 3) | (1 | 3, 0) => 3,
                    (0, 2) | (2, 0) => 4,
                    _ => 5,
                };
                for l in 0..2 {
                    p.scale8[l][q][pos] = p.lists.1[l][k] as i32 * NORM8[q][class] as i32;
                }
            }
        }
        Ok(p)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SliceKind {
    P,
    B,
    I,
}

/// Explicit weights of one reference: (weight, offset) for Y, Cb, Cr.
pub type Weights = [(i32, i32); 3];

#[derive(Clone)]
pub struct SliceHeader {
    pub sps: Arc<Sps>,
    pub pps: Arc<Pps>,
    pub idr: bool,
    pub ref_idc: u8,
    pub first_mb: usize,
    pub kind: SliceKind,
    pub frame_num: i32,
    pub poc_lsb: i32,
    pub delta_poc_bottom: i32,
    pub delta_poc: [i32; 2],
    pub redundant: bool,
    pub direct_spatial: bool,
    pub num_refs: [usize; 2],
    pub reorder: [Vec<(u32, u32)>; 2],
    /// log2 denominators (luma, chroma) and weights per list and reference.
    pub weights: Option<([u32; 2], [Vec<Weights>; 2])>,
    pub long_term_idr: bool,
    pub mmco: Vec<(u32, u32, u32)>,
    pub cabac_init: usize,
    pub qp: i32,
    pub deblock_mode: u32,
    pub alpha_offset: i32,
    pub beta_offset: i32,
}

impl SliceHeader {
    pub fn parse(r: &mut BitReader, nal: u8, spss: &[Option<Arc<Sps>>], ppss: &[Option<Arc<Pps>>]) -> Res<Self> {
        let idr = nal & 31 == 5;
        let first_mb = r.ue()? as usize;
        let kind = match r.ue()? % 5 {
            0 => SliceKind::P,
            1 => SliceKind::B,
            2 => SliceKind::I,
            _ => return Err(Error::Unsupported("SP/SI slices")),
        };
        let pps = ppss.get(r.ue()? as usize).cloned().flatten().ok_or(Error::Corrupt("missing PPS"))?;
        let sps = spss.get(pps.sps_id).cloned().flatten().ok_or(Error::Corrupt("missing SPS"))?;
        if first_mb >= sps.mb_width * sps.mb_height {
            return Err(Error::Corrupt("bad slice position"));
        }
        let mut h = SliceHeader {
            idr,
            ref_idc: nal >> 5 & 3,
            first_mb,
            kind,
            frame_num: r.bits(sps.log2_max_frame_num) as i32,
            poc_lsb: 0,
            delta_poc_bottom: 0,
            delta_poc: [0; 2],
            redundant: false,
            direct_spatial: true,
            num_refs: pps.num_refs,
            reorder: [vec![], vec![]],
            weights: None,
            long_term_idr: false,
            mmco: vec![],
            cabac_init: 0,
            qp: 0,
            deblock_mode: 0,
            alpha_offset: 0,
            beta_offset: 0,
            sps: sps.clone(),
            pps: pps.clone(),
        };
        if idr {
            r.ue()?;
        }
        if sps.poc_type == 0 {
            h.poc_lsb = r.bits(sps.log2_max_poc_lsb) as i32;
            if pps.pic_order_present {
                h.delta_poc_bottom = r.se()?;
            }
        } else if sps.poc_type == 1 && !sps.delta_poc_zero {
            h.delta_poc[0] = r.se()?;
            if pps.pic_order_present {
                h.delta_poc[1] = r.se()?;
            }
        }
        if pps.redundant {
            h.redundant = r.ue()? > 0;
        }
        if kind == SliceKind::B {
            h.direct_spatial = r.flag();
        }
        let lists = match kind {
            SliceKind::I => 0,
            SliceKind::P => 1,
            SliceKind::B => 2,
        };
        if lists > 0 {
            if r.flag() {
                for n in &mut h.num_refs[..lists] {
                    *n = r.ue()? as usize + 1;
                }
            }
            if h.num_refs.iter().any(|&n| n > 32) {
                return Err(Error::Corrupt("too many references"));
            }
            for l in 0..lists {
                if r.flag() {
                    loop {
                        match r.ue()? {
                            op @ 0..=2 => h.reorder[l].push((op, r.ue()?)),
                            3 => break,
                            _ => return Err(Error::Corrupt("bad reference list")),
                        }
                        if h.reorder[l].len() > 66 {
                            return Err(Error::Corrupt("bad reference list"));
                        }
                    }
                }
            }
        }
        if (kind == SliceKind::P && pps.weighted) || (kind == SliceKind::B && pps.weighted_bipred == 1) {
            let denom = [r.ue()?, r.ue()?];
            if denom.iter().any(|&d| d > 7) {
                return Err(Error::Corrupt("bad weights"));
            }
            let mut w = [vec![], vec![]];
            for l in 0..lists {
                for _ in 0..h.num_refs[l] {
                    let mut e: Weights = [(1 << denom[0], 0), (1 << denom[1], 0), (1 << denom[1], 0)];
                    if r.flag() {
                        e[0] = (r.se()?, r.se()?);
                    }
                    if r.flag() {
                        e[1] = (r.se()?, r.se()?);
                        e[2] = (r.se()?, r.se()?);
                    }
                    w[l].push(e);
                }
            }
            h.weights = Some((denom, w));
        }
        if h.ref_idc != 0 {
            if idr {
                r.flag();
                h.long_term_idr = r.flag();
            } else if r.flag() {
                loop {
                    let op = r.ue()?;
                    let e = match op {
                        0 => break,
                        1 | 2 | 4 | 6 => (op, r.ue()?, 0),
                        3 => (op, r.ue()?, r.ue()?),
                        5 => (op, 0, 0),
                        _ => return Err(Error::Corrupt("bad reference marking")),
                    };
                    h.mmco.push(e);
                    if h.mmco.len() > 66 {
                        return Err(Error::Corrupt("bad reference marking"));
                    }
                }
                if h.mmco.is_empty() {
                    h.mmco.push((2, u32::MAX, 0)); // adaptive marking without any changes
                }
            }
        }
        if pps.cabac && kind != SliceKind::I {
            h.cabac_init = r.ue()? as usize + 1;
            if h.cabac_init > 3 {
                return Err(Error::Corrupt("bad cabac_init_idc"));
            }
        }
        h.qp = pps.qp + r.se()?;
        if !(0..=51).contains(&h.qp) {
            return Err(Error::Corrupt("bad QP"));
        }
        if pps.deblock_control {
            h.deblock_mode = r.ue()?;
            if h.deblock_mode != 1 {
                h.alpha_offset = r.se()? * 2;
                h.beta_offset = r.se()? * 2;
            }
        }
        Ok(h)
    }
}

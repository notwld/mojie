//! A from-scratch H.264 / AVC decoder.
//!
//! Covers 8-bit 4:2:0 progressive video: Baseline (without FMO/ASO), Main and High
//! profile, CAVLC and CABAC, I/P/B slices, all prediction modes and the deblocking
//! filter. Output is bit-exact. Anything else returns `Error::Unsupported`.
//!
//! With a `vaapi::Device`, this module only parses headers and tracks reference pictures,
//! and the graphics chip does the rest.

mod bits;
mod cabac_tables;
mod deblock;
mod params;
mod recon;
mod slice;
mod tables;
pub mod vaapi;

pub use bits::unescape;
pub use params::Sps;

use bits::BitReader;
use params::{Pps, SliceHeader, SliceKind};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum Error {
    Unsupported(&'static str),
    Corrupt(&'static str),
    /// The graphics chip or its driver failed.
    Hardware(String),
}

impl From<String> for Error {
    fn from(e: String) -> Error {
        Error::Hardware(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Unsupported(s) => write!(f, "unsupported H.264 feature: {s}"),
            Error::Corrupt(s) => write!(f, "damaged H.264 data: {s}"),
            Error::Hardware(s) => write!(f, "{s}"),
        }
    }
}

pub type Res<T> = Result<T, Error>;
type Mv = [i16; 2];

/// A decoded frame, plus the motion data that later B-frames may refer to.
pub struct Picture {
    /// Coded size; a multiple of 16. See `Sps` for the visible part.
    pub width: usize,
    pub height: usize,
    /// Y, Cb, Cr. Strides are `width`, `width / 2`, `width / 2`.
    pub planes: [Vec<u8>; 3],
    /// The VA-API surface that holds the picture instead of `planes`, if decoded in hardware.
    pub surface: u32,
    id: i32,
    poc: i32,
    /// Picture order counts of the top and bottom field; `poc` is the smaller one.
    pocs: [i32; 2],
    /// Per 4x4 block.
    mv: [Vec<Mv>; 2],
    /// Per 8x8 block: reference index and the id of that picture, -1 if unused.
    ref_idx: [Vec<i8>; 2],
    ref_id: [Vec<i32>; 2],
}

impl Picture {
    fn new(mbw: usize, mbh: usize) -> Picture {
        let n = mbw * mbh;
        Picture {
            width: mbw * 16,
            height: mbh * 16,
            planes: [vec![0; n * 256], vec![128; n * 64], vec![128; n * 64]],
            surface: 0,
            id: 0,
            poc: 0,
            pocs: [0; 2],
            mv: [vec![[0; 2]; n * 16], vec![[0; 2]; n * 16]],
            ref_idx: [vec![-1; n * 4], vec![-1; n * 4]],
            ref_id: [vec![-1; n * 4], vec![-1; n * 4]],
        }
    }

    /// A picture whose contents live in video memory.
    fn in_hardware(mbw: usize, mbh: usize, surface: u32) -> Picture {
        Picture { width: mbw * 16, height: mbh * 16, surface, ..Picture::new(0, 0) }
    }
}

/// A picture that can be referenced.
#[derive(Clone)]
struct Reference {
    pic: Arc<Picture>,
    frame_num: i32,
    /// PicNum: frame_num adjusted for wrap-around, relative to the current frame.
    pic_num: i32,
    long_term: Option<i32>,
}

/// What a macroblock leaves behind for its neighbours and the deblocking filter.
#[derive(Clone)]
struct MbInfo {
    /// Slice number inside the picture, -1 if not decoded yet.
    slice: i32,
    kind: MbKind,
    skip: bool,
    /// B_Skip or B_Direct_16x16.
    direct: bool,
    transform8: bool,
    qp: u8,
    cbp: u8,
    /// coded_block_flag of the DC blocks: bit 0 luma, 1 Cb, 2 Cr.
    cbf_dc: u8,
    chroma_mode: u8,
    /// Per list, 4 bits: is ref_idx > 0 (not counting direct blocks)?
    ref_gt0: [u8; 2],
    /// Non-zero coefficients: 16 luma, 4 Cb, 4 Cr blocks in raster order.
    nnz: [u8; 24],
    intra_modes: [i8; 16],
    mvd: [[[u8; 2]; 16]; 2],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MbKind {
    I4x4,
    I8x8,
    I16x16,
    Pcm,
    Inter,
}

const EMPTY_MB: MbInfo = MbInfo {
    slice: -1,
    kind: MbKind::Inter,
    skip: false,
    direct: false,
    transform8: false,
    qp: 0,
    cbp: 0,
    cbf_dc: 0,
    chroma_mode: 0,
    ref_gt0: [0; 2],
    nnz: [0; 24],
    intra_modes: [2; 16],
    mvd: [[[0; 2]; 16]; 2],
};

/// Deblocking settings of one slice.
#[derive(Clone, Copy)]
struct DeblockParams {
    mode: u32,
    alpha_offset: i32,
    beta_offset: i32,
    chroma_offset: [i32; 2],
}

#[derive(Default)]
pub struct Decoder {
    hardware: Option<vaapi::Device>,
    sps: Vec<Option<Arc<Sps>>>,
    pps: Vec<Option<Arc<Pps>>>,
    active: Option<Arc<Sps>>,
    refs: Vec<Reference>,
    pool: Vec<Arc<Picture>>,
    mbs: Vec<MbInfo>,
    slices: Vec<DeblockParams>,
    rbsp: Vec<u8>,
    next_id: i32,
    // Picture order count state.
    prev_poc_msb: i32,
    prev_poc_lsb: i32,
    prev_frame_num: i32,
    prev_frame_num_offset: i32,
    prev_ref_frame_num: i32,
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// Decodes on the graphics chip.
    pub fn in_hardware(device: vaapi::Device) -> Decoder {
        Decoder { hardware: Some(device), ..Decoder::default() }
    }

    pub fn hardware(&self) -> Option<&vaapi::Device> {
        self.hardware.as_ref()
    }

    pub fn sps(&self) -> Option<&Sps> {
        self.active.as_deref().or_else(|| self.sps.iter().flatten().next().map(|s| &**s))
    }

    /// Feeds one parameter set NAL unit (from the MP4 header).
    pub fn parameter_set(&mut self, nal: &[u8]) -> Res<()> {
        let mut rbsp = Vec::new();
        unescape(nal, &mut rbsp);
        if rbsp.is_empty() {
            return Ok(());
        }
        let mut r = BitReader::new(&rbsp[1..]);
        match nal[0] & 31 {
            7 => {
                let s = Sps::parse(&mut r)?;
                put(&mut self.sps, s.id, Arc::new(s));
            }
            8 => {
                let p = Pps::parse(&mut r, &self.sps)?;
                put(&mut self.pps, p.id, Arc::new(p));
            }
            _ => {}
        }
        Ok(())
    }

    /// Decodes one frame (all NAL units of an access unit).
    pub fn decode(&mut self, nals: &[&[u8]]) -> Res<Option<Arc<Picture>>> {
        let mut current: Option<(Picture, SliceHeader)> = None;
        for nal in nals.iter().filter(|n| n.len() > 1) {
            match nal[0] & 31 {
                7 | 8 => self.parameter_set(nal)?,
                2..=4 => return Err(Error::Unsupported("data partitioning")),
                1 | 5 => {
                    let mut rbsp = std::mem::take(&mut self.rbsp);
                    unescape(nal, &mut rbsp);
                    let result = self.slice(nal, &rbsp, &mut current);
                    self.rbsp = rbsp;
                    if let Err(e) = result {
                        self.pool.extend(current.map(|(pic, _)| Arc::new(pic)));
                        return Err(e);
                    }
                }
                _ => {}
            }
        }
        let Some((mut pic, hdr)) = current else { return Ok(None) };
        match &mut self.hardware {
            Some(hw) => {
                if let Err(e) = hw.end(pic.surface) {
                    self.pool.push(Arc::new(pic));
                    return Err(Error::Hardware(e));
                }
            }
            None => deblock::picture(&mut pic, &self.mbs, &self.slices),
        }
        if hdr.mmco.iter().any(|m| m.0 == 5) {
            pic.pocs = pic.pocs.map(|p| p - pic.poc);
            pic.poc = 0;
        }
        let pic = Arc::new(pic);
        self.finish(pic.clone(), &hdr);
        Ok(Some(pic))
    }

    fn slice(&mut self, nal: &[u8], rbsp: &[u8], current: &mut Option<(Picture, SliceHeader)>) -> Res<()> {
        let mut r = BitReader::new(&rbsp[1..]);
        let hdr = SliceHeader::parse(&mut r, rbsp[0], &self.sps, &self.pps)?;
        if hdr.redundant {
            return Ok(());
        }
        let (sps, pps) = (hdr.sps.clone(), hdr.pps.clone());
        if current.is_none() {
            self.start_picture(&hdr, &sps)?;
            let pocs = self.picture_order_count(&hdr, &sps);
            let mut pic = self.take_picture(&sps)?;
            pic.pocs = pocs;
            pic.poc = pocs[0].min(pocs[1]);
            pic.id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1) & i32::MAX;
            let begun = self.hardware.as_mut().map(|hw| hw.begin(&pic, &hdr, &self.refs));
            *current = Some((pic, hdr.clone()));
            begun.transpose()?;
        }
        let pic = &mut current.as_mut().unwrap().0;
        if pic.width != sps.mb_width * 16 || pic.height != sps.mb_height * 16 {
            return Err(Error::Corrupt("size changed inside a frame"));
        }
        let lists = self.ref_lists(&hdr, pic.poc, &sps)?;
        if let Some(hw) = &mut self.hardware {
            return Ok(hw.slice(nal, 8 + r.pos, &hdr, &lists)?);
        }
        let slice_no = self.slices.len() as i32;
        self.slices.push(DeblockParams {
            mode: hdr.deblock_mode,
            alpha_offset: hdr.alpha_offset,
            beta_offset: hdr.beta_offset,
            chroma_offset: pps.chroma_offset,
        });
        slice::decode(r, &hdr, pic, &mut self.mbs, lists, slice_no)
    }

    fn take_picture(&mut self, sps: &Sps) -> Res<Picture> {
        // Reuse the memory of a picture nobody needs any more.
        if let Some(i) = self.pool.iter().position(|p| Arc::strong_count(p) == 1) {
            if let Ok(p) = Arc::try_unwrap(self.pool.swap_remove(i)) {
                if p.width == sps.mb_width * 16 && p.height == sps.mb_height * 16 {
                    return Ok(p);
                }
            }
        }
        Ok(match &mut self.hardware {
            Some(hw) => Picture::in_hardware(sps.mb_width, sps.mb_height, hw.surface()?),
            None => Picture::new(sps.mb_width, sps.mb_height),
        })
    }

    fn start_picture(&mut self, hdr: &SliceHeader, sps: &Arc<Sps>) -> Res<()> {
        let same = self.active.as_ref().is_some_and(|a| Arc::ptr_eq(a, sps));
        if !same {
            if !hdr.idr && self.active.is_none() {
                return Err(Error::Corrupt("video does not start with a key frame"));
            }
            let resized =
                self.active.as_ref().is_none_or(|a| (a.mb_width, a.mb_height) != (sps.mb_width, sps.mb_height));
            if resized {
                self.refs.clear();
                self.pool.clear();
                match &mut self.hardware {
                    Some(hw) => hw.configure(sps.mb_width * 16, sps.mb_height * 16)?,
                    None => self.mbs = vec![EMPTY_MB; sps.mb_width * sps.mb_height],
                }
            }
            self.active = Some(sps.clone());
        }
        for mb in &mut self.mbs {
            mb.slice = -1;
        }
        self.slices.clear();
        if hdr.idr {
            self.refs.clear();
            self.prev_ref_frame_num = 0;
            return Ok(());
        }
        // Fill gaps in frame_num with copies of the latest reference.
        let max = 1 << sps.log2_max_frame_num;
        if hdr.frame_num != self.prev_ref_frame_num {
            let mut num = (self.prev_ref_frame_num + 1) % max;
            let gap = (hdr.frame_num - num).rem_euclid(max);
            if gap > 0 && gap <= max / 2 {
                if gap > sps.max_refs as i32 {
                    num = (hdr.frame_num - sps.max_refs as i32).rem_euclid(max);
                }
                while num != hdr.frame_num {
                    let latest = self.refs.last().map(|r| r.pic.clone());
                    let Some(pic) = latest else { break };
                    self.slide_window(num, sps);
                    self.refs.push(Reference { pic, frame_num: num, pic_num: 0, long_term: None });
                    self.prev_frame_num = num;
                    num = (num + 1) % max;
                }
            }
        }
        Ok(())
    }

    fn picture_order_count(&mut self, h: &SliceHeader, sps: &Sps) -> [i32; 2] {
        let max_num = 1 << sps.log2_max_frame_num;
        let offset = if h.idr {
            0
        } else if self.prev_frame_num > h.frame_num {
            self.prev_frame_num_offset + max_num
        } else {
            self.prev_frame_num_offset
        };
        let is_ref = h.ref_idc != 0;
        let poc = match sps.poc_type {
            0 => {
                if h.idr {
                    self.prev_poc_msb = 0;
                    self.prev_poc_lsb = 0;
                }
                let max = 1 << sps.log2_max_poc_lsb;
                let msb = if h.poc_lsb < self.prev_poc_lsb && self.prev_poc_lsb - h.poc_lsb >= max / 2 {
                    self.prev_poc_msb + max
                } else if h.poc_lsb > self.prev_poc_lsb && h.poc_lsb - self.prev_poc_lsb > max / 2 {
                    self.prev_poc_msb - max
                } else {
                    self.prev_poc_msb
                };
                if is_ref {
                    self.prev_poc_msb = msb;
                    self.prev_poc_lsb = h.poc_lsb;
                }
                let top = msb + h.poc_lsb;
                [top, top + h.delta_poc_bottom]
            }
            1 => {
                let cycle = &sps.ref_frame_offsets;
                let n = cycle.len() as i32;
                let mut abs = if n != 0 { offset + h.frame_num } else { 0 };
                if !is_ref && abs > 0 {
                    abs -= 1;
                }
                let mut poc = 0;
                if abs > 0 {
                    let whole = (abs - 1) / n;
                    let rest = ((abs - 1) % n) as usize;
                    poc = whole * cycle.iter().sum::<i32>() + cycle[..=rest].iter().sum::<i32>();
                }
                if !is_ref {
                    poc += sps.offset_non_ref;
                }
                let top = poc + h.delta_poc[0];
                [top, top + sps.offset_top_bottom + h.delta_poc[1]]
            }
            _ if h.idr => [0; 2],
            _ => [2 * (offset + h.frame_num) - !is_ref as i32; 2],
        };
        self.prev_frame_num = h.frame_num;
        self.prev_frame_num_offset = offset;
        poc
    }

    fn ref_lists(&mut self, h: &SliceHeader, poc: i32, sps: &Sps) -> Res<[Vec<Reference>; 2]> {
        if h.kind == SliceKind::I {
            return Ok([vec![], vec![]]);
        }
        let max = 1 << sps.log2_max_frame_num;
        for r in &mut self.refs {
            r.pic_num = if r.frame_num > h.frame_num { r.frame_num - max } else { r.frame_num };
        }
        let mut long: Vec<_> = self.refs.iter().filter(|r| r.long_term.is_some()).cloned().collect();
        long.sort_by_key(|r| r.long_term);
        let mut short: Vec<_> = self.refs.iter().filter(|r| r.long_term.is_none()).cloned().collect();
        let mut lists = [vec![], vec![]];
        if h.kind == SliceKind::P {
            short.sort_by_key(|r| -r.pic_num);
            lists[0] = [short, long].concat();
        } else {
            short.sort_by_key(|r| r.pic.poc);
            let split = short.partition_point(|r| r.pic.poc < poc);
            let before: Vec<_> = short[..split].iter().rev().cloned().collect();
            let after = short[split..].to_vec();
            lists[0] = [before.clone(), after.clone(), long.clone()].concat();
            lists[1] = [after, before, long].concat();
            let same = lists[0].iter().zip(&lists[1]).all(|(a, b)| a.pic.id == b.pic.id);
            if lists[1].len() > 1 && same {
                lists[1].swap(0, 1);
            }
        }
        for (l, list) in lists.iter_mut().enumerate().take(1 + (h.kind == SliceKind::B) as usize) {
            let n = h.num_refs[l];
            list.truncate(n);
            self.reorder(list, &h.reorder[l], h.frame_num, max)?;
            list.truncate(n);
            // Missing references: repeat one instead of failing.
            let Some(fill) = list.first().or(self.refs.last()).cloned() else {
                return Err(Error::Corrupt("missing reference frame"));
            };
            list.resize(n, fill);
        }
        Ok(lists)
    }

    fn reorder(&self, list: &mut Vec<Reference>, ops: &[(u32, u32)], frame_num: i32, max: i32) -> Res<()> {
        let mut pred = frame_num;
        for (i, &(op, v)) in ops.iter().enumerate() {
            let found = if op == 2 {
                self.refs.iter().find(|r| r.long_term == Some(v as i32))
            } else {
                let diff = v as i32 + 1;
                pred = (if op == 0 { pred - diff } else { pred + diff }).rem_euclid(max);
                let num = if pred > frame_num { pred - max } else { pred };
                self.refs.iter().find(|r| r.long_term.is_none() && r.pic_num == num)
            };
            let Some(found) = found.cloned() else { continue };
            let same = |r: &Reference| r.long_term == found.long_term && r.pic_num == found.pic_num;
            if let Some(old) = list.iter().skip(i).position(same) {
                list.remove(i + old);
            }
            list.insert(i.min(list.len()), found);
        }
        Ok(())
    }

    fn slide_window(&mut self, frame_num: i32, sps: &Sps) {
        let max = 1 << sps.log2_max_frame_num;
        while self.refs.len() >= sps.max_refs.max(1) {
            let wrapped = |r: &Reference| if r.frame_num > frame_num { r.frame_num - max } else { r.frame_num };
            let oldest = (0..self.refs.len())
                .filter(|&i| self.refs[i].long_term.is_none())
                .min_by_key(|&i| wrapped(&self.refs[i]));
            self.refs.remove(oldest.unwrap_or(0));
        }
    }

    /// Reference marking after a picture is complete.
    fn finish(&mut self, pic: Arc<Picture>, h: &SliceHeader) {
        self.pool.push(pic.clone());
        if h.ref_idc == 0 {
            return;
        }
        let sps = h.sps.clone();
        let mut entry = Reference { pic, frame_num: h.frame_num, pic_num: 0, long_term: None };
        self.prev_ref_frame_num = h.frame_num;
        if h.idr {
            entry.long_term = h.long_term_idr.then_some(0);
        } else if h.mmco.is_empty() {
            self.slide_window(h.frame_num, &sps);
        } else {
            let max = 1 << sps.log2_max_frame_num;
            for r in &mut self.refs {
                r.pic_num = if r.frame_num > h.frame_num { r.frame_num - max } else { r.frame_num };
            }
            for &(op, a, b) in &h.mmco {
                let num = h.frame_num - (a as i32 + 1);
                match op {
                    1 => self.refs.retain(|r| r.long_term.is_some() || r.pic_num != num),
                    2 => self.refs.retain(|r| r.long_term != Some(a as i32)),
                    3 => {
                        self.refs.retain(|r| r.long_term != Some(b as i32));
                        let hit = self.refs.iter_mut().find(|r| r.long_term.is_none() && r.pic_num == num);
                        if let Some(r) = hit {
                            r.long_term = Some(b as i32);
                        }
                    }
                    4 => self.refs.retain(|r| r.long_term.is_none_or(|l| l < a as i32)),
                    5 => {
                        self.refs.clear();
                        entry.frame_num = 0;
                        self.prev_frame_num = 0;
                        self.prev_frame_num_offset = 0;
                        self.prev_ref_frame_num = 0;
                        self.prev_poc_msb = 0;
                        self.prev_poc_lsb = 0;
                    }
                    _ => {
                        self.refs.retain(|r| r.long_term != Some(a as i32));
                        entry.long_term = Some(a as i32);
                    }
                }
            }
            if self.refs.len() >= sps.max_refs.max(1) {
                self.slide_window(entry.frame_num, &sps); // only for damaged streams
            }
        }
        self.refs.push(entry);
    }
}

fn put<T>(list: &mut Vec<Option<T>>, i: usize, v: T) {
    if list.len() <= i {
        list.resize_with(i + 1, || None);
    }
    list[i] = Some(v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::Mp4;

    /// Every clip must decode to exactly what ffmpeg produces. The numbers are FNV-1a
    /// hashes of ffmpeg's raw yuv420p output.
    #[test]
    fn bit_exact() {
        let clips = [
            ("baseline", include_bytes!("../../tests/data/baseline.mp4") as &[u8], 0x0b54fcbfef190c03u64),
            ("cavlc_bframes", include_bytes!("../../tests/data/cavlc_bframes.mp4") as &[u8], 0x678def6c50bf8c30u64),
            ("cabac_temporal", include_bytes!("../../tests/data/cabac_temporal.mp4") as &[u8], 0xc9d7641d0723125du64),
            ("cabac_slices", include_bytes!("../../tests/data/cabac_slices.mp4") as &[u8], 0xf810736037a773c8u64),
        ];
        for (name, data, expected) in clips {
            let path = std::env::temp_dir().join(format!("mojie-{}-{name}.mp4", std::process::id()));
            std::fs::write(&path, data).unwrap();
            let mut mp4 = Mp4::open(&path).unwrap();
            let mut decoder = Decoder::new();
            mp4.parameter_sets.iter().for_each(|p| decoder.parameter_set(p).unwrap());
            let mut frames = vec![];
            let mut buf = vec![];
            for i in 0..mp4.samples.len() {
                mp4.read(i, &mut buf).unwrap();
                let pic = decoder.decode(&mp4.nals(&buf)).unwrap().unwrap();
                frames.push((mp4.samples[i].time, pic));
            }
            std::fs::remove_file(path).unwrap();
            frames.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (left, top, w, h) = decoder.sps().unwrap().crop;
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for (_, pic) in &frames {
                for (p, plane) in pic.planes.iter().enumerate() {
                    let s = (p > 0) as usize;
                    for row in plane.chunks(pic.width >> s).skip(top >> s).take(h >> s) {
                        for &b in &row[left >> s..(left + w) >> s] {
                            hash = (hash ^ b as u64).wrapping_mul(0x100_0000_01b3);
                        }
                    }
                }
            }
            assert_eq!(hash, expected, "{name}");
        }
    }

    /// The graphics chip must produce the same pictures. Skipped where it cannot decode.
    #[test]
    fn hardware_matches() {
        let clips = [
            ("baseline", include_bytes!("../../tests/data/baseline.mp4") as &[u8]),
            ("cavlc_bframes", include_bytes!("../../tests/data/cavlc_bframes.mp4") as &[u8]),
            ("cabac_temporal", include_bytes!("../../tests/data/cabac_temporal.mp4") as &[u8]),
            ("cabac_slices", include_bytes!("../../tests/data/cabac_slices.mp4") as &[u8]),
        ];
        for (name, data) in clips {
            let device = match vaapi::Device::open(std::path::Path::new("/dev/dri/renderD128")) {
                Ok(d) => d,
                Err(e) => return eprintln!("skipped: {e}"),
            };
            let path = std::env::temp_dir().join(format!("mojie-{}-hw-{name}.mp4", std::process::id()));
            std::fs::write(&path, data).unwrap();
            let mut mp4 = Mp4::open(&path).unwrap();
            let (mut soft, mut hard) = (Decoder::new(), Decoder::in_hardware(device));
            for p in &mp4.parameter_sets {
                soft.parameter_set(p).unwrap();
                hard.parameter_set(p).unwrap();
            }
            let mut buf = vec![];
            for i in 0..mp4.samples.len() {
                mp4.read(i, &mut buf).unwrap();
                let nals = mp4.nals(&buf);
                let a = soft.decode(&nals).unwrap().unwrap();
                let b = hard.decode(&nals).unwrap().unwrap();
                assert!(a.planes == hard.hardware().unwrap().read(&b), "{name}, frame {i}");
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Damaged input must give errors, never panics or endless loops.
    #[test]
    fn survives_damage() {
        let data = include_bytes!("../../tests/data/cabac_temporal.mp4");
        let path = std::env::temp_dir().join(format!("mojie-{}-damage.mp4", std::process::id()));
        let mut seed = 1u32;
        let mut random = move |n: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as usize % n
        };
        for _ in 0..300 {
            let mut bad = data.to_vec();
            for _ in 0..1 + random(12) {
                bad[random(data.len())] = random(256) as u8;
            }
            std::fs::write(&path, &bad).unwrap();
            let Ok(mut mp4) = Mp4::open(&path) else { continue };
            let mut decoder = Decoder::new();
            let sets = mp4.parameter_sets.clone();
            sets.iter().for_each(|p| _ = decoder.parameter_set(p));
            let mut buf = vec![];
            for i in 0..mp4.samples.len() {
                if mp4.read(i, &mut buf).is_ok() {
                    let _ = decoder.decode(&mp4.nals(&buf));
                }
            }
        }
        let _ = std::fs::remove_file(path);
    }
}

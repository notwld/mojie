//! The in-loop deblocking filter, run over a whole picture.

use super::tables::{chroma_qp, ALPHA, BETA, TC0};
use super::{DeblockParams, MbInfo, MbKind, Picture};

pub fn picture(pic: &mut Picture, mbs: &[MbInfo], slices: &[DeblockParams]) {
    let mbw = pic.width / 16;
    for (addr, mb) in mbs.iter().enumerate() {
        let Some(p) = usize::try_from(mb.slice).ok().and_then(|s| slices.get(s)) else { continue };
        if p.mode == 1 {
            continue;
        }
        let (mx, my) = (addr % mbw, addr / mbw);
        let neighbour = |ok: bool, back: usize| {
            let n = if ok { Some(&mbs[addr - back]) } else { None };
            n.filter(|n| n.slice >= 0 && (p.mode != 2 || n.slice == mb.slice))
        };
        let left = neighbour(mx > 0, 1);
        let top = neighbour(my > 0, mbw);
        for (vertical, other) in [(true, left), (false, top)] {
            for edge in 0..4 {
                if (edge == 0 && other.is_none()) || (edge & 1 == 1 && mb.transform8) {
                    continue;
                }
                let q = if edge == 0 { other.unwrap() } else { mb };
                let bs = strengths(pic, mb, q, mx, my, edge, vertical);
                if bs == [0; 4] {
                    continue;
                }
                let w = pic.width;
                let (pos, step, along) = if vertical {
                    (my * 16 * w + mx * 16 + edge * 4, 1, w)
                } else {
                    ((my * 16 + edge * 4) * w + mx * 16, w, 1)
                };
                let qp = (mb.qp as i32 + q.qp as i32 + 1) >> 1;
                filter::<4, false>(&mut pic.planes[0], pos, step, along, bs, qp, p);
                if edge & 1 == 0 {
                    let w = w / 2;
                    let (pos, step, along) = if vertical {
                        (my * 8 * w + mx * 8 + edge * 2, 1, w)
                    } else {
                        ((my * 8 + edge * 2) * w + mx * 8, w, 1)
                    };
                    for c in 0..2 {
                        let f = |m: &MbInfo| chroma_qp(m.qp as i32, p.chroma_offset[c]);
                        let qp = (f(mb) + f(q) + 1) >> 1;
                        filter::<2, true>(&mut pic.planes[1 + c], pos, step, along, bs, qp, p);
                    }
                }
            }
        }
    }
}

/// Boundary strength of the four 4-pixel segments along one edge.
fn strengths(pic: &Picture, mb: &MbInfo, other: &MbInfo, mx: usize, my: usize, edge: usize, vertical: bool) -> [u8; 4] {
    if mb.kind != MbKind::Inter || other.kind != MbKind::Inter {
        return [if edge == 0 { 4 } else { 3 }; 4];
    }
    let bw = pic.width / 4;
    let coded = |m: &MbInfo, x: usize, y: usize| {
        if m.transform8 {
            let i = y / 2 * 8 + x / 2 * 2;
            m.nnz[i] | m.nnz[i + 1] | m.nnz[i + 4] | m.nnz[i + 5] != 0
        } else {
            m.nnz[y * 4 + x] != 0
        }
    };
    let far =
        |a: [i16; 2], b: [i16; 2]| (a[0] as i32 - b[0] as i32).abs() >= 4 || (a[1] as i32 - b[1] as i32).abs() >= 4;
    std::array::from_fn(|i| {
        let (x, y) = if vertical { (edge, i) } else { (i, edge) };
        let (ox, oy) = if vertical { ((edge + 3) & 3, i) } else { (i, (edge + 3) & 3) };
        if coded(mb, x, y) || coded(other, ox, oy) {
            return 2;
        }
        let (gx, gy) = (mx * 4 + x, my * 4 + y);
        let (hx, hy) = if vertical { (gx - 1, gy) } else { (gx, gy - 1) };
        let motion = |x: usize, y: usize| {
            let r = y / 2 * (bw / 2) + x / 2;
            [0, 1].map(|l| {
                let id = pic.ref_id[l][r];
                (id, if id >= 0 { pic.mv[l][y * bw + x] } else { [0, 0] })
            })
        };
        let ([p0, p1], [q0, q1]) = (motion(gx, gy), motion(hx, hy));
        let straight = p0.0 == q0.0 && p1.0 == q1.0;
        let crossed = p0.0 == q1.0 && p1.0 == q0.0;
        let differs = match (straight, crossed) {
            (false, false) => true,
            (true, false) => far(p0.1, q0.1) || far(p1.1, q1.1),
            (false, true) => far(p0.1, q1.1) || far(p1.1, q0.1),
            (true, true) => (far(p0.1, q0.1) || far(p1.1, q1.1)) && (far(p0.1, q1.1) || far(p1.1, q0.1)),
        };
        differs as u8
    })
}

/// Filters one edge. `step` crosses the edge, `along` follows it; every strength
/// value covers `SEG` pixels.
fn filter<const SEG: usize, const CHROMA: bool>(
    s: &mut [u8],
    pos: usize,
    step: usize,
    along: usize,
    bs: [u8; 4],
    qp: i32,
    p: &DeblockParams,
) {
    let ia = (qp + p.alpha_offset).clamp(0, 51) as usize;
    let ib = (qp + p.beta_offset).clamp(0, 51) as usize;
    let (alpha, beta) = (ALPHA[ia] as i32, BETA[ib] as i32);
    if alpha == 0 || beta == 0 {
        return;
    }
    for (seg, &b) in bs.iter().enumerate().filter(|(_, b)| **b > 0) {
        for i in seg * SEG..(seg + 1) * SEG {
            let o = pos + i * along;
            let at = |k: usize| s[o + k * step] as i32;
            let back = |k: usize| s[o - k * step] as i32;
            let (q0, q1, p0, p1) = (at(0), at(1), back(1), back(2));
            if (p0 - q0).abs() >= alpha || (p1 - p0).abs() >= beta || (q1 - q0).abs() >= beta {
                continue;
            }
            if CHROMA {
                if b == 4 {
                    s[o - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
                    s[o] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
                } else {
                    let tc = TC0[ia][b as usize - 1] as i32 + 1;
                    let d = (((q0 - p0) * 4 + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                    s[o - step] = (p0 + d).clamp(0, 255) as u8;
                    s[o] = (q0 - d).clamp(0, 255) as u8;
                }
                continue;
            }
            let (q2, p2) = (at(2), back(3));
            let (ap, aq) = ((p2 - p0).abs() < beta, (q2 - q0).abs() < beta);
            if b == 4 {
                let strong = (p0 - q0).abs() < (alpha >> 2) + 2;
                if ap && strong {
                    let p3 = back(4);
                    s[o - step] = ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3) as u8;
                    s[o - 2 * step] = ((p2 + p1 + p0 + q0 + 2) >> 2) as u8;
                    s[o - 3 * step] = ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3) as u8;
                } else {
                    s[o - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
                }
                if aq && strong {
                    let q3 = s[o + 3 * step] as i32;
                    s[o] = ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3) as u8;
                    s[o + step] = ((p0 + q0 + q1 + q2 + 2) >> 2) as u8;
                    s[o + 2 * step] = ((2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3) as u8;
                } else {
                    s[o] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
                }
            } else {
                let tc0 = TC0[ia][b as usize - 1] as i32;
                let tc = tc0 + ap as i32 + aq as i32;
                let d = (((q0 - p0) * 4 + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                let mid = (p0 + q0 + 1) >> 1;
                if ap {
                    s[o - 2 * step] = (p1 + ((p2 + mid - 2 * p1) >> 1).clamp(-tc0, tc0)) as u8;
                }
                if aq {
                    s[o + step] = (q1 + ((q2 + mid - 2 * q1) >> 1).clamp(-tc0, tc0)) as u8;
                }
                s[o - step] = (p0 + d).clamp(0, 255) as u8;
                s[o] = (q0 - d).clamp(0, 255) as u8;
            }
        }
    }
}

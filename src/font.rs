//! TrueType outlines to anti-aliased glyphs, tuned for very small sizes.

pub struct Font {
    data: Vec<u8>,
    glyf: usize,
    loca: usize,
    long_loca: bool,
    hmtx: usize,
    num_hmetrics: usize,
    num_glyphs: usize,
    cmap: usize,
    units: f32,
}

/// All characters of a clip as coverage masks, sorted from least to most ink.
pub struct Atlas {
    pub cell_w: usize,
    pub cell_h: usize,
    /// `count` masks of cell_w * cell_h bytes.
    pub masks: Vec<u8>,
    /// Ink per character, 0 (emptiest) to 1 (fullest).
    pub ink: Vec<f32>,
}

type Point = (f32, f32);

impl Font {
    /// The built-in font: DejaVu Sans Mono Bold, reduced to ASCII.
    pub fn builtin() -> Font {
        Font::parse(include_bytes!("../assets/mono-bold.ttf").to_vec()).expect("built-in font")
    }

    pub fn parse(data: Vec<u8>) -> Result<Font, String> {
        let mut f = Font {
            data,
            glyf: 0,
            loca: 0,
            long_loca: false,
            hmtx: 0,
            num_hmetrics: 0,
            num_glyphs: 0,
            cmap: 0,
            units: 0.0,
        };
        // A font collection starts with a list of fonts; use the first.
        let base = if f.data.starts_with(b"ttcf") { f.u32(12) as usize } else { 0 };
        let table = |f: &Font, tag: &[u8; 4]| {
            (0..f.u16(base + 4) as usize)
                .map(|i| base + 12 + i * 16)
                .find(|&r| f.data.get(r..r + 4) == Some(tag))
                .map(|r| f.u32(r + 8) as usize)
                .ok_or_else(|| match tag {
                    b"glyf" => "this font has no TrueType outlines; use a .ttf file".to_string(),
                    _ => "not a usable TrueType font".to_string(),
                })
        };
        let head = table(&f, b"head")?;
        f.units = f.u16(head + 18) as f32;
        f.long_loca = f.u16(head + 50) != 0;
        f.glyf = table(&f, b"glyf")?;
        f.loca = table(&f, b"loca")?;
        f.hmtx = table(&f, b"hmtx")?;
        f.num_hmetrics = f.u16(table(&f, b"hhea")? + 34) as usize;
        f.num_glyphs = f.u16(table(&f, b"maxp")? + 4) as usize;
        let cmap = table(&f, b"cmap")?;
        // Pick the Unicode table that covers the most: format 12 before format 4.
        let subtables = (0..f.u16(cmap + 2) as usize).map(|i| cmap + f.u32(cmap + 8 + i * 8) as usize);
        f.cmap = subtables
            .filter(|&s| matches!(f.u16(s), 4 | 12))
            .max_by_key(|&s| f.u16(s))
            .ok_or("the font has no Unicode character map")?;
        if f.units < 16.0 || f.num_hmetrics == 0 {
            return Err("not a usable TrueType font".into());
        }
        Ok(f)
    }

    fn u8(&self, o: usize) -> u8 {
        self.data.get(o).copied().unwrap_or(0)
    }
    fn u16(&self, o: usize) -> u16 {
        (self.u8(o) as u16) << 8 | self.u8(o + 1) as u16
    }
    fn i16(&self, o: usize) -> i16 {
        self.u16(o) as i16
    }
    fn u32(&self, o: usize) -> u32 {
        (self.u16(o) as u32) << 16 | self.u16(o + 2) as u32
    }

    /// Glyph index of a character, 0 if missing.
    fn glyph(&self, c: char) -> usize {
        let (t, c) = (self.cmap, c as u32);
        if self.u16(t) == 12 {
            for i in 0..self.u32(t + 12) as usize {
                let g = t + 16 + i * 12;
                let (start, end) = (self.u32(g), self.u32(g + 4));
                if (start..=end).contains(&c) {
                    return (self.u32(g + 8) + c - start) as usize;
                }
            }
            return 0;
        }
        let n = self.u16(t + 6) as usize; // segment count * 2
        for i in (0..n).step_by(2) {
            let end = self.u16(t + 14 + i) as u32;
            if c > end {
                continue;
            }
            let start = self.u16(t + 16 + n + i) as u32;
            if c < start {
                return 0;
            }
            let delta = self.u16(t + 16 + 2 * n + i);
            let at = t + 16 + 3 * n + i;
            let range = self.u16(at) as usize;
            if range == 0 {
                return (c as u16).wrapping_add(delta) as usize;
            }
            let g = self.u16(at + range + (c - start) as usize * 2);
            return if g == 0 { 0 } else { g.wrapping_add(delta) as usize };
        }
        0
    }

    fn advance(&self, g: usize) -> f32 {
        self.u16(self.hmtx + g.min(self.num_hmetrics - 1) * 4) as f32
    }

    /// Closed contours of a glyph, as line segments in font units.
    fn outline(&self, g: usize, depth: usize, out: &mut Vec<Vec<Point>>) {
        if g >= self.num_glyphs || depth > 4 {
            return;
        }
        let at = |i: usize| {
            if self.long_loca {
                self.u32(self.loca + i * 4) as usize
            } else {
                self.u16(self.loca + i * 2) as usize * 2
            }
        };
        let (start, end) = (at(g), at(g + 1));
        if end <= start {
            return;
        }
        let p = self.glyf + start;
        let contours = self.i16(p);
        if contours < 0 {
            return self.composite(p + 10, depth, out);
        }
        let n = contours as usize;
        let ends: Vec<usize> = (0..n).map(|i| self.u16(p + 10 + i * 2) as usize).collect();
        let count = ends.last().map_or(0, |e| e + 1);
        let mut o = p + 10 + n * 2;
        o += 2 + self.u16(o) as usize; // skip hinting instructions
        let mut flags = Vec::with_capacity(count);
        while flags.len() < count && o < self.data.len() {
            let f = self.u8(o);
            o += 1;
            flags.push(f);
            if f & 8 != 0 {
                flags.extend(std::iter::repeat_n(f, self.u8(o) as usize));
                o += 1;
            }
        }
        if flags.len() < count {
            return;
        }
        let mut axis = |short: u8, same: u8| {
            let mut v = 0i32;
            let coords: Vec<f32> = flags[..count]
                .iter()
                .map(|f| {
                    if f & short != 0 {
                        let d = self.u8(o) as i32;
                        o += 1;
                        v += if f & same != 0 { d } else { -d };
                    } else if f & same == 0 {
                        v += self.i16(o) as i32;
                        o += 2;
                    }
                    v as f32
                })
                .collect();
            coords
        };
        let xs = axis(2, 16);
        let ys = axis(4, 32);
        let mut first = 0;
        for end in ends {
            if end >= first {
                let pts: Vec<_> = (first..=end).map(|i| ((xs[i], ys[i]), flags[i] & 1 != 0)).collect();
                out.push(flatten(&pts));
            }
            first = end + 1;
        }
    }

    fn composite(&self, mut o: usize, depth: usize, out: &mut Vec<Vec<Point>>) {
        loop {
            let (flags, g) = (self.u16(o), self.u16(o + 2) as usize);
            o += 4;
            let (dx, dy);
            if flags & 1 != 0 {
                (dx, dy) = (self.i16(o) as f32, self.i16(o + 2) as f32);
                o += 4;
            } else {
                (dx, dy) = (self.u8(o) as i8 as f32, self.u8(o + 1) as i8 as f32);
                o += 2;
            }
            let fixed = |o: usize| self.i16(o) as f32 / 16384.0;
            let mut m = [1.0, 0.0, 0.0, 1.0];
            if flags & 8 != 0 {
                m = [fixed(o), 0.0, 0.0, fixed(o)];
                o += 2;
            } else if flags & 0x40 != 0 {
                m = [fixed(o), 0.0, 0.0, fixed(o + 2)];
                o += 4;
            } else if flags & 0x80 != 0 {
                m = [fixed(o), fixed(o + 2), fixed(o + 4), fixed(o + 6)];
                o += 8;
            }
            let mut part = vec![];
            self.outline(g, depth + 1, &mut part);
            for c in &mut part {
                for p in c.iter_mut() {
                    *p = (p.0 * m[0] + p.1 * m[2] + dx, p.0 * m[1] + p.1 * m[3] + dy);
                }
            }
            out.append(&mut part);
            if flags & 0x20 == 0 || out.len() > 500 {
                return;
            }
        }
    }

    /// Height of a flat-topped letter in font units.
    fn height_of(&self, c: char) -> Option<f32> {
        let mut o = vec![];
        self.outline(self.glyph(c), 0, &mut o);
        o.iter().flatten().map(|p| p.1).reduce(f32::max).filter(|h| *h > 0.0)
    }

    /// Draws every character at `size` pixels per em.
    pub fn atlas(&self, chars: &[char], size: f32) -> Result<Atlas, String> {
        let missing: String = chars.iter().filter(|&&c| self.glyph(c) == 0).collect();
        if !missing.is_empty() {
            return Err(format!("the font has no \"{missing}\"; choose another one with --font"));
        }
        let scale = size / self.units;
        let advance = chars.iter().map(|&c| self.advance(self.glyph(c))).fold(1.0, f32::max);
        let cell_w = (advance * scale).round().max(1.0) as usize;
        let sx = cell_w as f32 / advance;
        // Snap the tops of small and capital letters to whole pixels. Without this,
        // tiny text turns into grey mush.
        let xh = self.height_of('x').unwrap_or(self.units * 0.5);
        let cap = self.height_of('H').unwrap_or(self.units * 0.7).max(xh + 1.0);
        let snap = |h: f32| (h * scale).round().max(1.0);
        let (xh_px, cap_px) = (snap(xh), snap(cap).max(snap(xh) + 1.0));
        let fit = |y: f32| {
            if y <= 0.0 {
                y * scale
            } else if y <= xh {
                y * xh_px / xh
            } else if y <= cap {
                xh_px + (y - xh) * (cap_px - xh_px) / (cap - xh)
            } else {
                cap_px + (y - cap) * scale
            }
        };
        let shapes: Vec<Vec<Vec<Point>>> = chars
            .iter()
            .map(|&c| {
                let mut o = vec![];
                self.outline(self.glyph(c), 0, &mut o);
                o.iter().map(|c| c.iter().map(|p| (p.0 * sx, fit(p.1))).collect()).collect()
            })
            .collect();
        // The cell is as tall as the tallest and deepest characters need.
        let ys = || shapes.iter().flatten().flatten().map(|p| p.1);
        let top = (ys().fold(1.0, f32::max) - 0.2).ceil();
        let bottom = (ys().fold(0.0, f32::min) + 0.2).floor();
        let cell_h = (top - bottom) as usize;
        let mut glyphs: Vec<(f32, Vec<u8>)> = shapes
            .iter()
            .map(|s| {
                let m = rasterize(s, cell_w, cell_h, top);
                (m.iter().map(|&v| v as f32).sum::<f32>(), m)
            })
            .collect();
        glyphs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (lo, hi) = (glyphs[0].0, glyphs[glyphs.len() - 1].0);
        let ink = glyphs.iter().map(|g| (g.0 - lo) / (hi - lo).max(1.0)).collect();
        // Tiny letters are mostly gaps, so stretch them to full brightness.
        let mut fullest = glyphs[glyphs.len() - 1].1.clone();
        fullest.sort_unstable();
        let peak = (fullest[fullest.len() * 9 / 10] as u32).max(1);
        let masks = glyphs.iter().flat_map(|g| &g.1).map(|&v| (v as u32 * 255 / peak).min(255) as u8).collect();
        Ok(Atlas { cell_w, cell_h, masks, ink })
    }
}

/// Turns a contour of on/off-curve points into line segments.
fn flatten(pts: &[(Point, bool)]) -> Vec<Point> {
    let n = pts.len();
    let mid = |a: Point, b: Point| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    // Start on the curve.
    let start = pts.iter().position(|p| p.1);
    let first = match start {
        Some(i) => pts[i].0,
        None => mid(pts[0].0, pts[n - 1].0),
    };
    let from = start.map_or(0, |i| i + 1);
    let mut out = vec![first];
    let mut last = first;
    let mut control: Option<Point> = None;
    let mut curve = |a: Point, c: Point, b: Point| {
        for i in 1..=8 {
            let t = i as f32 / 8.0;
            let u = 1.0 - t;
            let f = |a: f32, c: f32, b: f32| u * u * a + 2.0 * u * t * c + t * t * b;
            out.push((f(a.0, c.0, b.0), f(a.1, c.1, b.1)));
        }
    };
    let rest = (0..n).map(|i| pts[(from + i) % n]).chain([(first, true)]);
    for (p, on) in rest {
        match (control, on) {
            (None, true) => {
                curve(last, mid(last, p), p);
                last = p;
            }
            (None, false) => control = Some(p),
            (Some(c), true) => {
                curve(last, c, p);
                last = p;
                control = None;
            }
            (Some(c), false) => {
                let m = mid(c, p);
                curve(last, c, m);
                last = m;
                control = Some(p);
            }
        }
    }
    out
}

/// Exact-area anti-aliasing: each edge adds its signed coverage to the pixels it
/// crosses, and a running sum along the row fills the inside.
fn rasterize(contours: &[Vec<Point>], w: usize, h: usize, top: f32) -> Vec<u8> {
    let mut acc = vec![0f32; (w + 2) * h];
    for c in contours {
        for s in c.windows(2) {
            let (a, b) = ((s[0].0, top - s[0].1), (s[1].0, top - s[1].1));
            if a.1 == b.1 {
                continue;
            }
            let (dir, p, q) = if a.1 < b.1 { (1.0, a, b) } else { (-1.0, b, a) };
            let slope = (q.0 - p.0) / (q.1 - p.1);
            let (y0, y1) = (p.1.max(0.0), q.1.min(h as f32));
            let mut y = y0;
            while y < y1 {
                let row = y as usize;
                let next = (row as f32 + 1.0).min(y1);
                let dy = next - y;
                let clamp = |x: f32| x.clamp(0.0, w as f32);
                let (xa, xb) = (clamp(p.0 + (y - p.1) * slope), clamp(p.0 + (next - p.1) * slope));
                let (l, r) = if xa < xb { (xa, xb) } else { (xb, xa) };
                let line = &mut acc[row * (w + 2)..][..w + 2];
                let (first, last) = (l as usize, (r.ceil() as usize).max(l as usize + 1));
                // Share of the edge that is left of each pixel boundary.
                let mut before = 0.0;
                for x in first..last {
                    let right = x as f32 + 1.0;
                    // Average coverage of pixel x by the area right of the edge.
                    let cover = if r - l < 1e-6 {
                        right - l
                    } else {
                        let (e0, e1) = (l.max(x as f32), r.min(right));
                        let passed = (e0 - l) / (r - l);
                        let inside = (e1 - e0) / (r - l);
                        passed + inside * (right - (e0 + e1) / 2.0)
                    };
                    line[x] += dir * dy * (cover - before);
                    before = cover;
                }
                line[last] += dir * dy * (1.0 - before);
                y = next;
            }
        }
    }
    let mut out = Vec::with_capacity(w * h);
    for row in acc.chunks(w + 2) {
        let mut sum = 0.0;
        for v in &row[..w] {
            sum += v;
            out.push((sum.abs().min(1.0) * 255.0 + 0.5) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_coverage() {
        let c = vec![vec![(0.5, 0.0), (2.5, 0.0), (2.5, 2.0), (0.5, 2.0), (0.5, 0.0)]];
        assert_eq!(rasterize(&c, 4, 2, 2.0), [128, 255, 128, 0, 128, 255, 128, 0]);
    }

    #[test]
    fn diagonal_coverage() {
        let c = vec![vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 0.0)]];
        assert_eq!(rasterize(&c, 2, 2, 2.0), [0, 128, 128, 255]);
    }

    #[test]
    fn builtin_font_has_all_of_ascii() {
        let chars: Vec<char> = (' '..='~').collect();
        for size in [4.0, 6.0, 8.0, 12.0, 20.0] {
            let a = Font::builtin().atlas(&chars, size).unwrap();
            assert_eq!(a.masks.len(), 95 * a.cell_w * a.cell_h);
            assert!(a.ink.windows(2).all(|w| w[0] <= w[1]) && a.ink[1] > 0.0);
        }
    }
}

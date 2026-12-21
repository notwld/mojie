//! Video in, letter grid out.

use crate::clip::{Cell, Header, Writer};
use crate::font::Font;
use crate::h264::{self, Decoder, Picture, Sps};
use crate::mp4::Mp4;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Options {
    pub font_size: f32,
    pub font: Option<PathBuf>,
    /// None = use the video's colours.
    pub color: Option<[u8; 3]>,
    pub background: [u8; 3],
    pub chars: String,
    pub gamma: f32,
    pub invert: bool,
    pub fps: Option<f64>,
    pub start: f64,
    pub duration: Option<f64>,
}

/// One frame, averaged down to one pixel per letter.
#[derive(Clone)]
struct Grid {
    /// Brightness 0-255.
    luma: Vec<f32>,
    rgb: Vec<[u8; 3]>,
}

/// The largest centred area of `size` with the shape of the letter grid.
fn cover(size: (usize, usize), grid_px: (usize, usize)) -> (f64, f64, f64, f64) {
    let (w, h) = (size.0 as f64, size.1 as f64);
    let ratio = grid_px.0 as f64 / grid_px.1 as f64;
    let (cw, ch) = if w / h > ratio { (h * ratio, h) } else { (w, w / ratio) };
    ((w - cw) / 2.0, (h - ch) / 2.0, cw, ch)
}

/// Box filter along one axis: for every output, its first input and the weights.
struct Axis(Vec<(usize, Vec<f32>)>);

impl Axis {
    fn new(start: f64, len: f64, n: usize, limit: usize) -> Axis {
        let step = len / n as f64;
        Axis(
            (0..n)
                .map(|i| {
                    let (a, b) = (start + i as f64 * step, start + (i + 1) as f64 * step);
                    let first = (a as usize).min(limit - 1);
                    let last = ((b.ceil() as usize).max(first + 1)).min(limit);
                    let mut w: Vec<f32> =
                        (first..last).map(|p| (b.min(p as f64 + 1.0) - a.max(p as f64)).max(0.0) as f32).collect();
                    let sum: f32 = w.iter().sum();
                    if sum > 0.0 {
                        w.iter_mut().for_each(|v| *v /= sum);
                    } else {
                        w[0] = 1.0;
                    }
                    (first, w)
                })
                .collect(),
        )
    }
}

/// Averages decoded pictures down to grids.
struct Shrinker {
    cols: usize,
    rows: usize,
    x: [Axis; 2],
    y: [Axis; 2],
    crop: (usize, usize),
    /// Cr to R, Cb to G, Cr to G, Cb to B.
    matrix: [f32; 4],
    full_range: bool,
}

impl Shrinker {
    fn new(sps: &Sps, cols: usize, rows: usize, grid_px: (usize, usize)) -> Shrinker {
        let (cx, cy, w, h) = sps.crop;
        let (x, y, cw, ch) = cover((w, h), grid_px);
        let half = |v: usize| v.div_ceil(2);
        // Unspecified colours: HD video uses BT.709, smaller video BT.601.
        let bt601 = matches!(sps.matrix, 4..=6) || (sps.matrix != 1 && h < 720);
        Shrinker {
            cols,
            rows,
            x: [Axis::new(x, cw, cols, w), Axis::new(x / 2.0, cw / 2.0, cols, half(w))],
            y: [Axis::new(y, ch, rows, h), Axis::new(y / 2.0, ch / 2.0, rows, half(h))],
            crop: (cx, cy),
            matrix: if bt601 { [1.402, -0.34414, -0.71414, 1.772] } else { [1.5748, -0.18732, -0.46812, 1.8556] },
            full_range: sps.full_range,
        }
    }

    fn plane(&self, pic: &Picture, p: usize) -> Vec<f32> {
        let s = (p > 0) as usize;
        let stride = pic.width >> s;
        let (x, y) = (&self.x[s].0, &self.y[s].0);
        let mut out = vec![0f32; self.cols * self.rows];
        let mut line = vec![0f32; stride];
        for ((first, weights), out) in y.iter().zip(out.chunks_mut(self.cols)) {
            line.fill(0.0);
            for (i, w) in weights.iter().enumerate() {
                let row = &pic.planes[p][((self.crop.1 >> s) + first + i) * stride..][..stride];
                for (l, &v) in line.iter_mut().zip(row) {
                    *l += v as f32 * w;
                }
            }
            for ((first, weights), out) in x.iter().zip(out) {
                let src = &line[(self.crop.0 >> s) + first..];
                *out = weights.iter().zip(src).map(|(w, v)| w * v).sum();
            }
        }
        out
    }

    fn luma(&self, pic: &Picture) -> Vec<f32> {
        let mut y = self.plane(pic, 0);
        if !self.full_range {
            y.iter_mut().for_each(|v| *v = ((*v - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0));
        }
        y
    }

    fn grid(&self, pic: &Picture, color: bool) -> Grid {
        let luma = self.luma(pic);
        let mut rgb = vec![];
        if color {
            let scale = if self.full_range { 1.0 } else { 255.0 / 224.0 };
            let (cb, cr) = (self.plane(pic, 1), self.plane(pic, 2));
            let m = self.matrix;
            rgb = (0..luma.len())
                .map(|i| {
                    let (b, r) = ((cb[i] - 128.0) * scale, (cr[i] - 128.0) * scale);
                    [m[0] * r, m[1] * b + m[2] * r, m[3] * b].map(|c| (luma[i] + c + 0.5).clamp(0.0, 255.0) as u8)
                })
                .collect();
        }
        Grid { luma, rgb }
    }
}

/// A source of grids. `each` gets every output frame in order.
trait Source {
    fn fps(&self) -> f64;
    /// Brightness samples from all over the video.
    fn sample(&mut self) -> Result<Vec<f32>, String>;
    fn frames(
        &mut self,
        fps: f64,
        color: bool,
        each: &mut dyn FnMut(&Grid, f32) -> Result<(), String>,
    ) -> Result<(), String>;
}

// ------------------------------------------------------------ built-in decoder

struct Native {
    mp4: Mp4,
    decoder: Decoder,
    shrinker: Shrinker,
    start: f64,
    end: f64,
}

impl Native {
    fn open(path: &Path, o: &Options, cols: usize, rows: usize, px: (usize, usize)) -> Result<Native, String> {
        let mut mp4 = Mp4::open(path)?;
        if !matches!(&mp4.codec[..], "avc1" | "avc3") {
            return Err(format!("the video uses the {} codec", mp4.codec.trim()));
        }
        let mut decoder = Decoder::new();
        for p in &mp4.parameter_sets {
            decoder.parameter_set(p).map_err(|e| e.to_string())?;
        }
        // Decode the first frame now, so unsupported video is noticed early.
        let mut buf = vec![];
        mp4.read(0, &mut buf)?;
        decoder.decode(&mp4.nals(&buf)).map_err(|e| e.to_string())?;
        let sps = decoder.sps().ok_or("the video has no H.264 header")?;
        let shrinker = Shrinker::new(sps, cols, rows, px);
        let end = o.duration.map_or(mp4.duration, |d| (o.start + d).min(mp4.duration));
        if o.start >= end {
            return Err(format!("--start is past the end of the video ({:.1} s)", mp4.duration));
        }
        Ok(Native { mp4, decoder, shrinker, start: o.start, end })
    }

    fn decode(&mut self, i: usize, buf: &mut Vec<u8>) -> Result<Option<std::sync::Arc<Picture>>, h264::Error> {
        self.mp4.read(i, buf).map_err(|_| h264::Error::Corrupt("unreadable frame"))?;
        self.decoder.decode(&self.mp4.nals(buf))
    }

    fn restart(&mut self) {
        self.decoder = Decoder::new();
        for p in &self.mp4.parameter_sets {
            let _ = self.decoder.parameter_set(p);
        }
    }
}

impl Source for Native {
    fn fps(&self) -> f64 {
        self.mp4.samples.len() as f64 / self.mp4.duration.max(1e-3)
    }

    fn sample(&mut self) -> Result<Vec<f32>, String> {
        let s = &self.mp4.samples;
        let mut keys: Vec<usize> =
            (0..s.len()).filter(|&i| s[i].key && s[i].time >= self.start && s[i].time < self.end).collect();
        if keys.is_empty() {
            keys = (0..s.len()).rfind(|&i| s[i].key && s[i].time < self.end).into_iter().collect();
        }
        let step = keys.len().div_ceil(24).max(1);
        let (mut out, mut buf) = (vec![], vec![]);
        for i in keys.into_iter().step_by(step) {
            self.restart();
            if let Ok(Some(p)) = self.decode(i, &mut buf) {
                out.extend(self.shrinker.luma(&p));
            }
        }
        Ok(out)
    }

    fn frames(
        &mut self,
        fps: f64,
        color: bool,
        each: &mut dyn FnMut(&Grid, f32) -> Result<(), String>,
    ) -> Result<(), String> {
        let s = &self.mp4.samples;
        let mut order: Vec<usize> = (0..s.len()).collect();
        order.sort_by(|&a, &b| s[a].time.total_cmp(&s[b].time));
        // Which source frame does every output frame show?
        let total = ((self.end - self.start) * fps).round().max(1.0) as usize;
        let (mut plan, mut at) = (Vec::with_capacity(total), 0);
        for k in 0..total {
            let t = self.start + (k as f64 + 0.5) / fps;
            while at + 1 < order.len() && s[order[at + 1]].time <= t {
                at += 1;
            }
            plan.push(order[at]);
        }
        let mut uses = vec![0usize; s.len()];
        plan.iter().for_each(|&i| uses[i] += 1);
        let first = plan.iter().copied().min().unwrap();
        let last = plan.iter().copied().max().unwrap();
        let from = (0..=first).rev().find(|&i| s[i].key).unwrap_or(0);

        self.restart();
        let mut waiting = std::collections::HashMap::new();
        let mut previous: Option<Grid> = None;
        let (mut buf, mut shown, mut damaged) = (vec![], 0, 0);
        for i in from..=last {
            // Frames nobody needs and nobody refers to can be skipped.
            if uses[i] == 0 {
                self.mp4.read(i, &mut buf)?;
                let unused = |n: &&[u8]| n.first().is_some_and(|b| matches!(b & 31, 1 | 5) && b >> 5 == 0);
                let nals = self.mp4.nals(&buf);
                if nals.iter().any(unused) && !nals.iter().any(|n| matches!(n.first().map(|b| b & 31), Some(7 | 8))) {
                    continue;
                }
            }
            let grid = match self.decode(i, &mut buf) {
                Ok(Some(p)) if uses[i] > 0 => Some(self.shrinker.grid(&p, color)),
                Err(h264::Error::Unsupported(e)) => return Err(e.into()),
                Err(_) => {
                    damaged += 1;
                    None
                }
                _ => None,
            };
            if uses[i] > 0 {
                waiting.insert(i, grid);
            }
            while shown < total {
                let Some(g) = waiting.get(&plan[shown]) else { break };
                if let Some(g) = g.as_ref().or(previous.as_ref()) {
                    each(g, (shown + 1) as f32 / total as f32)?;
                }
                shown += 1;
                if shown == total || plan[shown] != plan[shown - 1] {
                    if let Some(Some(g)) = waiting.remove(&plan[shown - 1]) {
                        previous = Some(g);
                    }
                }
            }
        }
        if damaged > 0 {
            eprintln!("\nwarning: {damaged} damaged frames were replaced by the previous one");
        }
        Ok(())
    }
}

// ------------------------------------------------------------ ffmpeg fallback

/// For everything the built-in decoder does not speak (HEVC, AV1, VP9, GIF, ...).
struct Ffmpeg {
    path: PathBuf,
    start: f64,
    duration: Option<f64>,
    cols: usize,
    rows: usize,
    px: (usize, usize),
    fps: f64,
    length: f64,
}

impl Ffmpeg {
    fn open(path: &Path, o: &Options, cols: usize, rows: usize, px: (usize, usize)) -> Result<Ffmpeg, String> {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=avg_frame_rate:format=duration"])
            .args(["-of", "default=nw=1"])
            .arg(path)
            .output()
            .map_err(|_| "ffmpeg is not installed".to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::to_owned);
        let rate = get("avg_frame_rate=").ok_or("no video found in this file")?;
        let (a, b) = rate.split_once('/').unwrap_or((&rate, "1"));
        let fps = a.parse::<f64>().unwrap_or(0.0) / b.parse::<f64>().unwrap_or(1.0);
        let length = get("duration=").and_then(|d| d.parse().ok()).unwrap_or(0.0) - o.start;
        Ok(Ffmpeg {
            path: path.into(),
            start: o.start,
            duration: o.duration,
            cols,
            rows,
            px,
            fps: if fps.is_finite() && fps > 0.0 { fps } else { 30.0 },
            length: o.duration.map_or(length, |d| d.min(length)),
        })
    }

    fn run(&self, fps: Option<f64>, each: &mut dyn FnMut(&Grid) -> Result<(), String>) -> Result<(), String> {
        let (w, h) = self.px;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-nostdin"]);
        if fps.is_none() {
            cmd.args(["-skip_frame", "nokey"]);
        }
        cmd.args(["-ss", &self.start.to_string()]);
        if let Some(d) = self.duration {
            cmd.args(["-t", &d.to_string()]);
        }
        let mut filter =
            format!("crop='min(iw,ih*{w}/{h})':'min(ih,iw*{h}/{w})',scale={}:{}:flags=area", self.cols, self.rows);
        match fps {
            Some(f) => filter = format!("fps={f},{filter}"),
            None => filter += ",select='lt(n,200)'",
        }
        cmd.arg("-i").arg(&self.path).args(["-map", "0:v:0", "-vf", &filter]);
        cmd.args(["-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]);
        let mut child = cmd.stdout(Stdio::piped()).spawn().map_err(|_| "ffmpeg is not installed".to_string())?;
        let mut out = child.stdout.take().unwrap();
        let mut buf = vec![0u8; self.cols * self.rows * 3];
        let mut result = Ok(());
        while result.is_ok() && out.read_exact(&mut buf).is_ok() {
            let rgb: Vec<[u8; 3]> = buf.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
            let luma = rgb.iter().map(|c| 0.2126 * c[0] as f32 + 0.7152 * c[1] as f32 + 0.0722 * c[2] as f32).collect();
            result = each(&Grid { luma, rgb });
        }
        drop(out);
        let _ = child.wait();
        result
    }
}

impl Source for Ffmpeg {
    fn fps(&self) -> f64 {
        self.fps
    }
    fn sample(&mut self) -> Result<Vec<f32>, String> {
        let mut out = vec![];
        self.run(None, &mut |g| {
            out.extend_from_slice(&g.luma);
            Ok(())
        })?;
        Ok(out)
    }
    fn frames(
        &mut self,
        fps: f64,
        _: bool,
        each: &mut dyn FnMut(&Grid, f32) -> Result<(), String>,
    ) -> Result<(), String> {
        let (mut n, total) = (0.0, (self.length * fps).max(1.0));
        self.run(Some(fps), &mut |g| {
            n += 1.0;
            each(g, (n / total).min(1.0) as f32)
        })
    }
}

// ------------------------------------------------------------ choosing letters

/// A tiny xorshift generator; fixed seeds keep conversions reproducible.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }
}

const VARIANTS: usize = 256;

/// Table [variant * 256 + brightness] -> glyph.
///
/// Many characters are about equally dense. Every variant prefers them in its own
/// fixed random order, so all of them get used but still areas do not flicker.
fn lookup(ink: &[f32], lo: f32, hi: f32, gamma: f32, invert: bool) -> Vec<u8> {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let priority: Vec<Vec<u64>> = (0..VARIANTS).map(|_| ink.iter().map(|_| random.next()).collect()).collect();
    let mut table = vec![0u8; VARIANTS * 256];
    for b in 0..256 {
        let mut level = ((b as f32 - lo) / (hi - lo)).clamp(0.0, 1.0).powf(gamma);
        if invert {
            level = 1.0 - level;
        }
        let diff: Vec<f32> = ink.iter().map(|i| (i - level).abs()).collect();
        let nearest = (0..ink.len()).min_by(|&a, &b| diff[a].total_cmp(&diff[b])).unwrap();
        // Keep the darkest areas clean.
        let allowed: Vec<usize> = if ink[nearest] == 0.0 {
            vec![nearest]
        } else {
            let limit = diff[nearest].max(0.03);
            (0..ink.len()).filter(|&g| diff[g] <= limit).collect()
        };
        for (v, p) in priority.iter().enumerate() {
            table[v * 256 + b] = *allowed.iter().max_by_key(|&&g| p[g]).unwrap() as u8;
        }
    }
    table
}

fn load_font(o: &Options) -> Result<Font, String> {
    let Some(path) = &o.font else { return Ok(Font::builtin()) };
    let data = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Font::parse(data)
}

/// Converts `input` into a clip at `output`.
pub fn convert(input: &Path, output: &Path, width: usize, height: usize, o: &Options) -> Result<(), String> {
    let mut chars: Vec<char> = o.chars.chars().collect();
    chars.sort_unstable();
    chars.dedup();
    if !(2..=255).contains(&chars.len()) {
        return Err("--chars needs between 2 and 255 different characters".into());
    }
    let atlas = load_font(o)?.atlas(&chars, o.font_size)?;
    let (cw, ch) = (atlas.cell_w, atlas.cell_h);
    let (cols, rows) = (width.div_ceil(cw), height.div_ceil(ch));
    let px = (cols * cw, rows * ch);

    let mut source: Box<dyn Source> = match Native::open(input, o, cols, rows, px) {
        Ok(n) => Box::new(n),
        Err(why) => {
            let f = Ffmpeg::open(input, o, cols, rows, px).map_err(|e| {
                format!("{why}.\nThe built-in decoder reads H.264 .mp4 files. Other formats need ffmpeg, but: {e}")
            })?;
            println!("Using ffmpeg to decode: {why}");
            Box::new(f)
        }
    };
    let fps = o.fps.unwrap_or(source.fps().min(30.0)).clamp(1.0, 240.0);
    println!("{width}x{height} at {fps:.3} fps, {cols}x{rows} letters of {cw}x{ch} pixels");

    // One contrast range for the whole video, so the brightness does not pump.
    let mut luma = source.sample()?;
    let (mut lo, mut hi) = (0.0, 255.0);
    if !luma.is_empty() {
        luma.sort_unstable_by(f32::total_cmp);
        let at = |p: usize| luma[(luma.len() - 1) * p / 100];
        if at(99) - at(1) >= 10.0 {
            (lo, hi) = (at(1), at(99));
        }
    }
    drop(luma);
    let table = lookup(&atlas.ink, lo, hi, o.gamma, o.invert);
    let mut random = Random(42);
    let variant: Vec<usize> = (0..cols * rows).map(|_| random.next() as usize % VARIANTS * 256).collect();
    // The letter already carries the brightness, so lift dark colours.
    let lift: Vec<f32> = (0..256).map(|p| (p.max(1) as f32 / 255.0).powf(0.4) * 255.0 / p.max(1) as f32).collect();

    let header = Header {
        cols,
        rows,
        cell_w: cw,
        cell_h: ch,
        width,
        height,
        glyphs: chars.len(),
        frame_us: (1e6 / fps).round() as u32,
        frames: 0,
        background: o.background,
        mono: o.color,
        masks: atlas.masks,
    };
    // Written under a temporary name, so a cancelled run is never reused.
    let partial = output.with_extension("part");
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", partial.display());
    let mut writer = Writer::create(&partial, header).map_err(fail)?;
    let mut cells = vec![Cell::default(); cols * rows];
    let mut shown: Vec<(f32, [u8; 3])> = vec![(-99.0, [0; 3]); cols * rows];
    let mut percent = 101;
    let terminal = std::io::stdout().is_terminal();
    let result = source.frames(fps, o.color.is_none(), &mut |g, done| {
        for (i, cell) in cells.iter_mut().enumerate() {
            let (y, c) = (g.luma[i], if o.color.is_none() { g.rgb[i] } else { [0; 3] });
            // Ignore changes too small to see. This removes shimmer from video
            // noise and keeps playback cheap.
            let (sy, sc) = &mut shown[i];
            let moved = (0..3).any(|k| c[k].abs_diff(sc[k]) > 6);
            if (y - *sy).abs() < 2.5 && !moved {
                continue;
            }
            (*sy, *sc) = (y, c);
            cell.glyph = table[variant[i] + (y + 0.5) as usize];
            let l = lift[*c.iter().max().unwrap() as usize];
            let [r, g, b] = c.map(|v| ((v as f32 * l) as u16).min(255));
            // Empty letters have no visible colour.
            let blank = atlas.ink[cell.glyph as usize] == 0.0;
            cell.color = if blank || o.color.is_some() { 0 } else { r >> 3 << 11 | g >> 2 << 5 | b >> 3 };
        }
        writer.frame(&cells).map_err(fail)?;
        let p = (done * 100.0) as u32;
        if terminal && p != percent {
            percent = p;
            print!("\rConverting... {p}%");
            let _ = std::io::stdout().flush();
        }
        Ok(())
    });
    if terminal {
        println!();
    }
    let frames = result.and_then(|_| writer.finish().map_err(fail));
    match frames {
        Ok(n) if n > 0 => std::fs::rename(&partial, output).map_err(fail),
        other => {
            let _ = std::fs::remove_file(&partial);
            Err(other.err().unwrap_or("no frames could be decoded".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_character_is_used() {
        let chars: Vec<char> = (' '..='~').collect();
        for size in [6.0, 8.0, 10.0] {
            let a = Font::builtin().atlas(&chars, size).unwrap();
            let used: std::collections::HashSet<u8> = lookup(&a.ink, 0.0, 255.0, 1.0, false).into_iter().collect();
            assert_eq!(used.len(), 95, "size {size}");
        }
    }

    #[test]
    fn box_filter_keeps_the_average() {
        let a = Axis::new(0.5, 9.0, 4, 10);
        for (first, w) in &a.0 {
            assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5 && first + w.len() <= 10);
        }
        assert_eq!(cover((200, 100), (50, 50)), (50.0, 0.0, 100.0, 100.0));
    }
}

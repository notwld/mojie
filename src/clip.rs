//! The `.mojie` clip format: a letter grid that only stores what changes.
//!
//! All numbers are little-endian.
//!   header   "MOJIE1\0\0", u16: cols, rows, cell_w, cell_h, width, height, glyphs
//!            u32: frame time in microseconds, frame count
//!            [u8; 3] background, u8 mono flag, [u8; 3] letter colour (mono only), u8 0
//!            glyphs * cell_w * cell_h bytes of coverage masks
//!   frame    u32 size, then runs of: varint cells to skip, varint cells in the run,
//!            glyph bytes, colours as u16 RGB565 (not in mono clips)
//! The first frame stores every cell, so playback can loop back to it.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"MOJIE1\0\0";
const HEADER: usize = 38;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Cell {
    pub glyph: u8,
    pub color: u16,
}

#[derive(Clone)]
pub struct Header {
    pub cols: usize,
    pub rows: usize,
    pub cell_w: usize,
    pub cell_h: usize,
    /// Pixel size; the last row and column of cells may be cut off.
    pub width: usize,
    pub height: usize,
    pub glyphs: usize,
    pub frame_us: u32,
    pub frames: u32,
    pub background: [u8; 3],
    pub mono: Option<[u8; 3]>,
    pub masks: Vec<u8>,
}

pub struct Writer {
    out: BufWriter<File>,
    header: Header,
    last: Vec<Cell>,
    buf: Vec<u8>,
    frames: u32,
}

fn varint(out: &mut Vec<u8>, mut v: usize) {
    while v >= 128 {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8);
}

impl Writer {
    pub fn create(path: &Path, header: Header) -> std::io::Result<Writer> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(MAGIC)?;
        let h = &header;
        for v in [h.cols, h.rows, h.cell_w, h.cell_h, h.width, h.height, h.glyphs] {
            out.write_all(&(v as u16).to_le_bytes())?;
        }
        out.write_all(&h.frame_us.to_le_bytes())?;
        out.write_all(&0u32.to_le_bytes())?;
        out.write_all(&h.background)?;
        out.write_all(&[h.mono.is_some() as u8])?;
        out.write_all(&h.mono.unwrap_or_default())?;
        out.write_all(&[0])?;
        out.write_all(&h.masks)?;
        Ok(Writer { out, last: vec![], header, buf: vec![], frames: 0 })
    }

    pub fn frame(&mut self, cells: &[Cell]) -> std::io::Result<()> {
        self.buf.clear();
        let all = self.last.is_empty();
        let changed = |i: usize| all || cells[i] != self.last[i];
        let (mut i, mut end) = (0, 0);
        while i < cells.len() {
            if !changed(i) {
                i += 1;
                continue;
            }
            // Bridge single unchanged cells: a new run would cost more.
            let start = i;
            while i < cells.len() && (changed(i) || (i + 1 < cells.len() && changed(i + 1))) {
                i += 1;
            }
            varint(&mut self.buf, start - end);
            varint(&mut self.buf, i - start);
            self.buf.extend(cells[start..i].iter().map(|c| c.glyph));
            if self.header.mono.is_none() {
                self.buf.extend(cells[start..i].iter().flat_map(|c| c.color.to_le_bytes()));
            }
            end = i;
        }
        self.out.write_all(&(self.buf.len() as u32).to_le_bytes())?;
        self.out.write_all(&self.buf)?;
        self.last.clear();
        self.last.extend_from_slice(cells);
        self.frames += 1;
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<u32> {
        self.out.seek(SeekFrom::Start(26))?;
        self.out.write_all(&self.frames.to_le_bytes())?;
        self.out.flush()?;
        Ok(self.frames)
    }
}

pub struct Reader {
    file: BufReader<File>,
    pub header: Header,
    next: u32,
    first_frame: u64,
    buf: Vec<u8>,
    /// The current picture.
    pub cells: Vec<Cell>,
}

fn bad() -> String {
    "the clip is damaged; convert the video again with --force".into()
}

/// Does this file start like a clip? Unreadable files count, so `open` can explain.
pub fn is_clip(path: &Path) -> bool {
    let mut magic = [0u8; 8];
    !File::open(path).is_ok_and(|mut f| f.read_exact(&mut magic).is_ok() && &magic != MAGIC)
}

impl Reader {
    pub fn open(path: &Path) -> Result<Reader, String> {
        let file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let mut file = BufReader::with_capacity(16 << 10, file);
        let mut h = [0u8; HEADER];
        if file.read_exact(&mut h).is_err() || &h[..8] != MAGIC {
            return Err(format!("{} is not an mojie clip", path.display()));
        }
        let u16 = |i: usize| u16::from_le_bytes([h[8 + i * 2], h[9 + i * 2]]) as usize;
        let u32 = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let mut header = Header {
            cols: u16(0),
            rows: u16(1),
            cell_w: u16(2),
            cell_h: u16(3),
            width: u16(4),
            height: u16(5),
            glyphs: u16(6),
            frame_us: u32(22).max(1000),
            frames: u32(26),
            background: [h[30], h[31], h[32]],
            mono: (h[33] != 0).then_some([h[34], h[35], h[36]]),
            masks: vec![],
        };
        let d = &header;
        let covers = |n: usize, cell: usize, px: usize| px > 0 && n * cell >= px && (n - 1) * cell < px;
        if d.frames == 0
            || !(1..=256).contains(&d.glyphs)
            || !covers(d.cols, d.cell_w, d.width)
            || !covers(d.rows, d.cell_h, d.height)
            || d.cell_w * d.cell_h > 1 << 16
            || d.width * d.height > 1 << 27
        {
            return Err(bad());
        }
        header.masks = vec![0; d.glyphs * d.cell_w * d.cell_h];
        file.read_exact(&mut header.masks).map_err(|_| bad())?;
        let cells = vec![Cell::default(); header.cols * header.rows];
        let first_frame = (HEADER + header.masks.len()) as u64;
        Ok(Reader { file, header, next: 0, first_frame, buf: vec![], cells })
    }

    /// Moves to the next frame (after the last one: the first) and calls `changed`
    /// with the index of every cell that is different now.
    pub fn advance(&mut self, mut changed: impl FnMut(usize)) -> Result<(), String> {
        if self.next == self.header.frames {
            self.next = 0;
            self.file.seek(SeekFrom::Start(self.first_frame)).map_err(|_| bad())?;
        }
        let mut size = [0u8; 4];
        self.file.read_exact(&mut size).map_err(|_| bad())?;
        let size = u32::from_le_bytes(size) as usize;
        if size > self.cells.len() * 6 + 16 {
            return Err(bad());
        }
        self.buf.resize(size, 0);
        self.file.read_exact(&mut self.buf).map_err(|_| bad())?;
        self.next += 1;
        let (mono, glyphs) = (self.header.mono.is_some(), self.header.glyphs);
        let (mut p, mut at) = (0, 0usize);
        while p < size {
            let mut number = || {
                let (mut v, mut shift) = (0usize, 0);
                loop {
                    let b = *self.buf.get(p).ok_or_else(bad)?;
                    p += 1;
                    v |= (b as usize & 127) << shift;
                    shift += 7;
                    if b < 128 || shift > 28 {
                        return Ok::<usize, String>(v);
                    }
                }
            };
            at += number()?;
            let n = number()?;
            let run = self.buf.get(p..p + if mono { n } else { 3 * n }).ok_or_else(bad)?;
            let cells = self.cells.get_mut(at..at + n).ok_or_else(bad)?;
            for (i, cell) in cells.iter_mut().enumerate() {
                let color = if mono { 0 } else { u16::from_le_bytes([run[n + 2 * i], run[n + 2 * i + 1]]) };
                let new = Cell { glyph: run[i], color };
                if new.glyph as usize >= glyphs {
                    return Err(bad());
                }
                if new != *cell {
                    *cell = new;
                    changed(at + i);
                }
            }
            p += run.len();
            at += n;
        }
        Ok(())
    }
}

/// Draws cells into a 32-bit XRGB picture.
pub struct Painter {
    pub header: Header,
}

impl Painter {
    pub fn cell(&self, px: &mut [u32], index: usize, cell: Cell) {
        let h = &self.header;
        let (x0, y0) = (index % h.cols * h.cell_w, index / h.cols * h.cell_h);
        let (w, rows) = (h.cell_w.min(h.width - x0), h.cell_h.min(h.height - y0));
        let mask = &h.masks[cell.glyph as usize * h.cell_w * h.cell_h..][..h.cell_w * h.cell_h];
        let fg = h.mono.unwrap_or_else(|| {
            let c = cell.color as u32;
            let (r, g, b) = (c >> 11, c >> 5 & 63, c & 31);
            [(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8]
        });
        for y in 0..rows {
            let line = &mut px[(y0 + y) * h.width + x0..][..w];
            for (d, &m) in line.iter_mut().zip(&mask[y * h.cell_w..]) {
                let m = m as u32 + (m >> 7) as u32; // 0..=256
                let mix = |i: usize| (h.background[i] as u32 * (256 - m) + fg[i] as u32 * m) >> 8;
                *d = 0xff00_0000 | mix(0) << 16 | mix(1) << 8 | mix(2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_loop() {
        let path = std::env::temp_dir().join(format!("mojie-test-{}", std::process::id()));
        let header = Header {
            cols: 20,
            rows: 10,
            cell_w: 2,
            cell_h: 3,
            width: 39,
            height: 29,
            glyphs: 7,
            frame_us: 33333,
            frames: 0,
            background: [1, 2, 3],
            mono: None,
            masks: vec![9; 42],
        };
        let frames: Vec<Vec<Cell>> = (0..5usize)
            .map(|f| {
                (0..200usize).map(|i| Cell { glyph: ((i * (f / 2)) % 7) as u8, color: (i * f % 9) as u16 }).collect()
            })
            .collect();
        let mut w = Writer::create(&path, header).unwrap();
        frames.iter().for_each(|f| w.frame(f).unwrap());
        assert_eq!(w.finish().unwrap(), 5);
        let mut r = Reader::open(&path).unwrap();
        assert_eq!((r.header.frames, r.header.width, r.header.background), (5, 39, [1, 2, 3]));
        for i in 0..12 {
            let before = r.cells.clone();
            let mut seen = vec![];
            r.advance(|c| seen.push(c)).unwrap();
            assert!(r.cells == frames[i % 5]);
            assert_eq!(seen, (0..200).filter(|&c| before[c] != r.cells[c]).collect::<Vec<_>>());
        }
        std::fs::remove_file(path).unwrap();
    }
}

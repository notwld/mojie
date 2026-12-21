//! A small MP4 / MOV reader: finds the video track and hands out its frames.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub struct Sample {
    offset: u64,
    size: u32,
    /// Presentation time in seconds.
    pub time: f64,
    pub key: bool,
}

pub struct Mp4 {
    file: File,
    /// Four-character code of the codec, e.g. `avc1`.
    pub codec: String,
    /// SPS and PPS NAL units.
    pub parameter_sets: Vec<Vec<u8>>,
    nal_length: usize,
    /// In decoding order.
    pub samples: Vec<Sample>,
    pub duration: f64,
}

type Res<T> = Result<T, String>;

/// Splits a box's contents into (type, payload) children.
fn children(mut d: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = vec![];
    while d.len() >= 8 {
        let mut size = be32(d, 0) as usize;
        let mut head = 8;
        if size == 1 && d.len() >= 16 {
            size = (be32(d, 8) as usize) << 32 | be32(d, 12) as usize;
            head = 16;
        } else if size == 0 {
            size = d.len();
        }
        if size < head || size > d.len() {
            break;
        }
        out.push((&d[4..8], &d[head..size]));
        d = &d[size..];
    }
    out
}

fn find<'a>(d: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(d, |d, name| children(d).into_iter().find(|c| c.0 == *name).map(|c| c.1))
}

fn be32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()))
}

fn be64(d: &[u8], o: usize) -> u64 {
    (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64
}

/// Entries of a table box: version/flags, a count, then `n` words per entry.
fn table<const N: usize>(d: Option<&[u8]>) -> Vec<[u32; N]> {
    let Some(d) = d.filter(|d| d.len() >= 8) else { return vec![] };
    let count = be32(d, 4) as usize;
    d[8..].chunks_exact(4 * N).take(count).map(|c| std::array::from_fn(|i| be32(c, i * 4))).collect()
}

impl Mp4 {
    pub fn open(path: &Path) -> Res<Mp4> {
        let io = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
        let mut file = File::open(path).map_err(io)?;
        let len = file.metadata().map_err(io)?.len();
        // Walk the top-level boxes until the index (moov) shows up.
        let (mut pos, mut moov) = (0u64, vec![]);
        while pos + 8 <= len {
            let mut head = [0u8; 16];
            file.seek(SeekFrom::Start(pos)).map_err(io)?;
            let n = file.read(&mut head).map_err(io)?;
            let (mut size, mut skip) = (be32(&head, 0) as u64, 8);
            if size == 1 && n == 16 {
                size = be64(&head, 8);
                skip = 16;
            } else if size == 0 {
                size = len - pos;
            }
            if size < skip || size > len - pos {
                break;
            }
            if &head[4..8] == b"moov" {
                if size > 256 << 20 {
                    return Err("the MP4 index is too large".into());
                }
                moov = vec![0; (size - skip) as usize];
                file.seek(SeekFrom::Start(pos + skip)).map_err(io)?;
                file.read_exact(&mut moov).map_err(io)?;
                break;
            }
            pos += size;
        }
        if moov.is_empty() {
            return Err("not an MP4 file (no moov box)".into());
        }
        let track = children(&moov)
            .into_iter()
            .filter(|c| c.0 == b"trak")
            .find(|c| find(c.1, &[b"mdia", b"hdlr"]).is_some_and(|h| h.get(8..12) == Some(b"vide")))
            .ok_or("the file has no video track")?
            .1;
        let mdhd = find(track, &[b"mdia", b"mdhd"]).ok_or("damaged MP4 (mdhd)")?;
        let timescale = be32(mdhd, if mdhd.first() == Some(&1) { 20 } else { 12 }).max(1) as f64;
        let stbl = find(track, &[b"mdia", b"minf", b"stbl"]).ok_or("damaged MP4 (stbl)")?;
        let stsd = find(stbl, &[b"stsd"]).filter(|d| d.len() > 8).ok_or("damaged MP4 (stsd)")?;
        let (codec, entry) = children(&stsd[8..]).into_iter().next().ok_or("damaged MP4 (stsd)")?;
        let mut mp4 = Mp4 {
            file,
            codec: String::from_utf8_lossy(codec).into_owned(),
            parameter_sets: vec![],
            nal_length: 4,
            samples: vec![],
            duration: 0.0,
        };
        if let Some(c) = entry.get(78..).and_then(|d| find(d, &[b"avcC"])) {
            mp4.nal_length = (*c.get(4).ok_or("damaged avcC")? & 3) as usize + 1;
            let mut p = 5;
            for mask in [31, 255] {
                let count = c.get(p).copied().unwrap_or(0) & mask;
                p += 1;
                for _ in 0..count {
                    let n = be32(&[0, 0, *c.get(p).unwrap_or(&0), *c.get(p + 1).unwrap_or(&0)], 0) as usize;
                    mp4.parameter_sets.push(c.get(p + 2..p + 2 + n).ok_or("damaged avcC")?.to_vec());
                    p += 2 + n;
                }
            }
        }
        // An edit list may cut the start of the track.
        let start = find(track, &[b"edts", b"elst"]).map_or(0, |d| {
            if d.first() == Some(&1) {
                be64(d, 16) as i64
            } else {
                be32(d, 12) as i32 as i64
            }
        });
        mp4.index(stbl, start.max(0), timescale, len)?;
        Ok(mp4)
    }

    /// Combines the sample tables into one list.
    fn index(&mut self, stbl: &[u8], start: i64, timescale: f64, file_len: u64) -> Res<()> {
        let stsz = find(stbl, &[b"stsz"]).ok_or("damaged MP4 (stsz)")?;
        let (fixed, count) = (be32(stsz, 4), be32(stsz, 8) as usize);
        let mut chunks: Vec<u64> = table::<1>(find(stbl, &[b"stco"])).iter().map(|c| c[0] as u64).collect();
        if chunks.is_empty() {
            chunks = table::<2>(find(stbl, &[b"co64"])).iter().map(|c| (c[0] as u64) << 32 | c[1] as u64).collect();
        }
        let runs = table::<3>(find(stbl, &[b"stsc"]));
        let mut durations =
            table::<2>(find(stbl, &[b"stts"])).into_iter().flat_map(|e| std::iter::repeat_n(e[1], e[0] as usize));
        let mut shifts = table::<2>(find(stbl, &[b"ctts"]))
            .into_iter()
            .flat_map(|e| std::iter::repeat_n(e[1] as i32, e[0] as usize));
        let keys: Option<std::collections::HashSet<u32>> =
            find(stbl, &[b"stss"]).map(|d| table::<1>(Some(d)).iter().map(|k| k[0]).collect());
        let (mut run, mut time, mut i) = (0, 0i64, 0usize);
        for (c, &chunk) in chunks.iter().enumerate() {
            while run + 1 < runs.len() && runs[run + 1][0] as usize <= c + 1 {
                run += 1;
            }
            let mut offset = chunk;
            for _ in 0..runs.get(run).map_or(0, |r| r[1]) {
                if i >= count {
                    break;
                }
                let size = if fixed != 0 { fixed } else { be32(stsz, 12 + i * 4) };
                if offset + size as u64 > file_len {
                    return Err("the file is cut off".into());
                }
                let shown = time + shifts.next().unwrap_or(0) as i64 - start;
                let key = keys.as_ref().is_none_or(|k| k.contains(&(i as u32 + 1)));
                self.samples.push(Sample { offset, size, time: shown as f64 / timescale, key });
                let d = durations.next().unwrap_or(0) as i64;
                time += d;
                self.duration = self.duration.max((shown + d) as f64 / timescale);
                offset += size as u64;
                i += 1;
            }
        }
        if self.samples.is_empty() {
            return Err("the file has no frames (fragmented MP4 is not supported)".into());
        }
        Ok(())
    }

    /// Reads one frame into `buf`.
    pub fn read(&mut self, i: usize, buf: &mut Vec<u8>) -> Res<()> {
        let s = &self.samples[i];
        buf.resize(s.size as usize, 0);
        self.file
            .seek(SeekFrom::Start(s.offset))
            .and_then(|_| self.file.read_exact(buf))
            .map_err(|e| format!("cannot read the video: {e}"))
    }

    /// Splits a frame into its NAL units.
    pub fn nals<'a>(&self, mut d: &'a [u8]) -> Vec<&'a [u8]> {
        let mut out = vec![];
        while d.len() > self.nal_length {
            let n = d[..self.nal_length].iter().fold(0usize, |n, &b| n << 8 | b as usize);
            d = &d[self.nal_length..];
            let (nal, rest) = d.split_at(n.min(d.len()));
            out.push(nal);
            d = rest;
        }
        out
    }
}

//! Plays a video file as it is.
//!
//! The graphics chip decodes it and the compositor shows the decoded pictures directly,
//! so no pixel ever passes through this program. Without a suitable chip, the built-in
//! decoder does the work on the CPU.

use super::*;
use crate::h264::vaapi::Device;
use crate::h264::{Decoder, Error, Picture};
use crate::mp4::Mp4;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

/// Colour description of the video, as numbered by wp_color_representation_v1.
const BT709: u32 = 2;
const BT601: u32 = 4;
const BT2020: u32 = 6;

/// The visible part of a picture and how to read its colours.
#[derive(Clone, Copy)]
struct Look {
    /// Left, top, width, height.
    area: (usize, usize, usize, usize),
    matrix: u32,
    full_range: bool,
}

/// Decodes the frames in the order they are shown, over and over.
struct Film {
    mp4: Mp4,
    decoder: Decoder,
    /// Samples in the order they are shown, and for how long.
    order: Vec<(usize, Duration)>,
    /// Next entry of `order`, next sample to decode.
    at: usize,
    sample: usize,
    /// Decoded too early to be shown.
    waiting: HashMap<usize, Arc<Picture>>,
    /// Pictures since the start of the video.
    good: usize,
    buf: Vec<u8>,
}

impl Film {
    fn open(path: &Path) -> Res<Film> {
        let mp4 = Mp4::open(path)?;
        if !matches!(&mp4.codec[..], "avc1" | "avc3") {
            return Err(format!("the video uses the {} codec", mp4.codec.trim()));
        }
        let s = &mp4.samples;
        let average = mp4.duration / s.len() as f64;
        // Frames that an edit list cuts off are decoded, but not shown.
        let mut shown: Vec<usize> = (0..s.len()).filter(|&i| s[i].time > -average / 2.0).collect();
        shown.sort_by(|&a, &b| s[a].time.total_cmp(&s[b].time));
        let order: Vec<(usize, Duration)> = shown
            .iter()
            .enumerate()
            .map(|(k, &i)| {
                let end = shown.get(k + 1).map_or(mp4.duration, |&n| s[n].time);
                (i, Duration::from_secs_f64((end - s[i].time).clamp(0.001, 10.0)))
            })
            .collect();
        if order.is_empty() {
            return Err("the video has no frames".into());
        }
        let mut film = Film {
            mp4,
            decoder: Decoder::new(),
            order,
            at: 0,
            sample: 0,
            waiting: HashMap::new(),
            good: 0,
            buf: vec![],
        };
        film.restart(Decoder::new())?;
        Ok(film)
    }

    /// Goes back to the start with a new decoder.
    fn restart(&mut self, decoder: Decoder) -> Res<()> {
        (self.decoder, self.at, self.sample, self.good) = (decoder, 0, 0, 0);
        self.waiting.clear();
        self.mp4.parameter_sets.iter().try_for_each(|p| self.decoder.parameter_set(p)).map_err(|e| e.to_string())
    }

    /// The next frame and how long to show it. No picture if it is damaged.
    fn next(&mut self) -> Res<(Option<Arc<Picture>>, Duration)> {
        if self.at == self.order.len() {
            if self.good == 0 {
                return Err("the video is damaged".into());
            }
            (self.at, self.sample, self.good) = (0, 0, 0);
            self.waiting.clear();
        }
        let (wanted, time) = self.order[self.at];
        self.at += 1;
        while self.sample <= wanted {
            self.mp4.read(self.sample, &mut self.buf)?;
            match self.decoder.decode(&self.mp4.nals(&self.buf)) {
                Ok(Some(p)) => {
                    self.good += 1;
                    if self.mp4.samples[self.sample].time >= self.mp4.samples[wanted].time {
                        self.waiting.insert(self.sample, p);
                    }
                }
                // Carry on with the next one; `good` notices if nothing works.
                Ok(None) | Err(Error::Corrupt(_) | Error::Hardware(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
            self.sample += 1;
        }
        Ok((self.waiting.remove(&wanted), time))
    }

    fn look(&self) -> Res<Look> {
        let sps = self.decoder.sps().ok_or("the video has no H.264 header")?;
        let matrix = match sps.matrix {
            9 | 10 => BT2020,
            _ if sps.is_bt601() => BT601,
            _ => BT709,
        };
        Ok(Look { area: sps.crop, matrix, full_range: sps.full_range })
    }
}

/// Can the built-in decoder read this file? Returns the size of the picture.
pub fn probe(path: &Path) -> Res<(usize, usize)> {
    let mut film = Film::open(path)?;
    film.next()?.0.ok_or("the video is damaged")?;
    let (_, _, w, h) = film.look()?.area;
    Ok((w, h))
}

/// Turns pictures in video memory into Wayland buffers.
struct Gpu {
    dmabuf: u32,
    /// Buffer of every surface; made once, then used again.
    buffers: HashMap<u32, usize>,
}

impl Gpu {
    /// Finds the compositor's graphics chip. Decoding on another one would mean copying.
    fn open(c: &mut Connection) -> Res<(Gpu, Device)> {
        let version = c.globals.get("zwp_linux_dmabuf_v1").map_or(0, |g| g.1);
        let dmabuf = c.global("zwp_linux_dmabuf_v1", 4).ok_or("the desktop cannot show video memory")?;
        if version >= 4 {
            let feedback = c.new_id(Some(Kind::Feedback));
            c.request(dmabuf, 2, &[feedback]);
            c.round_trip()?;
            c.request(feedback, 0, &[]);
        }
        let node = c.gpu.and_then(render_node).unwrap_or("/dev/dri/renderD128".into());
        Ok((Gpu { dmabuf, buffers: HashMap::new() }, Device::open(&node)?))
    }

    /// The buffer that shows a picture.
    fn buffer(&mut self, c: &mut Connection, film: &Film, pic: &Picture, ids: &mut Vec<u32>) -> Res<usize> {
        if let Some(&i) = self.buffers.get(&pic.surface) {
            return Ok(i);
        }
        let e = film.decoder.hardware().ok_or("no graphics chip")?.export(pic)?;
        let params = c.new_id(Some(Kind::Import));
        c.request(self.dmabuf, 1, &[params]);
        for (i, p) in e.planes.iter().enumerate() {
            let modifier = [(e.modifier >> 32) as u32, e.modifier as u32];
            c.request(params, 1, &[i as u32, p.offset, p.pitch, modifier[0], modifier[1]]);
            c.send_fd(e.files[p.file].as_raw_fd())?;
        }
        // Leave out the padding below and right of the visible part.
        let (x, y, w, h) = film.look()?.area;
        c.imported = None;
        c.request(params, 2, &[(x + w) as u32, (y + h) as u32, e.format, 0]);
        c.flush()?;
        while c.imported.is_none() {
            c.receive()?;
        }
        c.request(params, 0, &[]);
        let id = c.imported.take().filter(|&id| id != 0).ok_or("the desktop refused the video format")?;
        let i = ids.len();
        c.kinds.insert(id, Kind::Buffer(i));
        ids.push(id);
        self.buffers.insert(pic.surface, i);
        Ok(i)
    }
}

fn render_node(device: u64) -> Option<PathBuf> {
    // The split of a device number into major and minor, as in glibc.
    let major = (device >> 8 & 0xfff) | (device >> 32 & !0xfff);
    let minor = (device & 0xff) | (device >> 12 & !0xff);
    let dir = std::fs::read_dir(format!("/sys/dev/char/{major}:{minor}/device/drm")).ok()?;
    let name = dir.flatten().map(|e| e.file_name()).find(|n| n.to_string_lossy().starts_with("renderD"))?;
    let path = Path::new("/dev/dri").join(name);
    std::fs::metadata(&path).is_ok_and(|m| m.rdev() != 0).then_some(path)
}

/// Shared memory for pictures decoded on the CPU.
struct Cpu {
    shm: u32,
    memory: Vec<SharedMemory>,
}

impl Cpu {
    /// Draws a picture into a free buffer, if there is one.
    fn buffer(
        &mut self,
        c: &mut Connection,
        pic: &Picture,
        look: &Look,
        ids: &mut Vec<u32>,
        held: &[Option<Arc<Picture>>],
    ) -> Res<Option<usize>> {
        let (_, _, w, h) = look.area;
        let i = match (0..self.memory.len()).find(|&i| held[i].is_none()) {
            Some(i) => i,
            None if self.memory.len() == 3 => return Ok(None),
            None => {
                let memory = SharedMemory::new(w * h).map_err(|e| format!("out of memory: {e}"))?;
                let pool = c.new_id(None);
                c.request(self.shm, 0, &[pool, (w * h * 4) as u32]);
                c.send_fd(memory.file.as_raw_fd())?;
                let id = c.new_id(Some(Kind::Buffer(ids.len())));
                c.request(pool, 0, &[id, 0, w as u32, h as u32, w as u32 * 4, 1]);
                c.request(pool, 1, &[]);
                self.memory.push(memory);
                ids.push(id);
                ids.len() - 1
            }
        };
        draw(pic, look, self.memory[i].pixels());
        Ok(Some(i))
    }
}

/// Converts the visible part of a picture to XRGB.
fn draw(pic: &Picture, look: &Look, px: &mut [u32]) {
    let (left, top, w, h) = look.area;
    let (kr, kb) = match look.matrix {
        BT601 => (0.299, 0.114),
        BT2020 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    let (base, ys, cs) = if look.full_range { (0, 1.0, 1.0) } else { (16, 255.0 / 219.0, 255.0 / 224.0) };
    // 16-bit fixed point.
    let fixed = |v: f64| (v * 65536.0).round() as i32;
    let y_scale = fixed(ys);
    let r_cr = fixed(2.0 * (1.0 - kr) * cs);
    let g_cb = fixed(-2.0 * (1.0 - kb) * kb / kg * cs);
    let g_cr = fixed(-2.0 * (1.0 - kr) * kr / kg * cs);
    let b_cb = fixed(2.0 * (1.0 - kb) * cs);
    let [luma, cb, cr] = &pic.planes;
    for (y, line) in px.chunks_exact_mut(w).take(h).enumerate() {
        let row = &luma[(top + y) * pic.width + left..][..w];
        let chroma = (top + y) / 2 * (pic.width / 2);
        for (x, (d, &l)) in line.iter_mut().zip(row).enumerate() {
            let at = chroma + (left + x) / 2;
            let (u, v) = (cb[at] as i32 - 128, cr[at] as i32 - 128);
            let l = (l as i32 - base) * y_scale + 0x8000;
            let c = |v: i32| ((l + v) >> 16).clamp(0, 255) as u32;
            *d = 0xff00_0000 | c(r_cr * v) << 16 | c(g_cb * u + g_cr * v) << 8 | c(b_cb * u);
        }
    }
}

enum Backend {
    Gpu(Gpu),
    Cpu(Cpu),
}

/// Plays a video on all monitors until the desktop goes away.
pub fn play(path: &Path, layer: Layer) -> Res<()> {
    let mut film = Film::open(path)?;
    let mut c = Connection::open()?;
    let stage = Stage::new(&mut c, layer)?;
    if stage.viewporter.is_none() {
        return Err(missing("wp_viewporter"));
    }
    // Per buffer: its id, and the picture the compositor is reading from it.
    let mut ids: Vec<u32> = vec![];
    let mut held: Vec<Option<Arc<Picture>>> = vec![];

    // Try the whole way from file to buffer once before relying on it.
    let gpu = Gpu::open(&mut c).and_then(|(mut gpu, device)| {
        film.restart(Decoder::in_hardware(device))?;
        let pic = film.next()?.0.ok_or("the video is damaged")?;
        film.decoder.hardware().unwrap().sync(&pic)?;
        gpu.buffer(&mut c, &film, &pic, &mut ids)?;
        Ok(gpu)
    });
    let mut output = match gpu {
        Ok(gpu) => {
            film.waiting.clear();
            (film.at, film.sample, film.good) = (0, 0, 0);
            Backend::Gpu(gpu)
        }
        Err(why) => {
            eprintln!("note: playing on the CPU, which uses more power: {why}");
            film.restart(Decoder::new())?;
            let shm = c.global("wl_shm", 1).ok_or_else(|| missing("wl_shm"))?;
            Backend::Cpu(Cpu { shm, memory: vec![] })
        }
    };

    let mut next = Instant::now();
    let (mut pic, mut time) = film.next()?;
    let look = film.look()?;
    // Tell the compositor how to read the colours. Pictures drawn here are plain RGB.
    let mut colors = None;
    if let (Backend::Gpu(_), Some(&(name, _))) = (&output, c.globals.get("wp_color_representation_manager_v1")) {
        let id = c.new_id(Some(Kind::ColorManager));
        c.bind(2, name, "wp_color_representation_manager_v1", 1, id);
        c.round_trip()?;
        let wanted = (look.matrix, if look.full_range { 1 } else { 2 });
        colors = c.colors.contains(&wanted).then_some((id, wanted));
    }

    loop {
        stage.cover_outputs(&mut c);
        if let Some((manager, (matrix, range))) = colors {
            let new: Vec<u32> = c.outputs.iter().filter(|(_, o)| o.color == 0).map(|(&n, _)| n).collect();
            for name in new {
                let id = c.new_id(None);
                c.request(manager, 1, &[id, c.outputs[&name].surface]);
                c.request(id, 2, &[matrix, range]);
                c.outputs.get_mut(&name).unwrap().color = id;
            }
        }
        c.flush()?;

        // Sleep until something happens or the next frame is due. When no monitor wants a
        // frame (locked, or a fullscreen window on top), nothing is decoded either.
        let wanted = c.outputs.values().any(|o| o.ready && o.size.is_some());
        // A bit early is fine: it keeps video at the monitor's own rate in step with it.
        let due = next - time.min(Duration::from_millis(20)) / 4;
        let timeout =
            if wanted { due.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000) as i32 } else { -1 };
        if sys::wait_readable(c.socket.as_raw_fd(), timeout) {
            c.receive()?;
            for i in std::mem::take(&mut c.released) {
                held[i] = None;
            }
            continue;
        }
        if !wanted || Instant::now() < due {
            continue;
        }
        next += time;
        if next < Instant::now() {
            next = Instant::now() + time; // resumed after a pause, or too slow
        }

        if let Some(pic) = pic.take() {
            let slot = match &mut output {
                Backend::Gpu(gpu) => {
                    let _ = film.decoder.hardware().unwrap().sync(&pic); // a broken frame passes quickly
                    Some(gpu.buffer(&mut c, &film, &pic, &mut ids)?)
                }
                Backend::Cpu(cpu) => cpu.buffer(&mut c, &pic, &look, &mut ids, &held)?,
            };
            held.resize(ids.len(), None);
            if let Some(i) = slot {
                let ready: Vec<u32> =
                    c.outputs.iter().filter(|(_, o)| o.ready && o.size.is_some()).map(|(&n, _)| n).collect();
                for name in ready {
                    let o = c.outputs.get_mut(&name).unwrap();
                    o.ready = false;
                    let (surface, viewport, size) = (o.surface, o.viewport, o.size.unwrap());
                    if std::mem::take(&mut o.resized) {
                        fill(&mut c, viewport, look.area, size);
                    }
                    c.request(surface, 1, &[ids[i], 0, 0]);
                    c.request(surface, 2, &[0, 0, i32::MAX as u32, i32::MAX as u32]);
                    let callback = c.new_id(Some(Kind::Frame(name)));
                    c.request(surface, 3, &[callback]);
                    c.request(surface, 6, &[]);
                }
                held[i] = Some(pic);
            }
        }
        c.flush()?;
        // Start on the next picture now, so that it is ready in time.
        (pic, time) = film.next()?;
    }
}

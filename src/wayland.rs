//! The wallpaper player: a Wayland client that speaks the wire protocol directly.

pub mod video;

use crate::clip::{Header, Painter, Reader};
use crate::sys::{self, SharedMemory};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

type Res<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Layer {
    Background = 0,
    Bottom = 1,
}

/// Object kinds whose events matter.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Registry,
    /// Sync callback.
    Sync,
    Output(u32),
    LayerSurface(u32),
    /// Frame callback of the surface on this output.
    Frame(u32),
    Buffer(usize),
    /// Default dmabuf feedback: tells which graphics chip the compositor uses.
    Feedback,
    /// A dmabuf that is being turned into a buffer.
    Import,
    ColorManager,
}

#[derive(Default)]
struct Output {
    id: u32,
    mode: (i32, i32),
    rotated: bool,
    scale: i32,
    surface: u32,
    layer: u32,
    viewport: u32,
    /// Colour description of the surface (video only).
    color: u32,
    /// Size in logical pixels; known after the first configure event.
    size: Option<(u32, u32)>,
    resized: bool,
    /// The compositor wants a new frame.
    ready: bool,
    /// Changed cells per row since this output was last updated: first, last + 1.
    damage: Vec<(usize, usize)>,
}

struct Connection {
    socket: UnixStream,
    out: Vec<u8>,
    input: Vec<u8>,
    next_id: u32,
    kinds: HashMap<u32, Kind>,
    globals: HashMap<String, (u32, u32)>,
    outputs: HashMap<u32, Output>,
    synced: bool,
    released: Vec<usize>,
    /// Device number of the compositor's graphics chip.
    gpu: Option<u64>,
    /// The answer to a dmabuf import: a buffer, or 0 if it was refused.
    imported: Option<u32>,
    /// Supported (matrix coefficients, range) pairs.
    colors: Vec<(u32, u32)>,
}

const DISPLAY: u32 = 1;

struct Args<'a>(&'a [u8]);

impl Args<'_> {
    fn u32(&mut self) -> u32 {
        let Some((v, rest)) = self.0.split_first_chunk::<4>() else { return 0 };
        self.0 = rest;
        u32::from_ne_bytes(*v)
    }
    fn i32(&mut self) -> i32 {
        self.u32() as i32
    }
    fn string(&mut self) -> String {
        let n = self.u32() as usize;
        let s = self.0.get(..n.saturating_sub(1)).unwrap_or_default();
        let s = String::from_utf8_lossy(s).into_owned();
        self.0 = self.0.get(n.next_multiple_of(4)..).unwrap_or_default();
        s
    }
}

fn string_arg(s: &str) -> Vec<u32> {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    let n = b.len() as u32;
    b.resize(b.len().next_multiple_of(4), 0);
    let words = b.chunks(4).map(|c| u32::from_ne_bytes(c.try_into().unwrap()));
    std::iter::once(n).chain(words).collect()
}

impl Connection {
    fn open() -> Res<Connection> {
        let name = std::env::var_os("WAYLAND_DISPLAY").map_or(PathBuf::from("wayland-0"), PathBuf::from);
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default());
        let socket = UnixStream::connect(dir.join(name))
            .map_err(|e| format!("cannot reach the desktop ({e}); is this a Wayland session?"))?;
        let mut c = Connection {
            socket,
            out: vec![],
            input: vec![],
            next_id: 2,
            kinds: HashMap::new(),
            globals: HashMap::new(),
            outputs: HashMap::new(),
            synced: false,
            released: vec![],
            gpu: None,
            imported: None,
            colors: vec![],
        };
        let registry = c.new_id(Some(Kind::Registry));
        c.request(DISPLAY, 1, &[registry]);
        c.round_trip()?; // learn the globals
        c.round_trip()?; // learn the output properties
        Ok(c)
    }

    fn new_id(&mut self, kind: Option<Kind>) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        if let Some(k) = kind {
            self.kinds.insert(id, k);
        }
        id
    }

    fn request(&mut self, object: u32, opcode: u32, args: &[u32]) {
        let size = 8 + args.len() as u32 * 4;
        for v in [object, size << 16 | opcode].iter().chain(args) {
            self.out.extend_from_slice(&v.to_ne_bytes());
        }
    }

    fn flush(&mut self) -> Res<()> {
        let r = self.socket.write_all(&self.out).map_err(|_| "the desktop closed the connection".into());
        self.out.clear();
        r
    }

    /// Sends everything so far, together with a file descriptor for the last request.
    fn send_fd(&mut self, fd: RawFd) -> Res<()> {
        let sent = sys::send_with_fd(&self.socket, &self.out, fd).map_err(|e| e.to_string())?;
        self.out.drain(..sent);
        Ok(())
    }

    fn round_trip(&mut self) -> Res<()> {
        let id = self.new_id(Some(Kind::Sync));
        self.synced = false;
        self.request(DISPLAY, 0, &[id]);
        self.flush()?;
        while !self.synced {
            self.receive()?;
        }
        Ok(())
    }

    /// Reads whatever the compositor sent (waiting for at least something).
    fn receive(&mut self) -> Res<()> {
        let mut buf = [0u8; 4096];
        let n = self.socket.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return Err("the desktop closed the connection".into());
        }
        self.input.extend_from_slice(&buf[..n]);
        let input = std::mem::take(&mut self.input);
        let mut d = &input[..];
        while d.len() >= 8 {
            let mut head = Args(d);
            let (object, word) = (head.u32(), head.u32());
            let size = (word >> 16) as usize;
            if size < 8 {
                return Err("bad message from the desktop".into());
            }
            if d.len() < size {
                break;
            }
            self.event(object, word & 0xffff, Args(&d[8..size]))?;
            d = &d[size..];
        }
        self.input = d.to_vec();
        Ok(())
    }

    fn event(&mut self, object: u32, opcode: u32, mut a: Args) -> Res<()> {
        if object == DISPLAY {
            if opcode == 0 {
                let (id, code) = (a.u32(), a.u32());
                return Err(format!("the desktop reported an error: {} (object {id}, code {code})", a.string()));
            }
            self.kinds.remove(&a.u32());
            return Ok(());
        }
        let Some(&kind) = self.kinds.get(&object) else { return Ok(()) };
        match (kind, opcode) {
            (Kind::Registry, 0) => {
                let (name, interface, version) = (a.u32(), a.string(), a.u32());
                if interface == "wl_output" {
                    let id = self.new_id(Some(Kind::Output(name)));
                    self.bind(object, name, &interface, version.min(2), id);
                    self.outputs.insert(name, Output { id, scale: 1, ..Output::default() });
                } else {
                    self.globals.insert(interface, (name, version));
                }
            }
            (Kind::Registry, _) => self.remove_surface(a.u32(), true),
            (Kind::Sync, _) => self.synced = true,
            (Kind::Output(name), 0) => {
                (0..5).for_each(|_| _ = a.u32());
                a.string();
                a.string();
                if let Some(o) = self.outputs.get_mut(&name) {
                    o.rotated = a.i32() & 1 == 1;
                }
            }
            (Kind::Output(name), 1) => {
                let (current, w, h) = (a.u32() & 1 == 1, a.i32(), a.i32());
                if let Some(o) = self.outputs.get_mut(&name).filter(|_| current) {
                    o.mode = (w, h);
                }
            }
            (Kind::Output(name), 3) => {
                if let Some(o) = self.outputs.get_mut(&name) {
                    o.scale = a.i32().max(1);
                }
            }
            (Kind::LayerSurface(name), 0) => {
                let (serial, w, h) = (a.u32(), a.u32(), a.u32());
                self.request(object, 6, &[serial]);
                if let Some(o) = self.outputs.get_mut(&name) {
                    o.ready |= o.size.is_none();
                    o.resized |= o.size != Some((w, h));
                    o.size = Some((w, h));
                }
            }
            (Kind::LayerSurface(name), 1) => self.remove_surface(name, false),
            (Kind::Frame(name), _) => {
                if let Some(o) = self.outputs.get_mut(&name) {
                    o.ready = true;
                }
            }
            (Kind::Buffer(i), 0) => self.released.push(i),
            (Kind::Feedback, 2) if a.u32() == 8 => self.gpu = Some(a.u32() as u64 | (a.u32() as u64) << 32),
            (Kind::Import, 0) => self.imported = Some(a.u32()),
            (Kind::Import, 1) => self.imported = Some(0),
            (Kind::ColorManager, 1) => self.colors.push((a.u32(), a.u32())),
            _ => {}
        }
        Ok(())
    }

    fn bind(&mut self, registry: u32, name: u32, interface: &str, version: u32, id: u32) {
        let args = [vec![name], string_arg(interface), vec![version, id]].concat();
        self.request(registry, 0, &args);
    }

    fn global(&mut self, interface: &str, version: u32) -> Option<u32> {
        let (name, have) = *self.globals.get(interface)?;
        let id = self.new_id(None);
        self.bind(2, name, interface, have.min(version), id);
        Some(id)
    }

    /// Drops the wallpaper of an output; `gone` if the monitor was unplugged.
    fn remove_surface(&mut self, name: u32, gone: bool) {
        let Some(o) = self.outputs.get_mut(&name) else { return };
        let old = std::mem::take(o);
        *o = Output { id: old.id, mode: old.mode, rotated: old.rotated, scale: old.scale, ..Output::default() };
        if gone {
            self.outputs.remove(&name);
        }
        for (id, destroy) in [(old.color, 0), (old.viewport, 0), (old.layer, 7), (old.surface, 0)] {
            if id != 0 {
                self.request(id, destroy, &[]);
            }
        }
    }
}

/// The size in pixels of the largest monitor.
pub fn screen_size() -> Option<(usize, usize)> {
    let c = Connection::open().ok()?;
    let size = |o: &Output| if o.rotated { (o.mode.1, o.mode.0) } else { o.mode };
    let best = c.outputs.values().map(size).max_by_key(|s| s.0 as i64 * s.1 as i64)?;
    (best.0 > 0 && best.1 > 0).then_some((best.0 as usize, best.1 as usize))
}

fn missing(what: &str) -> String {
    format!("this desktop does not support live wallpapers ({what} is missing)")
}

/// What is needed to put a surface on every monitor.
struct Stage {
    compositor: u32,
    shell: u32,
    viewporter: Option<u32>,
    layer: Layer,
}

impl Stage {
    fn new(c: &mut Connection, layer: Layer) -> Res<Stage> {
        Ok(Stage {
            compositor: c.global("wl_compositor", 4).ok_or_else(|| missing("wl_compositor"))?,
            shell: c.global("zwlr_layer_shell_v1", 1).ok_or_else(|| missing("wlr-layer-shell"))?,
            viewporter: c.global("wp_viewporter", 1),
            layer,
        })
    }

    /// Gives every monitor a wallpaper surface.
    fn cover_outputs(&self, c: &mut Connection) {
        let new: Vec<u32> = c.outputs.iter().filter(|(_, o)| o.surface == 0).map(|(&n, _)| n).collect();
        for name in new {
            let output = c.outputs[&name].id;
            let surface = c.new_id(None);
            c.request(self.compositor, 0, &[surface]);
            let region = c.new_id(None);
            c.request(self.compositor, 1, &[region]);
            c.request(surface, 5, &[region]); // empty input region: clicks pass through
            c.request(region, 0, &[]);
            let role = c.new_id(Some(Kind::LayerSurface(name)));
            // KWin takes the window type from this name, and "Peek at Desktop" hides all others.
            let args = [vec![role, surface, output, self.layer as u32], string_arg("desktop")].concat();
            c.request(self.shell, 0, &args);
            c.request(role, 1, &[15]); // anchor to all edges
            c.request(role, 2, &[u32::MAX]); // -1: ignore panels
            let mut viewport = 0;
            if let Some(v) = self.viewporter {
                viewport = c.new_id(None);
                c.request(v, 1, &[viewport, surface]);
            }
            c.request(surface, 6, &[]);
            let o = c.outputs.get_mut(&name).unwrap();
            (o.surface, o.layer, o.viewport) = (surface, role, viewport);
        }
    }
}

/// Fills a monitor of the given size with an area (x, y, width, height) of the buffer,
/// cropping if the shapes differ.
fn fill(c: &mut Connection, viewport: u32, area: (usize, usize, usize, usize), (ow, oh): (u32, u32)) {
    if viewport == 0 || ow == 0 || oh == 0 {
        return;
    }
    let (w, h) = (area.2 as f64, area.3 as f64);
    let zoom = (ow as f64 / w).max(oh as f64 / h);
    let (sw, sh) = ((ow as f64 / zoom).min(w), (oh as f64 / zoom).min(h));
    let fixed = |v: f64| (v * 256.0) as u32;
    let (x, y) = (area.0 as f64 + (w - sw) / 2.0, area.1 as f64 + (h - sh) / 2.0);
    c.request(viewport, 1, &[fixed(x), fixed(y), fixed(sw), fixed(sh)]);
    c.request(viewport, 2, &[ow, oh]);
}

struct Buffer {
    id: u32,
    memory: SharedMemory,
    busy: bool,
    /// Cells that are out of date in this buffer, as a bit set.
    stale: Vec<u64>,
}

/// Plays a clip on all monitors until the desktop goes away.
pub fn play(mut reader: Reader, layer: Layer) -> Res<()> {
    let mut c = Connection::open()?;
    let compositor_v = c.globals.get("wl_compositor").map_or(0, |g| g.1);
    let shm = c.global("wl_shm", 1).ok_or_else(|| missing("wl_shm"))?;
    let stage = Stage::new(&mut c, layer)?;

    // Only the painter needs the masks.
    let masks = std::mem::take(&mut reader.header.masks);
    let h = reader.header.clone();
    let painter = Painter { header: Header { masks, ..h.clone() } };
    let frame_time = Duration::from_micros(h.frame_us as u64);
    let n = h.cols * h.rows;
    let mut buffers: Vec<Buffer> = vec![];
    let mut next = Instant::now();

    loop {
        stage.cover_outputs(&mut c);
        c.flush()?;

        // Sleep until something happens or the next frame is due. When no monitor
        // wants a frame (locked, or a fullscreen window on top), just wait.
        let wanted = c.outputs.values().any(|o| o.ready && o.size.is_some());
        let timeout = if wanted {
            let left = next.saturating_duration_since(Instant::now());
            left.as_micros().div_ceil(1000) as i32
        } else {
            -1
        };
        if sys::wait_readable(c.socket.as_raw_fd(), timeout) {
            c.receive()?;
            for i in std::mem::take(&mut c.released) {
                buffers[i].busy = false;
            }
            continue;
        }
        if !wanted || Instant::now() < next {
            continue;
        }
        next += frame_time;
        if next < Instant::now() {
            next = Instant::now() + frame_time; // resumed after a pause
        }

        // Step the animation.
        reader.advance(|i| {
            buffers.iter_mut().for_each(|b| b.stale[i / 64] |= 1 << (i % 64));
            for o in c.outputs.values_mut().filter(|o| !o.damage.is_empty()) {
                let d = &mut o.damage[i / h.cols];
                *d = (d.0.min(i % h.cols), d.1.max(i % h.cols + 1));
            }
        })?;

        // Bring a free buffer up to date. The second one is only created if the
        // compositor holds on to the first.
        let slot = match buffers.iter().position(|b| !b.busy) {
            Some(i) => i,
            None if buffers.len() < 3 => {
                let memory = SharedMemory::new(h.width * h.height).map_err(|e| format!("out of memory: {e}"))?;
                let bytes = (h.width * h.height * 4) as u32;
                let pool = c.new_id(None);
                c.request(shm, 0, &[pool, bytes]);
                c.send_fd(memory.file.as_raw_fd())?;
                let id = c.new_id(Some(Kind::Buffer(buffers.len())));
                c.request(pool, 0, &[id, 0, h.width as u32, h.height as u32, h.width as u32 * 4, 1]);
                c.request(pool, 1, &[]);
                buffers.push(Buffer { id, memory, busy: false, stale: vec![u64::MAX; n.div_ceil(64)] });
                buffers.len() - 1
            }
            None => continue,
        };
        let b = &mut buffers[slot];
        let px = b.memory.pixels();
        for (w, bits) in b.stale.iter_mut().enumerate() {
            while *bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                *bits &= *bits - 1;
                if i < n {
                    painter.cell(px, i, reader.cells[i]);
                }
            }
        }

        let ready: Vec<u32> = c.outputs.iter().filter(|(_, o)| o.ready && o.size.is_some()).map(|(&n, _)| n).collect();
        for name in ready {
            let o = c.outputs.get_mut(&name).unwrap();
            let (surface, viewport) = (o.surface, o.viewport);
            let damage = std::mem::replace(&mut o.damage, vec![(usize::MAX, 0); h.rows]);
            let resized = std::mem::take(&mut o.resized);
            let (ow, oh) = o.size.unwrap();
            let first = damage.is_empty();
            if !first && !resized && damage.iter().all(|d| d.1 == 0) {
                continue; // nothing changed; stay ready for the next frame
            }
            o.ready = false;
            if resized {
                fill(&mut c, viewport, (0, 0, h.width, h.height), (ow, oh));
            }
            c.request(surface, 1, &[b.id, 0, 0]);
            if first || compositor_v < 4 {
                c.request(surface, 2, &[0, 0, i32::MAX as u32, i32::MAX as u32]);
            } else {
                // Merge rows into as few rectangles as sensible.
                let mut y = 0;
                while y < damage.len() {
                    if damage[y].1 == 0 {
                        y += 1;
                        continue;
                    }
                    let start = y;
                    let (mut x0, mut x1) = damage[y];
                    y += 1;
                    while y < damage.len() && damage[y].1 != 0 {
                        (x0, x1) = (x0.min(damage[y].0), x1.max(damage[y].1));
                        y += 1;
                    }
                    let (l, t) = (x0 * h.cell_w, start * h.cell_h);
                    let (r, m) = ((x1 * h.cell_w).min(h.width), (y * h.cell_h).min(h.height));
                    c.request(surface, 9, &[l as u32, t as u32, (r - l) as u32, (m - t) as u32]);
                }
            }
            let callback = c.new_id(Some(Kind::Frame(name)));
            c.request(surface, 3, &[callback]);
            c.request(surface, 6, &[]);
            b.busy = true;
        }
    }
}

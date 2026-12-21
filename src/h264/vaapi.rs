//! Decoding on the graphics chip through VA-API.
//!
//! libva is loaded at run time, so mojie still builds and starts without it. Pictures stay
//! in video memory; `export` hands them to the compositor without copying them.

use super::params::{SliceHeader, SliceKind};
use super::tables::{ZIGZAG4, ZIGZAG8};
use super::{Picture, Reference};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::File;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

type Display = *mut c_void;
type Res<T> = Result<T, String>;

const NO_SURFACE: u32 = u32::MAX;
const PROFILE_HIGH: c_int = 7; // includes everything Main and Baseline streams use here
const DECODE: c_int = 1;
const YUV420: u32 = 1;
const PROGRESSIVE: c_int = 1;
/// Buffer types.
const PICTURE: c_int = 0;
const MATRIX: c_int = 1;
const SLICE: c_int = 4;
const DATA: c_int = 5;
/// Picture flags.
const INVALID: u32 = 1;
const SHORT_TERM: u32 = 8;
const LONG_TERM: u32 = 16;
/// More pictures than any valid stream needs.
const MAX_SURFACES: usize = 40;

extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
}

fn load(library: &CStr) -> Res<*mut c_void> {
    // SAFETY: NUL-terminated name; RTLD_NOW.
    let p = unsafe { dlopen(library.as_ptr(), 2) };
    if p.is_null() {
        return Err(format!("{} is not installed", library.to_string_lossy()));
    }
    Ok(p)
}

fn symbol(library: *mut c_void, name: &CStr) -> Res<*mut c_void> {
    // SAFETY: `library` came from dlopen and is never closed.
    let p = unsafe { dlsym(library, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("libva has no {}", name.to_string_lossy()));
    }
    Ok(p)
}

macro_rules! functions {
    ($($field:ident = $name:literal ($($t:ty),*);)*) => {
        struct Functions { $($field: unsafe extern "C" fn($($t),*) -> c_int,)* }
        impl Functions {
            fn load(library: *mut c_void) -> Res<Functions> {
                // SAFETY: the signatures match va.h of libva 2 (a stable ABI).
                Ok(Functions { $($field: unsafe {
                    std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($t),*) -> c_int>(symbol(library, $name)?)
                },)* })
            }
        }
    };
}

functions! {
    initialize = c"vaInitialize"(Display, *mut c_int, *mut c_int);
    terminate = c"vaTerminate"(Display);
    create_config = c"vaCreateConfig"(Display, c_int, c_int, *const c_void, c_int, *mut u32);
    create_context = c"vaCreateContext"(Display, u32, c_int, c_int, c_int, *const u32, c_int, *mut u32);
    create_surfaces = c"vaCreateSurfaces"(Display, u32, u32, u32, *mut u32, u32, *const c_void, u32);
    create_buffer = c"vaCreateBuffer"(Display, u32, c_int, u32, u32, *const c_void, *mut u32);
    destroy_buffer = c"vaDestroyBuffer"(Display, u32);
    begin = c"vaBeginPicture"(Display, u32, u32);
    render = c"vaRenderPicture"(Display, u32, *const u32, c_int);
    end = c"vaEndPicture"(Display, u32);
    sync = c"vaSyncSurface"(Display, u32);
    export = c"vaExportSurfaceHandle"(Display, u32, u32, u32, *mut Descriptor);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VaPicture {
    surface: u32,
    frame_idx: u32,
    flags: u32,
    poc: [i32; 2],
    reserved: [u32; 4],
}

const NO_PICTURE: VaPicture =
    VaPicture { surface: NO_SURFACE, frame_idx: 0, flags: INVALID, poc: [0; 2], reserved: [0; 4] };

impl VaPicture {
    fn new(r: &Reference) -> VaPicture {
        let (frame_idx, flags) = match r.long_term {
            Some(i) => (i as u32, LONG_TERM),
            None => (r.frame_num as u32, SHORT_TERM),
        };
        VaPicture { surface: r.pic.surface, frame_idx, flags, poc: r.pic.pocs, reserved: [0; 4] }
    }
}

#[repr(C)]
struct PictureParameters {
    current: VaPicture,
    references: [VaPicture; 16],
    width_minus1: u16,
    height_minus1: u16,
    bit_depths_minus8: [u8; 2],
    num_ref_frames: u8,
    seq_fields: u32,
    slice_groups: [u8; 4],
    init_qp: i8,
    init_qs: i8,
    chroma_qp_offset: [i8; 2],
    pic_fields: u32,
    frame_num: u16,
    reserved: [u32; 8],
}

#[repr(C)]
struct Matrices {
    list4: [[u8; 16]; 6],
    list8: [[u8; 64]; 2],
    reserved: [u32; 4],
}

#[repr(C)]
struct ListWeights {
    luma_flag: u8,
    luma_weight: [i16; 32],
    luma_offset: [i16; 32],
    chroma_flag: u8,
    chroma_weight: [[i16; 2]; 32],
    chroma_offset: [[i16; 2]; 32],
}

#[repr(C)]
struct SliceParameters {
    size: u32,
    offset: u32,
    flag: u32,
    bit_offset: u16,
    first_mb: u16,
    kind: u8,
    direct_spatial: u8,
    num_refs_minus1: [u8; 2],
    cabac_init: u8,
    qp_delta: i8,
    deblock_mode: u8,
    alpha_offset_div2: i8,
    beta_offset_div2: i8,
    lists: [[VaPicture; 32]; 2],
    luma_denominator: u8,
    chroma_denominator: u8,
    weights: [ListWeights; 2],
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct Object {
    fd: c_int,
    size: u32,
    modifier: u64,
}

#[repr(C)]
#[derive(Default)]
struct LayerInfo {
    format: u32,
    planes: u32,
    object: [u32; 4],
    offset: [u32; 4],
    pitch: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct Descriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    num_objects: u32,
    objects: [Object; 4],
    num_layers: u32,
    layers: [LayerInfo; 4],
}

// The sizes in va.h on 64-bit Linux.
const _: () = assert!(size_of::<PictureParameters>() == 672);
const _: () = assert!(size_of::<Matrices>() == 240);
const _: () = assert!(size_of::<SliceParameters>() == 3128);
const _: () = assert!(size_of::<Descriptor>() == 312);

/// One plane of an exported picture.
pub struct Plane {
    /// Index into `Exported::files`.
    pub file: usize,
    pub offset: u32,
    pub pitch: u32,
}

/// A picture in video memory that other programs can use.
pub struct Exported {
    /// DRM format code.
    pub format: u32,
    pub modifier: u64,
    pub files: Vec<OwnedFd>,
    pub planes: Vec<Plane>,
}

pub struct Device {
    va: Functions,
    display: Display,
    config: u32,
    context: u32,
    size: (u32, u32),
    surfaces: usize,
    /// Parameters and data of the picture being decoded.
    buffers: Vec<u32>,
    /// Open for as long as the display is used.
    _node: File,
}

impl Device {
    /// Opens a render node such as /dev/dri/renderD128.
    pub fn open(node: &Path) -> Res<Device> {
        let file = File::options()
            .read(true)
            .write(true)
            .open(node)
            .map_err(|e| format!("cannot open {}: {e}", node.display()))?;
        let library = load(c"libva.so.2")?;
        let va = Functions::load(library)?;
        let get_display = symbol(load(c"libva-drm.so.2")?, c"vaGetDisplayDRM")?;
        // SAFETY: signatures as in va_drm.h and va.h. Without callbacks libva stays quiet.
        let display = unsafe {
            let get: unsafe extern "C" fn(c_int) -> Display = std::mem::transmute(get_display);
            let display = get(file.as_raw_fd());
            for name in [c"vaSetInfoCallback", c"vaSetErrorCallback"] {
                if let Ok(f) = symbol(library, name) {
                    type Set = unsafe extern "C" fn(Display, *const c_void, *const c_void) -> *const c_void;
                    std::mem::transmute::<*mut c_void, Set>(f)(display, std::ptr::null(), std::ptr::null());
                }
            }
            display
        };
        if display.is_null() {
            return Err("no VA-API display".into());
        }
        let mut d =
            Device { va, display, config: 0, context: 0, size: (0, 0), surfaces: 0, buffers: vec![], _node: file };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: valid display and out pointers.
        check("no video driver", unsafe { (d.va.initialize)(display, &mut major, &mut minor) })?;
        // SAFETY: as above; no attributes.
        check("the graphics chip cannot decode H.264", unsafe {
            (d.va.create_config)(display, PROFILE_HIGH, DECODE, std::ptr::null(), 0, &mut d.config)
        })?;
        Ok(d)
    }

    /// Sets the coded picture size. Only possible once.
    pub(super) fn configure(&mut self, width: usize, height: usize) -> Res<()> {
        if self.size != (0, 0) {
            return Err("the picture size changes".into());
        }
        self.size = (width as u32, height as u32);
        // SAFETY: valid configuration. Surfaces are created later, so none are listed.
        check("the graphics chip cannot decode this size", unsafe {
            (self.va.create_context)(
                self.display,
                self.config,
                width as c_int,
                height as c_int,
                PROGRESSIVE,
                std::ptr::null(),
                0,
                &mut self.context,
            )
        })
    }

    pub(super) fn surface(&mut self) -> Res<u32> {
        if self.surfaces == MAX_SURFACES {
            return Err("too many pictures in use".into());
        }
        let mut id = NO_SURFACE;
        // SAFETY: room for one surface id.
        check("out of video memory", unsafe {
            (self.va.create_surfaces)(self.display, YUV420, self.size.0, self.size.1, &mut id, 1, std::ptr::null(), 0)
        })?;
        self.surfaces += 1;
        Ok(id)
    }

    fn buffer<T>(&mut self, kind: c_int, data: &[T]) -> Res<()> {
        let mut id = 0;
        let size = std::mem::size_of_val(data) as u32;
        // SAFETY: libva copies `size` bytes out of `data`.
        check("the video driver refused the data", unsafe {
            (self.va.create_buffer)(self.display, self.context, kind, size, 1, data.as_ptr().cast(), &mut id)
        })?;
        self.buffers.push(id);
        Ok(())
    }

    /// Starts a picture.
    pub(super) fn begin(&mut self, pic: &Picture, h: &SliceHeader, refs: &[Reference]) -> Res<()> {
        self.clear();
        let (sps, pps) = (&h.sps, &h.pps);
        let mut references = [NO_PICTURE; 16];
        for (to, r) in references.iter_mut().zip(refs) {
            *to = VaPicture::new(r);
        }
        let bits = |fields: &[(u32, u32)]| fields.iter().fold(0, |v, &(value, shift)| v | value << shift);
        let flags = if h.ref_idc != 0 { SHORT_TERM } else { 0 };
        let parameters = PictureParameters {
            current: VaPicture {
                surface: pic.surface,
                frame_idx: h.frame_num as u32,
                flags,
                poc: pic.pocs,
                reserved: [0; 4],
            },
            references,
            width_minus1: sps.mb_width as u16 - 1,
            height_minus1: sps.mb_height as u16 - 1,
            bit_depths_minus8: [0; 2],
            num_ref_frames: sps.max_refs as u8,
            seq_fields: bits(&[
                (1, 0), // 4:2:0
                (sps.gaps_allowed as u32, 3),
                (1, 4), // frames only
                (sps.direct_8x8 as u32, 6),
                ((sps.level >= 31) as u32, 7),
                (sps.log2_max_frame_num - 4, 8),
                (sps.poc_type, 12),
                (sps.log2_max_poc_lsb.saturating_sub(4), 14),
                (sps.delta_poc_zero as u32, 18),
            ]),
            slice_groups: [0; 4],
            init_qp: (pps.qp - 26) as i8,
            init_qs: pps.qs_minus26 as i8,
            chroma_qp_offset: pps.chroma_offset.map(|v| v as i8),
            pic_fields: bits(&[
                (pps.cabac as u32, 0),
                (pps.weighted as u32, 1),
                (pps.weighted_bipred, 2),
                (pps.transform8 as u32, 4),
                (pps.constrained_intra as u32, 6),
                (pps.pic_order_present as u32, 7),
                (pps.deblock_control as u32, 8),
                (pps.redundant as u32, 9),
                ((h.ref_idc != 0) as u32, 10),
            ]),
            frame_num: h.frame_num as u16,
            reserved: [0; 8],
        };
        self.buffer(PICTURE, &[parameters])?;
        // Raster order here, zigzag order in the stream.
        let mut m = Matrices { list4: [[0; 16]; 6], list8: [[0; 64]; 2], reserved: [0; 4] };
        for (to, from) in m.list4.iter_mut().zip(&pps.lists.0) {
            ZIGZAG4.iter().zip(from).for_each(|(&at, &v)| to[at as usize] = v);
        }
        for (to, from) in m.list8.iter_mut().zip(&pps.lists.1) {
            ZIGZAG8.iter().zip(from).for_each(|(&at, &v)| to[at as usize] = v);
        }
        self.buffer(MATRIX, &[m])
    }

    /// Adds a slice: its NAL unit and the size of all headers in bits.
    pub(super) fn slice(
        &mut self,
        nal: &[u8],
        header_bits: usize,
        h: &SliceHeader,
        refs: &[Vec<Reference>; 2],
    ) -> Res<()> {
        let mut lists = [[NO_PICTURE; 32]; 2];
        for (to, from) in lists.iter_mut().zip(refs) {
            to.iter_mut().zip(from).for_each(|(to, r)| *to = VaPicture::new(r));
        }
        let (denominators, weights) = match &h.weights {
            Some((d, w)) => (*d, Some(w)),
            None => ([0; 2], None),
        };
        let weights = [0, 1].map(|l| {
            let list = weights.map_or(&[][..], |w| &w[l]);
            let used = !list.is_empty() as u8;
            let mut out = ListWeights {
                luma_flag: used,
                luma_weight: [0; 32],
                luma_offset: [0; 32],
                chroma_flag: used,
                chroma_weight: [[0; 2]; 32],
                chroma_offset: [[0; 2]; 32],
            };
            for (i, w) in list.iter().enumerate().take(32) {
                (out.luma_weight[i], out.luma_offset[i]) = (w[0].0 as i16, w[0].1 as i16);
                out.chroma_weight[i] = [w[1].0 as i16, w[2].0 as i16];
                out.chroma_offset[i] = [w[1].1 as i16, w[2].1 as i16];
            }
            out
        });
        let used = match h.kind {
            SliceKind::I => 0,
            SliceKind::P => 1,
            SliceKind::B => 2,
        };
        let parameters = SliceParameters {
            size: nal.len() as u32,
            offset: 0,
            flag: 0, // the whole slice
            bit_offset: header_bits as u16,
            first_mb: h.first_mb as u16,
            kind: match h.kind {
                SliceKind::P => 0,
                SliceKind::B => 1,
                SliceKind::I => 2,
            },
            direct_spatial: h.direct_spatial as u8,
            num_refs_minus1: [0, 1].map(|l| if l < used { h.num_refs[l] as u8 - 1 } else { 0 }),
            cabac_init: h.cabac_init.saturating_sub(1) as u8,
            qp_delta: (h.qp - h.pps.qp) as i8,
            deblock_mode: h.deblock_mode as u8,
            alpha_offset_div2: (h.alpha_offset / 2) as i8,
            beta_offset_div2: (h.beta_offset / 2) as i8,
            lists,
            luma_denominator: denominators[0] as u8,
            chroma_denominator: denominators[1] as u8,
            weights,
            reserved: [0; 4],
        };
        self.buffer(SLICE, &[parameters])?;
        self.buffer(DATA, nal)
    }

    /// Lets the chip decode the picture that was put together. Does not wait for it.
    pub(super) fn end(&mut self, surface: u32) -> Res<()> {
        let (va, d, context) = (&self.va, self.display, self.context);
        // SAFETY: valid ids; `buffers` holds as many ids as stated.
        let status = unsafe {
            let mut status = (va.begin)(d, context, surface);
            if status == 0 {
                status = (va.render)(d, context, self.buffers.as_ptr(), self.buffers.len() as c_int);
                let end = (va.end)(d, context);
                status = if status == 0 { end } else { status };
            }
            status
        };
        self.clear();
        check("the graphics chip could not decode a frame", status)
    }

    fn clear(&mut self) {
        for id in self.buffers.drain(..) {
            // SAFETY: created by `buffer` and destroyed once.
            unsafe { (self.va.destroy_buffer)(self.display, id) };
        }
    }

    /// Waits until a picture is complete.
    pub fn sync(&self, pic: &Picture) -> Res<()> {
        // SAFETY: valid ids.
        check("the graphics chip could not decode a frame", unsafe { (self.va.sync)(self.display, pic.surface) })
    }

    pub fn export(&self, pic: &Picture) -> Res<Exported> {
        let mut d = Descriptor::default();
        // SAFETY: DRM_PRIME_2 fills in exactly this structure. Read-only, one layer.
        check("the video driver cannot share pictures", unsafe {
            (self.va.export)(self.display, pic.surface, 0x4000_0000, 1 | 8, &mut d)
        })?;
        let files: Vec<OwnedFd> = d.objects[..d.num_objects.min(4) as usize]
            .iter()
            // SAFETY: the descriptors are new and ours to close.
            .map(|o| unsafe { OwnedFd::from_raw_fd(o.fd) })
            .collect();
        let l = &d.layers[0];
        let planes: Vec<Plane> = (0..l.planes.min(4) as usize)
            .map(|i| Plane { file: l.object[i] as usize, offset: l.offset[i], pitch: l.pitch[i] })
            .collect();
        if d.num_layers != 1 || planes.is_empty() || planes.iter().any(|p| p.file >= files.len()) {
            return Err("the video driver uses an unknown picture layout".into());
        }
        Ok(Exported { format: l.format, modifier: d.objects[0].modifier, files, planes })
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: frees everything that belongs to this display; it is not used afterwards.
        unsafe { (self.va.terminate)(self.display) };
    }
}

fn check(what: &str, status: c_int) -> Res<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{what} (VA-API error {status})"))
    }
}

#[cfg(test)]
impl Device {
    /// Copies a picture out of video memory as planar YUV.
    pub(super) fn read(&self, pic: &Picture) -> [Vec<u8>; 3] {
        #[repr(C)]
        #[derive(Default)]
        struct Image {
            id: u32,
            format: [u32; 12],
            buffer: u32,
            size: [u16; 2],
            data_size: u32,
            planes: u32,
            pitches: [u32; 3],
            offsets: [u32; 3],
            rest: [u32; 7],
        }
        assert_eq!(size_of::<Image>(), 120);
        type Create = unsafe extern "C" fn(Display, *const u32, c_int, c_int, *mut Image) -> c_int;
        type Get = unsafe extern "C" fn(Display, u32, c_int, c_int, u32, u32, u32) -> c_int;
        type Map = unsafe extern "C" fn(Display, u32, *mut *const u8) -> c_int;
        type Unmap = unsafe extern "C" fn(Display, u32) -> c_int;
        let library = load(c"libva.so.2").unwrap();
        let get = |name| symbol(library, name).unwrap();
        self.sync(pic).unwrap();
        let mut image = Image::default();
        let (w, h) = (pic.width, pic.height);
        // NV12, least significant byte first, 12 bits per pixel.
        let format = [0x3231_564e, 1, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: signatures as in va.h; the mapping covers `data_size` bytes until unmapped.
        unsafe {
            let create: Create = std::mem::transmute(get(c"vaCreateImage"));
            let copy: Get = std::mem::transmute(get(c"vaGetImage"));
            let map: Map = std::mem::transmute(get(c"vaMapBuffer"));
            let unmap: Unmap = std::mem::transmute(get(c"vaUnmapBuffer"));
            let destroy: Unmap = std::mem::transmute(get(c"vaDestroyImage"));
            assert_eq!(create(self.display, format.as_ptr(), w as c_int, h as c_int, &mut image), 0);
            assert_eq!(copy(self.display, pic.surface, 0, 0, w as u32, h as u32, image.id), 0);
            let mut p = std::ptr::null();
            assert_eq!(map(self.display, image.buffer, &mut p), 0);
            let data = std::slice::from_raw_parts(p, image.data_size as usize);
            let rows = |plane: usize, n: usize| {
                (0..n)
                    .flat_map(move |y| &data[image.offsets[plane] as usize + y * image.pitches[plane] as usize..][..w])
            };
            let luma = rows(0, h).copied().collect();
            let cb = rows(1, h / 2).step_by(2).copied().collect();
            let cr = rows(1, h / 2).skip(1).step_by(2).copied().collect();
            unmap(self.display, image.buffer);
            destroy(self.display, image.id);
            [luma, cb, cr]
        }
    }
}

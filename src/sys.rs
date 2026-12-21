//! The few libc calls the standard library does not offer.

use std::fs::File;
use std::io::{Error, Result};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
compile_error!("mojie needs 64-bit Linux");

#[repr(C)]
struct IoVec {
    base: *const u8,
    len: usize,
}
#[repr(C)]
struct MsgHdr {
    name: *const u8,
    name_len: u32,
    iov: *const IoVec,
    iov_len: usize,
    control: *const Control,
    control_len: usize,
    flags: i32,
}
#[repr(C)]
struct Control {
    len: usize,
    level: i32,
    kind: i32,
    fd: i32,
    pad: i32,
}
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

extern "C" {
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
    fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
    fn kill(pid: i32, signal: i32) -> i32;
    fn setsid() -> i32;
}

/// Memory that can be shared with the compositor, as 32-bit pixels.
pub struct SharedMemory {
    pub file: File,
    ptr: *mut u32,
    len: usize,
}

impl SharedMemory {
    pub fn new(pixels: usize) -> Result<SharedMemory> {
        // SAFETY: the name is NUL-terminated; a valid new descriptor is owned by `file`.
        let file = unsafe {
            let fd = memfd_create(c"mojie".as_ptr().cast(), 1); // MFD_CLOEXEC
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        file.set_len(pixels as u64 * 4)?;
        // SAFETY: a fresh shared mapping of exactly the file's size (read | write, shared).
        let ptr = unsafe { mmap(std::ptr::null_mut(), pixels * 4, 3, 1, file.as_raw_fd(), 0) };
        if ptr as isize == -1 {
            return Err(Error::last_os_error());
        }
        Ok(SharedMemory { file, ptr: ptr.cast(), len: pixels })
    }

    pub fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: the mapping holds `len` u32s, is page-aligned and lives as long as self.
        // The compositor only reads it.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly what `new` mapped.
        unsafe { munmap(self.ptr.cast(), self.len * 4) };
    }
}

/// Sends bytes together with a file descriptor.
pub fn send_with_fd(s: &UnixStream, data: &[u8], fd: RawFd) -> Result<usize> {
    let iov = IoVec { base: data.as_ptr(), len: data.len() };
    let control = Control { len: 20, level: 1, kind: 1, fd, pad: 0 }; // SOL_SOCKET, SCM_RIGHTS
    let msg = MsgHdr {
        name: std::ptr::null(),
        name_len: 0,
        iov: &iov,
        iov_len: 1,
        control: &control,
        control_len: std::mem::size_of::<Control>(),
        flags: 0,
    };
    // SAFETY: all pointers refer to locals that outlive the call.
    let n = unsafe { sendmsg(s.as_raw_fd(), &msg, 0x4000) }; // MSG_NOSIGNAL
    if n < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Waits until `fd` is readable; a negative timeout (in ms) waits forever.
pub fn wait_readable(fd: RawFd, timeout: i32) -> bool {
    let mut p = PollFd { fd, events: 1, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { poll(&mut p, 1, timeout) > 0 }
}

pub fn terminate(pid: i32) -> bool {
    // SAFETY: plain system call; SIGTERM.
    pid > 1 && unsafe { kill(pid, 15) } == 0
}

/// Detaches from the terminal. Meant for a child process before exec.
pub fn new_session() {
    // SAFETY: async-signal-safe system call without arguments.
    unsafe { setsid() };
}

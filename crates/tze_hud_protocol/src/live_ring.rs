//! Three single-producer/single-consumer slots. A PushLiveFrame envelope
//! with no body is the doorbell. The mapping never supplies an offset or size.

use std::{
    io,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};

const HEADER: usize = 16;
const FREE: u64 = 0;
const BUSY: u64 = 1;
const READY: u64 = 2;

pub struct LiveRing {
    mapping: os::Mapping,
    stride: usize,
    bytes: usize,
}

// SAFETY: Mapping owns its fixed extent for the ring lifetime. Slot access is
// serialized by acquire/release CAS, including when called from multiple threads.
unsafe impl Send for LiveRing {}
unsafe impl Sync for LiveRing {}

impl LiveRing {
    pub(crate) fn create(bytes: usize) -> io::Result<(Self, String)> {
        let name = format!("{}{}", os::PREFIX, uuid::Uuid::now_v7().simple());
        Ok((Self::map(&name, bytes, true)?, name))
    }

    /// Open the mapping returned by OpenLiveSurface, with the exact packed frame size.
    pub fn connect(name: &str, bytes: usize) -> io::Result<Self> {
        if !name
            .strip_prefix(os::PREFIX)
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Self::map(name, bytes, false)
    }

    fn map(name: &str, bytes: usize, create: bool) -> io::Result<Self> {
        if !(1..=4 * 1024 * 1024).contains(&bytes) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let stride = (bytes + HEADER).next_multiple_of(64);
        let mapping = os::Mapping::new(name, 64 + stride * 3, create)?;
        // SAFETY: the first cache line is page aligned and reserved for
        // layout metadata. Offsets always use the local validated size.
        let frame_size = unsafe { &*mapping.base.as_ptr().cast::<AtomicU64>() };
        if create {
            frame_size.store(bytes as u64, Ordering::Release);
        } else if frame_size.load(Ordering::Acquire) != bytes as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            mapping,
            stride,
            bytes,
        })
    }

    fn slot(&self, sequence: u64) -> (&AtomicU64, &AtomicU64, *mut u8) {
        // SAFETY: map is page-aligned, zeroed on creation and has exactly
        // three fixed, 64-byte-aligned strides of two atomics then payload.
        unsafe {
            let base = self
                .mapping
                .base
                .as_ptr()
                .add(64 + (sequence % 3) as usize * self.stride);
            (&*base.cast(), &*base.add(8).cast(), base.add(HEADER))
        }
    }

    /// On success send a doorbell with this sequence. Drop a busy frame.
    pub fn write(&self, sequence: u64, pixels: &[u8]) -> bool {
        if sequence == 0 || pixels.len() != self.bytes {
            return false;
        }
        let (state, tag, dst) = self.slot(sequence);
        let old = state.load(Ordering::Relaxed);
        if !matches!(old, FREE | READY)
            || state
                .compare_exchange(old, BUSY, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            return false;
        }
        // SAFETY: this writer owns the slot and both buffers have self.bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, self.bytes);
        }
        tag.store(sequence, Ordering::Relaxed);
        state.store(READY, Ordering::Release);
        true
    }

    pub(crate) fn read(&self, sequence: u64) -> Option<Vec<u8>> {
        let (state, tag, src) = self.slot(sequence);
        state
            .compare_exchange(READY, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        if tag.load(Ordering::Relaxed) != sequence {
            state.store(READY, Ordering::Release);
            return None;
        }
        let mut pixels = vec![0; self.bytes];
        // SAFETY: the consumer owns the slot. Copy only the prevalidated
        // extent to private storage before releasing ownership.
        unsafe {
            std::ptr::copy_nonoverlapping(src, pixels.as_mut_ptr(), self.bytes);
        }
        state.store(FREE, Ordering::Release);
        Some(pixels)
    }
}

#[cfg(unix)]
mod os {
    use super::*;
    use std::{
        ffi::CString,
        fs::File,
        os::fd::{AsRawFd, FromRawFd},
    };
    pub(super) const PREFIX: &str = "/tze-live-";
    struct Owner(CString);
    impl Drop for Owner {
        fn drop(&mut self) {
            // SAFETY: this creator owns the unique POSIX name.
            unsafe {
                libc::shm_unlink(self.0.as_ptr());
            }
        }
    }
    pub(super) struct Mapping {
        pub base: NonNull<u8>,
        len: usize,
        _owner: Option<Owner>,
    }
    impl Mapping {
        pub(super) fn new(name: &str, len: usize, create: bool) -> io::Result<Self> {
            let name = CString::new(name)?;
            let flags = libc::O_RDWR
                | if create {
                    libc::O_CREAT | libc::O_EXCL
                } else {
                    0
                };
            // SAFETY: fixed flags, NUL-terminated name and owned descriptor.
            unsafe {
                let fd = libc::shm_open(name.as_ptr(), flags, 0o600);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let file = File::from_raw_fd(fd);
                let owner = create.then(|| Owner(name));
                if create {
                    file.set_len(len as u64)?;
                }
                if file.metadata()?.len() != len as u64 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let raw = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                );
                if raw == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    base: NonNull::new(raw.cast()).ok_or(io::ErrorKind::InvalidData)?,
                    len,
                    _owner: owner,
                })
            }
        }
    }
    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: this instance owns the view for its entire lifetime.
            unsafe {
                libc::munmap(self.base.as_ptr().cast(), self.len);
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use windows_sys::Win32::{
        Foundation::*,
        Security::{Authorization::*, SECURITY_ATTRIBUTES},
        System::Memory::*,
    };
    pub(super) const PREFIX: &str = "Local\\tze-live-";
    pub(super) struct Mapping {
        pub base: NonNull<u8>,
        handle: HANDLE,
    }
    impl Mapping {
        pub(super) fn new(name: &str, len: usize, create: bool) -> io::Result<Self> {
            let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: name and descriptor live through their Win32 calls.
            // A protected owner-only DACL prevents inherited sharing.
            unsafe {
                let handle = if create {
                    let mut descriptor = std::ptr::null_mut();
                    if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        windows_sys::w!("D:P(A;;GA;;;OW)"),
                        SDDL_REVISION_1,
                        &mut descriptor,
                        std::ptr::null_mut(),
                    ) == 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    let sa = SECURITY_ATTRIBUTES {
                        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                        lpSecurityDescriptor: descriptor,
                        bInheritHandle: 0,
                    };
                    let h = CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        &sa,
                        PAGE_READWRITE,
                        0,
                        len as u32,
                        name.as_ptr(),
                    );
                    let error = GetLastError();
                    LocalFree(descriptor);
                    if h.is_null() || error == ERROR_ALREADY_EXISTS {
                        if !h.is_null() {
                            CloseHandle(h);
                        }
                        return Err(io::Error::from_raw_os_error(error as i32));
                    }
                    h
                } else {
                    OpenFileMappingW(FILE_MAP_WRITE, 0, name.as_ptr())
                };
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let view = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, len);
                let Some(base) = NonNull::new(view.Value.cast()) else {
                    let e = io::Error::last_os_error();
                    CloseHandle(handle);
                    return Err(e);
                };
                Ok(Self { base, handle })
            }
        }
    }
    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: the ring owns this view and handle.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base.as_ptr().cast(),
                });
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn superseded_doorbell_cannot_consume_a_newer_slot() {
        let (reader, name) = LiveRing::create(12).unwrap();
        assert!(LiveRing::connect(&name, 11).is_err());
        let writer = LiveRing::connect(&name, 12).unwrap();
        assert!(!writer.write(1, &[0; 11]));
        assert!(writer.write(1, &[1; 12]));
        assert!(writer.write(4, &[4; 12]));
        assert_eq!(reader.read(1), None);
        assert_eq!(reader.read(4), Some(vec![4; 12]));
        assert_eq!(reader.read(4), None);
    }
}

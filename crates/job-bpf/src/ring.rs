use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const BUSY: u32 = 1 << 31;
const DISCARD: u32 = 1 << 30;
const HEADER: usize = 8;

pub struct Ring {
    map: OwnedFd,
    consumer: *mut u64,
    producer: *const u64,
    data: *const u8,
    page: usize,
    bytes: usize,
}

// SAFETY: Ring owns its two mappings and the map descriptor alone; nothing in it is tied to the thread that opened it.
unsafe impl Send for Ring {}

impl Ring {
    pub fn open(map: OwnedFd, bytes: usize) -> io::Result<Self> {
        if !bytes.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the size of a ring buffer is a power of two",
            ));
        }
        // SAFETY: sysconf takes a plain name and touches no memory of this process.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page = usize::try_from(page).map_err(|_| io::Error::last_os_error())?;
        // SAFETY: a new shared mapping of the map's first page, at an address the kernel picks, aliases no Rust value.
        let consumer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                page,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                map.as_raw_fd(),
                0,
            )
        };
        if consumer == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new read-only mapping of the producer page and the data twice, at an address the kernel picks, aliases no Rust value.
        let producer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                page + 2 * bytes,
                libc::PROT_READ,
                libc::MAP_SHARED,
                map.as_raw_fd(),
                page as libc::off_t,
            )
        };
        if producer == libc::MAP_FAILED {
            let error = io::Error::last_os_error();
            // SAFETY: consumer is the mapping of page bytes made above, and nothing points into it yet.
            unsafe { libc::munmap(consumer, page) };
            return Err(error);
        }
        // SAFETY: the producer mapping is page plus twice bytes long, so page bytes past its start is still inside it.
        let data = unsafe { producer.cast_const().cast::<u8>().add(page) };
        Ok(Self {
            map,
            consumer: consumer.cast(),
            producer: producer.cast_const().cast(),
            data,
            page,
            bytes,
        })
    }

    pub fn wait(&self, milliseconds: i32) -> bool {
        let mut waiting = libc::pollfd {
            fd: self.map.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: waiting is one valid pollfd on the stack, and the count passed is one.
        unsafe { libc::poll(&raw mut waiting, 1, milliseconds) > 0 }
    }

    pub fn drain(&mut self, mut each: impl FnMut(&[u8])) -> usize {
        let mask = self.bytes as u64 - 1;
        let mut taken = 0;
        // SAFETY: consumer is the start of the writable consumer page, aligned for u64, shared with the kernel only through atomic access.
        let mut at = unsafe { AtomicU64::from_ptr(self.consumer) }.load(Ordering::Relaxed);
        loop {
            // SAFETY: producer is the start of the producer page, aligned for u64; the kernel writes it atomically, and it is only loaded here.
            let produced =
                unsafe { AtomicU64::from_ptr(self.producer.cast_mut()) }.load(Ordering::Acquire);
            if at >= produced {
                break;
            }
            // SAFETY: at masked by bytes minus one is below bytes, and data is followed by twice bytes of mapping.
            let head = unsafe { self.data.add((at & mask) as usize) };
            // SAFETY: every record starts at a multiple of eight inside the data, so head is aligned for u32, and the kernel writes the length atomically.
            let length =
                unsafe { AtomicU32::from_ptr(head.cast_mut().cast()) }.load(Ordering::Acquire);
            if length & BUSY != 0 {
                break;
            }
            let size = (length & !(BUSY | DISCARD)) as usize;
            if size + HEADER > self.bytes {
                break;
            }
            if length & DISCARD == 0 {
                // SAFETY: the header is inside the data, and the record behind it is at most bytes long, so it lies inside the data mapped twice.
                let body = unsafe { head.add(HEADER) };
                // SAFETY: body points at size bytes the kernel finished writing (BUSY is clear), which stay unchanged until the consumer position passes them.
                each(unsafe { std::slice::from_raw_parts(body, size) });
                taken += 1;
            }
            at += ((size + HEADER + 7) & !7) as u64;
            // SAFETY: consumer is the start of the writable consumer page, aligned for u64, shared with the kernel only through atomic access.
            unsafe { AtomicU64::from_ptr(self.consumer) }.store(at, Ordering::Release);
        }
        taken
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: consumer is the mapping of page bytes made by open, and no slice into it outlives drain.
        unsafe { libc::munmap(self.consumer.cast(), self.page) };
        // SAFETY: producer is the mapping of page plus twice bytes made by open, and no slice into it outlives drain.
        unsafe { libc::munmap(self.producer.cast_mut().cast(), self.page + 2 * self.bytes) };
    }
}

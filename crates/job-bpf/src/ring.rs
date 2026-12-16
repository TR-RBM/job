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

unsafe impl Send for Ring {}

impl Ring {
    pub fn open(map: OwnedFd, bytes: usize) -> io::Result<Self> {
        if !bytes.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the size of a ring buffer is a power of two",
            ));
        }
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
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
            unsafe { libc::munmap(consumer, page) };
            return Err(error);
        }
        Ok(Self {
            map,
            consumer: consumer.cast(),
            producer: producer.cast_const().cast(),
            data: unsafe { producer.cast_const().cast::<u8>().add(page) },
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
        unsafe { libc::poll(&raw mut waiting, 1, milliseconds) > 0 }
    }

    pub fn drain(&mut self, mut each: impl FnMut(&[u8])) -> usize {
        let mask = self.bytes as u64 - 1;
        let mut taken = 0;
        let mut at = unsafe { AtomicU64::from_ptr(self.consumer) }.load(Ordering::Relaxed);
        loop {
            let produced =
                unsafe { AtomicU64::from_ptr(self.producer.cast_mut()) }.load(Ordering::Acquire);
            if at >= produced {
                break;
            }
            let head = unsafe { self.data.add((at & mask) as usize) };
            let length =
                unsafe { AtomicU32::from_ptr(head.cast_mut().cast()) }.load(Ordering::Acquire);
            if length & BUSY != 0 {
                break;
            }
            let size = (length & !(BUSY | DISCARD)) as usize;
            if length & DISCARD == 0 {
                each(unsafe { std::slice::from_raw_parts(head.add(HEADER), size) });
                taken += 1;
            }
            at += ((size + HEADER + 7) & !7) as u64;
            unsafe { AtomicU64::from_ptr(self.consumer) }.store(at, Ordering::Release);
        }
        taken
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.consumer.cast(), self.page);
            libc::munmap(self.producer.cast_mut().cast(), self.page + 2 * self.bytes);
        }
    }
}

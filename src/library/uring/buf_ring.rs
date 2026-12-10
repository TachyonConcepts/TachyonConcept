// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use io_uring::{Submitter, types::BufRingEntry};
use std::{
    alloc::{Layout, alloc_zeroed},
    io,
    os::fd::RawFd,
    sync::atomic::{AtomicU16, Ordering},
};

/// A ring of receive buffers the kernel helps itself to.
///
/// The old way was `ProvideBuffers`: one SQE per buffer, a trip through the
/// ring and a completion to say thanks. Here a buffer goes back with three
/// stores, and the kernel learns about a whole batch of them from one bumped
/// tail. The kernel is happy. We are happier.
pub struct BufRing {
    ring: *mut BufRingEntry,
    bufs: *mut u8,
    buf_size: usize,
    mask: u16,
    tail: u16,
    /// Buffers in use. The ring has room for `mask + 1`.
    count: u16,
}

impl BufRing {
    /// `start` buffers now, room in the ring for `max` (a power of two).
    ///
    /// # Safety
    /// The memory is never freed: a worker and its ring live until the
    /// process dies, and so does this.
    pub unsafe fn new(
        submitter: &Submitter,
        ring_fd: RawFd,
        group: u16,
        start: u16,
        max: u16,
        buf_size: usize,
    ) -> io::Result<BufRing> {
        assert!(
            max.is_power_of_two(),
            "buffer ring size must be a power of two"
        );
        let ring = alloc_zeroed(
            Layout::from_size_align(max as usize * size_of::<BufRingEntry>(), 4096).unwrap(),
        ) as *mut BufRingEntry;
        // Address space for every buffer the ring can take, pages only for
        // the ones in use: untouched anonymous memory costs nothing.
        let bufs = libc::mmap(
            core::ptr::null_mut(),
            max as usize * buf_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        if ring.is_null() || bufs == libc::MAP_FAILED {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let entries = max;
        if let Err(e) = submitter.register_buf_ring_with_flags(ring as u64, entries, group, 0) {
            // Ubuntu's 6.8 kernels (6.8.0-151 at least) check the reserved
            // fields upside down: zeros get EINVAL, anything else gets in.
            // So ask once more with one bit set. A kernel that checks them
            // the right way says no again, and the first error stands.
            if e.raw_os_error() != Some(libc::EINVAL)
                || !register_upside_down(ring_fd, ring as u64, entries, group)
            {
                return Err(e);
            }
        }
        let mut me = BufRing {
            ring,
            bufs: bufs.cast(),
            buf_size,
            mask: max - 1,
            tail: 0,
            count: 0,
        };
        me.add(start.clamp(1, max));
        me.publish();
        Ok(me)
    }

    /// Buffers in use.
    #[inline(always)]
    pub fn count(&self) -> u16 {
        self.count
    }

    /// Doubles the buffers, as far as the ring has room. The kernel sees the
    /// new ones after the next [`publish`](Self::publish). False when it's full.
    ///
    /// # Safety
    /// Only from the thread that owns the ring.
    #[cold]
    pub unsafe fn grow(&mut self) -> bool {
        let room = self.mask as u32 + 1;
        if self.count as u32 >= room {
            return false;
        }
        self.add((self.count as u32 * 2).min(room) as u16);
        true
    }

    #[cold]
    unsafe fn add(&mut self, to: u16) {
        // Touch every page now. The first packets have better things to do
        // than wait for page faults.
        for page in (self.count as usize * self.buf_size..to as usize * self.buf_size).step_by(4096)
        {
            self.bufs.add(page).write_volatile(0);
        }
        for bid in self.count..to {
            self.give_back(bid);
        }
        self.count = to;
    }

    /// Where buffer `bid` lives.
    ///
    /// # Safety
    /// `bid` must be one of ours: below [`count`](Self::count).
    #[inline(always)]
    pub unsafe fn buf(&self, bid: u16) -> *const u8 {
        self.bufs.add(bid as usize * self.buf_size)
    }

    /// Puts a buffer back. The kernel sees it after the next [`publish`](Self::publish).
    ///
    /// # Safety
    /// `bid` must be a buffer the kernel handed us and we're done reading.
    #[inline(always)]
    pub unsafe fn give_back(&mut self, bid: u16) {
        let entry = &mut *self.ring.add((self.tail & self.mask) as usize);
        entry.set_addr(self.bufs.add(bid as usize * self.buf_size) as u64);
        entry.set_len(self.buf_size as u32);
        entry.set_bid(bid);
        self.tail = self.tail.wrapping_add(1);
    }

    /// Tells the kernel about every buffer given back since the last time.
    ///
    /// # Safety
    /// Only from the thread that owns the ring.
    #[inline(always)]
    pub unsafe fn publish(&self) {
        (*(BufRingEntry::tail(self.ring) as *const AtomicU16)).store(self.tail, Ordering::Release);
    }
}

/// IORING_REGISTER_PBUF_RING by hand, with a reserved field the kernel above
/// wants dirty.
unsafe fn register_upside_down(ring_fd: RawFd, ring_addr: u64, entries: u16, group: u16) -> bool {
    #[repr(C)]
    struct BufReg {
        ring_addr: u64,
        ring_entries: u32,
        bgid: u16,
        flags: u16,
        resv: [u64; 3],
    }
    let reg = BufReg {
        ring_addr,
        ring_entries: entries as u32,
        bgid: group,
        flags: 0,
        resv: [0, 0, 1],
    };
    const IORING_REGISTER_PBUF_RING: libc::c_long = 22;
    libc::syscall(
        libc::SYS_io_uring_register,
        ring_fd,
        IORING_REGISTER_PBUF_RING,
        &reg as *const BufReg,
        1,
    ) == 0
}

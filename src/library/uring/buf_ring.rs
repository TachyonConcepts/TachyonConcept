use io_uring::{Submitter, types::BufRingEntry};
use std::{
    alloc::{Layout, alloc_zeroed},
    io,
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
}

impl BufRing {
    /// # Safety
    /// The memory is never freed: a worker and its ring live until the
    /// process dies, and so does this.
    pub unsafe fn new(
        submitter: &Submitter,
        group: u16,
        entries: u16,
        buf_size: usize,
    ) -> io::Result<BufRing> {
        assert!(
            entries.is_power_of_two(),
            "buffer ring size must be a power of two"
        );
        let ring = alloc_zeroed(
            Layout::from_size_align(entries as usize * size_of::<BufRingEntry>(), 4096).unwrap(),
        ) as *mut BufRingEntry;
        let bufs =
            alloc_zeroed(Layout::from_size_align(entries as usize * buf_size, 4096).unwrap());
        if ring.is_null() || bufs.is_null() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        // Touch every page now. The first packets have better things to do
        // than wait for page faults.
        for page in (0..entries as usize * buf_size).step_by(4096) {
            bufs.add(page).write_volatile(0);
        }
        submitter.register_buf_ring_with_flags(ring as u64, entries, group, 0)?;
        let mut me = BufRing {
            ring,
            bufs,
            buf_size,
            mask: entries - 1,
            tail: 0,
        };
        for bid in 0..entries {
            me.give_back(bid);
        }
        me.publish();
        Ok(me)
    }

    /// Where buffer `bid` lives.
    ///
    /// # Safety
    /// `bid` must be one of ours: below the number of entries.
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

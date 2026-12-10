// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::library::{
    server_internals::{
        OP_ACCEPT, OP_CLOSE, OP_RECV, OP_SEND, OP_SHUTDOWN, build_listener, pack, unpack,
    },
    uring::{
        self,
        buf_ring::BufRing,
        kernel_cmds::{self, BUF_GROUP, accept_multi, close, recv_multi, send, shutdown},
    },
    utils::{
        http::{self, Parsed},
        reuseport::steer_by_cpu,
    },
};
use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
use core_affinity::CoreId;
use io_uring::{SubmissionQueue, Submitter, cqueue, squeue::Entry};
use nano_clock::{nano_http_date, timestamp};
use std::{
    io,
    net::TcpListener,
    os::fd::{AsRawFd, RawFd},
    thread,
    time::{Duration, Instant},
};
use thread_priority::{ThreadBuilderExt, ThreadPriority};
use tracing::{error, info, warn};

/// One receive buffer. Sixteen pipelined requests with a browser's headers weigh about 2.7 KB.
const BUF_SIZE: usize = 4096;
/// Receive buffers a worker starts with. They come back right after their bytes
/// are parsed, so while clients keep the line busy they only have to cover one
/// trip into the kernel, and every buffer past that is one the kernel writes
/// into cold: 128 of them were half a megabyte going round and round, never in
/// cache when the next request landed. 32 it is.
///
/// Clients that talk in bursts are another story. 256 connections speaking at
/// once want 256 buffers in one trip, and each one that finds the ring empty
/// costs a receive armed again for nothing: half a million a second, a fifth
/// of the throughput. So a worker that runs dry `GROW_AFTER` times within a
/// second doubles its buffers, up to `BUF_MAX`. A busy client that never
/// pauses misses a buffer under a hundred times a second and keeps its 32.
/// `TACHYON_BUFS` and `TACHYON_BUFS_MAX` override the two sizes.
const BUF_COUNT: u16 = 32;
const BUF_MAX: u16 = 4096;
const GROW_AFTER: u32 = 4096;
/// Responses piled up for one connection. A client that keeps asking and never
/// reads gets cut off here instead of eating all the memory.
const MAX_OUT: usize = 16 << 20;
/// The most connections one worker will hold, if the open file limit agrees.
const MAX_CONNS: u32 = 65536;
const DEFAULT_URING_SIZE: u32 = 4096;
/// How long a worker with nothing to do watches for new work before it goes to
/// sleep, in microseconds. Waking a sleeping thread costs whoever brings the
/// packet, and at a handful of connections per core that is most of the bill.
/// Long enough for a trip over a real network and back. Counted in time, not
/// in `pause`s: one `pause` is 3 ns on some chips and 60 on others, so each
/// worker finds out what it is on its own machine first.
/// `TACHYON_SPIN` overrides it, 0 turns it off.
const SPIN_US: u64 = 100;

/// The date header, "Date: Wed, 09 Dec 2026 07:26:36 GMT", without the line break.
pub type Date = [u8; 35];

/// What answers the requests: method, path, the date header, and where the
/// response goes.
pub trait Handler: Fn(&[u8], &[u8], &Date, &mut Vec<u8>) + Copy + Send + 'static {}
impl<T: Fn(&[u8], &[u8], &Date, &mut Vec<u8>) + Copy + Send + 'static> Handler for T {}

#[derive(Clone)]
pub struct Server {
    addr: &'static str,
    workers: usize,
    uring_size: u32,
}

impl Server {
    /// One worker per CPU we're allowed on, or `TACHYON_WORKERS` of them.
    pub fn new(addr: &'static str) -> Server {
        let workers = std::env::var("TACHYON_WORKERS")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or_else(num_cpus::get)
            .max(1);
        Server {
            addr,
            workers,
            uring_size: DEFAULT_URING_SIZE,
        }
    }
    #[inline(always)]
    pub fn get_workers(&self) -> usize {
        self.workers
    }
    #[inline(always)]
    pub fn set_workers(&mut self, workers: usize) -> &mut Self {
        self.workers = workers.max(1);
        self
    }
    #[inline(always)]
    pub fn set_uring_size(&mut self, uring_size: u32) -> &mut Self {
        self.uring_size = uring_size;
        self
    }
    #[inline(always)]
    pub fn build(&mut self) -> Self {
        self.clone()
    }
}

pub fn run<H: Handler>(server: Server, handler: H) -> io::Result<()> {
    let cores: Vec<CoreId> = core_affinity::get_core_ids().unwrap_or_default();
    // Every listener first, in order, so listener i is index i in the reuseport
    // group. The filter below sends a connection to the listener whose index is
    // the CPU that took its packet, and worker i sits on CPU i. The packet, the
    // socket and the worker all end up on one core.
    let listeners = (0..server.workers)
        .map(|_| build_listener(server.addr))
        .collect::<io::Result<Vec<TcpListener>>>()?;
    if let Err(e) = steer_by_cpu(listeners[0].as_raw_fd()) {
        warn!("CPU steering is off, the kernel hashes connections instead: {e}");
    }
    info!(
        "Listening on {} with {} workers",
        server.addr, server.workers
    );
    for (i, listener) in listeners.into_iter().enumerate() {
        let core = (!cores.is_empty()).then(|| cores[i % cores.len()]);
        let uring_size = server.uring_size;
        thread::Builder::new()
            .name(format!("Tachyon-{i}")) // Tachyon — fast, radioactive, and very real
            .stack_size(8 << 20)
            .spawn_with_priority(ThreadPriority::Max, move |_| {
                // A file table of our own. With nobody to share it with, the
                // kernel looks a descriptor up without taking a reference, so a
                // send skips two atomics on a cold cache line.
                if unsafe { libc::unshare(libc::CLONE_FILES) } != 0 {
                    warn!(
                        "unshare(CLONE_FILES) failed: {}",
                        io::Error::last_os_error()
                    );
                }
                if let Some(core) = core
                    && !core_affinity::set_for_current(core)
                {
                    error!("Failed to set core affinity");
                }
                // The thread lives forever, unless panic takes it to Valhalla
                loop {
                    if let Err(e) = unsafe { work(listener.as_raw_fd(), uring_size, handler) } {
                        error!("worker error: {e}");
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            })?;
    }
    // Main thread parks itself like a good coordinator
    loop {
        thread::park();
    }
}

/// Everything a receive looks at sits in the first cache line. By the time a
/// connection speaks again the kernel has long since washed it out of L1.
#[derive(Default)]
#[repr(C, align(64))]
struct Conn {
    /// The start of a request whose end is still on the wire.
    partial: Vec<u8>,
    /// Responses waiting for the next send.
    out: Vec<u8>,
    /// How much of `inflight` is gone.
    sent: u32,
    open: bool,
    recv_armed: bool,
    sending: bool,
    closing: bool,
    dirty: bool,
    /// Responses the kernel is sending right now. Hands off until it's done.
    inflight: Vec<u8>,
}

impl Conn {
    /// Answers every whole request in `data`. `false` means the client sent
    /// garbage and we're done talking.
    #[inline(always)]
    unsafe fn feed<H: Handler>(
        &mut self,
        data: &[u8],
        date: &Date,
        handler: H,
        served: &mut u64,
    ) -> bool {
        feed(
            &mut self.partial,
            &mut self.out,
            data,
            date,
            handler,
            served,
        )
    }

    fn reset(&mut self) {
        // Keep the memory for the next tenant, unless the last one was a hoarder.
        for v in [&mut self.out, &mut self.inflight, &mut self.partial] {
            v.clear();
            if v.capacity() > 1 << 16 {
                *v = Vec::new();
            }
        }
        self.sent = 0;
        self.open = false;
        self.recv_armed = false;
        self.sending = false;
        self.closing = false;
        self.dirty = false;
    }
}

/// Answers every whole request in `data`, with whatever was left over last time
/// in front of it. Leftovers go back to `partial`. `false` means garbage.
#[inline(always)]
unsafe fn feed<H: Handler>(
    partial: &mut Vec<u8>,
    out: &mut Vec<u8>,
    data: &[u8],
    date: &Date,
    handler: H,
    served: &mut u64,
) -> bool {
    if partial.is_empty() {
        let Some(used) = serve(data, out, date, handler, served) else {
            return false;
        };
        if used < data.len() {
            partial.extend_from_slice(&data[used..]);
        }
        return true;
    }
    partial.extend_from_slice(data);
    let Some(used) = serve(partial, out, date, handler, served) else {
        return false;
    };
    if used == partial.len() {
        partial.clear();
    } else {
        partial.drain(..used);
    }
    partial.len() <= http::MAX_HEAD + http::MAX_BODY
}

/// Answers the requests at the start of `buf` and says how many bytes they took.
#[inline(always)]
unsafe fn serve<H: Handler>(
    buf: &[u8],
    out: &mut Vec<u8>,
    date: &Date,
    handler: H,
    served: &mut u64,
) -> Option<usize> {
    let mut pos = 0;
    while pos < buf.len() {
        match http::parse(buf.get_unchecked(pos..)) {
            Parsed::Request(method, path, len) => {
                handler(method, path, date, out);
                pos += len;
                *served += 1;
            }
            Parsed::Partial => break,
            Parsed::Bad => return None,
        }
    }
    Some(pos)
}

struct Worker<H> {
    handler: H,
    listener: RawFd,
    /// Connections live in the ring's file table (`true`) or are plain descriptors.
    fixed: bool,
    /// Answer with a plain `send` straight out of `scratch` right after parsing.
    /// The ring only gets what the socket won't take.
    direct: bool,
    conns: Vec<Conn>,
    /// Where direct answers are written. One buffer for everybody, so it stays in L1.
    scratch: Vec<u8>,
    /// Connections with something to send, each once.
    dirty: Vec<u32>,
    bufs: BufRing,
    date: Date,
    second: i64,
    live: usize,
    // RPS and Hz
    served: u64,
    loops: u64,
    /// Receives that found the buffer ring empty.
    starved: u64,
    /// The same, this second and since the ring last grew.
    hungry: u32,
}

/// Pushes an SQE, making room first if the queue is full.
#[inline(always)]
unsafe fn push(sq: &mut SubmissionQueue, submitter: &Submitter, entry: &Entry) {
    while sq.push(entry).is_err() {
        sq.sync();
        if let Err(e) = submitter.submit() {
            warn!("submit failed while making room: {e}");
        }
        sq.sync();
    }
}

/// How many `pause`s make a microsecond on this machine. The best of three
/// tries, in case the scheduler barges into one.
fn pauses_per_us() -> u64 {
    (0..3)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..10_000 {
                core::hint::spin_loop();
            }
            10_000_000 / (start.elapsed().as_nanos() as u64).max(1)
        })
        .max()
        .unwrap_or(1)
        .max(1)
}

/// One worker: one ring, one listener, one core, no locks, no sharing.
unsafe fn work<H: Handler>(listener: RawFd, uring_size: u32, handler: H) -> io::Result<()> {
    let mode = std::env::var("TACHYON_RING").unwrap_or_else(|_| "defer".into());
    // Direct unless asked otherwise: one hot buffer beats a buffer per connection
    // as soon as there are a few hundred of them.
    let direct = std::env::var("TACHYON_SEND").map_or(true, |v| v != "ring");
    // A direct send needs a real file descriptor.
    let fixed = !direct && std::env::var("TACHYON_FIXED").map_or(true, |v| v != "0");
    let uring_size = std::env::var("TACHYON_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(uring_size);
    let (mut ring, kind) = uring::build(uring_size, &mode)?;
    let ring_fd = ring.as_raw_fd();
    let (submitter, mut sq, mut cq) = ring.split();
    let mut limit: libc::rlimit = std::mem::zeroed();
    libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
    let slots = MAX_CONNS
        .min(limit.rlim_cur.min(u32::MAX as u64) as u32)
        .max(64);
    if fixed {
        submitter.register_files_sparse(slots)?;
    }
    let env = |name: &str, default: u16| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(default)
    };
    let buf_max = env("TACHYON_BUFS_MAX", BUF_MAX)
        .clamp(1, 32768)
        .next_power_of_two();
    let buf_count = env("TACHYON_BUFS", BUF_COUNT);
    let bufs = BufRing::new(&submitter, ring_fd, BUF_GROUP, buf_count, buf_max, BUF_SIZE)?;
    // Without the task run flag there is nothing to watch.
    let spin = if uring::raises_taskrun_flag(kind) {
        std::env::var("TACHYON_SPIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(SPIN_US)
    } else {
        0
    };
    info!("Ring ready: {kind}, {slots} connection slots, fixed files: {fixed}, spin: {spin} µs");
    let spin = match spin {
        0 => 0,
        us => us.saturating_mul(pauses_per_us()).min(u32::MAX as u64) as u32,
    };

    let mut w = Worker {
        handler,
        listener,
        fixed,
        direct,
        conns: Vec::new(),
        scratch: Vec::with_capacity(1 << 16),
        dirty: Vec::with_capacity(1024),
        bufs,
        date: [0; 35],
        second: 0,
        live: 0,
        served: 0,
        loops: 0,
        starved: 0,
        hungry: 0,
    };
    w.tick();
    push(
        &mut sq,
        &submitter,
        &accept_multi(listener, fixed, pack(OP_ACCEPT, 0)),
    );
    loop {
        w.flush(&mut sq, &submitter);
        if w.hungry >= GROW_AFTER {
            w.hungry = 0;
            if w.bufs.grow() {
                info!("Receive buffers: {}", w.bufs.count());
            }
        }
        w.bufs.publish();
        sq.sync();
        if spin != 0 && sq.is_empty() {
            // Nothing to hand in. Watch for work a little before asking to sleep.
            let mut n = spin;
            while n != 0 && !sq.taskrun() {
                core::hint::spin_loop();
                n -= 1;
            }
        }
        cq.sync();
        if let Err(e) = submitter.submit_and_wait(1) {
            match e.raw_os_error() {
                Some(libc::EINTR) | Some(libc::EAGAIN) | Some(libc::EBUSY) => {}
                _ => return Err(e),
            }
        }
        w.loops += 1;
        w.tick();
        cq.sync();
        let mut next = cq.next();
        while let Some(cqe) = next {
            // Start pulling in the next one's memory while this one is busy.
            next = cq.next();
            if let Some(n) = &next {
                w.prefetch(n.user_data(), n.flags());
            }
            w.complete(
                cqe.user_data(),
                cqe.result(),
                cqe.flags(),
                &mut sq,
                &submitter,
            );
        }
    }
}

impl<H: Handler> Worker<H> {
    /// Once a second: a new date header and a line in the log.
    #[inline(always)]
    unsafe fn tick(&mut self) {
        let now = timestamp();
        if now == self.second {
            return;
        }
        self.second = now;
        nano_http_date(&mut self.date, false);
        if self.served != 0 {
            info!(
                "Server: RPS: {} kHz: {} CONNS: {} STARVED: {}",
                self.served,
                self.loops / 1000,
                self.live,
                self.starved
            );
        }
        self.served = 0;
        self.loops = 0;
        self.starved = 0;
        self.hungry = 0;
    }

    /// Hands every connection with fresh responses to the kernel.
    #[inline(always)]
    unsafe fn flush(&mut self, sq: &mut SubmissionQueue, submitter: &Submitter) {
        for k in 0..self.dirty.len() {
            let idx = *self.dirty.get_unchecked(k);
            let c = self.conns.get_unchecked_mut(idx as usize);
            c.dirty = false;
            if c.sending || c.closing || c.out.is_empty() {
                continue;
            }
            // The full buffer goes to the kernel, the empty one takes the next responses.
            std::mem::swap(&mut c.out, &mut c.inflight);
            c.sent = 0;
            c.sending = true;
            push(
                sq,
                submitter,
                &send(
                    kernel_cmds::Conn(idx, self.fixed),
                    c.inflight.as_ptr(),
                    c.inflight.len() as u32,
                    pack(OP_SEND, idx),
                ),
            );
        }
        self.dirty.clear();
    }

    #[inline(always)]
    unsafe fn mark_dirty(&mut self, idx: u32) {
        let c = self.conns.get_unchecked_mut(idx as usize);
        if !c.dirty && !c.out.is_empty() {
            c.dirty = true;
            self.dirty.push(idx);
        }
    }

    /// Asks for the connection and the received bytes of a completion that is
    /// up next. Both are cold by now and a miss costs more than the parse.
    #[inline(always)]
    unsafe fn prefetch(&self, user_data: u64, flags: u32) {
        let (op, idx) = unpack(user_data);
        if op != OP_RECV {
            return;
        }
        if (idx as usize) < self.conns.len() {
            _mm_prefetch::<_MM_HINT_T0>(self.conns.as_ptr().add(idx as usize).cast());
        }
        if let Some(bid) = cqueue::buffer_select(flags) {
            let p = self.bufs.buf(bid).cast::<i8>();
            _mm_prefetch::<_MM_HINT_T0>(p);
            _mm_prefetch::<_MM_HINT_T0>(p.add(64));
            _mm_prefetch::<_MM_HINT_T0>(p.add(128));
            _mm_prefetch::<_MM_HINT_T0>(p.add(192));
        }
    }

    #[inline(always)]
    unsafe fn complete(
        &mut self,
        user_data: u64,
        result: i32,
        flags: u32,
        sq: &mut SubmissionQueue,
        submitter: &Submitter,
    ) {
        let (op, idx) = unpack(user_data);
        match op {
            OP_RECV => self.on_recv(idx, result, flags, sq, submitter),
            OP_SEND => self.on_send(idx, result, sq, submitter),
            OP_ACCEPT => self.on_accept(result, flags, sq, submitter),
            // Only failures come back for these. The connection is on its way out anyway.
            OP_SHUTDOWN | OP_CLOSE => {}
            _ => warn!("Unmapped user data: {user_data:#x}"),
        }
    }

    #[inline(always)]
    unsafe fn on_recv(
        &mut self,
        idx: u32,
        result: i32,
        flags: u32,
        sq: &mut SubmissionQueue,
        submitter: &Submitter,
    ) {
        let more = cqueue::more(flags);
        if result > 0 {
            let bid = cqueue::buffer_select(flags).unwrap_unchecked();
            let data = core::slice::from_raw_parts(self.bufs.buf(bid), result as usize);
            let handler = self.handler;
            let c = self.conns.get_unchecked_mut(idx as usize);
            if self.direct && !c.closing && !c.sending && c.out.is_empty() {
                // Nothing queued ahead of us: answer into the hot scratch buffer
                // and hand it to the socket right here.
                let out = &mut self.scratch;
                out.clear();
                let ok = feed(
                    &mut c.partial,
                    out,
                    data,
                    &self.date,
                    handler,
                    &mut self.served,
                );
                self.bufs.give_back(bid);
                if !ok {
                    self.abort(idx, sq, submitter);
                } else if !out.is_empty() {
                    self.send_now(idx, sq, submitter);
                }
            } else {
                let ok = c.closing
                    || (c.feed(data, &self.date, handler, &mut self.served)
                        && c.out.len() <= MAX_OUT);
                self.bufs.give_back(bid);
                if !ok {
                    self.abort(idx, sq, submitter);
                } else {
                    self.mark_dirty(idx);
                }
            }
            if !more {
                self.rearm(idx, sq, submitter);
            }
            return;
        }
        if result == -libc::ENOBUFS {
            // Out of buffers for a moment. They're back by the time this goes in.
            self.starved += 1;
            self.hungry += 1;
            if !more {
                self.rearm(idx, sq, submitter);
            }
            return;
        }
        // Zero is goodbye, anything negative is a rude goodbye. Either way the
        // receive is over.
        self.conns.get_unchecked_mut(idx as usize).recv_armed = more;
        self.abort(idx, sq, submitter);
    }

    /// Sends the scratch buffer right away, the way the ancestors did.
    /// Whatever the socket won't take waits in the connection for the ring.
    #[inline(always)]
    unsafe fn send_now(&mut self, idx: u32, sq: &mut SubmissionQueue, submitter: &Submitter) {
        let out = &self.scratch;
        let n = libc::send(
            idx as RawFd,
            out.as_ptr().cast(),
            out.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        );
        if n as usize == out.len() {
            return;
        }
        let c = self.conns.get_unchecked_mut(idx as usize);
        if n >= 0 {
            c.out.extend_from_slice(out.get_unchecked(n as usize..));
        } else if *libc::__errno_location() == libc::EAGAIN {
            c.out.extend_from_slice(out);
        } else {
            self.abort(idx, sq, submitter);
            return;
        }
        self.mark_dirty(idx);
    }

    #[inline(always)]
    unsafe fn rearm(&mut self, idx: u32, sq: &mut SubmissionQueue, submitter: &Submitter) {
        let c = self.conns.get_unchecked_mut(idx as usize);
        if c.closing {
            c.recv_armed = false;
            self.maybe_close(idx, sq, submitter);
        } else {
            push(
                sq,
                submitter,
                &recv_multi(kernel_cmds::Conn(idx, self.fixed), pack(OP_RECV, idx)),
            );
        }
    }

    #[inline(always)]
    unsafe fn on_send(
        &mut self,
        idx: u32,
        result: i32,
        sq: &mut SubmissionQueue,
        submitter: &Submitter,
    ) {
        let c = self.conns.get_unchecked_mut(idx as usize);
        if result <= 0 {
            c.sending = false;
            c.inflight.clear();
            self.abort(idx, sq, submitter);
            return;
        }
        c.sent += result as u32;
        if (c.sent as usize) < c.inflight.len() {
            // The socket took a bite, not the whole thing. Feed it the rest.
            let rest = c.inflight.len() - c.sent as usize;
            let at = c.inflight.as_ptr().add(c.sent as usize);
            push(
                sq,
                submitter,
                &send(
                    kernel_cmds::Conn(idx, self.fixed),
                    at,
                    rest as u32,
                    pack(OP_SEND, idx),
                ),
            );
            return;
        }
        c.sending = false;
        c.inflight.clear();
        if c.closing {
            self.maybe_close(idx, sq, submitter);
        } else {
            self.mark_dirty(idx);
        }
    }

    #[cold]
    unsafe fn on_accept(
        &mut self,
        result: i32,
        flags: u32,
        sq: &mut SubmissionQueue,
        submitter: &Submitter,
    ) {
        if result >= 0 {
            let idx = result as u32;
            if self.conns.len() <= idx as usize {
                self.conns.resize_with(idx as usize + 1, Conn::default);
            }
            let c = self.conns.get_unchecked_mut(idx as usize);
            c.reset();
            c.open = true;
            c.recv_armed = true;
            self.live += 1;
            push(
                sq,
                submitter,
                &recv_multi(kernel_cmds::Conn(idx, self.fixed), pack(OP_RECV, idx)),
            );
        } else {
            warn!("Accept failed: {}", io::Error::from_raw_os_error(-result));
        }
        if !cqueue::more(flags) {
            push(
                sq,
                submitter,
                &accept_multi(self.listener, self.fixed, pack(OP_ACCEPT, 0)),
            );
        }
    }

    /// Done with this connection. It closes once nothing is in flight.
    #[cold]
    unsafe fn abort(&mut self, idx: u32, sq: &mut SubmissionQueue, submitter: &Submitter) {
        let c = self.conns.get_unchecked_mut(idx as usize);
        if !c.closing {
            c.closing = true;
            if c.recv_armed {
                // Ends the receive, and its completion brings us back here to close.
                push(
                    sq,
                    submitter,
                    &shutdown(kernel_cmds::Conn(idx, self.fixed), pack(OP_SHUTDOWN, idx)),
                );
            }
        }
        self.maybe_close(idx, sq, submitter);
    }

    #[cold]
    unsafe fn maybe_close(&mut self, idx: u32, sq: &mut SubmissionQueue, submitter: &Submitter) {
        let c = self.conns.get_unchecked_mut(idx as usize);
        if c.open && c.closing && !c.sending && !c.recv_armed {
            // Perform the sacred syscall ritual. RIP, file descriptor.
            c.reset();
            self.live -= 1;
            push(
                sq,
                submitter,
                &close(kernel_cmds::Conn(idx, self.fixed), pack(OP_CLOSE, idx)),
            );
        }
    }
}

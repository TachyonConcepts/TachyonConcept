// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::library::{
    server_internals::{
        OP_ACCEPT, OP_CLOSE, OP_RECV, OP_SEND, OP_SEND_NOW, OP_SHUTDOWN, build_listener, pack,
        unpack,
    },
    uring::{
        self,
        buf_ring::BufRing,
        kernel_cmds::{self, BUF_GROUP, accept_multi, close, recv_multi, send, send_now, shutdown},
    },
    request::Request,
    response::{Date, Response, Status},
    utils::{
        http::{self, Parsed},
        reuseport::steer_by_cpu,
    },
};
use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch, _rdtsc};
use core_affinity::CoreId;
use io_uring::{SubmissionQueue, Submitter, cqueue, squeue::Entry};
use nano_clock::{nano_http_date, timestamp};
use std::{
    io,
    net::TcpListener,
    os::fd::{AsRawFd, RawFd},
    sync::mpsc,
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
/// A worker keeps spinning while its waits average less than this. A spin cut
/// short that soon saved a trip through sleep and wake-up, which costs about
/// as much under a hypervisor. Longer waits cost more than they save, so a
/// worker that sees them sleeps instead and checks again every 64th loop.
const SPIN_WORTH_US: u64 = 4;
/// Seconds before a connection's client CPU is looked up again.
const CPU_RECHECK: u16 = 4;

/// What answers the requests. Every worker gets a clone of its own, so an
/// `Arc` of your state inside costs nothing per request.
pub trait Handler: Fn(&Request, &mut Response) + Clone + Send + 'static {}
impl<T: Fn(&Request, &mut Response) + Clone + Send + 'static> Handler for T {}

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

    /// Starts the workers and serves with `handler` until the process ends.
    /// Returns only if a worker can't get going: the address is taken, or
    /// io_uring is missing or forbidden (a container's seccomp filter, say).
    pub fn run<H: Handler>(self, handler: H) -> io::Result<()> {
        run(self, handler)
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
    if let Err(e) = steer_by_cpu(listeners[0].as_raw_fd(), listeners.len()) {
        warn!("CPU steering is off, the kernel hashes connections instead: {e}");
    }
    info!(
        "Listening on {} with {} workers",
        server.addr, server.workers
    );
    // Every worker reports once, ready or not, so a ring that can't be set up
    // comes back as an error here instead of a log line nobody reads.
    let (ready_tx, ready_rx) = mpsc::channel::<io::Result<()>>();
    for (i, listener) in listeners.into_iter().enumerate() {
        let core = (!cores.is_empty()).then(|| cores[i % cores.len()]);
        let ready = ready_tx.clone();
        let uring_size = server.uring_size;
        let handler = handler.clone();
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
                let mut ready = Some(ready);
                loop {
                    if let Err(e) = unsafe {
                        work(listener.as_raw_fd(), uring_size, handler.clone(), &mut ready)
                    } {
                        // Never served a thing: no point trying again.
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(Err(io::Error::new(
                                e.kind(),
                                format!("worker {i} couldn't start its ring: {e}"),
                            )));
                            return;
                        }
                        error!("worker error: {e}");
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            })?;
    }
    drop(ready_tx);
    for _ in 0..server.workers {
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => break,
        }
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
    /// This connection's answers in the worker's batch: where they start and
    /// how long they are. A length of zero means none.
    batch_at: u32,
    batch_len: u32,
    open: bool,
    recv_armed: bool,
    sending: bool,
    closing: bool,
    dirty: bool,
    /// The batch went to the kernel and hasn't said how it went.
    batching: bool,
    /// Close once everything queued is out: the client asked, or broke the rules.
    hangup: bool,
    /// A `100 Continue` went out for the request still coming in.
    continued: bool,
    /// The CPU the client's packets come in on, once we've asked. On
    /// loopback that's the client thread's own CPU.
    cpu: u16,
    /// The second we last asked, give or take a wrap.
    asked: u16,
    /// How much of `inflight` is gone.
    sent: u32,
    /// Responses the kernel is sending right now. Hands off until it's done.
    inflight: Vec<u8>,
}

impl Conn {
    fn reset(&mut self) {
        // Keep the memory for the next tenant, unless the last one was a hoarder.
        for v in [&mut self.out, &mut self.inflight, &mut self.partial] {
            v.clear();
            if v.capacity() > 1 << 16 {
                *v = Vec::new();
            }
        }
        self.sent = 0;
        self.batch_at = 0;
        self.batch_len = 0;
        self.batching = false;
        self.hangup = false;
        self.continued = false;
        self.cpu = u16::MAX;
        self.open = false;
        self.recv_armed = false;
        self.sending = false;
        self.closing = false;
        self.dirty = false;
    }
}

/// The per-connection bits a feed looks at.
struct Fed<'a> {
    partial: &'a mut Vec<u8>,
    continued: &'a mut bool,
}

/// Answers every whole request in `data`, with whatever was left over last time
/// in front of it. Leftovers go back to `partial`. `true` means hang up once
/// the answers are out: the client asked to, or sent something we won't take.
#[inline(always)]
unsafe fn feed<H: Handler>(
    conn: Fed,
    out: &mut Vec<u8>,
    data: &[u8],
    date: &Date,
    handler: &H,
    served: &mut u64,
) -> bool {
    let partial = conn.partial;
    if partial.is_empty() {
        let (used, hangup) = serve(data, out, date, handler, served, conn.continued);
        if !hangup && used < data.len() {
            partial.extend_from_slice(data.get_unchecked(used..));
        }
        return hangup;
    }
    partial.extend_from_slice(data);
    let (used, hangup) = serve_cold(partial, out, date, handler, served, conn.continued);
    if hangup || used == partial.len() {
        partial.clear();
    } else {
        partial.drain(..used);
    }
    hangup || partial.len() > http::MAX_HEAD + http::MAX_BODY
}

/// [`feed`] for the paths that aren't the hot one, kept out of line so the
/// hot one stays small enough for the handler to be inlined into it.
#[inline(never)]
unsafe fn feed_cold<H: Handler>(
    conn: Fed,
    out: &mut Vec<u8>,
    data: &[u8],
    date: &Date,
    handler: &H,
    served: &mut u64,
) -> bool {
    feed(conn, out, data, date, handler, served)
}

/// [`serve`] for a request that came in pieces. Rare, and out of line.
#[inline(never)]
unsafe fn serve_cold<H: Handler>(
    buf: &[u8],
    out: &mut Vec<u8>,
    date: &Date,
    handler: &H,
    served: &mut u64,
    continued: &mut bool,
) -> (usize, bool) {
    serve(buf, out, date, handler, served, continued)
}

/// Answers the requests at the start of `buf`: how many bytes they took, and
/// whether to hang up after.
#[inline(always)]
unsafe fn serve<H: Handler>(
    buf: &[u8],
    out: &mut Vec<u8>,
    date: &Date,
    handler: &H,
    served: &mut u64,
    continued: &mut bool,
) -> (usize, bool) {
    let mut pos = 0;
    while pos < buf.len() {
        let rest = buf.get_unchecked(pos..);
        match http::parse(rest) {
            Parsed::Request(line) => {
                let len = line.len;
                let head_only = line.method.len() == 4 && line.method == b"HEAD";
                let close = line.close;
                let mut res = Response::new(out, date, close, head_only);
                handler(&Request::new(rest, line), &mut res);
                res.finish();
                let close = res.closes();
                pos += len;
                *served += 1;
                *continued = false;
                if close {
                    return (pos, true);
                }
            }
            Parsed::Partial => break,
            Parsed::Continue => {
                if !*continued {
                    *continued = true;
                    out.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                break;
            }
            Parsed::Bad(code) => {
                refuse(out, date, code);
                return (pos, true);
            }
        }
    }
    (pos, false)
}

/// The answer to a request we won't take, on its way out the door.
#[cold]
#[inline(never)]
fn refuse(out: &mut Vec<u8>, date: &Date, code: u16) {
    let status = Status::of(code);
    let mut res = Response::new(out, date, true, false);
    res.status(status).text(status.reason());
}

/// How answers leave.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendMode {
    /// Every connection's answers go one after another into the worker's
    /// batch, and one submit hands the kernel a send for each, sends that
    /// never wait. One trip into the kernel for the lot, and the batch is free
    /// again the moment it returns.
    Batch,
    /// A plain `send` per connection, straight out of `scratch`, right after
    /// parsing.
    Direct,
    /// A buffer per connection and a ring send that waits for room.
    Ring,
}

struct Worker<H> {
    handler: H,
    listener: RawFd,
    /// Connections live in the ring's file table (`true`) or are plain descriptors.
    fixed: bool,
    mode: SendMode,
    /// Sends go out grouped by the CPU the client sits on.
    sort: bool,
    /// The batch's send order, scratch space: CPU, then position.
    order: Vec<u64>,
    conns: Vec<Conn>,
    /// Where direct answers are written, and batched ones. One buffer for
    /// everybody, so it stays in cache.
    scratch: Vec<u8>,
    /// Connections whose answers sit in `scratch`, not yet handed in.
    batch: Vec<u32>,
    /// Batched sends the kernel hasn't answered yet. `scratch` stays put until
    /// they're all back.
    pending: u32,
    /// Connections with something to send, each once.
    dirty: Vec<u32>,
    bufs: BufRing,
    date: Date,
    second: i64,
    live: usize,
    // RPS and Hz
    served: u64,
    loops: u64,
    /// Spins that work cut short, spins that ran out, and TSC ticks spent
    /// spinning, this second.
    spin_hits: u64,
    spin_misses: u64,
    spun: u64,
    /// Ticks the last few spins took, on average, the ones that ran out too.
    wait_avg: u64,
    /// TSC ticks a second.
    tsc_hz: u64,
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

/// How many time stamp counter ticks make a microsecond here. The best of
/// three tries, in case the scheduler barges into one.
fn ticks_per_us() -> u64 {
    (0..3)
        .map(|_| {
            let start = Instant::now();
            let t0 = unsafe { _rdtsc() };
            while start.elapsed() < Duration::from_micros(500) {}
            let t1 = unsafe { _rdtsc() };
            (t1 - t0) * 1000 / (start.elapsed().as_nanos() as u64).max(1)
        })
        .min()
        .unwrap_or(1)
        .max(1)
}

/// The CPU a socket's packets come in on, or the last CPU there is when the
/// kernel won't say.
#[cold]
fn incoming_cpu(fd: RawFd) -> u16 {
    let mut cpu: libc::c_int = -1;
    let mut len = core::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_INCOMING_CPU,
            (&mut cpu as *mut libc::c_int).cast(),
            &mut len,
        )
    } == 0;
    if ok && (0..u16::MAX as libc::c_int).contains(&cpu) {
        cpu as u16
    } else {
        u16::MAX - 1
    }
}

/// One worker: one ring, one listener, one core, no locks, no sharing.
unsafe fn work<H: Handler>(
    listener: RawFd,
    uring_size: u32,
    handler: H,
    ready: &mut Option<mpsc::Sender<io::Result<()>>>,
) -> io::Result<()> {
    let mode = std::env::var("TACHYON_RING").unwrap_or_else(|_| "defer".into());
    let send_mode = match std::env::var("TACHYON_SEND").as_deref() {
        Ok("direct") => SendMode::Direct,
        Ok("ring") => SendMode::Ring,
        _ => SendMode::Batch,
    };
    // A direct send needs a real file descriptor. The others could use the
    // ring's file table, and on 6.8 they're slower for it.
    let fixed = send_mode != SendMode::Direct
        && std::env::var("TACHYON_FIXED").is_ok_and(|v| v == "1");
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
    let tpu = if spin == 0 { 1 } else { ticks_per_us() };
    let spin = spin.saturating_mul(tpu);
    let worth = SPIN_WORTH_US * tpu;
    // No `pause` in the wait unless asked: under a hypervisor a loop of them
    // trips the pause filter, and every trip is an exit to the host that the
    // guest books as busy time spent on nothing.
    let pause = std::env::var("TACHYON_PAUSE").is_ok_and(|v| v == "1");

    let mut w = Worker {
        handler,
        listener,
        fixed,
        mode: send_mode,
        // Registered files have no descriptor to ask the kernel about.
        sort: !fixed && std::env::var("TACHYON_SORT").map_or(true, |v| v != "0"),
        order: Vec::with_capacity(1024),
        conns: Vec::new(),
        scratch: Vec::with_capacity(1 << 18),
        batch: Vec::with_capacity(1024),
        pending: 0,
        dirty: Vec::with_capacity(1024),
        bufs,
        date: [0; 35],
        second: 0,
        live: 0,
        served: 0,
        loops: 0,
        spin_hits: 0,
        spin_misses: 0,
        spun: 0,
        wait_avg: 0,
        tsc_hz: tpu * 1_000_000,
        starved: 0,
        hungry: 0,
    };
    w.tick();
    push(
        &mut sq,
        &submitter,
        &accept_multi(listener, fixed, pack(OP_ACCEPT, 0)),
    );
    if let Some(ready) = ready.take() {
        let _ = ready.send(Ok(()));
    }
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
        if spin != 0 && sq.is_empty() && (w.wait_avg <= worth || w.loops % 64 == 0) {
            // Nothing to hand in. Watch for work a little before asking to
            // sleep, while that keeps paying.
            let start = _rdtsc();
            let end = start + spin;
            let mut now = start;
            if pause {
                while !sq.taskrun() && now < end {
                    core::hint::spin_loop();
                    now = _rdtsc();
                }
            } else {
                while !sq.taskrun() && now < end {
                    now = _rdtsc();
                }
            }
            let took = now - start;
            w.spun += took;
            if now < end {
                w.spin_hits += 1;
            } else {
                w.spin_misses += 1;
            }
            w.wait_avg = w.wait_avg - w.wait_avg / 8 + took / 8;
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
                "Server: RPS: {} kHz: {} CONNS: {} STARVED: {} SPUN: {} found work, {} ran out, {}% of the second, {} ns lately",
                self.served,
                self.loops / 1000,
                self.live,
                self.starved,
                self.spin_hits,
                self.spin_misses,
                self.spun * 100 / self.tsc_hz.max(1),
                self.wait_avg * 1_000_000_000 / self.tsc_hz.max(1)
            );
        }
        self.served = 0;
        self.loops = 0;
        self.spin_hits = 0;
        self.spin_misses = 0;
        self.spun = 0;
        self.starved = 0;
        self.hungry = 0;
    }

    /// Hands every connection with fresh responses to the kernel.
    #[inline(always)]
    unsafe fn flush(&mut self, sq: &mut SubmissionQueue, submitter: &Submitter) {
        let base = self.scratch.as_ptr();
        if self.sort && self.batch.len() > 1 {
            // Answers to one client thread go out together: it wakes up once
            // for the lot instead of once for every few. Order of arrival
            // within each group.
            self.order.clear();
            let now = self.second as u16;
            for (k, &idx) in self.batch.iter().enumerate() {
                let c = self.conns.get_unchecked_mut(idx as usize);
                // Threads move, now and then, so every connection gets asked
                // again every few seconds: one system call per connection
                // per CPU_RECHECK. A connection on its way out isn't worth
                // one: it goes last.
                if c.hangup {
                    c.cpu = u16::MAX - 1;
                } else if c.cpu == u16::MAX || now.wrapping_sub(c.asked) >= CPU_RECHECK {
                    c.cpu = incoming_cpu(idx as RawFd);
                    c.asked = now;
                }
                self.order.push((c.cpu as u64) << 48 | (k as u64) << 32 | idx as u64);
            }
            self.order.sort_unstable();
            for (k, &key) in self.order.iter().enumerate() {
                *self.batch.get_unchecked_mut(k) = key as u32;
            }
        }
        for k in 0..self.batch.len() {
            let idx = *self.batch.get_unchecked(k);
            let c = self.conns.get_unchecked_mut(idx as usize);
            if c.batch_len == 0 || c.batching {
                continue;
            }
            if c.closing {
                c.batch_len = 0;
                continue;
            }
            c.batching = true;
            self.pending += 1;
            push(
                sq,
                submitter,
                &send_now(
                    kernel_cmds::Conn(idx, self.fixed),
                    base.add(c.batch_at as usize),
                    c.batch_len,
                    pack(OP_SEND_NOW, idx),
                ),
            );
        }
        self.batch.clear();
        for k in 0..self.dirty.len() {
            let idx = *self.dirty.get_unchecked(k);
            let c = self.conns.get_unchecked_mut(idx as usize);
            c.dirty = false;
            if c.sending || c.batching || c.closing || c.out.is_empty() {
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
            OP_SEND_NOW => self.on_send_now(idx, result, sq, submitter),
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
            let c = self.conns.get_unchecked_mut(idx as usize);
            if c.closing || c.hangup {
                // Done listening. Whatever else comes in is dropped.
                self.bufs.give_back(bid);
            } else if self.mode == SendMode::Batch
                && self.pending == 0
                && !c.sending
                && !c.batching
                && c.out.is_empty()
            {
                // The usual case: answers go to the end of the batch.
                if self.batch.is_empty() {
                    self.scratch.clear();
                }
                let at = self.scratch.len();
                let hangup = feed(
                    Fed {
                        partial: &mut c.partial,
                        continued: &mut c.continued,
                    },
                    &mut self.scratch,
                    data,
                    &self.date,
                    &self.handler,
                    &mut self.served,
                );
                self.bufs.give_back(bid);
                let n = (self.scratch.len() - at) as u32;
                if n != 0 {
                    if c.batch_len == 0 {
                        c.batch_at = at as u32;
                        c.batch_len = n;
                        self.batch.push(idx);
                    } else if (c.batch_at + c.batch_len) as usize == at {
                        c.batch_len += n;
                    } else {
                        // Someone else's answers got in between. Rare: this
                        // connection's go to its own buffer, in order.
                        let mine = self.scratch.get_unchecked(c.batch_at as usize..);
                        c.out.extend_from_slice(&mine[..c.batch_len as usize]);
                        c.out.extend_from_slice(self.scratch.get_unchecked(at..));
                        c.batch_len = 0;
                        c.hangup |= hangup;
                        self.mark_dirty(idx);
                        return self.received(idx, more, sq, submitter);
                    }
                }
                c.hangup = hangup;
                if hangup && c.batch_len == 0 {
                    self.abort(idx, sq, submitter);
                }
            } else if self.mode == SendMode::Direct && !c.sending && c.out.is_empty() {
                // Nothing queued ahead of us: answer into the hot scratch buffer
                // and hand it to the socket right here.
                self.scratch.clear();
                c.hangup = feed_cold(
                    Fed {
                        partial: &mut c.partial,
                        continued: &mut c.continued,
                    },
                    &mut self.scratch,
                    data,
                    &self.date,
                    &self.handler,
                    &mut self.served,
                );
                self.bufs.give_back(bid);
                if !self.scratch.is_empty() {
                    self.send_now(idx, sq, submitter);
                } else if c.hangup {
                    self.abort(idx, sq, submitter);
                }
            } else {
                if c.batch_len != 0 && !c.batching {
                    // Answers waiting in the batch come first.
                    let mine = self.scratch.get_unchecked(c.batch_at as usize..);
                    c.out.extend_from_slice(&mine[..c.batch_len as usize]);
                    c.batch_len = 0;
                }
                c.hangup = feed_cold(
                    Fed {
                        partial: &mut c.partial,
                        continued: &mut c.continued,
                    },
                    &mut c.out,
                    data,
                    &self.date,
                    &self.handler,
                    &mut self.served,
                );
                self.bufs.give_back(bid);
                if c.out.len() > MAX_OUT {
                    self.abort(idx, sq, submitter);
                } else {
                    self.mark_dirty(idx);
                }
            }
            return self.received(idx, more, sq, submitter);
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

    /// After a receive: arms the next one if the kernel stopped this one.
    #[inline(always)]
    unsafe fn received(&mut self, idx: u32, more: bool, sq: &mut SubmissionQueue, submitter: &Submitter) {
        if !more {
            self.rearm(idx, sq, submitter);
        }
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
            if self.conns.get_unchecked(idx as usize).hangup {
                self.abort(idx, sq, submitter);
            }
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
        } else if c.hangup && c.out.is_empty() {
            self.abort(idx, sq, submitter);
        } else {
            self.mark_dirty(idx);
        }
    }

    /// A batched send is back. What the socket wouldn't take goes in front of
    /// whatever piled up since, and waits for the ring.
    #[inline(always)]
    unsafe fn on_send_now(
        &mut self,
        idx: u32,
        result: i32,
        sq: &mut SubmissionQueue,
        submitter: &Submitter,
    ) {
        self.pending -= 1;
        let c = self.conns.get_unchecked_mut(idx as usize);
        c.batching = false;
        let len = c.batch_len;
        c.batch_len = 0;
        if result == len as i32 {
            if c.closing {
                self.maybe_close(idx, sq, submitter);
            } else if c.hangup && c.out.is_empty() {
                self.abort(idx, sq, submitter);
            } else {
                self.mark_dirty(idx);
            }
            return;
        }
        let sent = match result {
            n if n >= 0 => n as u32,
            n if n == -libc::EAGAIN => 0,
            _ => {
                self.abort(idx, sq, submitter);
                return;
            }
        };
        if !c.closing {
            let rest = self
                .scratch
                .get_unchecked((c.batch_at + sent) as usize..(c.batch_at + len) as usize);
            c.out.splice(0..0, rest.iter().copied());
            self.mark_dirty(idx);
        } else {
            self.maybe_close(idx, sq, submitter);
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
        if c.open && c.closing && !c.sending && !c.batching && !c.recv_armed {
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

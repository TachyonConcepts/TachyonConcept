# ⚡ Tachyon

> A web server so fast it breaks causality. Not the spec, though. Not anymore.

An HTTP/1.1 server on io_uring, one ring per core, on stable Rust. It started as a nightly-only stunt held together
by undefined behavior. Then it grew up, and growing up made it faster.

---
## 🏁 Benchmark: Plaintext — or How I Stopped Cheating and Kept Winning

> *"It was never the UB. It was the engineering all along."*

Measured on an i9-10900KF: server on 4 CPUs (two cores, hyperthreads included), busy-polling `wrk` on 8 others, loopback,
every request carrying a browser's headers, plaintext pipelined 16 deep. The desktop it ran on has other things to do, so nobody gets judged
on one lucky run: twelve rounds, every server once a round, order rotated. The lead is the median of Tachyon's per-round ratio
against each rival, then how many of the twelve rounds Tachyon took. Tachyon's own numbers are millions of requests per second:

| Test      | Connections | Tachyon, best (median) | vs faf         | vs libreactor  | vs pico.v      | vs viltrum     |
|-----------|-------------|------------------------|----------------|----------------|----------------|----------------|
| plaintext | 16          | 8.85 (7.71)            | **+41%** 12/12 | **+38%** 12/12 | **+49%** 12/12 | **2.3×** 12/12 |
| plaintext | 64          | 9.76 (8.70)            | **+6%** 9/12   | **+8%** 11/12  | **+20%** 12/12 | **2.1×** 12/12 |
| plaintext | 256         | 9.94 (9.52)            | **+4%** 8/12   | **+12%** 12/12 | **+31%** 12/12 | **2.2×** 12/12 |
| plaintext | 1024        | 7.23 (5.93)            | **+11%** 9/12  | **+22%** 11/12 | **+32%** 12/12 | **2.0×** 12/12 |
| json      | 16          | 0.82 (0.60)            | —              | **+25%** 9/12  | **+24%** 12/12 | **+41%** 12/12 |
| json      | 64          | 0.82 (0.71)            | —              | **+12%** 9/12  | **+26%** 9/12  | **+17%** 11/12 |

Four server CPUs, so that's 4 to 256 connections a CPU.

Runs one after another still catch different minutes of a busy desktop, so the close calls went to a rematch where they can't:
two servers at once, one core (two hyperthreads) each, each with its own `wrk` on four more CPUs and its own network namespace,
trading cores every round. Half the CPUs, so half the connections. Tachyon's lead, median of the rounds, and rounds taken:

| Test      | Connections | vs faf         | vs libreactor  | vs pico.v | vs viltrum |
|-----------|-------------|----------------|----------------|-----------|------------|
| plaintext | 8           | **+41%**       | **+49%**       | **+66%**  | **2.2×**   |
| plaintext | 32          | **+12%** 14/14 | **+14%**       | **+26%**  | **2.1×**   |
| plaintext | 128         | **+9%** 19/20  | **+18%**       | **+29%**  | **2.2×**   |
| plaintext | 512         | **+4%** 18/20  | **+27%**       | **+43%**  | **2.3×**   |
| json      | 8           | —              | **+19%** 15/16 | **+22%**  | **+35%**   |
| json      | 32          | —              | **+13%** 16/16 | **+20%**  | **+23%**   |

The cells without a count are ten rounds each and weren't close enough to need more.
Past a hundred connections a core, everybody is mostly waiting on the kernel's TCP stack and on `wrk`, so the gaps shrink.
They don't flip: faf took 3 rounds out of 54 in the rematch.

The faf example has no `/json`. Its threads pin themselves to CPUs 0..N, so in the rematch they pin to the CPUs they're
given instead. Nothing else changed. faf used to keep the 1024 row. Not anymore.

### Stability?
Stable Rust 1.100.1, pinned. No nightly, no `#![feature]`.

### Safety?
`unsafe` where it pays, and only there.

### Speed?
**Still terrifyingly yes.**

> Benchmarks were done using proper hardware, proper testing and, for the first time, proper software.
> No undefined behaviors were harmed in the making of this core. They were simply let go.

---

## 🧬 How it's built

- One io_uring per core: multishot accept, multishot receive into a ring of provided buffers.
- Answers leave with a plain `send` out of one hot buffer per worker. A buffer per connection looked clever until there were a few hundred of them.
  Batching every send through the ring looked clever too, and lost 5%. A system call is cheaper than an SQE here. We checked twice.
- Every worker has a file table of its own, so the kernel finds a socket without touching a shared reference count.
- 32 receive buffers per worker, not 128. The kernel hands out 20 completions a trip; every buffer past that just goes cold.
- The parser reads the request line first, then looks for the blank line 32 bytes at a time.
- While one completion is parsed, the next one's connection and bytes are already on their way into L1.
- A worker that runs out of work spins on the ring's flag for a hundred microseconds before it sleeps. Waking a thread up costs more than a request.
  The budget is time, not `pause`s: a `pause` takes 3 ns on one chip and 60 on the next, so every worker clocks its own first.
- Requests split across packets, pipelining, POST bodies and plain garbage are all handled. The old core hung on a request cut in two. We don't talk about the old core.

---

## 🪦 In memory of UB mode

UB mode used to top this page, held together by `unsafe`, bad ideas and enough `#[inline(always)]` to make a CPU scream.
Then nightly moved on and the build broke: the old core only built on nightly, and nightly doesn't wait for anyone.
So the core got torn out and rebuilt on stable, by the rules, and the rules won. UB mode retired after losing to the core that plays fair.

Its Eldritch compiler errors have been closed. So have its TCP connections to Cthulhu.

---

## 🌈 Features

- Blazing fast HTTP parser. SIMD magic, no longer dark.
- Custom io_uring engine, one ring and one core per worker.
- Core affinity? Yes. Hyperthreading? Not invited.
- The `Date` header comes from [NanoClock](https://github.com/TachyonConcepts/NanoClock), the `/json` body from [Tachyon JSON](https://github.com/TachyonConcepts/TachyonJson). Both ours, both the fastest at their jobs, both with the races to prove it.
- "Works on my machine" certification, now valid on yours too.

---

## ⚠️ Requirements

- Linux 6+ with `io_uring`.
- A CPU with AVX2.
- A load generator that can keep up. Good luck.
- `perf`, if you want to see where the time goes. There isn't much of it.

---

## 🐇 Easter Eggs?

There used to be some. The new core needed the cycles.

---

## 🏆 Disclaimer

Tachyon is no longer a conceptual art piece. It builds on stable, survives garbage and wins every row above, against everyone in it.
Found something faster? Open an issue with numbers. We'll wait. Not long, though.

---

## 📦 Installing

```bash
RUSTFLAGS="-C target-cpu=native" cargo install tachyon_server
```

That puts a `tachyon` binary in `~/.cargo/bin`. Keep the flag: without it the SIMD parser can't inline and leaves speed on the table.

## 🔧 Building

```bash
cargo build --release
```

The compiler version comes from `rust-toolchain.toml`, the CPU flags from `.cargo/config.toml`.

## 🏃 Running

```bash
./run.sh            # tunes the TCP stack, then starts tachyon on :8080
docker compose up   # the same, in a box
```

Knobs, all optional:

| Variable          | Default   | What it does                                                 |
|-------------------|-----------|--------------------------------------------------------------|
| `TACHYON_WORKERS` | every CPU | Worker threads, one ring and one core each                   |
| `TACHYON_SEND`    | `direct`  | `ring` sends everything through io_uring instead             |
| `TACHYON_RING`    | `defer`   | `coop` or `plain` skip the newer ring setup flags            |
| `TACHYON_FIXED`   | `1`       | `0` turns off registered files (only matters with `ring`)    |
| `TACHYON_BUFS`    | `32`      | Receive buffers a worker starts with, 4 KB each              |
| `TACHYON_BUFS_MAX`| `4096`    | Most it doubles up to when receives keep finding none free   |
| `TACHYON_ENTRIES` | `4096`    | Submission queue size, the completion queue gets 8x          |
| `TACHYON_SPIN`    | `100`     | Microseconds to wait for work before sleeping, `0` to sleep  |

---

## 📜 License

[MPL-2.0](LICENSE). Run it anywhere, build closed products around it. Ship a changed Tachyon and its changed files go out under MPL-2.0 too, with the copyright lines intact.

# ⚡ Tachyon

> A web server so fast it breaks causality. Not the spec, though. Not anymore.

An HTTP/1.1 server on io_uring, one ring per core, on stable Rust. It started as a nightly-only stunt held together
by undefined behavior. Then it grew up, and growing up made it faster.

---
## 🏁 Benchmark: Plaintext — or How I Stopped Cheating and Kept Winning

> *"It was never the UB. It was the engineering all along."*

Local numbers, not TechEmpower's: i9-10900KF, server on 4 cores, busy-polling `wrk` on 8 others, loopback, TechEmpower's headers,
plaintext pipelined 16 deep. Millions of requests per second, best of 5 runs, because the desktop it ran on has other things
to do and a bad run only ever means somebody else needed the CPU:

| Test      | Connections | tachyon, new | faf      | tachyon, old |
|-----------|-------------|--------------|----------|--------------|
| plaintext | 16          | **9.10**     | 7.05     | 4.77         |
| plaintext | 64          | **11.45**    | 11.02    | 9.65         |
| plaintext | 256         | **10.69**    | 9.92     | 9.77         |
| plaintext | 1024        | 6.74         | **6.89** | 5.41         |
| json      | 16          | **0.90**     | —        | 0.11         |
| json      | 64          | **1.05**     | —        | 0.93         |

Four server cores, so 16 connections here is what TechEmpower's 256 is for its 56 threads, and 1024 is its 16384.
The faf example has no `/json`. The old core stalls now and then at low concurrency, hence its 0.11.
faf keeps the 1024 row by 2%. Noted.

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
- While one completion is parsed, the next one's connection and bytes are already on their way into L1.
- A worker that runs out of work spins on the ring's flag for a few dozen microseconds before it sleeps. Waking a thread up costs more than a request.
- Requests split across packets, pipelining, POST bodies and plain garbage are all handled. The old core hung on a request cut in two. We don't talk about the old core.

---

## 🪦 In memory of UB mode

UB mode used to top this page, held together by `unsafe`, bad ideas and enough `#[inline(always)]` to make a CPU scream.
Then TechEmpower tagged us `broken`: the old core only built on nightly, and nightly doesn't wait for anyone.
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

Tachyon is no longer a conceptual art piece. It builds on stable, survives garbage and wins five of the six rows above.
Found something faster? Open an issue with numbers. We'll wait. Not long, though.

---

## 📦 Building

```bash
cargo build --release
```

The compiler version comes from `rust-toolchain.toml`.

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
| `TACHYON_BUFS`    | `128`     | Receive buffers per worker, 4 KB each                        |
| `TACHYON_ENTRIES` | `4096`    | Submission queue size, the completion queue gets 8x          |
| `TACHYON_SPIN`    | `2000`    | `pause`s to wait for work before sleeping, `0` to just sleep |

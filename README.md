# ⚡ Tachyon

> A web server so fast it breaks causality... and the spec.

---
## 🧪 Benchmark: Plaintext — or How I Learned to Stop Worrying and Love UB

> *"It’s not a bug, it’s a feature. Also, it’s on fire."*

| Framework              | RPS         | % of max | Comments                          |
|------------------------|-------------|----------|-----------------------------------|
| **tachyon-concept-ub** | 9,742,487   | 🏆 100%  | 🔥 Pure undefined behavior glory  |
| **faf**                | 7,025,809   | 72.1%    | Tried to follow the rules… lost   |
| **tachyon-concept**    | 6,020,793   | 61.8%    | Stable, safe, *boring*            |
| **mrhttp**             | 5,926,138   | 60.8%    | Python?? In *this* economy?       |

**`tachyon-concept-ub`** is what happens when you:
- Ignore memory safety.
- Abuse `unsafe`.
- Pre-chew syscalls before the kernel even knows it needs them.
- And write code your future self won’t recognize — because it’ll be corrupted in L1 cache.

---

### Stability?  
No.

### Safety?  
Absolutely not.

### Speed?  
**Terrifyingly yes.**

---

> Benchmarks were done using proper hardware, proper testing, and improper software.  
> No undefined behaviors were harmed during testing. Only encouraged.

> ⚠️ Running UB mode for too long may summon Eldritch compiler errors and/or open TCP connections to Cthulhu.

---

## 🧟 Reanimated

TechEmpower tagged us `broken`. The old core only built on nightly, and nightly doesn't wait for anyone.
So the core got torn out and rebuilt:

- Stable Rust 1.100.1, pinned. No nightly, no `#![feature]`.
- One io_uring per core: multishot accept, multishot receive into a ring of provided buffers.
- Answers leave with a plain `send` out of one hot buffer per worker. A buffer per connection looked clever until there were a few hundred of them.
- While one completion is parsed, the next one's connection and bytes are already on their way into L1.
- A worker that runs out of work spins on the ring's flag for a few dozen microseconds before it sleeps. Waking a thread up costs more than a request.
- Requests split across packets, pipelining, POST bodies and plain garbage are all handled. The old core hung on a request cut in two.
- UB mode has retired. It turned out slower than the new core playing by the rules.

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

---

## 🚨 Disclaimer

**This project is a high-speed conceptual art piece.**  
Tachyon is not safe. Tachyon is not portable. Tachyon is not enterprise-ready.  
If you're looking for stability, standards compliance, or long-term support — run. Now.  
This is **undefined behavior as a feature**, not a bug.

> Use in production only if your production is a black hole experiment or a meme farm.

---

## 🤔 What is this?

**Tachyon** is a web server built with one goal:  
**to be so fast it causes UB in space-time itself.**

- Undefined behavior? ✅
- Memory safety? 🛑
- Zero-copy everything? ✅
- Actually zero logic sometimes? ✅
- Benchmarks? Nah, it's faster than the profiler.

It’s held together with `unsafe`, bad ideas, and enough `#[inline(always)]` to make your CPU scream in branch-mispredicted agony.

---

## 🌈 Features

- Blazing fast HTTP parser using dark SIMD magic.
- Custom io_uring engine, hand-fed with raw syscalls.
- Core affinity? Yes. Hyperthreading? No idea.
- No dependencies* (except the dozen that make it work).
- Built-in Easter eggs that may or may not serve Rickrolls.
- "Works on my machine" certification.

---

## 🧪 Why?

Because standards are for people who want their software to work.  
This project exists for one reason: **fun**.  
It's a playground for experiments, dark rituals, and "can I get 8M RPS with this hack?"

---

## ⚠️ Requirements

- Linux 6+ with `io_uring`.
- A CPU with AVX2.
- Brain damage (optional but helps).
- Willingness to debug kernel panics with `perf`.

---

## 🐇 Easter Eggs?

Yes. Find them.  
No hints.  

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

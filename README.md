# ⚡ Tachyon

> A web server so fast it breaks causality. Not the spec, though. Not anymore.

An HTTP/1.1 server on io_uring, one ring per core, on stable Rust. It started as a nightly-only stunt held together
by undefined behavior. Then it grew up, and growing up made it faster.

---
## 🏁 Benchmark — or How I Stopped Cheating and Kept Winning

> *"It was never the UB. It was the engineering all along."*

The numbers come from [Vacuum](https://hpcl.io/vacuum), round
[VAC-20261211-002912](https://github.com/HPCL-IO/VACUUM/blob/main/results/20261211-002912.json): ten servers on an
8 vCPU EPYC 9354 under KVM, Linux 6.8, every one built from its public repo at a pinned commit, this one included.
The server gets one or two cores, `wrk` gets the rest, and the score is **VRPS**: 256 × requests ÷ busy core-seconds,
what the server would answer on 256 cores if every one did what these do. Browser headers, plaintext pipelined 16
deep, three runs a cell, taken in rounds across all ten servers.

| Test      | Cores | Tachyon        | Runner-up    | Lead      | Cycles a request, Tachyon vs runner-up |
|-----------|-------|----------------|--------------|-----------|----------------------------------------|
| plaintext | 1     | **456M VRPS**  | FaF, 449M    | +2%       | 2,111 vs 2,421                         |
| plaintext | 2     | **491M VRPS**  | FaF, 430M    | **+14%**  | 1,956 vs 2,284                         |
| json      | 1     | **35.0M VRPS** | Valk, 31.2M  | **+12%**  | 26,306 vs 32,206                       |
| json      | 2     | **36.5M VRPS** | Valk, 30.7M  | **+19%**  | 27,503 vs 30,286                       |

Every cell of the round, Tachyon against whoever came second in it:

| Test      | Connections a core | One core           | Two cores          |
|-----------|--------------------|--------------------|--------------------|
| plaintext | 16                 | **+7%** vs FaF     | **+5%** vs FaF     |
| plaintext | 64                 | **+7%** vs FaF     | **+14%** vs FaF    |
| plaintext | 256                | +0.5% vs FaF       | **+14%** vs FaF    |
| json      | 16                 | **+20%** vs viltrum| **+14%** vs Valk   |
| json      | 64                 | **+13%** vs Valk   | **+22%** vs Valk   |
| json      | 256                | **+12%** vs Valk   | **+16%** vs Valk   |

Twelve cells, twelve firsts. Last round FaF kept one; this round it keeps none. The thin one is plaintext on one core
at 256 connections, where FaF's three runs spread from 414M to 479M and Tachyon still spends 15% fewer cycles a
request. On one core FaF's best cell comes within 2%; on two it's 14% behind.

Behind the `/json` rows: 285 user-space cycles a request, where the next best server in the round spends 1,195, and
one system call per 180 requests. FaF has no `/json`. The rest, from cycles per request to a perf profile of every
entry, is on the [datasheet](https://hpcl.io/vacuum).

The 0.2 races on an i9 desktop are in this file's history. They were won too.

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
- Every connection's answers go one after another into one hot buffer per worker, and one trip into the kernel hands it a
  send for each, sends told never to wait. Each one is done before the trip returns, so the buffer is free again at once.
  One system call a loop instead of one per connection. On a host where every system call pays for Spectre, that's the
  difference between second place and first. (This page used to say a system call beats an SQE. It did, for SQEs that
  wait in line. These don't.)
- Those sends go out grouped by the CPU each client's packets arrive on. On loopback that's the client's own thread, so
  it wakes up once for a pile of answers instead of once for every few. Every wake-up is an interrupt from our core to its
  core, and under a hypervisor every interrupt is a trip out of the guest that nobody's profiler sees. Fewer trips, 10%
  more requests on the same core, a `getsockopt` per connection every few seconds to pay for it.
- A new connection goes to the worker for the CPU its first packet came in on: three instructions of classic BPF on the
  `SO_REUSEPORT` group, CPU number modulo the number of workers. With fewer workers than cores, every client thread
  still talks to exactly one worker. Leave it to the kernel's hash and two workers split every client thread between
  them, both waking it: on two cores that costs up to 10% of the requests.
- 32 receive buffers per worker to start with, doubled whenever receives find none free.
- The parser reads the request line first, then finds the blank line and any `Connection` header in one pass, 32 bytes
  at a time. `keep-alive` and `close` are three compares; anything fancier takes the long way.
- Responses are written straight into the send buffer, one bounds check for the whole head, copies of known sizes
  done as two loads and two stores instead of a call to `memcpy`.
- While one completion is parsed, the next one's connection and bytes are already on their way into L1.
- A worker that runs out of work watches the ring's flag for up to a hundred microseconds before it sleeps. Waking a
  thread up costs more than a request. Spinning through a wait that's longer than a wake-up costs more still, so a worker
  keeps an average of how long its waits run and sleeps through the long ones, trying again every 64th loop. On two
  cores at 16 connections each that's another 4%. The budget is time read off the TSC, and there's no `pause` in the
  loop: under a hypervisor, enough `pause`s in a row are another trip out of the guest.
- Requests split across packets, pipelining, POST bodies and plain garbage are all handled. The old core hung on a request cut in two. We don't talk about the old core.

---

## 🧰 Using it

Tachyon is a library now, not just a benchmark with a binary attached. The benchmark binary is forty lines on the same
public API as everything else. No back doors.

```toml
[dependencies]
tachyon_server = { git = "https://github.com/TachyonConcepts/TachyonConcept" }
```

crates.io still carries 0.2, from before the library. Until 0.3 lands there, take it from git, or pin a commit with
`rev = "..."`.

```rust
use tachyon_server::{Request, Response, Server, Status};

fn main() -> std::io::Result<()> {
    Server::new("0.0.0.0:8080").run(|req: &Request, res: &mut Response| {
        match (req.method(), req.path()) {
            (b"GET" | b"HEAD", b"/") => res.text("Hello, World!"),
            (b"GET", b"/hello") => {
                let name = req.param("name").unwrap_or(b"stranger");
                res.header("Cache-Control", "no-store").text(name)
            }
            _ => res.status(Status::NOT_FOUND).text("nothing here"),
        }
    })
}
```

- **`Request`** borrows the receive buffer: method, path, query, `param`, `header`, `headers`, body. Nothing is copied
  or decoded (a `param` comes back still percent-encoded), and a header is looked for only when you ask for it.
- **`Response`** writes straight into the bytes the kernel sends: `status`, `header`, `close`, then one body: `text`,
  `html`, `json`, `send`, `body_with` for a body you write yourself, `empty`, `redirect`. Server, Date, Content-Type
  and Content-Length are filled in for you, the length too when the body is written in place.
- **JSON** comes from [Tachyon JSON](https://github.com/TachyonConcepts/TachyonJson), re-exported: implement `Encode`
  or use `json!`, and `res.json(&value)` serializes into the response, not into a buffer that gets copied.
- **State** goes in through an `Arc`: every worker holds a clone of the handler. See [`examples/hello.rs`](examples/hello.rs).
- **The boring parts** are done before the handler runs: keep-alive, pipelining, requests cut across packets,
  `Connection: close`, HTTP/1.0, `HEAD`, `Expect: 100-continue`, bodies up to 1 MB, and a 400, 413, 431 or 501 with
  the door closed behind it for whatever doesn't parse.

`run` returns only if a worker can't get going: the port is taken, or io_uring is missing or forbidden. Docker's
default seccomp profile forbids it, so a container needs one that doesn't: `--security-opt seccomp=sec.json` with the
profile in this repo, or `privileged: true` as `docker-compose.yaml` has it.

The handler runs on the worker that received the request, between two trips into the kernel, so it should compute and
answer, not wait. A database call or a file read belongs on threads of your own. Not here yet: TLS (put a proxy in
front), HTTP/2, chunked request bodies, streaming responses.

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

- Linux 6.1+ with `io_uring`.
- A CPU with AVX2.
- A load generator that can keep up. Good luck.
- `perf`, if you want to see where the time goes. There isn't much of it.

---

## 🐇 Easter Eggs?

There used to be some. The new core needed the cycles.

---

## 🏆 Disclaimer

Tachyon is no longer a conceptual art piece. It builds on stable, survives garbage, ships as a library and takes all
twelve cells of Vacuum against nine other servers. Found something faster? Send it to [Vacuum](https://github.com/HPCL-IO/VACUUM)
as a pull request. We'll wait. Not long, though.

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
| `TACHYON_SEND`    | `batch`   | `direct` sends with a system call each, `ring` queues them   |
| `TACHYON_SORT`    | `1`       | `0` sends in arrival order, not grouped by client CPU        |
| `TACHYON_RING`    | `defer`   | `coop` or `plain` skip the newer ring setup flags            |
| `TACHYON_FIXED`   | `0`       | `1` turns on registered files (not with `direct`)            |
| `TACHYON_BUFS`    | `32`      | Receive buffers a worker starts with, 4 KB each              |
| `TACHYON_BUFS_MAX`| `4096`    | Most it doubles up to when receives keep finding none free   |
| `TACHYON_ENTRIES` | `4096`    | Submission queue size, the completion queue gets 8x          |
| `TACHYON_SPIN`    | `100`     | Longest wait for work before sleeping, in µs, `0` to sleep   |
| `TACHYON_PAUSE`   | `0`       | `1` puts a `pause` in that wait, for bare metal              |

---

## 📜 License

[MPL-2.0](LICENSE). Run it anywhere, build closed products around it. Ship a changed Tachyon and its changed files go out under MPL-2.0 too, with the copyright lines intact.

// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An HTTP/1.1 server on io_uring: one ring per core, one worker per ring,
//! no locks, no async runtime, nothing shared between workers.
//!
//! ```no_run
//! use tachyon_server::{Request, Response, Server, Status};
//!
//! fn main() -> std::io::Result<()> {
//!     Server::new("0.0.0.0:8080").run(|req: &Request, res: &mut Response| {
//!         match (req.method(), req.path()) {
//!             (b"GET" | b"HEAD", b"/") => res.text("Hello, World!"),
//!             (b"GET", b"/hello") => {
//!                 let name = req.param("name").unwrap_or(b"stranger");
//!                 res.header("Cache-Control", "no-store").text(name)
//!             }
//!             _ => res.status(Status::NOT_FOUND).text("nothing here"),
//!         }
//!     })
//! }
//! ```
//!
//! A `HEAD` request reaches the handler as `HEAD`; answer it like a `GET`
//! and the server keeps the headers, `Content-Length` included, and drops
//! the body. `Connection: close`, HTTP/1.0, `Expect: 100-continue` and
//! malformed requests are handled before and after the handler, so it only
//! ever sees whole requests with their whole bodies.
//!
//! The handler runs on the worker that received the request, in the middle
//! of the event loop, so it has to be quick: compute, look things up in
//! memory, answer. Anything slow (a database, a disk, another service)
//! belongs on threads of your own, with the result coming back through
//! shared state. Each worker holds its own clone of the handler, so state
//! goes in through an `Arc`.
//!
//! Every worker pins itself to one CPU and listens on its own
//! `SO_REUSEPORT` socket. A new connection goes to the worker for the CPU its
//! first packet came in on, modulo the number of workers, so with fewer
//! workers than CPUs each client thread still talks to one worker.
//! Linux 6.1 or newer, x86-64 with AVX2.
//!
//! Answers pile up in one buffer per worker and leave in one system call a
//! loop, grouped by the CPU each client's packets arrive on, so a client
//! thread wakes up once for a pile of answers.
//!
//! Environment knobs, for tuning without a rebuild: `TACHYON_WORKERS`,
//! `TACHYON_SPIN` (most microseconds a worker watches for work before it
//! sleeps, 0 for none; it stops watching when work keeps coming late), `TACHYON_BUFS` and `TACHYON_BUFS_MAX` (receive buffers),
//! `TACHYON_SEND` and `TACHYON_SORT` (how answers leave). The README has
//! the whole table.

#![allow(unsafe_op_in_unsafe_fn)]

mod library;

pub use library::request::{Headers, Request};
pub use library::response::{Date, Response, Status};
pub use library::server::{Handler, Server, run};
/// JSON for [`Response::json`]: implement [`Encode`]
/// for your types, or write them with [`json!`](tachyon_json::json).
pub use tachyon_json;
pub use tachyon_json::{Encode, json};

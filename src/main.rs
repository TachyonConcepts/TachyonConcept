// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The benchmark server: `/plaintext` and `/json`, written against the same
//! public API as anything else built on Tachyon. No back doors.

use mimalloc::MiMalloc;
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

use tachyon_server::{Encode, Request, Response, Server, Status, json, tachyon_json::Sink};
use tracing_subscriber::fmt;

fn bootstrap_logs() {
    fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(true)
        .with_thread_ids(true)
        .with_thread_names(true)
        .with_target(false)
        .compact()
        .with_ansi(true)
        .init();
}

/// The JSON test wants an object made and serialized for every request. Here it is.
struct Message {
    message: &'static str,
}

impl Encode for Message {
    #[inline(always)]
    fn encode<S: Sink>(&self, out: &mut S) -> Result<(), S::Error> {
        json!(out, {"message": self.message})
    }
}

/// Router.
#[inline(always)]
fn handler(req: &Request, res: &mut Response) {
    match (req.method(), req.path()) {
        (b"GET", b"/plaintext") => res.text("Hello, World!"),
        (b"GET", b"/json") => res.json(&Message {
            message: "Hello, World!",
        }),
        _ => res.status(Status::NOT_FOUND).text("Not, found!"),
    }
}

fn main() -> std::io::Result<()> {
    bootstrap_logs();
    Server::new("0.0.0.0:8080")
        .set_uring_size(4096)
        // .set_workers(1) // TACHYON_WORKERS=1 does the same without a rebuild
        .build()
        .run(handler)
}

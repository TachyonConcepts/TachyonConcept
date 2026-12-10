// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![allow(unsafe_op_in_unsafe_fn)]

use mimalloc::MiMalloc;
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

pub mod library;
use library::server::{self, Date, Server};
use tachyon_json::{Encode, Sink, TachyonBuffer, json};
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

// Everything that doesn't change between requests. The date, the length of
// the JSON and the JSON itself are put in for every single one.
const PLAINTEXT_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nServer: Tachyon\r\nContent-Type: text/plain\r\nContent-Length: 13\r\n";
const JSON_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nServer: Tachyon\r\nContent-Type: application/json\r\nContent-Length: ";
const NOT_FOUND_HEAD: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nServer: Tachyon\r\nContent-Type: text/plain\r\nContent-Length: 11\r\n";
/// Room one response may take, at most.
const MAX_RESPONSE: usize = 256;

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

/// A pointer and a lot of confidence. The room was reserved before the first byte.
struct Cursor(*mut u8);

impl Cursor {
    #[inline(always)]
    unsafe fn put(&mut self, bytes: &[u8]) {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.0, bytes.len());
        self.0 = self.0.add(bytes.len());
    }

    /// A length, in decimal. Responses here are short, so four digits will do.
    #[inline(always)]
    unsafe fn put_len(&mut self, n: usize) {
        debug_assert!(n < 10_000);
        let digits = [
            b'0' + (n / 1000 % 10) as u8,
            b'0' + (n / 100 % 10) as u8,
            b'0' + (n / 10 % 10) as u8,
            b'0' + (n % 10) as u8,
        ];
        let skip = if n >= 1000 {
            0
        } else if n >= 100 {
            1
        } else if n >= 10 {
            2
        } else {
            3
        };
        self.put(&digits[skip..]);
    }
}

/// Router. Writes one response to `out`.
#[inline(always)]
fn handler(method: &[u8], path: &[u8], date: &Date, out: &mut Vec<u8>) {
    out.reserve(MAX_RESPONSE);
    unsafe {
        let start = out.as_mut_ptr().add(out.len());
        let mut w = Cursor(start);
        if method == b"GET" && path == b"/plaintext" {
            w.put(PLAINTEXT_HEAD);
            w.put(date);
            w.put(b"\r\n\r\nHello, World!");
        } else if method == b"GET" && path == b"/json" {
            let mut body = TachyonBuffer::<64>::new();
            let message = Message {
                message: "Hello, World!",
            };
            let _ = json!(body, message);
            w.put(JSON_HEAD);
            w.put_len(body.len());
            w.put(b"\r\n");
            w.put(date);
            w.put(b"\r\n\r\n");
            w.put(body.as_bytes());
        } else {
            w.put(NOT_FOUND_HEAD);
            w.put(date);
            w.put(b"\r\n\r\nNot, found!");
        }
        out.set_len(out.len() + w.0.offset_from(start) as usize);
    }
}

fn main() {
    bootstrap_logs();
    let server: Server = Server::new("0.0.0.0:8080")
        .set_uring_size(4096)
        // .set_workers(1) // TACHYON_WORKERS=1 does the same without a rebuild
        .build();

    server::run(server, handler).unwrap();
}

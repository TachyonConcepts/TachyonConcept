// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A small app: routes, a query parameter, headers, a POST body, JSON, and
//! state shared by every worker.
//!
//! ```text
//! cargo run --release --example hello
//! curl localhost:8080/
//! curl 'localhost:8080/hello?name=Ada'
//! curl -d 'one two three' localhost:8080/count
//! curl localhost:8080/stats
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use tachyon_server::{Encode, Request, Response, Server, Status, json, tachyon_json::Sink};

/// Shared by every worker. Each one holds a clone of the handler, and with
/// it a clone of this `Arc`.
#[derive(Default)]
struct Stats {
    hellos: AtomicU64,
    words: AtomicU64,
}

struct Report<'a> {
    hellos: u64,
    words: u64,
    agent: &'a str,
}

impl Encode for Report<'_> {
    fn encode<S: Sink>(&self, out: &mut S) -> Result<(), S::Error> {
        json!(out, {"hellos": self.hellos, "words": self.words, "you": self.agent})
    }
}

fn main() -> std::io::Result<()> {
    let stats = Arc::new(Stats::default());
    Server::new("0.0.0.0:8080").run(move |req: &Request, res: &mut Response| {
        match (req.method(), req.path()) {
            (b"GET" | b"HEAD", b"/") => res.text("Hello, World!"),

            (b"GET", b"/hello") => {
                stats.hellos.fetch_add(1, Relaxed);
                let name = req.param("name").unwrap_or(b"stranger");
                res.header("Cache-Control", "no-store");
                res.body_with(b"text/html; charset=utf-8", |out| {
                    out.extend_from_slice(b"<h1>Hello, ");
                    // whatever's in the query goes out as text, not markup
                    for &b in name {
                        match b {
                            b'<' => out.extend_from_slice(b"&lt;"),
                            b'>' => out.extend_from_slice(b"&gt;"),
                            b'&' => out.extend_from_slice(b"&amp;"),
                            b'"' => out.extend_from_slice(b"&quot;"),
                            b'\'' => out.extend_from_slice(b"&#39;"),
                            _ => out.push(b),
                        }
                    }
                    out.extend_from_slice(b"!</h1>");
                });
            }

            (b"POST", b"/count") => {
                let words = req.body().split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty()).count();
                stats.words.fetch_add(words as u64, Relaxed);
                res.status(Status::CREATED).json(&words);
            }

            (b"GET", b"/stats") => {
                let agent = req.header("User-Agent").unwrap_or_default();
                res.json(&Report {
                    hellos: stats.hellos.load(Relaxed),
                    words: stats.words.load(Relaxed),
                    agent: std::str::from_utf8(agent).unwrap_or("?"),
                });
            }

            (b"GET", b"/old") => res.redirect(Status::MOVED_PERMANENTLY, "/"),

            (b"GET", b"/bye") => res.close().text("bye"),

            _ => res.status(Status::NOT_FOUND).text("nothing here"),
        }
    })
}

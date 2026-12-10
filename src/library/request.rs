// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::library::utils::http::Line;

/// One request, borrowed straight from the receive buffer. Nothing was
/// copied to make it and nothing is parsed until you ask: the headers are
/// looked up when you call [`header`](Request::header), not before.
pub struct Request<'a> {
    buf: &'a [u8],
    line: Line<'a>,
}

impl<'a> Request<'a> {
    #[inline(always)]
    pub(crate) fn new(buf: &'a [u8], line: Line<'a>) -> Request<'a> {
        Request { buf, line }
    }

    /// `b"GET"`, `b"POST"` and friends, exactly as sent.
    #[inline(always)]
    pub fn method(&self) -> &'a [u8] {
        self.line.method
    }

    /// The path without the query: `b"/users/7"` for `/users/7?full=1`.
    #[inline(always)]
    pub fn path(&self) -> &'a [u8] {
        unsafe { self.line.target.get_unchecked(..self.line.query) }
    }

    /// What follows the `?`, if there is one: `b"full=1"` for `/users/7?full=1`.
    #[inline(always)]
    pub fn query(&self) -> Option<&'a [u8]> {
        self.line.target.get(self.line.query + 1..)
    }

    /// Path and query, as sent.
    #[inline(always)]
    pub fn target(&self) -> &'a [u8] {
        self.line.target
    }

    /// The value of a query parameter, still percent-encoded: `b"1"` for `full`
    /// in `/users/7?full=1`. A parameter without a `=` has an empty value.
    pub fn param(&self, name: &str) -> Option<&'a [u8]> {
        self.query()?.split(|&b| b == b'&').find_map(|pair| {
            let (key, value) = match memchr::memchr(b'=', pair) {
                Some(i) => (&pair[..i], &pair[i + 1..]),
                None => (pair, &pair[pair.len()..]),
            };
            (key == name.as_bytes()).then_some(value)
        })
    }

    /// A header's value, without the spaces around it. Names match whatever
    /// their case. The first one wins if a header comes twice.
    pub fn header(&self, name: &str) -> Option<&'a [u8]> {
        self.headers()
            .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            .map(|(_, v)| v)
    }

    /// Every header, name and value, in the order they came.
    pub fn headers(&self) -> Headers<'a> {
        Headers {
            rest: &self.buf[self.line.headers..self.line.head],
        }
    }

    /// The body. Empty for a GET, and for anything without a Content-Length.
    #[inline(always)]
    pub fn body(&self) -> &'a [u8] {
        unsafe { self.buf.get_unchecked(self.line.head..self.line.len) }
    }

    /// HTTP/1.0 rather than 1.1.
    #[inline(always)]
    pub fn is_http10(&self) -> bool {
        self.line.old
    }

    /// The connection stays open after this one.
    #[inline(always)]
    pub fn keep_alive(&self) -> bool {
        !self.line.close
    }

    /// The whole request as it came off the wire, head and body.
    #[inline(always)]
    pub fn raw(&self) -> &'a [u8] {
        unsafe { self.buf.get_unchecked(..self.line.len) }
    }
}

/// The headers of a [`Request`], name and value.
pub struct Headers<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Headers<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let end = memchr::memchr(b'\n', self.rest)?;
            let line = &self.rest[..end];
            self.rest = &self.rest[end + 1..];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(colon) = memchr::memchr(b':', line) {
                return Some((&line[..colon], line[colon + 1..].trim_ascii()));
            }
            // the request line's tail and the empty line at the end
        }
    }
}

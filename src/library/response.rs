// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use tachyon_json::Encode;

/// The date header, "Date: Wed, 09 Dec 2026 07:26:36 GMT", without the line break.
pub type Date = [u8; 35];

/// A status line, ready to go out as is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status(&'static [u8]);

macro_rules! statuses {
    ($($name:ident $line:literal,)*) => {
        impl Status {
            $(pub const $name: Status = Status(concat!("HTTP/1.1 ", $line, "\r\n").as_bytes());)*
        }
    };
}

statuses! {
    CONTINUE "100 Continue",
    OK "200 OK",
    CREATED "201 Created",
    ACCEPTED "202 Accepted",
    NO_CONTENT "204 No Content",
    MOVED_PERMANENTLY "301 Moved Permanently",
    FOUND "302 Found",
    SEE_OTHER "303 See Other",
    NOT_MODIFIED "304 Not Modified",
    TEMPORARY_REDIRECT "307 Temporary Redirect",
    PERMANENT_REDIRECT "308 Permanent Redirect",
    BAD_REQUEST "400 Bad Request",
    UNAUTHORIZED "401 Unauthorized",
    FORBIDDEN "403 Forbidden",
    NOT_FOUND "404 Not Found",
    METHOD_NOT_ALLOWED "405 Method Not Allowed",
    CONFLICT "409 Conflict",
    GONE "410 Gone",
    PAYLOAD_TOO_LARGE "413 Content Too Large",
    UNSUPPORTED_MEDIA_TYPE "415 Unsupported Media Type",
    UNPROCESSABLE "422 Unprocessable Content",
    TOO_MANY_REQUESTS "429 Too Many Requests",
    HEADERS_TOO_LARGE "431 Request Header Fields Too Large",
    INTERNAL_SERVER_ERROR "500 Internal Server Error",
    NOT_IMPLEMENTED "501 Not Implemented",
    BAD_GATEWAY "502 Bad Gateway",
    SERVICE_UNAVAILABLE "503 Service Unavailable",
}

impl Status {
    /// Any other status, from its whole line: `Status::line(b"HTTP/1.1 418 I'm a teapot\r\n")`.
    pub const fn line(line: &'static [u8]) -> Status {
        assert!(
            line.len() > 14
                && line[0] == b'H'
                && line[8] == b' '
                && line[12] == b' '
                && line[line.len() - 2] == b'\r'
                && line[line.len() - 1] == b'\n',
            "a status line looks like \"HTTP/1.1 418 I'm a teapot\\r\\n\""
        );
        Status(line)
    }

    /// The number: 200, 404, ...
    pub fn code(&self) -> u16 {
        self.0[9..12]
            .iter()
            .fold(0, |n, d| n * 10 + (d - b'0') as u16)
    }

    /// The words after the number: "Not Found".
    pub fn reason(&self) -> &'static [u8] {
        &self.0[13..self.0.len() - 2]
    }

    /// The status a parse error answers with.
    pub(crate) fn of(code: u16) -> Status {
        match code {
            413 => Status::PAYLOAD_TOO_LARGE,
            431 => Status::HEADERS_TOO_LARGE,
            501 => Status::NOT_IMPLEMENTED,
            _ => Status::BAD_REQUEST,
        }
    }
}

const SERVER: &[u8] = b"Server: Tachyon\r\n";
/// "Date: ...", without its line break.
const DATE: usize = core::mem::size_of::<Date>();
const CLOSE: &[u8] = b"Connection: close\r\n";
const LENGTH: &[u8] = b"\r\nContent-Length: ";
/// Room for a length in decimal, and the empty line after it.
const GAP: usize = 20 + 4;

/// Where a response is written: straight into the bytes that go to the
/// socket, no copies on the way. Status and headers first, then one of the
/// body calls, which ends the response:
///
/// ```ignore
/// res.status(Status::CREATED).header("Location", "/users/7").json(&user);
/// ```
///
/// Server, Date, Content-Type and Content-Length are taken care of. A
/// handler that sends no body answers 200 with an empty one. The first body
/// ends the response; any after it are ignored, and so is a status set after
/// a header.
pub struct Response<'a> {
    out: &'a mut Vec<u8>,
    date: &'a Date,
    status: Status,
    /// Where this response starts in `out`, or `usize::MAX` before the
    /// status line goes out.
    start: usize,
    done: bool,
    /// A HEAD request: everything but the body.
    head_only: bool,
    close: bool,
}

impl<'a> Response<'a> {
    #[inline(always)]
    pub(crate) fn new(
        out: &'a mut Vec<u8>,
        date: &'a Date,
        close: bool,
        head_only: bool,
    ) -> Response<'a> {
        Response {
            out,
            date,
            status: Status::OK,
            start: usize::MAX,
            done: false,
            head_only,
            close,
        }
    }

    /// The status. Before any header.
    #[inline(always)]
    pub fn status(&mut self, status: Status) -> &mut Self {
        debug_assert!(self.start == usize::MAX, "status after a header");
        self.status = status;
        self
    }

    /// A header of your own. Server, Date, Content-Type and Content-Length
    /// are written for you.
    #[inline(always)]
    pub fn header(&mut self, name: &str, value: impl AsRef<[u8]>) -> &mut Self {
        if self.done {
            return self;
        }
        let value = value.as_ref();
        unsafe {
            let mut w = self.begin(name.len() + value.len() + 4);
            w.put(name.as_bytes());
            w.put(b": ");
            w.put(value);
            w.put(b"\r\n");
            w.commit(self.out);
        }
        self
    }

    /// Asks the client to go away after this one.
    #[inline(always)]
    pub fn close(&mut self) -> &mut Self {
        self.close = true;
        self
    }

    /// A `text/plain` body.
    #[inline(always)]
    pub fn text(&mut self, body: impl AsRef<[u8]>) {
        self.send(b"text/plain", body.as_ref());
    }

    /// A `text/html; charset=utf-8` body.
    #[inline(always)]
    pub fn html(&mut self, body: impl AsRef<[u8]>) {
        self.send(b"text/html; charset=utf-8", body.as_ref());
    }

    /// An `application/json` body, written by
    /// [tachyon_json](https://crates.io/crates/tachyon_json) straight into
    /// the response.
    #[inline(always)]
    pub fn json<T: Encode + ?Sized>(&mut self, value: &T) {
        self.body_with(b"application/json", |out| {
            let _ = value.encode(out);
        });
    }

    /// A body of any type, whole.
    #[inline(always)]
    pub fn send(&mut self, content_type: &[u8], body: &[u8]) {
        if self.done {
            return;
        }
        self.done = true;
        let len = body.len();
        let body = if self.head_only { &[][..] } else { body };
        unsafe {
            let mut w = self.head(content_type, body.len());
            w.put_len(len);
            w.put(b"\r\n\r\n");
            w.put(body);
            w.commit(self.out);
        }
    }

    /// A body written by `write`, for when you don't know its length up
    /// front. It goes straight into the response; the length is filled in
    /// after.
    #[inline(always)]
    pub fn body_with(&mut self, content_type: &[u8], write: impl FnOnce(&mut Vec<u8>)) {
        if self.done {
            return;
        }
        self.done = true;
        unsafe {
            // Room for the length goes in blank, the body after it.
            let w = self.head(content_type, 0);
            core::ptr::write_bytes(w.0, b' ', GAP);
            let gap = w.0.offset_from(self.out.as_ptr()) as usize;
            self.out.set_len(gap + GAP);
            write(self.out);
            let at = gap + GAP;
            let len = self.out.len() - at;
            let mut w = Cursor(self.out.as_mut_ptr().add(gap));
            w.put_len(len);
            w.put(b"\r\n\r\n");
            let to = w.0.offset_from(self.out.as_ptr()) as usize;
            if self.head_only {
                self.out.set_len(to);
            } else {
                copy(self.out.as_ptr().add(at), w.0, len);
                self.out.set_len(to + len);
            }
        }
    }

    /// No body at all, Content-Length: 0.
    #[inline(always)]
    pub fn empty(&mut self) {
        self.send(b"", b"");
    }

    /// Sends the client elsewhere: `res.redirect(Status::FOUND, "/login")`.
    pub fn redirect(&mut self, status: Status, location: &str) {
        self.status(status).header("Location", location).empty();
    }

    /// The client asked to close, or the handler did.
    #[inline(always)]
    pub(crate) fn closes(&self) -> bool {
        self.close
    }

    /// Ends a response the handler left unfinished.
    #[inline(always)]
    pub(crate) fn finish(&mut self) {
        if !self.done {
            self.empty();
        }
    }

    /// Room for the status line, the server's name and `more`, and a cursor
    /// past the first two, which go out once.
    #[inline(always)]
    unsafe fn begin(&mut self, more: usize) -> Cursor {
        let line = self.status.0;
        self.out.reserve(line.len() + SERVER.len() + more);
        let mut w = Cursor(self.out.as_mut_ptr().add(self.out.len()));
        if self.start == usize::MAX {
            self.start = self.out.len();
            w.put(line);
            w.put(SERVER);
        }
        w
    }

    /// Everything up to the length's digits, with room for the rest of the
    /// head and `room` bytes of body. One reserve for the lot.
    #[inline(always)]
    unsafe fn head(&mut self, content_type: &[u8], room: usize) -> Cursor {
        const TYPE: &[u8] = b"Content-Type: ";
        let mut w = self.begin(
            TYPE.len() + content_type.len() + 2 + CLOSE.len() + DATE + LENGTH.len() + GAP + room,
        );
        if !content_type.is_empty() {
            w.put(TYPE);
            w.put(content_type);
            w.put(b"\r\n");
        }
        if self.close {
            w.put(CLOSE);
        }
        w.put(self.date);
        w.put(LENGTH);
        w
    }
}

/// Copies `n` bytes, the regions may overlap. The sizes a response is made
/// of are two loads and two stores, no call: memcpy's own trick for small
/// sizes, without the trip to memcpy.
#[inline(always)]
unsafe fn copy(src: *const u8, dst: *mut u8, n: usize) {
    use core::arch::x86_64::{__m128i, __m256i};
    if n <= 16 {
        if n >= 8 {
            let a = (src as *const u64).read_unaligned();
            let b = (src.add(n - 8) as *const u64).read_unaligned();
            (dst as *mut u64).write_unaligned(a);
            (dst.add(n - 8) as *mut u64).write_unaligned(b);
        } else if n >= 4 {
            let a = (src as *const u32).read_unaligned();
            let b = (src.add(n - 4) as *const u32).read_unaligned();
            (dst as *mut u32).write_unaligned(a);
            (dst.add(n - 4) as *mut u32).write_unaligned(b);
        } else if n > 0 {
            let (a, b, c) = (*src, *src.add(n / 2), *src.add(n - 1));
            *dst = a;
            *dst.add(n / 2) = b;
            *dst.add(n - 1) = c;
        }
    } else if n <= 32 {
        let a = (src as *const __m128i).read_unaligned();
        let b = (src.add(n - 16) as *const __m128i).read_unaligned();
        (dst as *mut __m128i).write_unaligned(a);
        (dst.add(n - 16) as *mut __m128i).write_unaligned(b);
    } else if n <= 64 {
        let a = (src as *const __m256i).read_unaligned();
        let b = (src.add(n - 32) as *const __m256i).read_unaligned();
        (dst as *mut __m256i).write_unaligned(a);
        (dst.add(n - 32) as *mut __m256i).write_unaligned(b);
    } else {
        core::ptr::copy(src, dst, n);
    }
}

/// A pointer and a lot of confidence. The room was reserved before the first byte.
pub(crate) struct Cursor(pub(crate) *mut u8);

impl Cursor {
    #[inline(always)]
    pub(crate) unsafe fn put(&mut self, bytes: &[u8]) {
        copy(bytes.as_ptr(), self.0, bytes.len());
        self.0 = self.0.add(bytes.len());
    }

    /// A length, in decimal.
    #[inline(always)]
    pub(crate) unsafe fn put_len(&mut self, mut n: usize) {
        if n < 10 {
            *self.0 = b'0' + n as u8;
            self.0 = self.0.add(1);
            return;
        }
        if n < 100 {
            *self.0 = b'0' + (n / 10) as u8;
            *self.0.add(1) = b'0' + (n % 10) as u8;
            self.0 = self.0.add(2);
            return;
        }
        let mut digits = [0u8; 20];
        let mut i = 20;
        while n != 0 {
            i -= 1;
            digits[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        self.put(&digits[i..]);
    }

    /// Marks everything up to the cursor as written.
    #[inline(always)]
    pub(crate) unsafe fn commit(self, out: &mut Vec<u8>) {
        out.set_len(self.0.offset_from(out.as_ptr()) as usize);
    }
}

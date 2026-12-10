// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::arch::x86_64::{
    _mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8,
    _mm256_or_si256, _mm256_set1_epi8,
};
// Welcome to the hot path. This function lives in a tight loop and eats CPU for breakfast.
// Touch it, and the benchmark gods will smite you.
//
// The old parser went hunting for "GET" anywhere in the buffer and believed whatever it
// found. Fast, until a header said GET or a request got cut in half between two packets.
// This one walks the requests in order: request line first, then where the head ends,
// and says so when the rest of a request hasn't arrived yet.

/// A head longer than this is not a request, it's an attack. Or a cookie.
pub const MAX_HEAD: usize = 8192;
/// Bodies bigger than this get the door.
pub const MAX_BODY: usize = 1 << 20;

/// A whole request, found at the start of a buffer.
pub struct Line<'a> {
    pub method: &'a [u8],
    /// Path and query, as sent.
    pub target: &'a [u8],
    /// Where the query starts in `target`, at its `?`, or `target.len()`.
    pub query: usize,
    /// The header lines start here, at the request line's line break.
    pub headers: usize,
    /// The head ends here, past its empty line. The body runs from here to `len`.
    pub head: usize,
    pub len: usize,
    /// HTTP/1.0.
    pub old: bool,
    /// The client wants the connection closed after this one.
    pub close: bool,
}

pub enum Parsed<'a> {
    Request(Line<'a>),
    /// The rest of it is still on the wire.
    Partial,
    /// The head is here and asks for a `100 Continue` before the body comes.
    Continue,
    /// Not HTTP, or not HTTP we speak. The status to say so with.
    Bad(u16),
}

/// Not done yet, unless it's already too long to ever be done.
#[inline(always)]
fn incomplete<'a>(len: usize) -> Parsed<'a> {
    if len > MAX_HEAD {
        Parsed::Bad(431)
    } else {
        Parsed::Partial
    }
}

/// Parses the request at the start of `buf`.
///
/// # Safety
/// Needs AVX2. The build asks for `target-cpu=native`, so you'd better have it.
#[inline(always)]
pub unsafe fn parse(buf: &[u8]) -> Parsed<'_> {
    let len = buf.len();
    let p = buf.as_ptr();
    // Method. GET gets the express lane: one load, one compare.
    let get = len >= 4 && (p as *const u32).read_unaligned() == u32::from_le_bytes(*b"GET ");
    let method_len = if get {
        3
    } else {
        match memchr::memchr3(b' ', b'\r', b'\n', &buf[..len.min(16)]) {
            Some(n) if n > 0 && *p.add(n) == b' ' => n,
            Some(_) => return Parsed::Bad(400),
            None if len < 16 => return Parsed::Partial,
            None => return Parsed::Bad(400),
        }
    };
    // Path, up to the next space. A line break first means it isn't HTTP.
    let path_start = method_len + 1;
    let (path_len, query) = match find_space(buf, path_start) {
        Space::At(n, q) if n > 0 => (n, q),
        Space::At(..) | Space::Bad => return Parsed::Bad(400),
        Space::Partial => return incomplete(len),
    };
    let path_end = path_start + path_len;
    // " HTTP/1.", a digit and the line break.
    if path_end + 11 > len {
        return incomplete(len);
    }
    if (p.add(path_end) as *const u64).read_unaligned() != u64::from_le_bytes(*b" HTTP/1.") {
        return Parsed::Bad(400);
    }
    // The head ends at the first empty line, which can't start before the
    // request line's own line break.
    let old = *p.add(path_end + 8) == b'0';
    let headers = path_end + 9;
    let Some((head, close)) = scan_head(buf, headers, old) else {
        return incomplete(len);
    };
    let mut line = Line {
        method: core::slice::from_raw_parts(p, method_len),
        target: core::slice::from_raw_parts(p.add(path_start), path_len),
        query,
        headers,
        head,
        len: head,
        old,
        close,
    };
    if get {
        // A GET with a body is legal and pointless, and nobody sends one.
        return Parsed::Request(line);
    }
    match body_len(buf.get_unchecked(headers..head)) {
        Body::Length(body, expect) if body <= MAX_BODY => {
            if head + body > len {
                if expect && len == head { Parsed::Continue } else { Parsed::Partial }
            } else {
                line.len = head + body;
                Parsed::Request(line)
            }
        }
        Body::Length(..) => Parsed::Bad(413),
        Body::Chunked => Parsed::Bad(501),
        Body::Bad => Parsed::Bad(400),
    }
}

/// Where the head ends, the index just past the first "\r\n\r\n" at `from`
/// or later, and whether the client wants the connection closed after this
/// request: HTTP/1.1 unless it says `Connection: close`, HTTP/1.0 unless it
/// says `Connection: keep-alive`.
///
/// Every "\r\n\r\n" has a "\n\r" in the middle, and in a sane request nothing
/// else does: each header line ends in "\r\n" and the next one starts with a
/// letter. Every header line starts right after a "\n", so the same pair of
/// loads finds the lines that start with a C, and only those get read. One
/// pass of 32-byte compares for both.
///
/// # Safety
/// Needs AVX2, like everything else in here.
#[inline(always)]
pub unsafe fn scan_head(buf: &[u8], from: usize, old: bool) -> Option<(usize, bool)> {
    const END: u32 = u32::from_le_bytes(*b"\r\n\r\n");
    let p = buf.as_ptr();
    let len = buf.len();
    let lf = _mm256_set1_epi8(b'\n' as i8);
    let cr = _mm256_set1_epi8(b'\r' as i8);
    let c = _mm256_set1_epi8(b'c' as i8);
    let case = _mm256_set1_epi8(0x20);
    let mut close = None;
    // A window at `i` looks at the line breaks at i..i+32 and the byte after
    // each, so it finds the ends that start at i-1..i+31 and reads up to i+34.
    let mut i = from + 1;
    while i + 34 <= len {
        let a = _mm256_cmpeq_epi8(_mm256_loadu_si256(p.add(i).cast()), lf);
        let b = _mm256_loadu_si256(p.add(i + 1).cast());
        let ends = _mm256_movemask_epi8(_mm256_and_si256(a, _mm256_cmpeq_epi8(b, cr))) as u32;
        let cs = _mm256_movemask_epi8(_mm256_and_si256(
            a,
            _mm256_cmpeq_epi8(_mm256_or_si256(b, case), c),
        )) as u32;
        if let Some(found) = window(buf, i, ends, cs, old, &mut close) {
            return Some(found);
        }
        i += 32;
    }
    // The end of the buffer, where the last request of a batch ends. One more
    // window, flush with the end, with what the loop already saw masked off.
    if i + 3 > len {
        return None;
    }
    if len >= 34 {
        let j = len - 34;
        let a = _mm256_cmpeq_epi8(_mm256_loadu_si256(p.add(j).cast()), lf);
        let b = _mm256_loadu_si256(p.add(j + 1).cast());
        // i - j is 1..=31 here: the loop stopped because i passed j, and
        // the check above keeps i at most len - 3.
        let seen = (u64::MAX.checked_shl((i - j) as u32).unwrap_or(0)) as u32;
        let ends = _mm256_movemask_epi8(_mm256_and_si256(a, _mm256_cmpeq_epi8(b, cr))) as u32;
        let cs = _mm256_movemask_epi8(_mm256_and_si256(
            a,
            _mm256_cmpeq_epi8(_mm256_or_si256(b, case), c),
        )) as u32;
        return window(buf, j, ends & seen, cs & seen, old, &mut close);
    }
    // A buffer this short only happens when a request got cut up.
    let s = (i - 1..=len - 4).find(|&s| (p.add(s) as *const u32).read_unaligned() == END)?;
    let mut at = from + 1;
    while close.is_none() && at < s {
        if *p.add(at) == b'\n' && *p.add(at + 1) | 0x20 == b'c' {
            close = connection_at(buf, at + 1, old);
        }
        at += 1;
    }
    Some((s + 4, close.unwrap_or(old)))
}

/// One window of [`scan_head`], at `i`: `ends` marks the line breaks with a
/// "\r" after them, `cs` the ones with a C. The head, if it ends here.
#[inline(always)]
unsafe fn window(
    buf: &[u8],
    i: usize,
    mut ends: u32,
    mut cs: u32,
    old: bool,
    close: &mut Option<bool>,
) -> Option<(usize, bool)> {
    const END: u32 = u32::from_le_bytes(*b"\r\n\r\n");
    let p = buf.as_ptr();
    let mut end = None;
    while ends != 0 {
        let s = i + ends.trailing_zeros() as usize - 1;
        if (p.add(s) as *const u32).read_unaligned() == END {
            end = Some(s);
            break;
        }
        ends &= ends - 1;
    }
    if let Some(s) = end {
        // The line breaks past the end belong to the next request.
        cs &= ((1u64 << (s + 1 - i)) - 1) as u32;
    }
    while cs != 0 && close.is_none() {
        *close = connection_at(buf, i + cs.trailing_zeros() as usize + 1, old);
        cs &= cs - 1;
    }
    end.map(|s| (s + 4, close.unwrap_or(old)))
}

/// If the line at `at` is a Connection header, whether it closes. The two
/// values anyone sends are three compares; the rest take the long way.
#[inline(always)]
unsafe fn connection_at(buf: &[u8], at: usize, old: bool) -> Option<bool> {
    const LOWER: u64 = 0x2020_2020_2020_2020;
    let p = buf.as_ptr();
    if at + 24 > buf.len() {
        return connection(buf, at, old);
    }
    let word = |k: usize| (p.add(at + k) as *const u64).read_unaligned() | LOWER;
    if word(0) != u64::from_le_bytes(*b"connecti") {
        return None;
    }
    let tail = word(16);
    match word(8) {
        w if w == u64::from_le_bytes(*b"on: keep")
            && tail & 0xFFFF_FFFF_FFFF == u64::from_le_bytes(*b"-alive\0\0")
            && *p.add(at + 22) == b'\r' =>
        {
            Some(false)
        }
        w if w == u64::from_le_bytes(*b"on: clos")
            && tail as u8 == b'e'
            && *p.add(at + 17) == b'\r' =>
        {
            Some(true)
        }
        _ => connection(buf, at, old),
    }
}

/// The long way: any spacing, any list of tokens.
#[cold]
fn connection(buf: &[u8], at: usize, old: bool) -> Option<bool> {
    let line = &buf[at..];
    let line = &line[..memchr::memchr(b'\n', line).unwrap_or(line.len())];
    if line.len() < 11 || !line[..11].eq_ignore_ascii_case(b"connection:") {
        return None;
    }
    let value = &line[11..];
    let has = |token: &[u8]| {
        value
            .split(|&b| b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
    };
    Some(if old { !has(b"keep-alive") } else { has(b"close") })
}

enum Space {
    /// The first space, counted from where the search began, and the first
    /// `?` before it, or the space again if there's none.
    At(usize, usize),
    /// None yet.
    Partial,
    /// A line break came first.
    Bad,
}

/// The first space in `buf[from..]`, unless a line break gets there first.
#[inline(always)]
unsafe fn find_space(buf: &[u8], from: usize) -> Space {
    let len = buf.len();
    let mut rest = from;
    if from + 32 <= len {
        let v = _mm256_loadu_si256(buf.as_ptr().add(from).cast());
        let sp = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b' ' as i8));
        let nl = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'\n' as i8));
        let m = _mm256_movemask_epi8(_mm256_or_si256(sp, nl)) as u32;
        if m != 0 {
            let n = m.trailing_zeros() as usize;
            if *buf.get_unchecked(from + n) != b' ' {
                return Space::Bad;
            }
            let q = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'?' as i8))) as u32;
            let q = (q | (1 << n)).trailing_zeros() as usize;
            return Space::At(n, q);
        }
        rest = from + 32;
    }
    if rest >= len {
        return Space::Partial;
    }
    match memchr::memchr2(b' ', b'\n', buf.get_unchecked(rest..)) {
        Some(n) if *buf.get_unchecked(rest + n) == b' ' => {
            let n = rest - from + n;
            let q = memchr::memchr(b'?', buf.get_unchecked(from..from + n)).unwrap_or(n);
            Space::At(n, q)
        }
        Some(_) => Space::Bad,
        None => Space::Partial,
    }
}

enum Body {
    /// Content-Length, and whether the client waits for `100 Continue` first.
    Length(usize, bool),
    /// Transfer-Encoding, which we don't speak.
    Chunked,
    /// A length that isn't a number.
    Bad,
}

/// How long the body is, from Content-Length.
#[cold]
fn body_len(headers: &[u8]) -> Body {
    let mut len = 0;
    let mut expect = false;
    for line in headers.split(|&b| b == b'\n').skip(1) {
        if line.len() > 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let value = line[15..].trim_ascii();
            if value.is_empty() || value.len() > 18 || !value.iter().all(u8::is_ascii_digit) {
                return Body::Bad;
            }
            len = value.iter().fold(0, |n, d| n * 10 + (d - b'0') as usize);
        } else if line.len() > 18 && line[..18].eq_ignore_ascii_case(b"transfer-encoding:") {
            return Body::Chunked;
        } else if line.len() > 7 && line[..7].eq_ignore_ascii_case(b"expect:") {
            expect = line[7..].trim_ascii().eq_ignore_ascii_case(b"100-continue");
        }
    }
    Body::Length(len, expect)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a parse came to, without the borrow.
    #[derive(Debug, PartialEq, Clone)]
    enum Got {
        Request(Vec<u8>, Vec<u8>, usize, bool),
        Partial,
        Bad,
    }

    fn got(p: Parsed<'_>) -> Got {
        match p {
            Parsed::Request(l) => Got::Request(l.method.to_vec(), l.target.to_vec(), l.len, l.close),
            Parsed::Partial | Parsed::Continue => Got::Partial,
            Parsed::Bad(_) => Got::Bad,
        }
    }

    /// The slow, obvious version of the same rules.
    fn reference(buf: &[u8]) -> Got {
        let incomplete = || {
            if buf.len() > MAX_HEAD {
                Got::Bad
            } else {
                Got::Partial
            }
        };
        let first16 = &buf[..buf.len().min(16)];
        let method_len = match first16.iter().position(|&b| b == b' ' || b == b'\r' || b == b'\n') {
            Some(n) if n > 0 && buf[n] == b' ' => n,
            Some(_) => return Got::Bad,
            None if buf.len() < 16 => return Got::Partial,
            None => return Got::Bad,
        };
        let path_start = method_len + 1;
        let path_len = match buf[path_start.min(buf.len())..]
            .iter()
            .position(|&b| b == b' ' || b == b'\n')
        {
            Some(n) if buf[path_start + n] == b' ' && n > 0 => n,
            Some(_) => return Got::Bad,
            None => return incomplete(),
        };
        let path_end = path_start + path_len;
        if path_end + 11 > buf.len() {
            return incomplete();
        }
        if &buf[path_end..path_end + 8] != b" HTTP/1." {
            return Got::Bad;
        }
        let Some(head) = buf[path_end + 9..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|s| path_end + 9 + s + 4)
        else {
            return incomplete();
        };
        let method = buf[..method_len].to_vec();
        let path = buf[path_start..path_end].to_vec();
        let old = buf[path_end + 8] == b'0';
        let close = buf[path_end + 9..head]
            .split(|&b| b == b'\n')
            .skip(1)
            .find_map(|line| {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let (name, value) = line.split_at(line.iter().position(|&b| b == b':')?);
                if !name.eq_ignore_ascii_case(b"connection") {
                    return None;
                }
                let has = |t: &[u8]| value[1..].split(|&b| b == b',').any(|v| v.trim_ascii().eq_ignore_ascii_case(t));
                Some(if old { !has(b"keep-alive") } else { has(b"close") })
            })
            .unwrap_or(old);
        if method == b"GET" {
            return Got::Request(method, path, head, close);
        }
        match body_len(&buf[path_end + 9..head]) {
            Body::Length(body, _) if body <= MAX_BODY => {
                if head + body > buf.len() {
                    Got::Partial
                } else {
                    Got::Request(method, path, head + body, close)
                }
            }
            _ => Got::Bad,
        }
    }

    const BROWSER: &[u8] = b"GET /plaintext HTTP/1.1\r\nHost: localhost\r\nAccept: text/plain,text/html;q=0.9,application/xhtml+xml;q=0.9,application/xml;q=0.8,*/*;q=0.7\r\nConnection: keep-alive\r\n\r\n";

    fn check(buf: &[u8]) {
        let want = reference(buf);
        let have = got(unsafe { parse(buf) });
        assert_eq!(have, want, "input {:?}", String::from_utf8_lossy(buf));
    }

    #[test]
    fn browser_request_and_every_prefix() {
        for n in 0..=BROWSER.len() {
            check(&BROWSER[..n]);
        }
        assert_eq!(
            got(unsafe { parse(BROWSER) }),
            Got::Request(b"GET".to_vec(), b"/plaintext".to_vec(), BROWSER.len(), false)
        );
    }

    #[test]
    fn pipelined_batch_walks_through() {
        let batch: Vec<u8> = BROWSER.repeat(16);
        let mut pos = 0;
        let mut n = 0;
        while pos < batch.len() {
            match unsafe { parse(&batch[pos..]) } {
                Parsed::Request(l) => {
                    assert_eq!(l.target, b"/plaintext");
                    assert_eq!(l.len, BROWSER.len());
                    pos += l.len;
                    n += 1;
                }
                _ => panic!("stuck at {pos}"),
            }
        }
        assert_eq!(n, 16);
    }

    #[test]
    fn small_and_odd_requests() {
        for req in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            b"GET / HTTP/1.0\r\n\r\nGET",
            b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello",
            b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhel",
            b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"PUT /a HTTP/1.1\r\ncontent-length: x\r\n\r\n",
            b"GET /a\r\n\r\n",
            b"GET  HTTP/1.1\r\n\r\n",
            b" GET / HTTP/1.1\r\n\r\n",
            b"G\r\nET / HTTP/1.1\r\n\r\n",
            b"GET /a\nb HTTP/1.1\r\n\r\n",
            b"GET / HTTP/2.0\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: \n\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\n\r\r\n\r\n",
            b"GARBAGEGARBAGEGARBAGE",
            b"",
            b"\r\n\r\n",
        ] {
            for n in 0..=req.len() {
                check(&req[..n]);
            }
        }
    }

    fn line(buf: &[u8]) -> Line<'_> {
        match unsafe { parse(buf) } {
            Parsed::Request(l) => l,
            _ => panic!("not a request: {:?}", String::from_utf8_lossy(buf)),
        }
    }

    #[test]
    fn keep_alive_and_close() {
        let pad = "X-Pad: ".to_string() + &"y".repeat(40) + "\r\n";
        for (req, close) in [
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", false),
            ("GET / HTTP/1.1\r\nConnection: close\r\n\r\n", true),
            ("GET / HTTP/1.1\r\nconnection: Close\r\n\r\n", true),
            ("GET / HTTP/1.1\r\nCONNECTION: upgrade, close\r\n\r\n", true),
            ("GET / HTTP/1.1\r\nConnection: keep-alive\r\n\r\n", false),
            ("GET / HTTP/1.1\r\nCookie: close\r\n\r\n", false),
            ("GET / HTTP/1.1\r\nContent-Type: close\r\nConnectionX: close\r\n\r\n", false),
            ("GET / HTTP/1.0\r\nHost: a\r\n\r\n", true),
            ("GET / HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n", false),
        ] {
            assert_eq!(line(req.as_bytes()).close, close, "{req:?}");
            // the same with the header deep in the head, past the first windows
            let long = req.replacen("\r\n", &("\r\n".to_string() + &pad.repeat(4)), 1);
            assert_eq!(line(long.as_bytes()).close, close, "{long:?}");
        }
        assert!(!line(BROWSER).close);
    }

    #[test]
    fn query_and_body() {
        let l = line(b"GET /a/b?x=1&y=2 HTTP/1.1\r\n\r\n");
        assert_eq!(l.target, b"/a/b?x=1&y=2");
        assert_eq!(&l.target[..l.query], b"/a/b");
        let l = line(b"GET /plain HTTP/1.1\r\n\r\n");
        assert_eq!(l.query, l.target.len());
        let long = format!("GET /{}?q HTTP/1.1\r\n\r\n", "p".repeat(50));
        let l = line(long.as_bytes());
        assert_eq!(l.query, 51);
        let req = b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        let l = line(req);
        assert_eq!(&req[l.head..l.len], b"hello");
        assert!(matches!(
            unsafe { parse(b"POST /x HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n") },
            Parsed::Continue
        ));
        assert!(matches!(
            unsafe { parse(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n") },
            Parsed::Bad(501)
        ));
    }

    #[test]
    fn random_garbage_never_disagrees() {
        // xorshift, so the test needs no crates.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let alphabet = b"GET /\r\n:HTPa1.0 ";
        for _ in 0..200_000 {
            let len = (next() % 300) as usize;
            let mut buf: Vec<u8> = if next() % 2 == 0 {
                (0..len).map(|_| alphabet[(next() % alphabet.len() as u64) as usize]).collect()
            } else {
                // A real request with a few bytes flipped to line breaks and spaces.
                let mut b = BROWSER.repeat(2);
                for _ in 0..(next() % 4) {
                    let at = (next() % b.len() as u64) as usize;
                    b[at] = alphabet[(next() % alphabet.len() as u64) as usize];
                }
                b.truncate((next() % b.len() as u64) as usize + 1);
                b
            };
            buf.shrink_to_fit();
            check(&buf);
        }
    }

    #[test]
    fn random_headers_never_disagree() {
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let lines: [&[u8]; 14] = [
            b"Connection: close",
            b"connection: keep-alive",
            b"Connection: Keep-Alive",
            b"CONNECTION: Close, upgrade",
            b"Connection : close",
            b"Connection:close",
            b"Connection: closed",
            b"Content-Length: 0",
            b"Cookie: close",
            b"Cache-Control: no-cache",
            b"Host: c",
            b"X-Pad: cccccccccccccccccccccccccccccccc",
            b"connectio: close",
            b"Accept: */*",
        ];
        for _ in 0..200_000 {
            let mut buf = Vec::new();
            for _ in 0..1 + next() % 2 {
                buf.extend_from_slice(if next() % 4 == 0 { b"GET /a HTTP/1.0\r\n" } else { b"GET /a?b HTTP/1.1\r\n" });
                for _ in 0..next() % 7 {
                    buf.extend_from_slice(lines[(next() % lines.len() as u64) as usize]);
                    buf.extend_from_slice(b"\r\n");
                }
                buf.extend_from_slice(b"\r\n");
            }
            if next() % 3 == 0 {
                buf.truncate((next() % buf.len() as u64) as usize + 1);
            }
            buf.shrink_to_fit();
            check(&buf);
        }
    }
}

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

pub enum Parsed<'a> {
    /// Method, path, and how many bytes the whole request took.
    Request(&'a [u8], &'a [u8], usize),
    /// The rest of it is still on the wire.
    Partial,
    /// Not HTTP, or not HTTP we speak.
    Bad,
}

/// Not done yet, unless it's already too long to ever be done.
#[inline(always)]
fn incomplete<'a>(len: usize) -> Parsed<'a> {
    if len > MAX_HEAD {
        Parsed::Bad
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
            Some(_) => return Parsed::Bad,
            None if len < 16 => return Parsed::Partial,
            None => return Parsed::Bad,
        }
    };
    // Path, up to the next space. A line break first means it isn't HTTP.
    let path_start = method_len + 1;
    let path_len = match find_space(buf, path_start) {
        Space::At(n) if n > 0 => n,
        Space::At(_) | Space::Bad => return Parsed::Bad,
        Space::Partial => return incomplete(len),
    };
    let path_end = path_start + path_len;
    // " HTTP/1.", a digit and the line break.
    if path_end + 11 > len {
        return incomplete(len);
    }
    if (p.add(path_end) as *const u64).read_unaligned() != u64::from_le_bytes(*b" HTTP/1.") {
        return Parsed::Bad;
    }
    // The head ends at the first empty line, which can't start before the
    // request line's own line break.
    let Some(head) = head_end(buf, path_end + 9) else {
        return incomplete(len);
    };
    let method = core::slice::from_raw_parts(p, method_len);
    let path = core::slice::from_raw_parts(p.add(path_start), path_len);
    if get {
        // A GET with a body is legal and pointless, and nobody sends one.
        return Parsed::Request(method, path, head);
    }
    match body_len(&buf[..head]) {
        Some(body) if body <= MAX_BODY => {
            if head + body > len {
                Parsed::Partial
            } else {
                Parsed::Request(method, path, head + body)
            }
        }
        _ => Parsed::Bad,
    }
}

/// Where the head ends: the index just past the first "\r\n\r\n" that starts
/// at `from` or later.
///
/// Every "\r\n\r\n" has a "\n\r" in the middle, and in a sane request nothing
/// else does: each header line ends in "\r\n" and the next one starts with a
/// letter. So one pair of loads, two compares and one mask per 32 bytes find
/// the only candidate, and four bytes confirm it.
///
/// # Safety
/// Needs AVX2, like everything else in here.
#[inline(always)]
pub unsafe fn head_end(buf: &[u8], from: usize) -> Option<usize> {
    const END: u32 = u32::from_le_bytes(*b"\r\n\r\n");
    let p = buf.as_ptr();
    let len = buf.len();
    let lf = _mm256_set1_epi8(b'\n' as i8);
    let cr = _mm256_set1_epi8(b'\r' as i8);
    // A window at `i` checks the pairs that start at i..i+32, so the matches
    // that start at i-1..i+31, and reads up to i+34.
    let mut i = from + 1;
    while i + 34 <= len {
        let a = _mm256_loadu_si256(p.add(i).cast());
        let b = _mm256_loadu_si256(p.add(i + 1).cast());
        let mut m = _mm256_movemask_epi8(_mm256_and_si256(
            _mm256_cmpeq_epi8(a, lf),
            _mm256_cmpeq_epi8(b, cr),
        )) as u32;
        while m != 0 {
            let s = i + m.trailing_zeros() as usize - 1;
            if (p.add(s) as *const u32).read_unaligned() == END {
                return Some(s + 4);
            }
            m &= m - 1;
        }
        i += 32;
    }
    // The end of the buffer, where the last request of a batch ends. One more
    // window, flush with the end, with the pairs already seen masked off.
    let s = i - 1;
    if s + 4 > len {
        return None;
    }
    if len >= 34 {
        let j = len - 34;
        let a = _mm256_loadu_si256(p.add(j).cast());
        let b = _mm256_loadu_si256(p.add(j + 1).cast());
        let mut m = _mm256_movemask_epi8(_mm256_and_si256(
            _mm256_cmpeq_epi8(a, lf),
            _mm256_cmpeq_epi8(b, cr),
        )) as u32;
        // i - j is 1..=31 here: the loop stopped because i passed j.
        m &= (u64::MAX << (i - j)) as u32;
        while m != 0 {
            let s = j + m.trailing_zeros() as usize - 1;
            if (p.add(s) as *const u32).read_unaligned() == END {
                return Some(s + 4);
            }
            m &= m - 1;
        }
        return None;
    }
    // A buffer this short only happens when a request got cut up.
    (s..=len - 4)
        .find(|&s| (p.add(s) as *const u32).read_unaligned() == END)
        .map(|s| s + 4)
}

enum Space {
    /// The first space, counted from where the search began.
    At(usize),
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
            return if *buf.get_unchecked(from + n) == b' ' {
                Space::At(n)
            } else {
                Space::Bad
            };
        }
        rest = from + 32;
    }
    if rest >= len {
        return Space::Partial;
    }
    match memchr::memchr2(b' ', b'\n', buf.get_unchecked(rest..)) {
        Some(n) if *buf.get_unchecked(rest + n) == b' ' => Space::At(rest - from + n),
        Some(_) => Space::Bad,
        None => Space::Partial,
    }
}

/// How long the body is, from Content-Length. `None` for chunked bodies,
/// which we don't speak, and for lengths that aren't numbers.
#[cold]
fn body_len(head: &[u8]) -> Option<usize> {
    let mut len = 0;
    for line in head.split(|&b| b == b'\n').skip(1) {
        if line.len() > 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            let value = line[15..].trim_ascii();
            if value.is_empty() || value.len() > 18 || !value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            len = value.iter().fold(0, |n, d| n * 10 + (d - b'0') as usize);
        } else if line.len() > 18 && line[..18].eq_ignore_ascii_case(b"transfer-encoding:") {
            return None;
        }
    }
    Some(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a parse came to, without the borrow.
    #[derive(Debug, PartialEq, Clone)]
    enum Got {
        Request(Vec<u8>, Vec<u8>, usize),
        Partial,
        Bad,
    }

    fn got(p: Parsed<'_>) -> Got {
        match p {
            Parsed::Request(m, p, l) => Got::Request(m.to_vec(), p.to_vec(), l),
            Parsed::Partial => Got::Partial,
            Parsed::Bad => Got::Bad,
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
        if method == b"GET" {
            return Got::Request(method, path, head);
        }
        match body_len(&buf[..head]) {
            Some(body) if body <= MAX_BODY => {
                if head + body > buf.len() {
                    Got::Partial
                } else {
                    Got::Request(method, path, head + body)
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
            Got::Request(b"GET".to_vec(), b"/plaintext".to_vec(), BROWSER.len())
        );
    }

    #[test]
    fn pipelined_batch_walks_through() {
        let batch: Vec<u8> = BROWSER.repeat(16);
        let mut pos = 0;
        let mut n = 0;
        while pos < batch.len() {
            match unsafe { parse(&batch[pos..]) } {
                Parsed::Request(_, path, len) => {
                    assert_eq!(path, b"/plaintext");
                    assert_eq!(len, BROWSER.len());
                    pos += len;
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
}

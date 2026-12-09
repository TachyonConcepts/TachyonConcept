use std::arch::x86_64::{
    _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8,
};
// Welcome to the hot path. This function lives in a tight loop and eats CPU for breakfast.
// Touch it, and the benchmark gods will smite you.
//
// The old parser went hunting for "GET" anywhere in the buffer and believed whatever it
// found. Fast, until a header said GET or a request got cut in half between two packets.
// This one walks the requests in order, finds where each head ends, and says so when
// the rest of a request hasn't arrived yet.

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

/// Parses the request at the start of `buf`.
///
/// # Safety
/// Needs AVX2. The build asks for `target-cpu=native`, so you'd better have it.
#[inline(always)]
pub unsafe fn parse(buf: &[u8]) -> Parsed<'_> {
    let Some(head) = head_end(buf) else {
        return if buf.len() > MAX_HEAD {
            Parsed::Bad
        } else {
            Parsed::Partial
        };
    };
    let p = buf.as_ptr();
    // Method. GET gets the express lane: one load, one compare.
    let get = (p as *const u32).read_unaligned() == u32::from_le_bytes(*b"GET ");
    let method_len = if get {
        3
    } else {
        match memchr::memchr(b' ', &buf[..head.min(16)]) {
            Some(n) if n > 0 => n,
            _ => return Parsed::Bad,
        }
    };
    // Path, up to the next space. Then " HTTP/1." or go home.
    let path_start = method_len + 1;
    let Some(path_len) = find_space(buf, path_start, head) else {
        return Parsed::Bad;
    };
    let path_end = path_start + path_len;
    if path_len == 0
        || path_end + 11 > head
        || (p.add(path_end) as *const u64).read_unaligned() != u64::from_le_bytes(*b" HTTP/1.")
    {
        return Parsed::Bad;
    }
    let method = core::slice::from_raw_parts(p, method_len);
    let path = core::slice::from_raw_parts(p.add(path_start), path_len);
    if get {
        // A GET with a body is legal and pointless, and nobody sends one.
        return Parsed::Request(method, path, head);
    }
    match body_len(&buf[..head]) {
        Some(body) if body <= MAX_BODY => {
            if head + body > buf.len() {
                Parsed::Partial
            } else {
                Parsed::Request(method, path, head + body)
            }
        }
        _ => Parsed::Bad,
    }
}

/// Where the head ends: the index just past the first "\r\n\r\n".
///
/// One load per 32 bytes. The CR and LF masks of each block are glued to the
/// last three bytes of the previous one, so a "\r\n\r\n" split between two
/// blocks is still found.
///
/// # Safety
/// Needs AVX2, like everything else in here.
#[inline(always)]
pub unsafe fn head_end(buf: &[u8]) -> Option<usize> {
    let p = buf.as_ptr();
    let len = buf.len();
    let cr = _mm256_set1_epi8(b'\r' as i8);
    let lf = _mm256_set1_epi8(b'\n' as i8);
    let (mut cr_prev, mut lf_prev) = (0u64, 0u64);
    let mut i = 0;
    while i + 32 <= len {
        let v = _mm256_loadu_si256(p.add(i).cast());
        // Bit k is byte i + k - 3.
        let c = ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, cr)) as u32 as u64) << 3) | cr_prev;
        let l = ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, lf)) as u32 as u64) << 3) | lf_prev;
        // Bit k: bytes i+k-6 .. i+k-3 read \r \n \r \n. Bits below 3 end in the previous block.
        let hit = l & (c << 1) & (l << 2) & (c << 3) & !0b111;
        if hit != 0 {
            return Some(i + hit.trailing_zeros() as usize - 2);
        }
        cr_prev = c >> 32;
        lf_prev = l >> 32;
        i += 32;
    }
    // The last few bytes, the boring way, starting where a "\r\n\r\n" could still begin.
    let mut j = i.saturating_sub(3);
    while j + 4 <= len {
        if (p.add(j) as *const u32).read_unaligned() == u32::from_le_bytes(*b"\r\n\r\n") {
            return Some(j + 4);
        }
        j += 1;
    }
    None
}

/// The first space in `buf[from..limit]`, counted from `from`.
#[inline(always)]
unsafe fn find_space(buf: &[u8], from: usize, limit: usize) -> Option<usize> {
    if from + 32 <= buf.len() {
        let v = _mm256_loadu_si256(buf.as_ptr().add(from).cast());
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, _mm256_set1_epi8(b' ' as i8))) as u32;
        if mask != 0 {
            let n = mask.trailing_zeros() as usize;
            return if from + n < limit { Some(n) } else { None };
        }
        if from + 32 >= limit {
            return None;
        }
        return memchr::memchr(b' ', &buf[from + 32..limit]).map(|n| n + 32);
    }
    if from >= limit {
        return None;
    }
    memchr::memchr(b' ', &buf[from..limit])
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

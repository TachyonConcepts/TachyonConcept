// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::{io, mem::size_of, os::fd::RawFd};

use libc::{
    BPF_A, BPF_ABS, BPF_ALU, BPF_K, BPF_LD, BPF_MOD, BPF_RET, BPF_W, SKF_AD_CPU, SKF_AD_OFF,
    SOL_SOCKET, sock_filter, sock_fprog, socklen_t,
};

// asm-generic/socket.h, which x86-64 and arm64 both use
const SO_ATTACH_REUSEPORT_CBPF: libc::c_int = 51;

/// Picks the listener for a new connection by the CPU its packet came in on.
///
/// The reuseport group gets a classic BPF program three instructions long:
/// load the number of the current CPU, take it modulo the number of
/// listeners, return it. The kernel reads the result as an index into the
/// group. With a worker on every CPU the modulo changes nothing. With fewer
/// workers than CPUs, the connections from one CPU still land on one worker,
/// instead of an index past the end sending them all back to the kernel's
/// hash: every client thread then talks to one worker, and its answers come
/// from one place. Set it on one listener and the whole group follows.
///
/// Credit where due: the trick is errantmind's, from faf
/// (https://github.com/errantmind/faf).
pub fn steer_by_cpu(fd: RawFd, listeners: usize) -> io::Result<()> {
    let mut code = [
        sock_filter {
            code: (BPF_LD | BPF_W | BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: (SKF_AD_OFF + SKF_AD_CPU) as u32,
        },
        sock_filter {
            code: (BPF_ALU | BPF_MOD | BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: listeners.max(1) as u32,
        },
        sock_filter {
            code: (BPF_RET | BPF_A) as u16,
            jt: 0,
            jf: 0,
            k: 0,
        },
    ];
    let prog = sock_fprog {
        len: code.len() as u16,
        filter: code.as_mut_ptr(),
    };
    // the kernel copies the program in, so the stack arrays can go right after
    let ret = unsafe {
        libc::setsockopt(
            fd,
            SOL_SOCKET,
            SO_ATTACH_REUSEPORT_CBPF,
            (&prog as *const sock_fprog).cast(),
            size_of::<sock_fprog>() as socklen_t,
        )
    };
    if ret == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

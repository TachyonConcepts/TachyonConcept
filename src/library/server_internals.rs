// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{io, net::TcpListener};

// What a completion is about lives in the top half of its user data, the
// connection (its slot in the ring's file table) in the bottom half.
pub const OP_ACCEPT: u64 = 0xA;
pub const OP_RECV: u64 = 0xCCA;
pub const OP_SEND: u64 = 0xCCC;
pub const OP_SEND_NOW: u64 = 0xCCD;
pub const OP_SHUTDOWN: u64 = 0xDEAD;
pub const OP_CLOSE: u64 = 0xF1;

#[inline(always)]
pub const fn pack(op: u64, conn: u32) -> u64 {
    (op << 32) | conn as u64
}

#[inline(always)]
pub const fn unpack(user_data: u64) -> (u64, u32) {
    (user_data >> 32, user_data as u32)
}

/// One listener per worker, all on the same port. Options set here are
/// inherited by every connection it accepts, which matters: an accepted
/// connection lives in the ring's file table and has no descriptor to call
/// `setsockopt` on.
pub fn build_listener(addr: &str) -> io::Result<TcpListener> {
    let listener = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    listener.set_reuse_address(true)?;
    listener.set_reuse_port(true)?;
    // Disable Nagle's algorithm — small packets need love too.
    listener.set_tcp_nodelay(true)?;
    listener.bind(&SockAddr::from(
        addr.parse::<std::net::SocketAddr>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?,
    ))?;
    listener.listen(65535)?;
    listener.set_nonblocking(true)?;
    Ok(listener.into())
}

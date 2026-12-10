// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use io_uring::{
    opcode,
    squeue::{Entry, Flags},
    types::{Fd, Fixed},
};
use std::os::fd::RawFd;

/// A connection: a slot in the ring's file table, or a plain file descriptor.
#[derive(Clone, Copy)]
pub struct Conn(pub u32, pub bool);

macro_rules! target {
    ($conn:expr, $op:ident ( $($arg:expr),* ) $($rest:tt)*) => {
        if $conn.1 {
            opcode::$op::new(Fixed($conn.0), $($arg),*) $($rest)*
        } else {
            opcode::$op::new(Fd($conn.0 as RawFd), $($arg),*) $($rest)*
        }
    };
}

/// The buffer group every receive picks its buffers from.
pub const BUF_GROUP: u16 = 42;

/// Accepts connections until told otherwise, straight into the ring's own
/// file table. A connection never becomes a file descriptor in our process,
/// so the kernel never has to look one up. Fewer locks, fewer atomics, more
/// requests.
#[inline(always)]
pub fn accept_multi(listener: RawFd, fixed: bool, user_data: u64) -> Entry {
    opcode::AcceptMulti::new(Fd(listener))
        .allocate_file_index(fixed)
        .build()
        .user_data(user_data)
}

/// Receives until the connection dies. Buffers come from [`BUF_GROUP`].
#[inline(always)]
pub fn recv_multi(conn: Conn, user_data: u64) -> Entry {
    target!(conn, RecvMulti(BUF_GROUP).build().user_data(user_data))
}

/// Sends `len` bytes from `data`, which must stay put until the completion.
#[inline(always)]
pub fn send(conn: Conn, data: *const u8, len: u32, user_data: u64) -> Entry {
    target!(
        conn,
        Send(data, len)
            .flags(libc::MSG_NOSIGNAL)
            .build()
            .user_data(user_data)
    )
}

/// Shuts a connection down both ways, which also ends its receive.
/// Only a failure comes back.
/// A send that never waits: whatever the socket won't take right now comes
/// back as a short count or EAGAIN instead of sitting in the kernel, so the
/// memory it points at is free again as soon as the submit returns.
#[inline(always)]
pub fn send_now(conn: Conn, data: *const u8, len: u32, user_data: u64) -> Entry {
    target!(
        conn,
        Send(data, len)
            .flags(libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
            .build()
            .user_data(user_data)
    )
}

#[inline(always)]
pub fn shutdown(conn: Conn, user_data: u64) -> Entry {
    target!(
        conn,
        Shutdown(libc::SHUT_RDWR)
            .build()
            .user_data(user_data)
            .flags(Flags::SKIP_SUCCESS)
    )
}

/// Closes a connection and frees its slot. Only a failure comes back.
#[inline(always)]
pub fn close(conn: Conn, user_data: u64) -> Entry {
    target!(
        conn,
        Close()
            .build()
            .user_data(user_data)
            .flags(Flags::SKIP_SUCCESS)
    )
}

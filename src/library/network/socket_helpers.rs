use libc::{fcntl, socklen_t, O_NONBLOCK};
use std::os::fd::RawFd;

pub unsafe fn prepare_incoming_socket(client_fd: RawFd) {
    let one: libc::c_int = 1;
    libc::setsockopt(
        client_fd,
        libc::SOL_SOCKET,
        libc::SO_PREFER_BUSY_POLL,
        &one as *const _ as *const _,
        size_of::<i32>() as _,
    );

    let timeout: i32 = 50;
    libc::setsockopt(
        client_fd,
        libc::SOL_SOCKET,
        libc::SO_BUSY_POLL,
        &timeout as *const _ as *const libc::c_void,
        size_of::<i32>() as socklen_t,
    );
    let one: i32 = 1;
    libc::setsockopt(
        client_fd,
        libc::IPPROTO_TCP,
        libc::TCP_QUICKACK,
        &one as *const _ as *const _,
        size_of::<i32>() as _,
    );

    // Disable Nagle's algorithm — small packets need love too.
    let flag: i32 = 1;
    libc::setsockopt(
        client_fd,
        libc::IPPROTO_TCP,
        libc::TCP_NODELAY,
        &flag as *const _ as *const libc::c_void,
        size_of::<i32>() as socklen_t,
    );
    // Make the socket non-blocking — like a true async rebel.
    let flag = fcntl(client_fd, libc::F_GETFL);
    fcntl(client_fd, libc::F_SETFL, flag | O_NONBLOCK);
}

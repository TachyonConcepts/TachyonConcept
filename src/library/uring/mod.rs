// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

pub mod buf_ring;
pub mod kernel_cmds;

use io_uring::IoUring;
// The magic portal to kernel-space IO wizardry.
use std::io;

/// Builds the ring for one worker, with the best tricks the kernel will take.
///
/// First choice is DEFER_TASKRUN: the kernel does our completion work only
/// when we come asking for completions, on our thread, all in one go. Nobody
/// interrupts the parser to say a packet arrived. Needs 6.1. An older kernel
/// gets cooperative task running, and a very old one gets a plain ring and our
/// condolences.
///
/// Returns the ring and the name of what we got, for the logs.
pub fn build(entries: u32, mode: &str) -> io::Result<(IoUring, &'static str)> {
    let cq = entries * 8; // multishot receives can flood the CQ, so give it room
    if mode == "defer" {
        // The task run flag tells us in user space that the kernel has work
        // waiting, so a worker can spin on it instead of going to sleep.
        for flag in [true, false] {
            let mut builder = IoUring::builder();
            builder
                .setup_single_issuer()
                .setup_defer_taskrun()
                .setup_submit_all()
                .setup_clamp()
                .setup_cqsize(cq);
            if flag {
                builder.setup_taskrun_flag();
            }
            if let Ok(ring) = builder.build(entries) {
                return Ok((
                    ring,
                    if flag {
                        "defer taskrun"
                    } else {
                        "defer taskrun, no flag"
                    },
                ));
            }
        }
    }
    let mut builder = IoUring::builder();
    if mode != "plain" {
        builder
            .setup_single_issuer()
            .setup_coop_taskrun()
            .setup_taskrun_flag()
            .setup_submit_all()
            .setup_clamp()
            .setup_cqsize(cq);
        if let Ok(ring) = builder.build(entries) {
            return Ok((ring, "coop taskrun"));
        }
    }
    let mut builder = IoUring::builder();
    builder.setup_clamp().setup_cqsize(cq);
    Ok((builder.build(entries)?, "plain"))
}

/// Whether a ring `build` called `kind` raises the task run flag.
pub fn raises_taskrun_flag(kind: &str) -> bool {
    kind == "defer taskrun" || kind == "coop taskrun"
}

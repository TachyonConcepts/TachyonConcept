// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

pub mod http;
#[allow(dead_code)]
mod irq;
#[allow(dead_code)]
pub mod memory;
pub mod reuseport;

#[allow(dead_code)]
pub fn print_as_const(bytes: &[u8], name: &str) {
    print!("const {}: &[u8] = &[\n    ", name);
    for (i, b) in bytes.iter().enumerate() {
        print!("{:3},", b);
        if (i + 1) % 16 == 0 {
            print!("\n    ");
        }
    }
    println!("\n];");
}

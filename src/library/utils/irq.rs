// Copyright (c) 2025-2026 TachyonConcepts, https://github.com/TachyonConcepts/TachyonConcept
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::{
    ffi::OsStr,
    fs,
    io::{self, ErrorKind},
    path::Path,
};
use tracing::info;

/// Returns the default IPv4 interface name by reading /proc/net/route.
/// Suitable when the server binds to 0.0.0.0.
fn default_iface_v4() -> io::Result<String> {
    let s = fs::read_to_string("/proc/net/route")?;
    for line in s.lines().skip(1) {
        let cols: Vec<_> = line.split_whitespace().collect();
        if cols.len() >= 3 && cols[1] == "00000000" {
            return Ok(cols[0].to_string());
        }
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "default IPv4 interface not found (no default route)",
    ))
}

/// Lists RX queue indices for an interface: /sys/class/net/<iface>/queues/rx-*
fn rx_queue_indices(iface: &str) -> io::Result<Vec<usize>> {
    let base = format!("/sys/class/net/{}/queues", iface);
    let mut out = Vec::new();
    for e in fs::read_dir(base)? {
        let p = e?.path();
        let name = p.file_name().unwrap_or(OsStr::new("")).to_string_lossy();
        if let Some(n) = name.strip_prefix("rx-") {
            if let Ok(k) = n.parse::<usize>() {
                out.push(k);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// Maps RX queues to their IRQ numbers by parsing /proc/interrupts.
/// Returns (rx_index, irq). Driver naming differs, so we try a few patterns.
fn rx_irqs_for_iface(iface: &str) -> io::Result<Vec<(usize, u32)>> {
    let txt = fs::read_to_string("/proc/interrupts")?;
    let mut out = Vec::new();
    for line in txt.lines() {
        let (left, right) = match line.split_once(':') {
            Some(x) => x,
            None => continue,
        };
        let irq = match left.trim().parse::<u32>() {
            Ok(n) => n,
            Err(_) => continue,
        };
        // Typically the interrupt source name is the last whitespace-separated token.
        let tail = right.split_whitespace().last().unwrap_or("");
        if !tail.contains(iface) {
            continue;
        }

        // Try to extract queue index with a few common patterns.
        let patterns = ["rx-", "Rx-", "TxRx-", "combined-", "queue-"];
        for pat in patterns {
            if let Some(pos) = tail.rfind(pat) {
                let idx_str_full = &tail[pos + pat.len()..];
                // Trim non-digits after the index (e.g., "/...", "@...", ":...")
                let idx_str = idx_str_full
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap_or("");
                if let Ok(k) = idx_str.parse::<usize>() {
                    out.push((k, irq));
                    break;
                }
            }
        }
    }
    out.sort_by_key(|(k, _)| *k);
    Ok(out)
}

/// Builds a hex CPU mask string for a *single* CPU (CPU0 = bit 0).
/// Output is a comma-separated hex of 64-bit words, MSW first.
/// Both /proc/irq/*/smp_affinity and rps/xps sysfs accept this form.
fn cpu_mask_hex_single(cpu: usize) -> String {
    let words = (cpu / 64) + 1;
    let mut v = vec![0u64; words];
    v[cpu / 64] |= 1u64 << (cpu % 64);

    // Render MSW first, drop leading zero-words but leave at least one word.
    let mut parts: Vec<String> = v.iter().rev().map(|w| format!("{:x}", w)).collect();
    while parts.len() > 1 && parts.first().map(|s| s == "0").unwrap_or(false) {
        parts.remove(0);
    }
    parts.join(",")
}

fn write_str<P: AsRef<Path>>(p: P, s: &str) -> io::Result<()> {
    fs::write(p, s.as_bytes())
}

/// Pins IRQ + RPS (and XPS if available) of <iface>'s queues to the provided CPU list.
/// Queues and CPUs are matched by index: rx[i] -> cpus[i].
/// Excess queues or CPUs are ignored gracefully.
fn pin_iface_queues(iface: &str, cpus: &[usize]) -> io::Result<usize> {
    let rx_idxs = rx_queue_indices(iface)?;
    if rx_idxs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("no RX queues found for iface {}", iface),
        ));
    }
    let irqs = rx_irqs_for_iface(iface).unwrap_or_default();

    let n = rx_idxs.len().min(cpus.len());
    info!(
        "IRQ pinning: iface='{}', rx_queues={}, usable_pairs={}, cpu_targets={}",
        iface,
        rx_idxs.len(),
        n,
        cpus.len()
    );

    for i in 0..n {
        let rx = rx_idxs[i];
        let cpu = cpus[i];
        let mask = cpu_mask_hex_single(cpu);

        // RPS: steer softirq for this RX queue to the target CPU.
        let rps = format!("/sys/class/net/{}/queues/rx-{}/rps_cpus", iface, rx);
        write_str(&rps, &mask)?;

        // Optional: increase flow slots (safe to ignore errors if not present).
        let _ = write_str(
            format!("/sys/class/net/{}/queues/rx-{}/rps_flow_cnt", iface, rx),
            "2048",
        );

        // XPS: steer TX selection to the same CPU if supported.
        let xps = format!("/sys/class/net/{}/queues/tx-{}/xps_cpus", iface, rx);
        if Path::new(&xps).exists() {
            let _ = write_str(&xps, &mask);
        }

        // IRQ affinity for this queue if we found a matching IRQ.
        if let Some((_, irq)) = irqs.iter().find(|(k, _)| *k == rx) {
            let smp = format!("/proc/irq/{}/smp_affinity", irq);
            write_str(&smp, &mask)?;
            info!(
                "Pinned rx-{:02} -> CPU {:02} (mask {}), IRQ {}",
                rx, cpu, mask, irq
            );
        } else {
            info!(
                "Pinned rx-{:02} -> CPU {:02} (mask {}), IRQ not matched (driver naming differs)",
                rx, cpu, mask
            );
        }
    }

    if cpus.len() > rx_idxs.len() {
        info!(
            "Note: {} CPUs provided but iface '{}' has only {} RX queues; extra CPUs won't get dedicated queues.",
            cpus.len(),
            iface,
            rx_idxs.len()
        );
        info!(
            "Consider increasing queues: `ethtool -L {} combined {}` and RSS: `ethtool -X {} equal {}`",
            iface,
            cpus.len(),
            iface,
            cpus.len()
        );
    } else if rx_idxs.len() > cpus.len() {
        info!(
            "Note: iface '{}' has {} RX queues but only {} CPUs provided; remaining queues keep default affinity.",
            iface,
            rx_idxs.len(),
            cpus.len()
        );
    }

    Ok(n)
}

/// Public entry: pin NIC queues/IRQs to the first `num_cpus` logical CPUs (0..num_cpus-1).
/// Returns how many RX queues were actually pinned (min(num_cpus, rx_queues)).
pub fn pin_nic_to_first_cpus(num_cpus: usize) -> io::Result<usize> {
    if num_cpus == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "num_cpus must be > 0",
        ));
    }
    let iface = default_iface_v4()?;
    // Build the target CPU list (0..num_cpus-1). Customize mapping here if needed.
    let cpus: Vec<usize> = (0..num_cpus).collect();
    let pinned = pin_iface_queues(&iface, &cpus)?;
    info!(
        "Pinned {} RX queues of '{}' to CPUs 0..{}",
        pinned,
        iface,
        pinned.saturating_sub(1)
    );
    Ok(pinned)
}

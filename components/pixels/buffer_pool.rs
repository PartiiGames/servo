/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (perf, putImageData): a small pool of large pixel buffers.
//!
//! A game that calls putImageData every frame (glitterfall, Sandii, Digii, the perf-blur page) made
//! a fresh ~0.9 MB buffer per frame on the script thread and copied it twice more on its way to the
//! canvas thread. Buffers that size come from mmap, so every frame also paid page faults to map
//! and zero them (blur profile 2026-12-09: Script and Canvas threads ~9 ms CPU per frame, mostly
//! kernel page-fault time). The script side now copies the ImageData into a buffer taken from
//! here, the snapshot moves to the canvas thread without a copy in a single process, and the
//! canvas thread gives the buffer back once its pixels are in the canvas.
//!
//! Bounded: at most `MAX_BUFFERS` buffers, each `MIN_BYTES`..=`MAX_BYTES`; a buffer is reused
//! only for a request of at least half its capacity. `PARTII_PUTIMAGE_FAST=0` turns off the pool,
//! the zero-copy hand-over and the opaque premultiply fast path (one binary for the A/B).

use std::sync::{Mutex, OnceLock};

const MAX_BUFFERS: usize = 3;
const MIN_BYTES: usize = 64 * 1024;
const MAX_BYTES: usize = 64 * 1024 * 1024;

static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Whether the putImageData fast paths are on (`PARTII_PUTIMAGE_FAST`, default on).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("PARTII_PUTIMAGE_FAST").as_deref(), Ok("0")))
}

/// A copy of `src`, in a pooled buffer when one fits.
pub fn copy_from(src: &[u8]) -> Vec<u8> {
    if enabled() && (MIN_BYTES..=MAX_BYTES).contains(&src.len()) {
        let taken = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .position(|b| b.capacity() >= src.len() && b.capacity() / 2 <= src.len())
                .map(|i| pool.swap_remove(i))
        };
        if let Some(mut buf) = taken {
            buf.clear();
            buf.extend_from_slice(src);
            return buf;
        }
    }
    src.to_vec()
}

/// Hands a buffer back for reuse (dropped when the pool is full or the size is out of range).
pub fn give(mut buf: Vec<u8>) {
    if !enabled() ||
        buf.capacity() % 4 != 0 ||
        !(MIN_BYTES..=MAX_BYTES).contains(&buf.capacity())
    {
        return;
    }
    buf.clear();
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < MAX_BUFFERS {
        pool.push(buf);
    }
}

/// Bytes held by the pool (for memory reports).
pub fn held_bytes() -> usize {
    POOL.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|b| b.capacity())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_and_bounds() {
        let a = copy_from(&vec![7u8; 100_000]);
        assert_eq!(a.len(), 100_000);
        assert!(a.iter().all(|&b| b == 7));
        let cap = a.capacity();
        let ptr = a.as_ptr();
        give(a);
        let b = copy_from(&vec![9u8; 90_000]);
        if enabled() {
            assert_eq!(b.as_ptr(), ptr);
            assert_eq!(b.capacity(), cap);
        }
        assert_eq!(b.len(), 90_000);
        assert!(b.iter().all(|&x| x == 9));
        // Too small to pool: plain copy.
        let c = copy_from(&[1, 2, 3]);
        assert_eq!(c, vec![1, 2, 3]);
        for _ in 0..10 {
            give(vec![0u8; 70_000]);
        }
        assert!(POOL.lock().unwrap().len() <= MAX_BUFFERS);
    }
}

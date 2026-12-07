/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii: free replaced styles off the restyle path.
//!
//! A restyle replaces each changed element's `ComputedValues`, and freeing the old one (its
//! uniquely owned style structs and their contents) showed up as ~14% of style-thread time and
//! ~10% of the script thread in a MotionMark Multiply profile (run79). Old styles are handed to
//! one background thread instead.
//!
//! Bounded: each thread gathers old styles in a local batch of `BATCH` and hands full batches to
//! the drop thread over a channel of `QUEUE_BATCHES` batches. When the channel is full the batch
//! is dropped inline, as before, so a burst can never grow memory past
//! `QUEUE_BATCHES * BATCH` queued styles plus one partial batch per thread.
//!
//! Rule tree: dropping a style drops its rule node, and `RuleTree::gc` must not run while another
//! thread touches the tree. The drop thread holds `RULE_TREE_LOCK` while it frees a batch;
//! `RuleTree::maybe_gc` skips a GC while the lock is held (it runs on the next call), and `gc` and
//! the tree's own drop wait for it.
//!
//! `PARTII_STYLE_DROP_THREAD=0` turns it off (every drop inline). `PARTII_STYLE_DROP_LOG=1`
//! prints counts of deferred and inline batches to stderr every 2 s.

use crate::data::ElementStyles;
use crate::properties::ComputedValues;
use servo_arc::Arc;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{LazyLock, Mutex};

/// Held by the drop thread while it frees a batch, and by rule tree GC (see the module docs).
pub static RULE_TREE_LOCK: Mutex<()> = Mutex::new(());

const BATCH: usize = 256;
const QUEUE_BATCHES: usize = 64;

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("PARTII_STYLE_DROP_THREAD").map_or(true, |v| v != "0"));
static LOG: LazyLock<bool> =
    LazyLock::new(|| std::env::var("PARTII_STYLE_DROP_LOG").is_ok_and(|v| v != "0"));
static DEFERRED: AtomicU64 = AtomicU64::new(0);
static INLINE: AtomicU64 = AtomicU64::new(0);

static SENDER: LazyLock<Option<SyncSender<Vec<ElementStyles>>>> = LazyLock::new(|| {
    let (tx, rx) = sync_channel::<Vec<ElementStyles>>(QUEUE_BATCHES);
    std::thread::Builder::new()
        .name("StyleDrop".into())
        .spawn(move || {
            let mut last = std::time::Instant::now();
            while let Ok(batch) = rx.recv() {
                let guard = RULE_TREE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                drop(batch);
                drop(guard);
                if *LOG && last.elapsed().as_secs() >= 2 {
                    last = std::time::Instant::now();
                    eprintln!(
                        "[style-drop] deferred_batches={} inline_batches={}",
                        DEFERRED.load(Ordering::Relaxed),
                        INLINE.load(Ordering::Relaxed)
                    );
                }
            }
        })
        .ok()
        .map(|_| tx)
});

thread_local! {
    static PENDING: RefCell<Vec<ElementStyles>> = const { RefCell::new(Vec::new()) };
}

/// Free `styles` later on the drop thread (or now, if that is off or its queue is full).
pub fn defer(styles: ElementStyles) {
    if !*ENABLED || styles.pseudos.is_empty() && styles.primary.as_ref().is_none_or(|p| !p.is_unique()) {
        // Nothing to free, or the primary style is still referenced elsewhere (layout's boxes and
        // fragments): dropping here is only a reference-count decrement.
        return;
    }
    let full = PENDING.with(|p| {
        let Ok(mut p) = p.try_borrow_mut() else {
            return None;
        };
        if p.capacity() == 0 {
            p.reserve_exact(BATCH);
        }
        p.push(styles);
        (p.len() >= BATCH).then(|| std::mem::replace(&mut *p, Vec::with_capacity(BATCH)))
    });
    let Some(batch) = full else { return };
    match SENDER.as_ref() {
        Some(tx) => match tx.try_send(batch) {
            Ok(()) => {
                DEFERRED.fetch_add(1, Ordering::Relaxed);
            },
            Err(TrySendError::Full(batch)) | Err(TrySendError::Disconnected(batch)) => {
                INLINE.fetch_add(1, Ordering::Relaxed);
                drop(batch);
            },
        },
        None => drop(batch),
    }
}

/// Free one replaced `ComputedValues` later (see [`defer`]).
pub fn defer_computed_values(style: Arc<ComputedValues>) {
    if !*ENABLED {
        return;
    }
    // Only worth a trip when this is the last reference; otherwise dropping is a decrement.
    if !style.is_unique() {
        return;
    }
    defer(ElementStyles {
        primary: Some(style),
        pseudos: Default::default(),
    });
}

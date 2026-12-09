/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (gaps-3): an in-memory cache of compiled module scripts, per script thread.
//!
//! A page that loads the same module again in this event loop (a game that reloads itself, a second page of the
//! same origin) gets the module's SpiderMonkey stencil from here instead of parsing the source again: the module is
//! instantiated from the stencil, as Gecko does with its in-memory script cache. The cached stencil also collects the
//! functions each page compiles lazily (JS::StartCollectingDelazifications), so the next page instantiates those too
//! and doesn't compile them again when they first run.
//!
//! The key is the module's URL, the compile options that differ between our compiles (start line, introduction
//! type) and the full source text: a hit is the same text, so the same parse. `PARTII_STENCIL_CACHE=0` turns it off.

use std::cell::RefCell;
use std::ffi::CStr;
use std::ptr;
use std::sync::Arc;

use js::jsapi::{
    CollectDelazificationsResult, DelazificationOption, EagerBaselineOption, InstantiateOptions,
    JSObject, ReadOnlyCompileOptions, Stencil, StencilRelease,
};
use js::realm::CurrentRealm;
use js::rust::transform_str_to_source_text;
use js::rust::wrappers2::{InstantiateModuleStencil, StartCollectingDelazifications1};

/// At most this many modules, and this much source text, per script thread (least recently used out first).
const MAX_ENTRIES: usize = 32;
const MAX_SOURCE_BYTES: usize = 64 << 20;

struct Entry {
    url: String,
    line: u32,
    intro: Option<&'static CStr>,
    /// Shared with the disk tier's verify and encoder (one copy of the text per compile, as before).
    source: Arc<str>,
    stencil: *mut Stencil,
}

impl Drop for Entry {
    #[expect(unsafe_code)]
    fn drop(&mut self) {
        // The stencil is reference counted and holds no GC things: releasing it needs no JSContext.
        unsafe { StencilRelease(self.stencil) };
    }
}

thread_local!(static CACHE: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) });

pub(crate) fn enabled() -> bool {
    // Windows ARM64: MSVC returns `already_AddRefed<Stencil>` through a hidden pointer in x8, which a Rust
    // declaration can't express (see compile_to_stencil); no cache there until that call is done in asm or C++.
    if cfg!(all(windows, not(target_arch = "x86_64"))) {
        return false;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PARTII_STENCIL_CACHE").map_or(true, |v| v != "0"))
}

/// `JS::CompileModuleScriptToStencil`: the stencil (owned), or null with the error pending on `cx`.
///
/// It returns `already_AddRefed<Stencil>` by value. mfbt makes that class trivial on Unix so it comes back in a
/// register, which is what the bindgen declaration assumes. MSVC returns it through a hidden pointer instead (the
/// class has user-declared constructors and a private member), passed in RCX ahead of the arguments, so through the
/// bindgen declaration every argument lands one register off: the function read the compile options as the
/// JSContext and crashed (0xC0000005 in JSContext::stackLimitForCurrentPrincipal on every module worker, desk-1).
/// On Windows x64 it's called with the hidden pointer spelled out.
#[expect(unsafe_code)]
unsafe fn compile_to_stencil(
    cx: &mut CurrentRealm,
    options: *const ReadOnlyCompileOptions,
    text: &mut js::jsapi::SourceText<js::jsapi::mozilla::Utf8Unit>,
) -> *mut Stencil {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        type Msvc = unsafe extern "C" fn(
            *mut *mut Stencil,
            *mut js::jsapi::JSContext,
            *const ReadOnlyCompileOptions,
            *mut js::jsapi::SourceText<js::jsapi::mozilla::Utf8Unit>,
        ) -> *mut *mut Stencil;
        let f: Msvc =
            unsafe { std::mem::transmute(js::jsapi::CompileModuleScriptToStencil as *const ()) };
        let mut out: *mut Stencil = ptr::null_mut();
        unsafe { f(&mut out, cx.raw_cx(), options, text) };
        out
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        unsafe { js::rust::wrappers2::CompileModuleScriptToStencil(cx, options, text) }.mRawPtr
    }
}

fn instantiate_options() -> InstantiateOptions {
    // The defaults: fill_compile_options sets none of these.
    InstantiateOptions {
        skipFilenameValidation: false,
        hideScriptFromDebugger: false,
        deferDebugMetadata: false,
        eagerDelazificationStrategy_: DelazificationOption::OnDemandOnly,
        eagerBaselineStrategy_: EagerBaselineOption::None,
    }
}

/// Compile (or instantiate from the cache) a module, as `CompileModule1` does: the module record, or null with the
/// parse error pending on `cx`.
#[expect(unsafe_code)]
pub(crate) unsafe fn compile_module(
    cx: &mut CurrentRealm,
    options: *const ReadOnlyCompileOptions,
    url: &str,
    line: u32,
    intro: Option<&'static CStr>,
    source: &str,
) -> *mut JSObject {
    let _compile = servo_base::frame_trace::span(servo_base::frame_trace::Phase::ScriptCompile);
    let cached = CACHE.with_borrow_mut(|c| {
        let i = c.iter().position(|e| {
            e.url == url && e.line == line && e.intro == intro && *e.source == *source
        })?;
        // Most recently used last.
        let e = c.remove(i);
        let s = e.stencil;
        c.push(e);
        Some(s)
    });
    let (stencil, fresh) = match cached {
        Some(s) => (s, None),
        None => {
            // The in-memory entry's copy of the source, made here instead of after the compile: the disk tier's
            // verifier and encoder share it, so the disk tier adds no copy of the text on this thread.
            let text: Arc<str> = Arc::from(source);
            // Partii (startup cut 2, gate v6): the on-disk tier (stencil_disk.rs), then the source. A first launch
            // (no entry in the cache folders) skips the lookup: no key, no read on this thread. Otherwise a cheap key
            // (length + prefix) and a read; a hit is decoded while the full source is verified on another thread, and
            // used only once that verify succeeds.
            let disk = if super::stencil_disk::cacheable_url(url) {
                super::stencil_disk::folders()
            } else {
                Vec::new()
            };
            let build_id = (!disk.is_empty())
                .then(script_bindings::stencil_transcode::build_id)
                .filter(|id| !id.is_empty());
            let intro_str = intro.and_then(|c| c.to_str().ok());
            let looked = build_id.as_ref().map(|id| {
                super::stencil_disk::find(
                    &disk,
                    id,
                    url,
                    line,
                    intro_str,
                    &text,
                    |bytes| {
                        let s = unsafe {
                            script_bindings::stencil_transcode::decode(cx.raw_cx(), options, bytes)
                        };
                        (!s.is_null()).then_some(s)
                    },
                    |s| unsafe { StencilRelease(s) },
                )
            });
            match looked {
                Some(super::stencil_disk::Lookup::Hit(s)) => (s, Some(text)),
                looked => {
                    let mut t = transform_str_to_source_text(source);
                    let s = unsafe { compile_to_stencil(cx, options, &mut t) };
                    if s.is_null() {
                        return ptr::null_mut();
                    }
                    // Queued for the encoder thread (stencil_encoder.rs), with its own reference and the shared text:
                    // the key, the full-source hash, the encode and the write all happen there.
                    if let (Some(id), Some(_)) = (build_id, looked) {
                        super::stencil_disk::note(format_args!("miss {url}"));
                        if unsafe { script_bindings::stencil_transcode::add_ref(s) } {
                            super::stencil_encoder::enqueue(
                                super::stencil_encoder::PendingEncode {
                                    stencil: s,
                                    source: text.clone(),
                                    url: url.to_owned(),
                                    line,
                                    intro: intro_str,
                                    build_id: id,
                                    folders: disk,
                                },
                            );
                        }
                    }
                    (s, Some(text))
                },
            }
        },
    };
    let opts = instantiate_options();
    rooted!(&in(cx) let module = unsafe { InstantiateModuleStencil(cx, &opts, stencil, ptr::null_mut()) });
    if module.is_null() {
        if fresh.is_some() {
            unsafe { StencilRelease(stencil) };
        }
        return ptr::null_mut();
    }
    // Lazily compiled functions of this page go into the (shared) stencil, for the next page.
    let mut result = CollectDelazificationsResult::NotSupported;
    if !unsafe { StartCollectingDelazifications1(cx, module.handle(), stencil, &mut result) } {
        unsafe { js::rust::wrappers2::JS_ClearPendingException(cx) };
    }
    if let Some(text) = fresh {
        CACHE.with_borrow_mut(|c| {
            c.push(Entry {
                url: url.to_owned(),
                line,
                intro,
                source: text,
                stencil,
            });
            while c.len() > MAX_ENTRIES
                || (c.len() > 1
                    && c.iter().map(|e| e.source.len()).sum::<usize>() > MAX_SOURCE_BYTES)
            {
                c.remove(0);
            }
        });
    }
    module.get()
}

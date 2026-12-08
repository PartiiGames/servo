/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (startup cut 2): SpiderMonkey stencil encode / decode (stencil_shim.cpp), for the on-disk tier of the
//! module stencil cache (script/modules/stencil_cache.rs). Built only with the SpiderMonkey headers of the linked
//! build (the same condition as the incremental GC shim, `partii_gc_shim`); without them every call answers "no"
//! and the disk tier stays off.

use js::jsapi::{JSContext, ReadOnlyCompileOptions, Stencil};

#[cfg(partii_gc_shim)]
unsafe extern "C" {
    fn partii_stencil_encode(cx: *mut JSContext, stencil: *mut Stencil, len: *mut usize)
    -> *mut u8;
    fn partii_stencil_buffer_free(p: *mut u8);
    fn partii_stencil_addref(stencil: *mut Stencil);
    fn partii_stencil_decode(
        cx: *mut JSContext,
        options: *const ReadOnlyCompileOptions,
        data: *const u8,
        len: usize,
    ) -> *mut Stencil;
    fn partii_stencil_build_id(out: *mut u8, cap: usize) -> usize;
    fn partii_encoder_fc_new(stack_size: usize) -> *mut std::ffi::c_void;
    fn partii_encoder_fc_free(fc: *mut std::ffi::c_void);
    fn partii_stencil_encode_fc(
        fc: *mut std::ffi::c_void,
        stencil: *mut Stencil,
        len: *mut usize,
    ) -> *mut u8;
    fn partii_stencil_compile_module_fc(
        fc: *mut std::ffi::c_void,
        src: *const u8,
        len: usize,
    ) -> *mut Stencil;
}

/// Whether this build can encode and decode stencils.
pub fn available() -> bool {
    cfg!(partii_gc_shim)
}

/// The stencil serialized (SpiderMonkey's XDR, source text included), or None.
///
/// # Safety
/// `cx` is a live context on this thread and `stencil` a live stencil.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn encode(cx: *mut JSContext, stencil: *mut Stencil) -> Option<Vec<u8>> {
    #[cfg(partii_gc_shim)]
    {
        let mut len = 0usize;
        let p = unsafe { partii_stencil_encode(cx, stencil, &mut len) };
        if p.is_null() {
            return None;
        }
        let v = unsafe { std::slice::from_raw_parts(p, len) }.to_vec();
        unsafe { partii_stencil_buffer_free(p) };
        Some(v)
    }
    #[cfg(not(partii_gc_shim))]
    None
}

/// Takes one more reference to `stencil` (release it with `StencilRelease`). Returns false (no reference taken)
/// in a build without the shim.
///
/// # Safety
/// `stencil` is a live stencil.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn add_ref(stencil: *mut Stencil) -> bool {
    #[cfg(partii_gc_shim)]
    {
        unsafe { partii_stencil_addref(stencil) };
        true
    }
    #[cfg(not(partii_gc_shim))]
    false
}

/// A stencil decoded from `data` (owned by the caller: one reference, release with `StencilRelease`), or null when
/// the data is from another build (XDR's build-id check), damaged or misaligned.
///
/// # Safety
/// `cx` is a live context on this thread; `options` live compile options.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn decode(
    cx: *mut JSContext,
    options: *const ReadOnlyCompileOptions,
    data: &[u8],
) -> *mut Stencil {
    #[cfg(partii_gc_shim)]
    {
        unsafe { partii_stencil_decode(cx, options, data.as_ptr(), data.len()) }
    }
    #[cfg(not(partii_gc_shim))]
    std::ptr::null_mut()
}

/// SpiderMonkey's transcoding build id (the embedder's build id, see script_runtime.rs `servo_build_id`, plus the
/// XDR layout facts SpiderMonkey adds), or empty.
#[allow(unsafe_code)]
pub fn build_id() -> Vec<u8> {
    #[cfg(partii_gc_shim)]
    {
        let mut buf = vec![0u8; 512];
        let n = unsafe { partii_stencil_build_id(buf.as_mut_ptr(), buf.len()) };
        buf.truncate(n);
        buf
    }
    #[cfg(not(partii_gc_shim))]
    Vec::new()
}

/// A front-end context for one encoder thread (JS::FrontendContext, opaque here): made, used and freed on that
/// thread only. Null without the shim or on OOM.
///
/// # Safety
/// `stack_size` is the calling thread's stack size; free it with `encoder_context_free` on the same thread.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn encoder_context_new(stack_size: usize) -> *mut std::ffi::c_void {
    #[cfg(partii_gc_shim)]
    {
        unsafe { partii_encoder_fc_new(stack_size) }
    }
    #[cfg(not(partii_gc_shim))]
    std::ptr::null_mut()
}

/// # Safety
/// `fc` came from `encoder_context_new` on this thread (or is null).
#[allow(unsafe_code, unused_variables)]
pub unsafe fn encoder_context_free(fc: *mut std::ffi::c_void) {
    #[cfg(partii_gc_shim)]
    if !fc.is_null() {
        unsafe { partii_encoder_fc_free(fc) };
    }
}

/// The stencil serialized with no JSContext (JS::EncodeStencil's FrontendContext form), or None.
///
/// # Safety
/// `fc` is this thread's context from `encoder_context_new` (or null: None); the caller holds a reference to
/// `stencil` for the whole call.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn encode_with(fc: *mut std::ffi::c_void, stencil: *mut Stencil) -> Option<Vec<u8>> {
    #[cfg(partii_gc_shim)]
    {
        if fc.is_null() {
            return None;
        }
        let mut len = 0usize;
        let p = unsafe { partii_stencil_encode_fc(fc, stencil, &mut len) };
        if p.is_null() {
            return None;
        }
        let v = unsafe { std::slice::from_raw_parts(p, len) }.to_vec();
        unsafe { partii_stencil_buffer_free(p) };
        Some(v)
    }
    #[cfg(not(partii_gc_shim))]
    None
}

/// Tests only: a module stencil compiled with no JSContext (one reference, release with `StencilRelease`), or null.
///
/// # Safety
/// `fc` is this thread's context from `encoder_context_new`; the engine is initialized.
#[allow(unsafe_code, unused_variables)]
pub unsafe fn compile_module_for_test(fc: *mut std::ffi::c_void, src: &str) -> *mut Stencil {
    #[cfg(partii_gc_shim)]
    {
        unsafe { partii_stencil_compile_module_fc(fc, src.as_ptr(), src.len()) }
    }
    #[cfg(not(partii_gc_shim))]
    std::ptr::null_mut()
}

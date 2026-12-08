/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Partii (startup cut 2): encode and decode SpiderMonkey stencils for the on-disk tier of the module stencil
// cache (script/modules/stencil_cache.rs). mozjs has no binding for JS::EncodeStencil (its TranscodeBuffer is a
// mozilla::Vector), and DecodeStencil's options and range are C++ classes, hence this file. Built with
// incremental_gc_shim.cpp against the same SpiderMonkey headers (build.rs).

#include <cstdlib>
#include <cstring>

#include "jsapi.h"
#include "js/BuildId.h"
#include "js/CompileOptions.h"
#include "js/Transcoding.h"
#include "js/experimental/JSStencil.h"
#include "mozilla/RefPtr.h"

extern "C" {

// The stencil serialized (SpiderMonkey's XDR, which starts with its transcoding build id): a malloc'd buffer the
// caller frees with partii_stencil_buffer_free, or null (nothing pending on cx).
uint8_t* partii_stencil_encode(JSContext* cx, JS::Stencil* stencil, size_t* len) {
  *len = 0;
  JS::TranscodeBuffer buf;
  if (JS::EncodeStencil(cx, stencil, buf) != JS::TranscodeResult::Ok) {
    JS_ClearPendingException(cx);
    return nullptr;
  }
  uint8_t* out = static_cast<uint8_t*>(malloc(buf.length()));
  if (!out) {
    return nullptr;
  }
  memcpy(out, buf.begin(), buf.length());
  *len = buf.length();
  return out;
}

void partii_stencil_buffer_free(uint8_t* p) { free(p); }

// One more reference to a stencil (released with JS::StencilRelease).
void partii_stencil_addref(JS::Stencil* stencil) { JS::StencilAddRef(stencil); }

// A stencil decoded from bytes (copied; the buffer may be freed after), owned by the caller (one reference), or
// null: wrong build id, damaged or misaligned data (nothing pending on cx).
JS::Stencil* partii_stencil_decode(JSContext* cx, const JS::ReadOnlyCompileOptions* options, const uint8_t* data,
                                   size_t len) {
  if (!JS::IsTranscodingBytecodeAligned(data)) {
    return nullptr;
  }
  JS::DecodeOptions decode(*options);
  JS::TranscodeRange range(data, len);
  RefPtr<JS::Stencil> stencil;
  if (JS::DecodeStencil(cx, decode, range, getter_AddRefs(stencil)) != JS::TranscodeResult::Ok) {
    JS_ClearPendingException(cx);
    return nullptr;
  }
  return stencil.forget().take();
}

// SpiderMonkey's transcoding build id (the embedder's build id plus pointer size, endianness and the like), up to cap
// bytes into out; its length, 0 on failure.
size_t partii_stencil_build_id(char* out, size_t cap) {
  JS::BuildIdCharVector id;
  if (!JS::GetScriptTranscodingBuildId(&id)) {
    return 0;
  }
  size_t n = id.length() < cap ? id.length() : cap;
  memcpy(out, id.begin(), n);
  return n;
}

}  // extern "C"

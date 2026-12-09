/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Partii (waitasync, 2026-12-08): the event-loop dispatch hooks SpiderMonkey needs for off-thread
// promise tasks, with the delayed dispatch that mozjs_sys's SetUpEventLoopDispatch leaves null.
//
// SpiderMonkey calls the delayed-dispatch callback for every Atomics.waitAsync with a finite,
// non-zero timeout (the WaitAsyncTimeoutTask). With it null, such a call jumps to address 0:
// `Atomics.waitAsync(i32, 0, 0, 500)` crashed the content process. Here both callbacks wrap the
// task in mozjs_sys's DispatchablePointer (so js::glue::DispatchableRun runs and frees it) and hand
// it to Rust; when Rust refuses (the runtime is shutting down), the task goes back to SpiderMonkey
// with JS::Dispatchable::ReleaseFailedTask, as the JS API contract asks (jsglue leaked it).

#include <stdint.h>

#include <utility>

#include "jsapi.h"
#include "js/Promise.h"

// Same definition as mozjs_sys's jsglue.cpp (js::glue::DispatchableRun deletes it with `delete`).
struct DispatchablePointer {
  js::UniquePtr<JS::Dispatchable> ptr;
};

typedef bool (*PartiiDispatchCallback)(void* closure, DispatchablePointer* ptr);
typedef bool (*PartiiDelayedDispatchCallback)(void* closure,
                                              DispatchablePointer* ptr,
                                              uint32_t delay_ms);

namespace {

struct PartiiDispatchData {
  PartiiDispatchCallback dispatch;
  PartiiDelayedDispatchCallback delayed;
  void* closure;
};

bool Refused(DispatchablePointer* wrapper) {
  JS::Dispatchable::ReleaseFailedTask(std::move(wrapper->ptr));
  delete wrapper;
  return false;
}

bool PartiiDispatch(void* closure, js::UniquePtr<JS::Dispatchable>&& d) {
  auto* data = static_cast<PartiiDispatchData*>(closure);
  auto* wrapper = new DispatchablePointer{std::move(d)};
  return data->dispatch(data->closure, wrapper) || Refused(wrapper);
}

bool PartiiDelayedDispatch(void* closure, js::UniquePtr<JS::Dispatchable>&& d,
                           uint32_t delay_ms) {
  auto* data = static_cast<PartiiDispatchData*>(closure);
  auto* wrapper = new DispatchablePointer{std::move(d)};
  return data->delayed(data->closure, wrapper, delay_ms) || Refused(wrapper);
}

}  // namespace

extern "C" {

// Installs both callbacks for cx. The data block lives as long as the runtime (leaked, like
// jsglue's).
void partii_set_up_event_loop_dispatch(JSContext* cx,
                                       PartiiDispatchCallback dispatch,
                                       PartiiDelayedDispatchCallback delayed,
                                       void* closure) {
  auto* data = new PartiiDispatchData{dispatch, delayed, closure};
  JS::InitAsyncTaskCallbacks(cx, PartiiDispatch, PartiiDelayedDispatch,
                             nullptr, nullptr, data);
}

// A task Rust accepted but will never run (its delay had not passed when the runtime shut down):
// back to SpiderMonkey, which cleans it up (a waitAsync timeout clears itself; its promise task is
// then cancelled at shutdown).
void partii_release_failed_dispatchable(DispatchablePointer* wrapper) {
  JS::Dispatchable::ReleaseFailedTask(std::move(wrapper->ptr));
  delete wrapper;
}

// sizeof/alignof DispatchablePointer as these headers see it (one pointer, as in jsglue).
void partii_dispatchable_pointer_layout(size_t* out) {
  out[0] = sizeof(DispatchablePointer);
  out[1] = alignof(DispatchablePointer);
}

}  // extern "C"

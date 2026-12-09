/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// Partii: the black remark of incremental_gc.rs. A callback tracer that shades every child it is
// handed with SpiderMonkey's incremental pre-barrier. Run from the mutator side (outside any GC
// slice) over the Rust fields of reflectors that are already marked, it pushes whatever they point
// to onto the black mark stack, so a Dom<T> moved into an already-scanned object is marked black
// before marking ends. mozjs has no way to make a JS::CallbackTracer from Rust, hence this file.

#include "jsapi.h"
#include "js/GCAPI.h"
#include "js/HeapAPI.h"
#include "js/TracingAPI.h"
#include "js/shadow/Zone.h"

namespace {

class BarrierTracer final : public JS::CallbackTracer {
 public:
  explicit BarrierTracer(JSRuntime* rt)
      : JS::CallbackTracer(rt, JS::TracerKind::Callback,
                           JS::TraceOptions(JS::WeakMapTraceAction::Skip,
                                            JS::WeakEdgeTraceAction::Skip)) {}

  size_t edges = 0;

  bool onChild(JS::GCCellPtr thing, const char* name) override {
    edges++;
    JS::IncrementalPreWriteBarrier(thing);
    return true;
  }
};

}  // namespace

extern "C" {

// A tracer for partii_barrier_tracer_finish to delete. The JSTracer* is what trace hooks take.
JSTracer* partii_barrier_tracer_new(JSContext* cx) {
  return new BarrierTracer(JS_GetRuntime(cx));
}

// Deletes the tracer; returns how many edges it shaded.
size_t partii_barrier_tracer_finish(JSTracer* trc) {
  auto* tracer = static_cast<BarrierTracer*>(static_cast<JS::CallbackTracer*>(trc));
  size_t edges = tracer->edges;
  delete tracer;
  return edges;
}

// sizeof and alignof JSTracer as these headers see it. The Rust side compares them with the
// bindgen layout of the mozjs_sys actually linked, so headers from a different SpiderMonkey
// configuration than the linked library turn the black remark off instead of corrupting memory.
void partii_barrier_tracer_layout(size_t* out) {
  out[0] = sizeof(JSTracer);
  out[1] = alignof(JSTracer);
}

// The GC state of obj's zone (JS::shadow::Zone::GCState: 2 and 3 are marking). Lets the tests
// wait for marking without allocating: an allocation can run a whole GC slice of its own when a
// background GC task has asked for one.
uint32_t partii_zone_gc_state(JSObject* obj) {
  return JS::shadow::Zone::from(JS::GetObjectZone(obj))->gcState();
}

// Traces this thread's JS stack roots (every JS::Rooted, the Rooted<Traceable>s that mozjs's
// rooted! makes for Rust values among them) and AutoGCRooters with trc. SpiderMonkey scans these
// once, when a GC starts; a value moved off the heap into one while that GC marks is otherwise
// seen by neither the heap scan nor the root scan.
void partii_trace_stack_roots(JSContext* cx, JSTracer* trc) {
  JS::RootingContext* rcx = JS::RootingContext::get(cx);
  rcx->traceStackRoots(trc);
  rcx->traceAllGCRooters(trc);
}

// Installs (op non-null) or removes SpiderMonkey's finish-marking tracer (JS_SetFinishMarkingTracer,
// Partii's SpiderMonkey patch partii-finish-marking-tracer.patch): op runs with the marking tracer,
// in black, each time marking of a sweep group ends, inside the GC. Returns false when these headers
// come from a SpiderMonkey without the patch (the caller keeps the black remark before every slice).
bool partii_set_finish_marking_tracer(JSContext* cx, JSTraceDataOp op, void* data) {
#ifdef JS_PARTII_FINISH_MARKING_TRACER
  JS_SetFinishMarkingTracer(cx, op, data);
  return true;
#else
  (void)cx;
  (void)op;
  (void)data;
  return false;
#endif
}

// Whether these headers have the finish-marking tracer (no context needed).
bool partii_finish_marking_tracer_built() {
#ifdef JS_PARTII_FINISH_MARKING_TRACER
  return true;
#else
  return false;
#endif
}

}  // extern "C"

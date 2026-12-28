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

#include <cstdio>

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

// Measurement only (PARTII_GC_GRAY_CHECK=1): traces what the gray-roots remark would trace, marks
// nothing, and counts the children in a zone that is still marking whose cell is not marked yet:
// the edges only the gray remark would have found. Zero in every GC means the black remark before
// the slice had already covered them.
class CheckTracer final : public JS::CallbackTracer {
 public:
  explicit CheckTracer(JSRuntime* rt)
      : JS::CallbackTracer(rt, JS::TracerKind::Callback,
                           JS::TraceOptions(JS::WeakMapTraceAction::Skip,
                                            JS::WeakEdgeTraceAction::Skip)) {}

  size_t edges = 0;
  size_t unmarked = 0;

  bool onChild(JS::GCCellPtr thing, const char* name) override {
    edges++;
    js::gc::Cell* cell = thing.asCell();
    if (js::gc::IsInsideNursery(cell)) {
      // The nursery is evicted before a major GC marks; a nursery child here would be news.
      unmarked++;
      return true;
    }
    auto* tenured = reinterpret_cast<const js::gc::TenuredCell*>(cell);
    JS::Zone* zone = js::gc::detail::GetTenuredGCThingZone(tenured);
    if (!JS::shadow::Zone::from(zone)->isGCMarking()) {
      return true;
    }
    if (!js::gc::detail::TenuredCellIsMarkedBlack(tenured) &&
        !js::gc::detail::NonBlackCellIsMarkedGray(tenured)) {
      unmarked++;
      // What it is (first 8 per check): the edge's name, the thing's kind, its zone's GC state
      // (2 MarkBlackOnly, 3 MarkBlackAndGray), and whether it is in the atoms zone.
      if (unmarked <= 8) {
        fprintf(stderr, "[gc-sched] gray check unmarked: edge %s kind %d zone state %u atoms %d\n",
                name ? name : "?", int(thing.kind()),
                uint32_t(JS::shadow::Zone::from(zone)->gcState()),
                int(JS::shadow::Zone::from(zone)->isAtomsZone()));
      }
    }
    return true;
  }
};

}  // namespace

extern "C" {

// The check tracer (see CheckTracer); partii_check_tracer_finish deletes it.
JSTracer* partii_check_tracer_new(JSContext* cx) {
  return new CheckTracer(JS_GetRuntime(cx));
}

// Deletes the check tracer; out[0] = edges traced, out[1] = children not yet marked.
void partii_check_tracer_finish(JSTracer* trc, size_t* out) {
  auto* tracer = static_cast<CheckTracer*>(static_cast<JS::CallbackTracer*>(trc));
  out[0] = tracer->edges;
  out[1] = tracer->unmarked;
  delete tracer;
}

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

}  // extern "C"

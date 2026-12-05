# GStreamer playback segfault (video_loop_base): stack, triggers and the player shutdown

Status: closed as a GStreamer 1.24.2 decodebin3 bug (2026-12-04, see "Outcome" at
the end). Found by the svg-dom stream while judging fork 39a49eee; the same on the
old fork 3f6d027d9. WPT meta marks the affected media tests flaky (30844d8e).
GStreamer is only in stock servoshell and WPT runs: partii-runtime and the launcher
build the native media backend (media-native), so players never run this code.

## What crashes

Paired job run13 (one boat VM, both builds, 10 ABBA rounds x 4 reps per side,
GST_DEBUG=2, core dumps + gdb `thread apply all bt`), video_loop_base.html:

| | 3f6d027d9 (old) | 39a49eee (new) |
|---|---|---|
| CRASH results | 0/40 | 0/40 |
| TIMEOUT results | 17/40 | 16/40 |
| "Caught signal 11" in the logs | 21 | 21 |
| core dumps | 6 | 6 |

All 12 cores show the same SIGSEGV thread: an unnamed GStreamer streaming
thread (no Rust thread name, so servoshell's handler prints no name). There are
no Servo frames below the signal handler and no Rust panic (not the RefCell
attribute-storage panic). Example (r4-new, core 43633, LWP 43764); the other 11
match, except r1-old, whose frame 7 is `gst_object_replace` under
`gst_element_change_state`:

```
#4  servoshell::crash_handler::install::handler
#5  signal_hook_registry::handler
#6  <signal handler called>
#7  ??? libgstplayback.so          <- SIGSEGV here
#8  ??? libgstplayback.so
#9  ??? libgstreamer-1.0.so.0
#10 g_hook_list_marshal            <- a pad probe callback
#11 ??? libgstreamer-1.0.so.0
...
#15 gst_pad_push_event
...
#20 gst_pad_push_event
#22 gst_pad_forward
#23 gst_pad_event_default
#25 gst_pad_send_event
#26 ??? libgstplayback.so          <- a playbin/decodebin probe sends the event
#28 g_hook_list_marshal
... (the same pattern repeats further down)
```

So an event (by its path, the loop's seek: flush-start/flush-stop/segment, or
EOS) travels downstream through pad probes that libgstplayback installs
(playbin3 / decodebin3 / urisourcebin / playsink), and one of those probe
callbacks touches freed or half-torn-down state. The frames are unnamed because
the VM had no GStreamer debug symbols (Ubuntu 24.04, GStreamer 1.24.x).
**Step 1 of the repro below installs the -dbgsym packages to name frames 7/8/26.**

Other threads at the time: about 98 threads per core. One (LWP 43758 in r4-new)
is blocked in `pthread_mutex_lock`, which fits a streaming thread waiting on a
pad or element lock that the crashing thread holds.

## Which path triggers it

Each "Caught signal 11" placed against wptrunner's lifecycle log (same raw.log):

1. **Browser exit after a TIMEOUT: 31 of 42** (16 old, 15 new).
   - The segfault comes 10-90 ms after "Trying to shut down gracefully by
     extension command", once the test has timed out.
   - So servoshell exits while the playbin is still running: the loop's seek is
     in flight, or the pipeline is blocked.
   - These produced no core files (wptrunner's teardown kills the process
     group), only the handler's backtrace.
2. **Mid-playback: 11 of 42** (5 old, 6 new; all 12 cores come from these).
   - The segfault comes about 2.2 s after test_start, in a freshly started
     browser.
   - That is when the 2x2-green clip reaches its end and loop=true seeks back
     to 0.
   - No teardown is involved: it is the loop seek itself.
   - The test then reports TIMEOUT, not CRASH, because the result never arrives.

Most TIMEOUTs without a segfault are probably the same seek hanging rather than
crashing (see "Seek data blocks a streaming thread" below).

## Reading of Servo's GStreamer player shutdown (components/media/backends/gstreamer)

Questions asked: do we set playbin to NULL and wait, remove pad probes, and join
streaming threads before freeing player/probe user data?

- **No explicit NULL state anywhere.**
  - `GStreamerPlayer::stop` / `PlayerInner::stop` calls
    `gstreamer_play::Play::stop()`.
  - In GstPlay that is asynchronous: it is queued to GstPlay's own thread and
    takes the playbin to READY (to verify against 1.24 gstplay.c), not NULL.
  - Nothing waits for the state change (no `state(timeout)`).
  - NULL is only reached when the GstPlay object is disposed, which quits and
    joins its thread.
- **The GstPlay object is never disposed: a reference cycle.**
  - `PlayerInner` owns `player: Play` and `signal_adapter: PlaySignalAdapter`.
  - The closures registered in `setup()` hold a strong
    `Arc<Mutex<PlayerInner>>`:
    - `connect_state_changed` (`inner_clone`) and `connect_media_info_updated`
      (`inner_clone`), stored on the signal adapter that PlayerInner owns;
    - `pipeline.connect("source-setup", ...)` (`inner_clone`), stored on the
      playbin that the Play owns.
  - Only the temporary error handler is disconnected (after setup).
  - So `PlayerInner`, the Play, the playbin and its streaming threads live
    until process exit, even after `HTMLMediaElement::reset_media_player` sets
    `player = None` and `GStreamerPlayer::drop` runs.
  - At exit (path 1), those threads are still pushing events through playbin's
    probes while the process tears down.
- **Pad probes:** the backend installs none (no `add_probe` in
  components/media). The probes in the stack are GStreamer's own, inside
  libgstplayback, so there is nothing of ours to remove. The bug is that we
  never stop the elements that own them before exit.
- **Streaming threads are never joined.** That is GStreamer's job on the
  transition to NULL, which never happens (above).
- **Seek data blocks a streaming thread.**
  - The servosrc `seek_data` callback runs on the appsrc streaming thread.
  - It sends `PlayerEvent::SeekData` to script, then blocks in
    `SeekChannel::_await()` (`recv().unwrap()`) until script answers.
  - If script never acks (the element was reset, or the fetch for the new
    range fails or is cancelled), that thread blocks forever while holding the
    appsrc's seek path. If the sender is dropped, it panics on a C thread.
  - A blocked seek is a likely source of the TIMEOUTs.
  - A pipeline with a thread stuck there cannot reach NULL either.
- **Synchronous signal emission plus the inner mutex.**
  - The adapter is `PlaySignalAdapter::new_sync_emit`, so state-changed and
    media-info closures run on GstPlay's thread and lock `inner`.
  - Script-side calls (`stop`, `seek`, `set_rate`) hold `inner` while calling
    into the Play.
  - That is a lock-order hazard between the two threads. Not seen in these
    cores, but worth closing in the same fix.
- **Side note:** the backend's "ShutdownThread" in lib.rs handles exactly one
  `BackendMsg::Shutdown` and exits, so later players' shutdown messages go
  nowhere. Their `rx_ack.recv()` returns at once because the sender is dropped,
  so nothing hangs, but the instance list is not cleaned up.

The mid-playback crashes (path 2) are not explained by the shutdown order alone.
Either GStreamer 1.24's playbin3/decodebin3 crashes on a flushing seek fed by
our appsrc (a seek_data reply racing the flush), or the flush races our blocked
seek_data. The named frames from step 1 decide which.

## Proposed fix (not written; for partii-backend's OK)

1. **Break the cycle.**
   - Closures capture `Weak<Mutex<PlayerInner>>` and upgrade on use: the
     state-changed, media-info and source-setup closures.
   - Keep the `SignalHandlerId`s of the signal-adapter and pipeline handlers
     and disconnect them on shutdown.
2. **Real shutdown in `GStreamerPlayer::drop`, and in an explicit
   `Player::shutdown()` that script calls from `reset_media_player`.**
   - (a) Release any pending seek: send the SeekChannel ack (or close it so
     `_await` returns an error that `seek_data` treats as "seek failed").
     Replace `recv().unwrap()` with a timeout and error path.
   - (b) Push EOS / `end_of_stream` on the servosrc so it stops waiting for
     data.
   - (c) `playbin.set_state(Null)`, then `playbin.state(5 s)` to wait for the
     transition. GStreamer joins the streaming threads on the way to NULL.
     Log if it times out.
   - (d) Drop the Play and the signal adapter last, after NULL, so GstPlay's
     thread is quit and joined.
3. **Process exit.**
   - Servo's shutdown sequence (constellation/script exit) must drop every
     live player before `exit()`, or call (2) for every registered instance
     (the backend already keeps `instances` per context).
   - Fix the one-shot ShutdownThread loop while there.
4. **Mid-playback crash.**
   - Decide from the named frames. If it is our seek_data/flush race, (2a) and
     a non-blocking `seek_data` fix it.
   - If it is a GStreamer 1.24 playbin3 bug, pin or patch: check the
     GStreamer 1.24.x changelogs for decodebin3/urisourcebin flushing-seek
     fixes; Linux exports ship their own GStreamer.

## Repro test (proposed)

A stress page plus a counted job, run as one paired job on one VM (old build vs
fixed build, ABBA):

- **Page** `tests/wpt/mozilla/tests/mozilla/media/video-loop-seek-teardown-crash.html`
  (crashtest style):
  - N=8 `<video loop muted>` elements on /media/2x2-green, each played.
  - Random `currentTime` seeks every 50-200 ms for 3 s.
  - Then remove every element, or navigate away, mid-seek, and finish.
- **Runner script:**
  - Runs the page `--repeat 50` with `--processes 1`.
  - After each repeat, also runs a plain servoshell launch of the page with
    `--exit-after-load`-style teardown (path 1).
  - Counts "Caught signal", core dumps and TIMEOUTs per build.
- **Step 1 of the job:** `apt-get install` the GStreamer -dbgsym packages
  (ddebs.ubuntu.com) so the cores name frames 7/8/26. Alternatively run gdb
  with debuginfod (`DEBUGINFOD_URLS=https://debuginfod.ubuntu.com`; the run13
  gdb printed `???`, so debuginfod was not reached or not installed).
- **Judge:** the fixed build has 0 segfaults in 50x8 players, and the old build
  shows the crash at a measurable rate in the same job. Also video_loop_base
  x40: the TIMEOUT rate falls if the seek-ack path was the hang.

## Data

The run13 artifacts (res13.tgz) are in the svg-dom stream scratchpad:
- per-round raw.log and gst.log;
- 12 `gdb-core.*.txt` files with all-thread backtraces;
- the job script, run13.sh.

## Outcome (2026-12-04)

### Named frames (run21, run24)

Symbols from the exact-version Launchpad dbgsym packages (libgstreamer1.0-0
1.24.2-1ubuntu0.2, gstreamer1.0-plugins-base 1.24.2-1ubuntu0.7, Ubuntu noble),
loaded with `set debug-file-directory` (debuginfod named only glibc).

Mid-playback and at exit, old code (run21, 3 of 3 cores), on a streaming thread:

```
#7  all_inputs_are_eos (dbin=0x1ae)                 gstdecodebin3-parse.c:89
    (or g_mutex_lock (mutex=0x...1cf))              gstdecodebin3-parse.c:294
#8  parse_chain_output_probe (pad=[GstPad|src], input=...)   gstdecodebin3-parse.c:292
#9  probe_hook_marshal                              gstpad.c:3695
#16 gst_pad_push_event (sticky events)              gstpad.c:5737
#28 uri_src_probe                                   gsturidecodebin3.c:1263
```

The probe's DecodebinInput points at a freed decodebin3: a use-after-free inside
decodebin3 while uridecodebin3 switches or removes its source (loop seek, element
removal, exit).

With the teardown change on this branch (08bb16c0, pipelines really reach NULL),
the crash moves to the NULL transition itself (run24, 3 of 3 cores; on the
"GStreamerPlayer shutdown" worker or on GstPlay's own thread):

```
#11 gst_object_replace (oldobj=0x8, newobj=0x0)     gstobject.c:354
#12 remove_input_stream (dbin=[decodebin3-0], stream=0x0)    gstdecodebin3-parse.c:416
#13 reset_input                                     gstdecodebin3.c:1246
#14 gst_decodebin3_reset                            gstdecodebin3.c:673
#15 gst_decodebin3_change_state (PAUSED_TO_READY)   gstdecodebin3.c:3737
#25 gst_play_bin3_change_state (PAUSED_TO_READY)    gstplaybin3.c:2710
#27 gst_element_set_state (playbin3, NULL)  <- spawn_shutdown_worker / gst_play_stop_internal
```

Both are decodebin3 (1.24.2) faults on input reset/removal, not Servo lifetime bugs.

### Teardown fix A/B (run23)

Fork 08bb16c0 (weak refs, handler disconnects, shutdown worker, shutdown_all at
exit, looping ShutdownThread, bounded seeks) vs e61bbea8, one boat VM, ABAB x6,
8-video stress pages, 15 s cap. SIGSEGV runs: old 25/36, new 28/36 (full 6/6 vs
6/6, seek 2/6 vs 2/6, cycle 6/6 vs 6/6, loop 1/6 vs 2/6, close at 3 s 6/6 vs 6/6
and 4/6 vs 6/6). No change: the fix makes dropped players actually tear down, and
the teardown hits the decodebin3 fault. Not landed.

### No playbin2 route

libgstplay-1.0 1.24.2 has no playbin selector (no USE_PLAYBIN env string; GstPlay
always builds playbin3, so decodebin3). Avoiding decodebin3 would mean replacing
GstPlay with a hand-built playbin: out of scope for a backend that only WPT uses.

### Decision

The media WPT tests that hit this stay marked flaky (OK/TIMEOUT/CRASH) citing these
frames; no further GStreamer work. The seek-safety part (bounded seek wait,
SeekLock::unlock, looping ShutdownThread) was split to stream/media-seek-safe
(8314b3e4) and lands only if run26 shows its WPT crashes on the base side too.

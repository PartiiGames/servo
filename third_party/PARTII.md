# Vendored crates (Partii fork)

`stylo/` and `stylo_static_prefs/` are crates.io `stylo 0.22.0` and `stylo_static_prefs 0.22.0`
(the versions Servo 0.7.0 locks), patched in via `[patch.crates-io]` in the root `Cargo.toml`.
An embedder workspace (partii-runtime) must patch them the same way.

Patches on top of 0.22.0:
- `backdrop-filter` is gated on its own pref `layout.css.backdrop-filter.enabled` (Servo pref
  `layout_css_backdrop_filter_enabled`) instead of `layout.unimplemented`.
- `text-wrap-style` and the `text-wrap` shorthand are enabled for Servo (Gecko only upstream);
  Servo's inline layout implements `text-wrap-style: balance`.
- Container query length units (cqw, cqh, cqi, cqb, cqmin, cqmax) parse for Servo too (Gecko only
  upstream); Servo's layout supplies container sizes (`query_container_size`).
- `@container` rules parse for Servo when `layout.container-queries.enabled` is on (rule_parser.rs; Gecko
  only upstream, so every @container block was dropped and the size queries above never had a rule to match).
- The `container` shorthand (`container: name / inline-size`) parses for Servo under the same pref (shorthands.toml,
  shorthands.rs; Gecko only upstream): without it a named container was never a container at all.
- `:has()` invalidation (`invalidation/element/relative_selector.rs`, `AncestorEarlierSibling`):
  an ancestor whose earlier siblings aren't on the sibling search path ends the walk over those
  siblings only (`break`), not the whole upward walk (`return`), so `:has(~ div .test)` still
  finds its anchor when `.test` sits in a later sibling of a child of `div` (WPT
  has-in-sibling-position / has-in-adjacent-position).

`webrender/` is crates.io `webrender 0.70.0` (the version Servo 0.7.0 locks; MPL-2.0, `webrender/LICENSE`),
patched in the same way. The vendoring commit copies the published crate unchanged (without the registry's
`.cargo_vcs_info.json`, `Cargo.toml.orig` and `Cargo.lock`), so `git diff <that commit> -- third_party/webrender`
shows every Partii patch. `webrender_api` and `webrender_build` stay on crates.io.

Patches on top of webrender 0.70.0:
- `PARTII_WR_BACKDROP_LOCAL` (on by default; `=0` is upstream): a backdrop-filter sub-graph
  splits and is a dependency of only the picture-cache tiles it is drawn on, so backdrops on
  different tiles render in the same passes instead of one chain after another
  (src/surface.rs, src/invalidation/cached_surface.rs, src/tile_cache/mod.rs, src/picture.rs,
  src/prepare.rs).
- `PARTII_WR_BACKDROP_UNDERLAY` (on by default; `=0` is upstream): a backdrop-filter over a
  compositor-surface candidate (a WebGL canvas) no longer makes its slice atomic; an underlay copy
  of the surface, clipped to the backdrop plus the blur's reach, is drawn under it when the surface
  is promoted (src/scene_building.rs, src/tile_cache/slice_builder.rs, src/tile_cache/mod.rs,
  src/prim_store/image.rs).
- `PARTII_WR_BACKDROP_HALF_RES` (on by default; `=0` is upstream): a backdrop-filter that is one
  `blur()` the blur chain would halve anyway (std deviation above `PARTII_WR_BACKDROP_BLUR_SIGMA`,
  2 device px) runs at half resolution: its capture/blur picture and the intermediate surface
  `BackdropRender` draws from get half the device pixel scale, so the resolve blit halves the
  backdrop as it copies it and two full-size targets a frame (the full-size capture with its
  scaling pass, and the full-size intermediate) become quarter-size ones
  (src/picture.rs `partii_backdrop_half_res`, src/scene_building.rs `add_backdrop_filter`).
- `PARTII_WR_FILTER_CACHE` (on by default; `=0` is upstream): a `drop-shadow()` picture (shadows
  sharing one blur radius) drawn straight onto a picture cache keeps its content and blur in the
  render task cache while its content hash (the per-primitive data tile invalidation compares)
  is unchanged; a tile dirtied by something else composites the cached result instead of
  re-running the picture and its downscale-and-blur chain (src/picture.rs,
  src/picture_composite_mode.rs, src/render_task_cache.rs, src/resource_cache.rs, src/surface.rs,
  src/tile_cache/mod.rs, src/invalidation/vert_buffer.rs, src/batch.rs).
- `PARTII_WR_INVAL_LOG=<passes>` (off by default; measurement only): logs why picture-cache tiles are
  redrawn (a summary every 2 s, and a dump of frames with at least <passes> render passes)
  (src/invalidation/, src/picture.rs, src/frame_builder.rs).
- `PARTII_WR_WARMUP` (on by default on a software GL only: llvmpipe, softpipe, swrast; `=0` off, `=1` on any
  GL): the device records each new (program, draw state: target format, raw blend/depth/colour-mask
  state, bound texture targets/formats/filters/swizzles) to `$MESA_SHADER_CACHE_DIR/partii-wr-warmup.txt`
  (else `~/.cache/partii/wr-warmup.txt`, or `PARTII_WR_WARMUP_FILE`), and the renderer replays those
  entries at start, one degenerate instance each into 4x4 scratch targets, so the software GL builds
  its draw-time shader variants before the first frame (`PARTII_WR_WARMUP_MS` caps it, default 4000)
  (src/device/partii_warm.rs, src/device/gl.rs, src/renderer/shade.rs, src/renderer/init.rs).
- Frame trace spans (stream frame-attr, `src/partii_trace.rs`): the embedder sets `partii_trace::set_hooks`
  and WebRender calls them around scene building (`process_transaction`), the render backend's document
  updates and frame builds, texture-cache uploads and shader compiles. Servo's paint sets them when
  `PARTII_FRAME_TRACE` is on (servo_base::frame_trace); unset, a span is one `OnceLock` load.

- Render target pool, Partii default 8 MB (GATE-MEMCUTS-CONFIRM cut 1c3b, passed 2026-12-12; WebRender's is 64 MB):
  the size under which the idle pool is never trimmed (src/resource_cache.rs `gc_render_targets`).
  `PARTII_WR_RTPOOL_MB=<1..64>` overrides it. The shared atlas sizes are smaller by default too: lin 1024,
  glyph 512, a8 512, a8glyph 512. They are set in Servo's paint (`PARTII_WR_TCACHE` overrides,
  components/paint/painter.rs).

## Taffy (third_party/taffy, 0.14.0 from crates.io)
- `TrackSizingFunction::has_fixed_component` counts calc() as a fixed <length-percentage> (src/style/grid.rs).
  Upstream only took plain lengths/percentages, so `repeat(auto-fill, minmax(min(100%, 260px), 1fr))` was an
  invalid template (zero explicit tracks, one implicit auto column): the launcher's store, home and Make grids.
  Px-only calc() simplifies to a length at computed-value time and was never affected.

## html5ever (third_party/html5ever, 0.40.1) and xml5ever (third_party/xml5ever, 0.40.0) from crates.io
- `TreeBuilder::trace_handles` / `XmlTreeBuilder::trace_handles` read their `RefCell`s with `try_borrow_unguarded`
  (`gc_trace_read`, src/tree_builder/mod.rs) instead of `borrow()`. The parser's trace hook can run on a
  SpiderMonkey parallel-marking helper thread together with other markers; `borrow()` writes the non-atomic borrow
  flag and a lost update leaves the cell "mutably borrowed" (the AttributeStorage panic, stream/attr-gc-trace).
  Otherwise unchanged from the published crates (the vendoring commit cc7897018 is the unchanged copy, so
  `git diff cc7897018 -- third_party/html5ever third_party/xml5ever` is the whole patch).
- Patched sites: html5ever src/tree_builder/mod.rs `gc_trace_read` and `TreeBuilder::trace_handles` (open_elems,
  active_formatting, head_elem, form_elem, context_elem); xml5ever src/tree_builder/mod.rs `gc_trace_read` and
  `XmlTreeBuilder::trace_handles` (open_elems, curr_elem). Each carries a "Partii patch" comment.
- On an upgrade (Servo bumps html5ever/xml5ever): copy the new release over these dirs, reapply the patch, then
  check that `trace_handles` (and anything else reached from script_bindings/trace.rs's TreeBuilder/XmlTokenizer
  CustomTraceable impls) reads no RefCell/Cell with borrow(), borrow_mut(), take() or replace(); bump the versions
  in Cargo.toml's [patch.crates-io] comment and here. If upstream adopts unguarded reads, drop the vendoring.

`sctp-proto/` is crates.io `sctp-proto 0.10.9` (the version str0m 0.25 locks; MIT OR Apache-2.0), vendored unchanged
in its own commit and patched in the same way (`[patch.crates-io]`; an embedder workspace patches it too).

Patches on top of sctp-proto 0.10.9:
- `Stream::packetize`: an empty message (PPI WebRTC String Empty / Binary Empty) is sent as one 0x00 byte (RFC 8831
  sec. 6.6). Upstream produced no DATA chunk, so `RTCDataChannel.send("")` (and empty ArrayBuffer/Blob) never
  arrived (WPT RTCDataChannel-send, -bufferedAmount waited on it). str0m's receive side already drops the byte.

`surfman/` is crates.io `surfman 0.14.0` (the version Servo 0.7.0 locks; MIT/Apache-2.0/MPL-2.0), patched in the same
way. The vendoring commit copies the published crate unchanged (without the registry's `.cargo_vcs_info.json`,
`Cargo.toml.orig` and `Cargo.lock`), so `git diff <that commit> -- third_party/surfman` shows every Partii patch.
Embedders (partii-runtime's tauri-runtime and the game export template) patch it the same way.

Patches on top of surfman 0.14.0:
- macOS (`src/base/io_surface/surface.rs`, rule in `src/idle_link.rs`): each widget surface's CVDisplayLink stops after
  30 vsyncs with no present and starts again at the next present, before that present waits for its vsync (the wait
  is bounded at 50 ms). Upstream runs it for the surface's whole life, so a window nobody sees woke its process on
  every vsync: a covered Partii game window idled at 2.55-3.09 % of a core on an M5 (macq 3745, 2026-12-20; bar 2 %;
  Linux, with no display link, about 0.9 %). Tested with a fake link on every platform (`cargo test idle_link`).

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (SWGL plan, runtime harness/perf/swgl-plan.txt): WebRender's software compositor when SWGL is its GL
//! (paint_api `swgl`). `SwCompositor` composites picture-cache tiles into SWGL's default framebuffer (the
//! present target's buffer) on its composite thread while the render thread rasterises, instead of WebRender
//! drawing every tile as a GL quad. It needs a `MappableCompositor` underneath for native layers; there are none
//! here (`use_native_compositor` is false), so [`NoNativeLayers`] does nothing.

use std::os::raw::c_void;

use webrender::sw_compositor::SwCompositor;
use webrender::{
    ClipRadius, Compositor, CompositorCapabilities, CompositorConfig, CompositorSurfaceTransform, Device,
    MappableCompositor, MappedTileInfo, NativeSurfaceId, NativeSurfaceInfo, NativeTileId,
    SWGLCompositeSurfaceInfo, WindowVisibility,
};
use webrender_api::units::{DeviceIntPoint, DeviceIntRect, DeviceIntSize};
use webrender_api::{ColorF, ExternalImageId, ImageRendering};

/// WebRender's compositor config: the software compositor over `swgl` (its composite thread on).
pub(crate) fn compositor_config(swgl: swgl::Context) -> CompositorConfig {
    CompositorConfig::Native {
        compositor: Box::new(SwCompositor::new(swgl, Box::new(NoNativeLayers), false)),
    }
}

/// The native-layer compositor under `SwCompositor` when it composites into the framebuffer itself.
struct NoNativeLayers;

impl Compositor for NoNativeLayers {
    fn create_surface(&mut self, _: &mut Device, _: NativeSurfaceId, _: DeviceIntPoint, _: DeviceIntSize, _: bool) {}
    fn create_external_surface(&mut self, _: &mut Device, _: NativeSurfaceId, _: bool) {}
    fn create_backdrop_surface(&mut self, _: &mut Device, _: NativeSurfaceId, _: ColorF) {}
    fn destroy_surface(&mut self, _: &mut Device, _: NativeSurfaceId) {}
    fn create_tile(&mut self, _: &mut Device, _: NativeTileId) {}
    fn destroy_tile(&mut self, _: &mut Device, _: NativeTileId) {}
    fn attach_external_image(&mut self, _: &mut Device, _: NativeSurfaceId, _: ExternalImageId) {}
    fn bind(&mut self, _: &mut Device, _: NativeTileId, _: DeviceIntRect, _: DeviceIntRect) -> NativeSurfaceInfo {
        NativeSurfaceInfo {
            origin: DeviceIntPoint::zero(),
            fbo_id: 0,
        }
    }
    fn unbind(&mut self, _: &mut Device) {}
    fn begin_frame(&mut self, _: &mut Device) {}
    fn add_surface(
        &mut self,
        _: &mut Device,
        _: NativeSurfaceId,
        _: CompositorSurfaceTransform,
        _: DeviceIntRect,
        _: ImageRendering,
        _: DeviceIntRect,
        _: ClipRadius,
    ) {
    }
    fn end_frame(&mut self, _: &mut Device) {}
    fn enable_native_compositor(&mut self, _: &mut Device, _: bool) {}
    fn deinit(&mut self, _: &mut Device) {}
    fn get_capabilities(&self, _: &mut Device) -> CompositorCapabilities {
        CompositorCapabilities::default()
    }
    fn get_window_visibility(&self, _: &mut Device) -> WindowVisibility {
        WindowVisibility::default()
    }
}

impl MappableCompositor for NoNativeLayers {
    fn map_tile(&mut self, _: &mut Device, _: NativeTileId, _: DeviceIntRect, _: DeviceIntRect) -> Option<MappedTileInfo> {
        None
    }
    fn unmap_tile(&mut self, _: &mut Device) {}
    fn lock_composite_surface(
        &mut self,
        _: &mut Device,
        _: *mut c_void,
        _: ExternalImageId,
        _: *mut SWGLCompositeSurfaceInfo,
    ) -> bool {
        false
    }
    fn unlock_composite_surface(&mut self, _: &mut Device, _: *mut c_void, _: ExternalImageId) {}
}

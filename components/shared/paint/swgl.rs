/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii: SWGL (WebRender's own software GL, third_party/swgl) instead of the system GL for WebRender when the
//! system GL is itself a software rasteriser (Mesa llvmpipe, softpipe, swrast). Plan and gate: the runtime's
//! harness/perf/swgl-plan.txt (SWGL gate v1).
//!
//! - [`swgl_selected`] is the one selection rule (gate condition (a)): only a software renderer string, or
//!   `PARTII_SWGL=1`, can take SWGL; `PARTII_SWGL=0` forces the system GL. Real GPUs never take it.
//! - SWGL is built for Linux only (the `sw_compositor` feature of webrender is a Linux-target dependency):
//!   macOS and iOS have no SWGL code at all, and `PARTII_SWGL=1` is refused there with a log line.
//! - `SwglRenderingContext` (Linux) wraps the embedder's system-GL context: WebRender draws with SWGL into a
//!   CPU colour buffer that is presented with no GL in between (X11 MIT-SHM `XShmPutImage`, else `XPutImage`;
//!   Wayland `wl_shm`; headless keeps the buffer). The wrapped context stays: WebGL keeps rendering with it
//!   (surfman, llvmpipe), and its frames reach WebRender through a readback into SWGL textures.
//! - Any failure at init or at the probe present (gate condition (b)) logs `partii-swgl: fallback <reason>` and
//!   WebRender uses the embedder's context exactly as before, in the same process, before the first frame.
//!   `PARTII_SWGL_FORCE_FAIL=init|present` forces those failures for tests.

/// Mesa's software rasterisers, as WebRender's GL_RENDERER string names them.
const SOFTWARE_RENDERERS: [&str; 3] = ["llvmpipe", "softpipe", "swrast"];

/// Whether SWGL is the default on a software GL (with `PARTII_SWGL` unset). Off until the SWGL gate v1 passes
/// (plan step S4); the default then flips for software GLs only, never for a hardware renderer.
pub const SWGL_DEFAULT_ON_SOFTWARE_GL: bool = false;

/// The selection rule (gate condition (a)): `gl_renderer` is the system GL's GL_RENDERER string and
/// `partii_swgl` the value of `PARTII_SWGL`. `0` forces SWGL off, `1` forces it on (tests); otherwise SWGL is
/// used only for a software renderer string (llvmpipe, softpipe, swrast), and only once the default is on.
pub fn swgl_selected(gl_renderer: &str, partii_swgl: Option<&str>) -> bool {
    swgl_selected_with_default(gl_renderer, partii_swgl, SWGL_DEFAULT_ON_SOFTWARE_GL)
}

/// [`swgl_selected`] with the default made explicit (for the unit tests of both defaults).
pub fn swgl_selected_with_default(
    gl_renderer: &str,
    partii_swgl: Option<&str>,
    default_on_software_gl: bool,
) -> bool {
    match partii_swgl.map(str::trim) {
        Some("0") => false,
        Some("1") => true,
        _ => default_on_software_gl && is_software_renderer(gl_renderer),
    }
}

/// Whether a GL_RENDERER string names one of Mesa's software rasterisers.
pub fn is_software_renderer(gl_renderer: &str) -> bool {
    let renderer = gl_renderer.to_ascii_lowercase();
    SOFTWARE_RENDERERS.iter().any(|name| renderer.contains(name))
}

/// The `partii-swgl: off (...)` reason for a renderer that [`swgl_selected`] did not take.
pub fn off_reason(gl_renderer: &str, partii_swgl: Option<&str>) -> &'static str {
    if partii_swgl.map(str::trim) == Some("0") {
        "PARTII_SWGL=0"
    } else if !is_software_renderer(gl_renderer) {
        "hardware"
    } else {
        "software GL, not the default yet; PARTII_SWGL=1 turns it on"
    }
}

/// Where a rendering context's frames go, for SWGL's present (`RenderingContext::swgl_target`).
#[derive(Clone, Copy, Debug)]
pub enum SwglTarget {
    /// The context can't hand its window to SWGL (SWGL is never used with it).
    Unsupported,
    /// No window: frames stay in SWGL's colour buffer (read with `read_to_image`).
    Offscreen,
    /// An X11 window (Xlib or XCB window id); SWGL opens its own display connection to `$DISPLAY`.
    X11 { window: u64 },
    /// A Wayland surface on a display connection (`wl_display*`, `wl_surface*`).
    Wayland {
        display: std::ptr::NonNull<std::ffi::c_void>,
        surface: std::ptr::NonNull<std::ffi::c_void>,
    },
}

#[cfg(target_os = "linux")]
pub use self::linux::{SwglRenderingContext, select_for_webrender};

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::rc::Rc;
    use std::sync::Arc;

    use dpi::PhysicalSize;
    use embedder_traits::RefreshDriver;
    use euclid::default::Size2D as UntypedSize2D;
    use gleam::gl::{self, Gl};
    use image::RgbaImage;
    use surfman::{Connection, Surface, SurfaceTexture};
    use webrender_api::units::DeviceIntRect;

    use super::{SwglTarget, off_reason, swgl_selected};
    use crate::rendering_context::{Error, RenderingContext};

    fn say(line: &str) {
        // stderr, not log: an embedder with no logger (partii-tauri-runtime, exported games) still says it.
        eprintln!("partii-swgl: {line}");
    }

    /// Partii: picks WebRender's GL for `system`, the embedder's rendering context (see the module docs).
    /// Returns the context WebRender should use and, when that is SWGL, the SWGL context (for WebRender's
    /// software compositor). Logs `partii-swgl: on (...)`, `partii-swgl: off (...)` or
    /// `partii-swgl: fallback <reason>`.
    pub fn select_for_webrender(
        system: Rc<dyn RenderingContext>,
    ) -> (Rc<dyn RenderingContext>, Option<swgl::Context>) {
        use servo_base::frame_trace::{Phase, span};
        let _span = span(Phase::BootSwglSelect);
        let env = std::env::var("PARTII_SWGL").ok();
        let renderer = {
            let _span = span(Phase::BootSwglRenderer);
            let _ = system.make_current();
            system.gleam_gl_api().get_string(gl::RENDERER)
        };
        if !swgl_selected(&renderer, env.as_deref()) {
            say(&format!("off ({})", off_reason(&renderer, env.as_deref())));
            return (system, None);
        }
        match SwglRenderingContext::new(system.clone()) {
            Ok(context) => {
                let swgl = context.context;
                let target = context.target_name();
                say(&format!(
                    "on ({target}, {}x{}; system GL {renderer})",
                    context.size.get().width,
                    context.size.get().height
                ));
                let context: Rc<dyn RenderingContext> = Rc::new(context);
                // The embedder presents, reads and resizes its own context: those calls now reach SWGL.
                system.set_swgl_redirect(Some(Rc::downgrade(&context)));
                (context, Some(swgl))
            },
            Err(reason) => {
                say(&format!("fallback {reason}"));
                let _span = span(Phase::BootSwglTeardown);
                let _ = system.make_current();
                (system, None)
            },
        }
    }

    fn force_fail(what: &str) -> bool {
        std::env::var("PARTII_SWGL_FORCE_FAIL").is_ok_and(|v| v.trim() == what)
    }

    /// A [`RenderingContext`] whose GL is SWGL. See the module docs.
    pub struct SwglRenderingContext {
        /// The embedder's system-GL context: WebGL's surfman connection and the source of its frames.
        system: Rc<dyn RenderingContext>,
        context: swgl::Context,
        gleam_gl: Rc<dyn Gl>,
        size: Cell<PhysicalSize<u32>>,
        present: RefCell<Present>,
        /// Readback buffers backing SWGL textures made from system-GL textures (WebGL frames), by SWGL texture.
        imported: RefCell<rustc_hash::FxHashMap<u32, Vec<u8>>>,
        /// Spare readback buffers, reused by the next import of the same size.
        spare: RefCell<Vec<Vec<u8>>>,
        present_failed: Cell<bool>,
    }

    enum Present {
        Offscreen,
        X11(x11::X11Present),
        Wayland(wayland::WaylandPresent),
    }

    impl SwglRenderingContext {
        /// SWGL for `system`'s target, with one probe present (gate condition (b): a failure here falls back).
        pub fn new(system: Rc<dyn RenderingContext>) -> Result<Self, String> {
            if force_fail("init") {
                return Err("init (PARTII_SWGL_FORCE_FAIL=init)".into());
            }
            let size = system.size();
            if size.width == 0 || size.height == 0 {
                return Err(format!("init: size {}x{}", size.width, size.height));
            }
            use servo_base::frame_trace::{Phase, span};
            let present_span = span(Phase::BootSwglPresentSetup);
            let present = match system.swgl_target() {
                SwglTarget::Unsupported => return Err("init: this rendering context has no SWGL target".into()),
                SwglTarget::Offscreen => Present::Offscreen,
                SwglTarget::X11 { window } => Present::X11(x11::X11Present::new(window, size)?),
                SwglTarget::Wayland { display, surface } => {
                    Present::Wayland(wayland::WaylandPresent::new(display, surface, size)?)
                },
            };
            drop(present_span);
            let context_span = span(Phase::BootSwglContext);
            let context = swgl::Context::create();
            context.make_current();
            let this = SwglRenderingContext {
                system,
                context,
                gleam_gl: Rc::new(context),
                size: Cell::new(size),
                present: RefCell::new(present),
                imported: Default::default(),
                spare: Default::default(),
                present_failed: Cell::new(false),
            };
            this.init_framebuffer();
            drop(context_span);
            let probe = {
                let _span = span(Phase::BootSwglProbe);
                if force_fail("present") {
                    Err("present (PARTII_SWGL_FORCE_FAIL=present)".into())
                } else {
                    this.present.borrow_mut().probe().map_err(|e| format!("present: {e}"))
                }
            };
            if let Err(e) = probe {
                // The failed context's teardown, timed (fallback cost; the caller's span covers the rest).
                let _span = span(Phase::BootSwglTeardown);
                drop(this);
                return Err(e);
            }
            Ok(this)
        }

        fn target_name(&self) -> &'static str {
            match &*self.present.borrow() {
                Present::Offscreen => "offscreen",
                Present::X11(x) if x.uses_shm() => "X11 XShmPutImage",
                Present::X11(_) => "X11 XPutImage",
                Present::Wayland(_) => "Wayland wl_shm",
            }
        }

        /// Points SWGL's default framebuffer at the present target's buffer (X11: the shared image itself, so
        /// SWGL renders straight into what the server reads), or at SWGL's own buffer.
        fn init_framebuffer(&self) {
            let size = self.size.get();
            let (w, h) = (size.width as i32, size.height as i32);
            self.context.make_current();
            match &*self.present.borrow() {
                Present::X11(x) => {
                    self.context
                        .init_default_framebuffer(0, 0, w, h, w * 4, x.buffer() as *mut c_void)
                },
                _ => self
                    .context
                    .init_default_framebuffer(0, 0, w, h, 0, std::ptr::null_mut()),
            }
        }

        /// SWGL's colour buffer: (pixels BGRA, top row first; width, height, stride in bytes).
        fn color_buffer(&self) -> (*const u8, i32, i32, i32) {
            let (data, w, h, stride) = self.context.get_color_buffer(0, true);
            (data as *const u8, w, h, stride)
        }

        fn take_buffer(&self, len: usize) -> Vec<u8> {
            let mut spare = self.spare.borrow_mut();
            match spare.iter().position(|b| b.len() == len) {
                Some(i) => spare.swap_remove(i),
                None => vec![0; len],
            }
        }
    }

    impl Drop for SwglRenderingContext {
        fn drop(&mut self) {
            self.context.make_current();
            let textures: Vec<u32> = self.imported.borrow().keys().copied().collect();
            if !textures.is_empty() {
                self.context.delete_textures(&textures);
            }
            self.context.destroy();
        }
    }

    impl RenderingContext for SwglRenderingContext {
        fn prepare_for_rendering(&self) {
            self.context.bind_framebuffer(gl::FRAMEBUFFER, 0);
        }

        fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
            // `source_rectangle` is in GL's bottom-left origin (as the system contexts read it); SWGL's buffer
            // is top row first (WebRender's software compositor writes it top-left), like the image.
            let (data, w, h, stride) = self.color_buffer();
            if data.is_null() {
                return None;
            }
            let r = source_rectangle;
            if r.min.x < 0 || r.min.y < 0 || r.max.x > w || r.max.y > h || r.is_empty() {
                return None;
            }
            let (rw, rh) = (r.width() as usize, r.height() as usize);
            let top = (h - r.max.y) as usize;
            let mut pixels = vec![0u8; rw * rh * 4];
            #[allow(unsafe_code)]
            let buffer = unsafe { std::slice::from_raw_parts(data, stride as usize * h as usize) };
            for y in 0..rh {
                let src = &buffer[(top + y) * stride as usize + r.min.x as usize * 4..][..rw * 4];
                let dst = &mut pixels[y * rw * 4..][..rw * 4];
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
                }
            }
            RgbaImage::from_raw(rw as u32, rh as u32, pixels)
        }

        fn size(&self) -> PhysicalSize<u32> {
            self.size.get()
        }

        fn resize(&self, size: PhysicalSize<u32>) {
            if size.width == 0 || size.height == 0 || size == self.size.get() {
                return;
            }
            // Set first: the system context forwards its resize back here (set_swgl_redirect), which then
            // returns at once.
            self.size.set(size);
            self.system.resize(size);
            if let Err(error) = self.present.borrow_mut().resize(size) {
                say(&format!("resize to {}x{} failed: {error}", size.width, size.height));
            }
            self.init_framebuffer();
        }

        fn present(&self) {
            let span = servo_base::frame_trace::span(servo_base::frame_trace::Phase::PresentSwap);
            self.context.finish();
            let (data, w, h, stride) = self.color_buffer();
            if let Err(error) = self.present.borrow_mut().present(data, w, h, stride) {
                if !self.present_failed.replace(true) {
                    say(&format!("present failed: {error}"));
                }
            }
            drop(span);
            servo_base::frame_trace::mark(servo_base::frame_trace::Phase::Present, 0);
        }

        fn make_current(&self) -> Result<(), Error> {
            self.context.make_current();
            Ok(())
        }

        fn gleam_gl_api(&self) -> Rc<dyn Gl> {
            self.gleam_gl.clone()
        }

        /// Unsupported with SWGL: SWGL has no glow binding. This returns the system GL context's glow API, and
        /// nothing drawn through it is presented. Only servoshell's egui uses glow; the Partii runtime does not.
        fn glow_gl_api(&self) -> Arc<glow::Context> {
            self.system.glow_gl_api()
        }

        /// A system-GL surface (a WebGL frame) as an SWGL texture: the system GL reads the frame back (BGRA),
        /// and the SWGL texture points at that buffer (no copy into SWGL).
        fn create_texture(&self, surface: Surface) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
            let (surface_texture, system_texture, size) = self.system.create_texture(surface)?;
            let (w, h) = (size.width.max(1), size.height.max(1));
            let mut buffer = self.take_buffer(w as usize * h as usize * 4);
            let _ = self.system.make_current();
            let system_gl = self.system.gleam_gl_api();
            let framebuffer = system_gl.gen_framebuffers(1)[0];
            system_gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer);
            system_gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                system_texture,
                0,
            );
            if system_gl.get_type() == gl::GlType::Gl {
                system_gl.read_pixels_into_buffer(0, 0, w, h, gl::BGRA, gl::UNSIGNED_BYTE, &mut buffer);
            } else {
                system_gl.read_pixels_into_buffer(0, 0, w, h, gl::RGBA, gl::UNSIGNED_BYTE, &mut buffer);
                buffer.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
            }
            system_gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
            system_gl.delete_framebuffers(&[framebuffer]);
            self.context.make_current();
            let texture = self.context.gen_textures(1)[0];
            self.context.set_texture_buffer(
                texture,
                gl::RGBA8,
                w,
                h,
                w * 4,
                buffer.as_mut_ptr() as *mut c_void,
                w,
                h,
            );
            self.imported.borrow_mut().insert(texture, buffer);
            Some((surface_texture, texture, size))
        }

        fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
            self.system.destroy_texture(surface_texture)
        }

        fn release_texture(&self, surface_texture: SurfaceTexture, texture: u32) -> Option<Surface> {
            if let Some(buffer) = self.imported.borrow_mut().remove(&texture) {
                self.context.make_current();
                self.context.delete_textures(&[texture]);
                let mut spare = self.spare.borrow_mut();
                spare.push(buffer);
                if spare.len() > 4 {
                    spare.remove(0);
                }
            }
            self.system.destroy_texture(surface_texture)
        }

        fn connection(&self) -> Option<Connection> {
            self.system.connection()
        }

        fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
            self.system.refresh_driver()
        }
    }

    impl Present {
        fn probe(&mut self) -> Result<(), String> {
            match self {
                Present::Offscreen => Ok(()),
                Present::X11(x) => x.probe(),
                Present::Wayland(w) => w.probe(),
            }
        }

        fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), String> {
            match self {
                Present::Offscreen => Ok(()),
                Present::X11(x) => x.resize(size),
                Present::Wayland(w) => w.resize(size),
            }
        }

        fn present(&mut self, data: *const u8, w: i32, h: i32, stride: i32) -> Result<(), String> {
            match self {
                Present::Offscreen => Ok(()),
                // SWGL rendered straight into the shared image.
                Present::X11(x) => x.present(),
                Present::Wayland(wl) => wl.present(data, w, h, stride),
            }
        }
    }

    #[allow(unsafe_code)]
    mod x11 {
        use std::os::raw::{c_char, c_int, c_uint, c_ulong};
        use std::ptr;
        use std::sync::atomic::{AtomicBool, Ordering};

        use dpi::PhysicalSize;
        use x11_dl::xlib::{self, Display, XErrorEvent, XImage, Xlib};
        use x11_dl::xshm::{XShmSegmentInfo, Xext};

        static X_ERROR: AtomicBool = AtomicBool::new(false);

        unsafe extern "C" fn note_error(_: *mut Display, _: *mut XErrorEvent) -> c_int {
            X_ERROR.store(true, Ordering::SeqCst);
            0
        }

        /// SWGL's frames to an X11 window: an image in MIT-SHM shared memory (`XShmPutImage`), else in process
        /// memory (`XPutImage`). SWGL renders into the image's pixels directly.
        pub(super) struct X11Present {
            xlib: Xlib,
            xext: Option<Xext>,
            display: *mut Display,
            window: c_ulong,
            gc: xlib::GC,
            visual: *mut xlib::Visual,
            depth: c_uint,
            image: *mut XImage,
            shm: Option<Box<XShmSegmentInfo>>,
            /// The pixels of a non-shared image (owned here; the XImage only points at them).
            plain: Vec<u8>,
            size: PhysicalSize<u32>,
        }

        impl X11Present {
            pub(super) fn new(window: u64, size: PhysicalSize<u32>) -> Result<Self, String> {
                let xlib = Xlib::open().map_err(|e| format!("init: libX11: {e}"))?;
                let display = unsafe { (xlib.XOpenDisplay)(ptr::null()) };
                if display.is_null() {
                    return Err("init: XOpenDisplay failed".into());
                }
                let screen = unsafe { (xlib.XDefaultScreen)(display) };
                let visual = unsafe { (xlib.XDefaultVisual)(display, screen) };
                let depth = unsafe { (xlib.XDefaultDepth)(display, screen) } as c_uint;
                // SWGL's pixels are BGRA bytes (0xAARRGGBB words): the window's visual must be 24/32-bit TrueColor
                // with red in bits 16-23.
                let masks = unsafe { ((*visual).red_mask, (*visual).green_mask, (*visual).blue_mask) };
                if !(depth == 24 || depth == 32) || masks != (0xff0000, 0xff00, 0xff) {
                    unsafe { (xlib.XCloseDisplay)(display) };
                    return Err(format!("init: X visual depth {depth}, masks {masks:x?} (needs 24-bit xRGB)"));
                }
                let gc = unsafe { (xlib.XCreateGC)(display, window as c_ulong, 0, ptr::null_mut()) };
                let xext = if std::env::var("PARTII_SWGL_X11_PLAIN").is_ok_and(|v| v == "1") {
                    None
                } else {
                    Xext::open().ok().filter(|xext| unsafe { (xext.XShmQueryExtension)(display) } != 0)
                };
                let mut this = X11Present {
                    xlib,
                    xext,
                    display,
                    window: window as c_ulong,
                    gc,
                    visual,
                    depth,
                    image: ptr::null_mut(),
                    shm: None,
                    plain: Vec::new(),
                    size,
                };
                this.make_image(size)?;
                Ok(this)
            }

            pub(super) fn uses_shm(&self) -> bool {
                self.shm.is_some()
            }

            pub(super) fn buffer(&self) -> *mut u8 {
                if self.image.is_null() {
                    ptr::null_mut()
                } else {
                    unsafe { (*self.image).data as *mut u8 }
                }
            }

            fn make_image(&mut self, size: PhysicalSize<u32>) -> Result<(), String> {
                self.free_image();
                let (w, h) = (size.width, size.height);
                let bytes = w as usize * h as usize * 4;
                if self.xext.is_some() {
                    match self.make_shm_image(w, h, bytes) {
                        Ok(()) => {
                            self.size = size;
                            return Ok(());
                        },
                        Err(error) => {
                            // A display that can't share memory with us (e.g. a remote one): plain images.
                            eprintln!("partii-swgl: MIT-SHM unavailable ({error}); XPutImage");
                            self.xext = None;
                        },
                    }
                }
                self.plain = vec![0u8; bytes];
                let image = unsafe {
                    (self.xlib.XCreateImage)(
                        self.display,
                        self.visual,
                        self.depth,
                        xlib::ZPixmap,
                        0,
                        self.plain.as_mut_ptr() as *mut c_char,
                        w,
                        h,
                        32,
                        (w * 4) as c_int,
                    )
                };
                if image.is_null() {
                    return Err("XCreateImage failed".into());
                }
                self.image = image;
                self.size = size;
                Ok(())
            }

            fn make_shm_image(&mut self, w: u32, h: u32, bytes: usize) -> Result<(), String> {
                let xext = self.xext.as_ref().unwrap();
                let mut info = Box::new(XShmSegmentInfo {
                    shmseg: 0,
                    shmid: -1,
                    shmaddr: ptr::null_mut(),
                    readOnly: 0,
                });
                let image = unsafe {
                    (xext.XShmCreateImage)(
                        self.display,
                        self.visual,
                        self.depth,
                        xlib::ZPixmap,
                        ptr::null_mut(),
                        &mut *info,
                        w,
                        h,
                    )
                };
                if image.is_null() {
                    return Err("XShmCreateImage failed".into());
                }
                let free_image = |image: *mut XImage| unsafe {
                    (*image).data = ptr::null_mut();
                    if let Some(destroy) = (*image).funcs.destroy_image {
                        destroy(image);
                    }
                };
                let stride = unsafe { (*image).bytes_per_line } as usize;
                if stride != w as usize * 4 {
                    free_image(image);
                    return Err(format!("shared image stride {stride} for width {w}"));
                }
                let id = unsafe { libc::shmget(libc::IPC_PRIVATE, bytes, libc::IPC_CREAT | 0o600) };
                if id < 0 {
                    free_image(image);
                    return Err("shmget failed".into());
                }
                let addr = unsafe { libc::shmat(id, ptr::null(), 0) };
                if addr as isize == -1 {
                    unsafe { libc::shmctl(id, libc::IPC_RMID, ptr::null_mut()) };
                    free_image(image);
                    return Err("shmat failed".into());
                }
                info.shmid = id;
                info.shmaddr = addr as *mut c_char;
                unsafe { (*image).data = addr as *mut c_char };
                // XShmAttach fails asynchronously (BadAccess) on a display that can't map our segment: catch it.
                X_ERROR.store(false, Ordering::SeqCst);
                let attached = unsafe {
                    let previous = (self.xlib.XSetErrorHandler)(Some(note_error));
                    let ok = (xext.XShmAttach)(self.display, &mut *info);
                    (self.xlib.XSync)(self.display, xlib::False);
                    (self.xlib.XSetErrorHandler)(previous);
                    ok != 0 && !X_ERROR.load(Ordering::SeqCst)
                };
                // The segment goes away with the last detach (ours and the server's).
                unsafe { libc::shmctl(id, libc::IPC_RMID, ptr::null_mut()) };
                if !attached {
                    unsafe { libc::shmdt(addr) };
                    free_image(image);
                    return Err("XShmAttach failed".into());
                }
                self.image = image;
                self.shm = Some(info);
                Ok(())
            }

            fn free_image(&mut self) {
                if self.image.is_null() {
                    return;
                }
                unsafe {
                    if let (Some(xext), Some(info)) = (self.xext.as_ref(), self.shm.as_mut()) {
                        (xext.XShmDetach)(self.display, &mut **info);
                        (self.xlib.XSync)(self.display, xlib::False);
                        libc::shmdt(info.shmaddr as *const libc::c_void);
                    }
                    // The pixels are ours (shared segment or `plain`): XDestroyImage must not free them.
                    (*self.image).data = ptr::null_mut();
                    if let Some(destroy) = (*self.image).funcs.destroy_image {
                        destroy(self.image);
                    }
                }
                self.image = ptr::null_mut();
                self.shm = None;
            }

            fn put(&self, w: u32, h: u32) -> Result<(), String> {
                if self.image.is_null() {
                    return Err("no X image (a resize failed)".into());
                }
                X_ERROR.store(false, Ordering::SeqCst);
                unsafe {
                    let previous = (self.xlib.XSetErrorHandler)(Some(note_error));
                    match (self.xext.as_ref(), self.shm.is_some()) {
                        (Some(xext), true) => {
                            (xext.XShmPutImage)(
                                self.display,
                                self.window,
                                self.gc,
                                self.image,
                                0,
                                0,
                                0,
                                0,
                                w,
                                h,
                                xlib::False,
                            );
                        },
                        _ => {
                            (self.xlib.XPutImage)(
                                self.display,
                                self.window,
                                self.gc,
                                self.image,
                                0,
                                0,
                                0,
                                0,
                                w,
                                h,
                            );
                        },
                    }
                    // The server has read the image before SWGL draws the next frame into it.
                    (self.xlib.XSync)(self.display, xlib::False);
                    (self.xlib.XSetErrorHandler)(previous);
                }
                if X_ERROR.load(Ordering::SeqCst) {
                    return Err("X error on put image".into());
                }
                Ok(())
            }

            /// One pixel through the real path (the window shows it until the first frame).
            pub(super) fn probe(&mut self) -> Result<(), String> {
                self.put(1, 1)
            }

            pub(super) fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), String> {
                self.make_image(size)
            }

            pub(super) fn present(&mut self) -> Result<(), String> {
                self.put(self.size.width, self.size.height)
            }
        }

        impl Drop for X11Present {
            fn drop(&mut self) {
                self.free_image();
                unsafe {
                    (self.xlib.XFreeGC)(self.display, self.gc);
                    (self.xlib.XCloseDisplay)(self.display);
                }
            }
        }
    }

    #[allow(unsafe_code)]
    mod wayland {
        use std::fs::File;
        use std::os::fd::{AsFd, FromRawFd};
        use std::ptr::NonNull;

        use dpi::PhysicalSize;
        use memmap2::MmapMut;
        use wayland_client::backend::{Backend, ObjectId};
        use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface};
        use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

        #[derive(Default)]
        struct State {
            shm: Option<wl_shm::WlShm>,
            released: [bool; 2],
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for State {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global { name, interface, .. } = event &&
                    interface == "wl_shm" &&
                    state.shm.is_none()
                {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
            }
        }

        impl Dispatch<wl_shm::WlShm, ()> for State {
            fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }

        impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
            fn event(
                _: &mut Self,
                _: &wl_shm_pool::WlShmPool,
                _: wl_shm_pool::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<wl_buffer::WlBuffer, usize> for State {
            fn event(
                state: &mut Self,
                _: &wl_buffer::WlBuffer,
                event: wl_buffer::Event,
                index: &usize,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_buffer::Event::Release = event {
                    state.released[*index] = true;
                }
            }
        }

        struct Buffers {
            pool: wl_shm_pool::WlShmPool,
            buffers: [wl_buffer::WlBuffer; 2],
            map: MmapMut,
            size: PhysicalSize<u32>,
        }

        impl Drop for Buffers {
            fn drop(&mut self) {
                for buffer in &self.buffers {
                    buffer.destroy();
                }
                self.pool.destroy();
            }
        }

        /// SWGL's frames to a Wayland surface: two `wl_shm` buffers, each frame copied into a released one.
        pub(super) struct WaylandPresent {
            connection: Connection,
            queue: EventQueue<State>,
            state: State,
            surface: wl_surface::WlSurface,
            buffers: Option<Buffers>,
        }

        impl WaylandPresent {
            pub(super) fn new(
                display: NonNull<std::ffi::c_void>,
                surface: NonNull<std::ffi::c_void>,
                size: PhysicalSize<u32>,
            ) -> Result<Self, String> {
                let backend = unsafe { Backend::from_foreign_display(display.as_ptr() as *mut _) };
                let connection = Connection::from_backend(backend);
                let mut queue = connection.new_event_queue::<State>();
                let qh = queue.handle();
                let surface_id = unsafe {
                    ObjectId::from_ptr(wl_surface::WlSurface::interface(), surface.as_ptr() as *mut _)
                }
                .map_err(|_| "init: invalid wl_surface".to_string())?;
                let surface = wl_surface::WlSurface::from_id(&connection, surface_id)
                    .map_err(|_| "init: invalid wl_surface".to_string())?;
                let _registry = connection.display().get_registry(&qh, ());
                let mut state = State::default();
                queue.roundtrip(&mut state).map_err(|e| format!("init: wayland roundtrip: {e}"))?;
                if state.shm.is_none() {
                    return Err("init: no wl_shm".into());
                }
                let mut this = WaylandPresent { connection, queue, state, surface, buffers: None };
                this.resize(size)?;
                Ok(this)
            }

            pub(super) fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), String> {
                self.buffers = None;
                let stride = size.width as i32 * 4;
                let one = stride as usize * size.height as usize;
                let fd = unsafe { libc::memfd_create(c"partii-swgl".as_ptr(), libc::MFD_CLOEXEC) };
                if fd < 0 {
                    return Err("memfd_create failed".into());
                }
                let file = unsafe { File::from_raw_fd(fd) };
                file.set_len((one * 2) as u64).map_err(|e| format!("shm size: {e}"))?;
                let map = unsafe { MmapMut::map_mut(&file) }.map_err(|e| format!("shm map: {e}"))?;
                let qh = self.queue.handle();
                let shm = self.state.shm.as_ref().unwrap();
                let pool = shm.create_pool(file.as_fd(), (one * 2) as i32, &qh, ());
                let buffer = |index: usize| {
                    pool.create_buffer(
                        (one * index) as i32,
                        size.width as i32,
                        size.height as i32,
                        stride,
                        wl_shm::Format::Xrgb8888,
                        &qh,
                        index,
                    )
                };
                let buffers = [buffer(0), buffer(1)];
                self.state.released = [true, true];
                self.buffers = Some(Buffers { pool, buffers, map, size });
                self.connection.flush().map_err(|e| format!("wayland flush: {e}"))?;
                Ok(())
            }

            pub(super) fn probe(&mut self) -> Result<(), String> {
                // The shm pool and buffers exist and the connection works; the first frame is the first commit.
                self.queue
                    .dispatch_pending(&mut self.state)
                    .map(|_| ())
                    .map_err(|e| format!("wayland dispatch: {e}"))
            }

            pub(super) fn present(&mut self, data: *const u8, w: i32, h: i32, stride: i32) -> Result<(), String> {
                let Some(buffers) = self.buffers.as_mut() else {
                    return Err("no wl_shm buffers".into());
                };
                if data.is_null() || w as u32 != buffers.size.width || h as u32 != buffers.size.height {
                    return Err("SWGL buffer and wl_shm buffers differ in size".into());
                }
                self.queue
                    .dispatch_pending(&mut self.state)
                    .map_err(|e| format!("wayland dispatch: {e}"))?;
                let mut waits = 0;
                let index = loop {
                    if let Some(i) = self.state.released.iter().position(|r| *r) {
                        break i;
                    }
                    // Both buffers are still on screen: wait for the compositor to release one.
                    waits += 1;
                    if waits > 50 {
                        return Err("no wl_buffer released".into());
                    }
                    self.queue
                        .blocking_dispatch(&mut self.state)
                        .map_err(|e| format!("wayland dispatch: {e}"))?;
                };
                let one = w as usize * h as usize * 4;
                let source = unsafe { std::slice::from_raw_parts(data, stride as usize * h as usize) };
                let target = &mut buffers.map[one * index..one * (index + 1)];
                if stride == w * 4 {
                    target.copy_from_slice(&source[..one]);
                } else {
                    for y in 0..h as usize {
                        target[y * w as usize * 4..(y + 1) * w as usize * 4]
                            .copy_from_slice(&source[y * stride as usize..][..w as usize * 4]);
                    }
                }
                self.state.released[index] = false;
                self.surface.attach(Some(&buffers.buffers[index]), 0, 0);
                self.surface.damage_buffer(0, 0, w, h);
                self.surface.commit();
                self.connection.flush().map_err(|e| format!("wayland flush: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GL_RENDERER strings of our real-GPU lanes and common GPUs: never SWGL, whatever the default.
    const HARDWARE: &[&str] = &[
        "Apple M1",
        "Apple M2 Pro",
        "Apple M3 Max",
        "Apple M4",
        "Apple M5",
        "ANGLE (Apple, ANGLE Metal Renderer: Apple M5, Unspecified Version)",
        "ANGLE (Apple, Apple M2 Pro, OpenGL 4.1)",
        "NVIDIA GeForce RTX 4090/PCIe/SSE2",
        "NVIDIA GeForce RTX 3060 Laptop GPU/PCIe/SSE2",
        "Tesla T4/PCIe/SSE2",
        "NVIDIA RTX A4000/PCIe/SSE2",
        "ANGLE (NVIDIA, NVIDIA GeForce GTX 1080 Direct3D11 vs_5_0 ps_5_0, D3D11)",
        "AMD Radeon RX 7900 XTX (radeonsi, navi31, LLVM 17.0.6, DRM 3.57, 6.8.0-49-generic)",
        "AMD Radeon Graphics (radeonsi, renoir, LLVM 15.0.7, DRM 3.54, 6.5.0)",
        "AMD Radeon Pro 5500M OpenGL Engine",
        "Mesa Intel(R) UHD Graphics 620 (KBL GT2)",
        "Mesa Intel(R) Arc(tm) A770 Graphics (DG2)",
        "Intel(R) Iris(TM) Plus Graphics OpenGL Engine",
        "Mali-G78",
        "Mali-G710 MC10",
        "Adreno (TM) 740",
        "Adreno (TM) 650",
        "virgl (Intel(R) UHD Graphics 630)",
        "Software WebRender",
    ];

    const SOFTWARE: &[&str] = &[
        "llvmpipe (LLVM 20.1.2, 256 bits)",
        "llvmpipe (LLVM 15.0.7, 128 bits)",
        "softpipe",
        "Mesa DRI swrast",
        "Gallium 0.4 on llvmpipe (LLVM 3.4, 256 bits)",
    ];

    #[test]
    fn real_gpus_never_take_swgl() {
        for renderer in HARDWARE {
            for default_on in [false, true] {
                assert!(!swgl_selected_with_default(renderer, None, default_on), "{renderer}");
                assert!(!swgl_selected_with_default(renderer, Some(""), default_on), "{renderer}");
                assert!(!swgl_selected_with_default(renderer, Some("0"), default_on), "{renderer}");
            }
            assert!(!swgl_selected(renderer, None), "{renderer}");
            assert_eq!(off_reason(renderer, None), "hardware", "{renderer}");
        }
    }

    #[test]
    fn software_gls_take_swgl_only_by_default_rule_or_flag() {
        for renderer in SOFTWARE {
            assert!(is_software_renderer(renderer), "{renderer}");
            assert!(swgl_selected_with_default(renderer, None, true), "{renderer}");
            assert!(!swgl_selected_with_default(renderer, None, false), "{renderer}");
            assert!(!swgl_selected_with_default(renderer, Some("0"), true), "{renderer}");
            assert!(swgl_selected_with_default(renderer, Some("1"), false), "{renderer}");
            assert_eq!(swgl_selected(renderer, None), SWGL_DEFAULT_ON_SOFTWARE_GL, "{renderer}");
            assert_eq!(off_reason(renderer, Some("0")), "PARTII_SWGL=0");
        }
    }

    #[test]
    fn the_flag_forces_either_way() {
        assert!(swgl_selected("NVIDIA GeForce RTX 4090/PCIe/SSE2", Some("1")));
        assert!(swgl_selected("NVIDIA GeForce RTX 4090/PCIe/SSE2", Some(" 1 ")));
        assert!(!swgl_selected("llvmpipe (LLVM 20.1.2, 256 bits)", Some("0")));
    }
}

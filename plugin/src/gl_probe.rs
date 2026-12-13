//! Checks what OpenGL the display offers before the plugin window opens.
//!
//! The window library panics when OpenGL can't give it the framebuffer it
//! asks for, and a panic in a plugin takes the whole DAW down. On Linux some
//! displays (remote desktops, virtual machines, headless X servers) have no
//! sRGB-capable framebuffer, or no OpenGL at all. So we ask first, the same
//! way the window library will: sRGB if offered, plain if not, and no custom
//! window at all if nothing works (the DAW then shows its own parameter panel).
//! macOS and Windows always provide what the window needs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlSupport {
    Srgb,
    /// Works, but without an sRGB framebuffer: colours are drawn slightly lighter.
    NoSrgb,
    /// No usable OpenGL: don't open a custom window.
    Unavailable,
}

#[cfg(not(target_os = "linux"))]
pub fn probe() -> GlSupport {
    GlSupport::Srgb
}

#[cfg(target_os = "linux")]
pub fn probe() -> GlSupport {
    use std::os::raw::c_int;
    use x11::{glx, xlib};

    const GLX_FRAMEBUFFER_SRGB_CAPABLE_ARB: c_int = 0x20B2;

    unsafe extern "C" fn ignore_x_errors(_: *mut xlib::Display, _: *mut xlib::XErrorEvent) -> c_int {
        0
    }

    // The same attributes baseview passes (see its src/gl/x11.rs), so our answer matches its.
    unsafe fn has_config(display: *mut xlib::Display, srgb: bool) -> bool {
        let screen = xlib::XDefaultScreen(display);
        #[rustfmt::skip]
        let attribs = [
            glx::GLX_X_RENDERABLE, 1,
            glx::GLX_X_VISUAL_TYPE, glx::GLX_TRUE_COLOR,
            glx::GLX_DRAWABLE_TYPE, glx::GLX_WINDOW_BIT,
            glx::GLX_RENDER_TYPE, glx::GLX_RGBA_BIT,
            glx::GLX_RED_SIZE, 8,
            glx::GLX_GREEN_SIZE, 8,
            glx::GLX_BLUE_SIZE, 8,
            glx::GLX_ALPHA_SIZE, 8,
            glx::GLX_DEPTH_SIZE, 24,
            glx::GLX_STENCIL_SIZE, 8,
            glx::GLX_DOUBLEBUFFER, 1,
            glx::GLX_SAMPLE_BUFFERS, 0,
            glx::GLX_SAMPLES, 0,
            GLX_FRAMEBUFFER_SRGB_CAPABLE_ARB, srgb as c_int,
            0,
        ];
        let mut n = 0;
        let configs = glx::glXChooseFBConfig(display, screen, attribs.as_ptr(), &mut n);
        if configs.is_null() {
            return false;
        }
        let mut ok = false;
        if n > 0 {
            let visual = glx::glXGetVisualFromFBConfig(display, *configs);
            if !visual.is_null() {
                ok = true;
                xlib::XFree(visual as *mut _);
            }
        }
        xlib::XFree(configs as *mut _);
        ok
    }

    unsafe {
        let display = xlib::XOpenDisplay(std::ptr::null());
        if display.is_null() {
            return GlSupport::Unavailable;
        }
        // Xlib's default error handler exits the process; never let a probe do that to a DAW.
        let previous = xlib::XSetErrorHandler(Some(ignore_x_errors));
        let (mut error_base, mut event_base) = (0, 0);
        let result = if glx::glXQueryExtension(display, &mut error_base, &mut event_base) == 0 {
            GlSupport::Unavailable
        } else if has_config(display, true) {
            GlSupport::Srgb
        } else if has_config(display, false) {
            GlSupport::NoSrgb
        } else {
            GlSupport::Unavailable
        };
        xlib::XSync(display, 0);
        xlib::XSetErrorHandler(previous);
        xlib::XCloseDisplay(display);
        result
    }
}

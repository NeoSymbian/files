// SPDX-License-Identifier: GPL-3.0-only
//! DP5 (protocol 1.27): with `video-see-through` the video view is see-through (premultiplied ARGB 0) but for the
//! controls, in portrait and turned (landscape), as neoapp's pixel writer draws it, after Slint's opaque picture of the
//! CPU path (redrawn in place: the buffer reused).
use files_ui::FilesApp;
use files_ui::video::{VideoPlayer, show_video};
use slint::ComponentHandle;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RenderingRotation, RepaintBufferType,
    TargetPixel,
};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;

struct Host(Rc<MinimalSoftwareWindow>);

impl Platform for Host {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> core::time::Duration {
        core::time::Duration::ZERO
    }
}

/// neoapp's `Xrgb8888`: premultiplied ARGB, the background see-through
#[derive(Clone, Copy)]
struct Argb(u32);

impl TargetPixel for Argb {
    fn blend(&mut self, c: PremultipliedRgbaColor) {
        let inv = 255 - c.alpha as u32;
        let ch = |shift: u32, src: u8| ((self.0 >> shift & 0xFF) * inv / 255 + src as u32).min(255);
        self.0 = ch(24, c.alpha) << 24 | ch(16, c.red) << 16 | ch(8, c.green) << 8 | ch(0, c.blue);
    }
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self(0xFF00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32)
    }
    fn background() -> Self {
        Self(0)
    }
}

#[test]
fn see_through_portrait_and_turned() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Host(window.clone()))).unwrap();
    let ui = FilesApp::new().unwrap();
    ui.global::<files_ui::Theme>().set_dp(3.0);
    ui.set_view("video".into());
    ui.set_video_see_through(true);
    ui.show().unwrap();
    for (w, h, rot) in [
        (1080u32, 2160u32, RenderingRotation::NoRotation),
        (2160, 1080, RenderingRotation::Rotate90),
    ] {
        window.set_size(slint::PhysicalSize::new(w, h));
        let mut v = VideoPlayer::new((1280, 720), 20_000_000);
        v.layout(ui.get_video_view_w() as u32, ui.get_video_view_h() as u32);
        v.touched(0);
        // paused on the CPU path: Slint's picture, opaque
        ui.set_video_see_through(false);
        let (_, _, pw, ph) = v.place();
        let mut b = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(pw / 2, ph / 2);
        b.make_mut_slice().fill(slint::Rgb8Pixel {
            r: 200,
            g: 10,
            b: 10,
        });
        ui.set_video_frame(slint::Image::from_rgb8(b));
        show_video(&ui, &v, 8_000_000, 20_000_000, false);
        let mut px = vec![Argb(0xFFFF_FFFF); 1080 * 2160];
        let draw = |px: &mut Vec<Argb>| {
            slint::platform::update_timers_and_animations();
            window.draw_if_needed(|r| {
                r.set_rendering_rotation(rot);
                r.render(px, 1080);
            });
        };
        window.request_redraw();
        draw(&mut px);
        // playing on the plane: see-through, Slint's picture gone, the controls stay
        ui.set_video_see_through(true);
        ui.set_video_frame(slint::Image::default());
        show_video(&ui, &v, 8_100_000, 20_000_000, true);
        draw(&mut px);
        show_video(&ui, &v, 9_100_000, 20_000_000, true);
        draw(&mut px);
        // a point of the picture clear of the controls (the surface is portrait: turned, x is the window's height)
        let (sx, sy) = if rot == RenderingRotation::NoRotation {
            (270, 1080 - 400)
        } else {
            (700, 540)
        };
        let p = px[sy * 1080 + sx].0;
        assert_eq!(p, 0, "{w}x{h}: pixel at ({sx},{sy}) is {p:08x}");
    }
}

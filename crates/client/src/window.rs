//! Window: presents the newest decoded picture and forwards input.

use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;

use lindesk_proto::InputEvent;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{CursorIcon, Fullscreen, Window, WindowId};

use crate::audio::AudioPlayer;
use crate::decode::Latest;
use crate::session::Session;

pub enum UserEvent {
    Frame,
    Title(String),
    ControlLock(bool),
    Quit,
}

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

// Linux evdev key codes for Ctrl+Alt+Del injection.
const EV_KEY_LEFTCTRL: u16 = 29;
const EV_KEY_LEFTALT: u16 = 56;
const EV_KEY_DELETE: u16 = 111;

struct App {
    session: Arc<Session>,
    latest: Latest,
    audio: Option<Arc<AudioPlayer>>,
    fullscreen: bool,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    ctx: Option<softbuffer::Context<Rc<Window>>>,
    shown: u64,
    cursor: (f64, f64),
    scroll_accum: (f32, f32),
    /// Pause forwarding mouse/keyboard to the remote host (local view-only mode).
    input_paused: bool,
    /// Present 1:1 pixel ratio (centered, cropped if larger) instead of fit-to-window.
    original_size: bool,
    muted: bool,
    recording: bool,
    modifiers: winit::keyboard::ModifiersState,
    base_title: String,
    control_locked: bool,
}

/// Linux evdev code of a key. winit already subtracts the xkb offset of 8.
fn evdev_code(key: PhysicalKey) -> Option<u16> {
    key.to_scancode().and_then(|c| u16::try_from(c).ok())
}

/// Destination rectangle of the picture inside the window (aspect preserved).
fn layout(win: (u32, u32), pic: (usize, usize), original_size: bool) -> (u32, u32, u32, u32) {
    let (ww, wh) = (win.0 as u64, win.1 as u64);
    let (pw, ph) = (pic.0 as u64, pic.1 as u64);
    if pw == 0 || ph == 0 {
        return (0, 0, win.0, win.1);
    }
    if original_size && pw <= ww && ph <= wh {
        return (((ww - pw) / 2) as u32, ((wh - ph) / 2) as u32, pw as u32, ph as u32);
    }
    let (dw, dh) = if ww * ph > wh * pw { (wh * pw / ph, wh) } else { (ww, ww * ph / pw) };
    (((ww - dw) / 2) as u32, ((wh - dh) / 2) as u32, dw as u32, dh as u32)
}

/// Fast 8-bit fixed-point bilinear down/up-scaler for packed `0x00RRGGBB` frames.
fn scale_bilinear(
    src: &[u32],
    sw: usize,
    sh: usize,
    dst: &mut [u32],
    stride: usize,
    ox: usize,
    oy: usize,
    dw: usize,
    dh: usize,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let x_step = (((sw.saturating_sub(1)) as u64) << 16) / (dw.saturating_sub(1).max(1) as u64);
    let y_step = (((sh.saturating_sub(1)) as u64) << 16) / (dh.saturating_sub(1).max(1) as u64);
    let xmap: Vec<(usize, usize, u32)> = (0..dw)
        .map(|x| {
            let fx = x as u64 * x_step;
            let x0 = (fx >> 16) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = ((fx >> 8) & 0xff) as u32;
            (x0, x1, wx)
        })
        .collect();
    for y in 0..dh {
        let fy = y as u64 * y_step;
        let y0 = (fy >> 16) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = ((fy >> 8) & 0xff) as u32;
        let iwy = 256 - wy;
        let row0 = &src[y0 * sw..(y0 + 1) * sw];
        let row1 = &src[y1 * sw..(y1 + 1) * sw];
        let out = &mut dst[(oy + y) * stride + ox..][..dw];
        for (d, &(x0, x1, wx)) in out.iter_mut().zip(&xmap) {
            let iwx = 256 - wx;
            let c00 = row0[x0];
            let c10 = row0[x1];
            let c01 = row1[x0];
            let c11 = row1[x1];

            let rb0 = (((c00 & 0x00ff_00ff) * iwx + (c10 & 0x00ff_00ff) * wx) >> 8) & 0x00ff_00ff;
            let rb1 = (((c01 & 0x00ff_00ff) * iwx + (c11 & 0x00ff_00ff) * wx) >> 8) & 0x00ff_00ff;
            let rb = ((rb0 * iwy + rb1 * wy) >> 8) & 0x00ff_00ff;

            let g0 = (((c00 & 0x0000_ff00) * iwx + (c10 & 0x0000_ff00) * wx) >> 8) & 0x0000_ff00;
            let g1 = (((c01 & 0x0000_ff00) * iwx + (c11 & 0x0000_ff00) * wx) >> 8) & 0x0000_ff00;
            let g = ((g0 * iwy + g1 * wy) >> 8) & 0x0000_ff00;

            *d = rb | g;
        }
    }
}

impl App {
    fn update_title(&self) {
        if let Some(w) = &self.window {
            let mut title = self.base_title.clone();
            if self.input_paused {
                title.push_str(" [view-only]");
            }
            if self.original_size {
                title.push_str(" [1:1]");
            }
            if self.muted {
                title.push_str(" [muted]");
            }
            if self.recording {
                title.push_str(" [REC]");
            }
            w.set_title(&title);
        }
    }

    fn redraw(&mut self) {
        let (Some(win), Some(surface)) = (self.window.as_ref(), self.surface.as_mut()) else { return };
        let size = win.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        let pic = self.latest.lock().unwrap();
        self.shown = pic.serial;
        buf.fill(0);
        if pic.width == 0 {
            let _ = buf.present();
            return;
        }
        let (ox, oy, dw, dh) = layout((size.width, size.height), (pic.width, pic.height), self.original_size);
        let stride = size.width as usize;
        if dw as usize == pic.width && dh as usize == pic.height {
            for y in 0..dh as usize {
                let dst = (oy as usize + y) * stride + ox as usize;
                buf[dst..dst + dw as usize].copy_from_slice(&pic.pixels[y * pic.width..(y + 1) * pic.width]);
            }
        } else {
            scale_bilinear(&pic.pixels, pic.width, pic.height, &mut buf, stride, ox as usize, oy as usize, dw as usize, dh as usize);
        }
        if self.control_locked {
            draw_lock_badge(&mut buf, stride, size.height as usize, self.cursor.0 as i32 + 16, self.cursor.1 as i32 + 16);
        }
        let _ = buf.present();
    }

    fn normalized(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let win = self.window.as_ref()?;
        let size = win.inner_size();
        let pic = self.latest.lock().unwrap();
        let (ox, oy, dw, dh) = layout((size.width, size.height), (pic.width, pic.height), self.original_size);
        let nx = ((x - ox as f64) / dw.max(1) as f64).clamp(0.0, 1.0);
        let ny = ((y - oy as f64) / dh.max(1) as f64).clamp(0.0, 1.0);
        Some(((nx * 65535.0) as u16, (ny * 65535.0) as u16))
    }

    fn send_ctrl_alt_del(&self) {
        self.session.input(InputEvent::Key { code: EV_KEY_LEFTCTRL, state: 1 });
        self.session.input(InputEvent::Key { code: EV_KEY_LEFTALT, state: 1 });
        self.session.input(InputEvent::Key { code: EV_KEY_DELETE, state: 1 });
        self.session.input(InputEvent::Key { code: EV_KEY_DELETE, state: 0 });
        self.session.input(InputEvent::Key { code: EV_KEY_LEFTALT, state: 0 });
        self.session.input(InputEvent::Key { code: EV_KEY_LEFTCTRL, state: 0 });
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("lindesk")
            .with_inner_size(PhysicalSize::new(1280, 720))
            .with_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)));
        let win = Rc::new(el.create_window(attrs).expect("create window"));
        let ctx = softbuffer::Context::new(win.clone()).expect("softbuffer context");
        self.surface = Some(softbuffer::Surface::new(&ctx, win.clone()).expect("softbuffer surface"));
        self.ctx = Some(ctx);
        self.window = Some(win);
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: UserEvent) {
        if matches!(ev, UserEvent::Quit) {
            el.exit();
            return;
        }
        if let UserEvent::Title(t) = ev {
            self.base_title = t;
            self.update_title();
            return;
        }
        if let UserEvent::ControlLock(locked) = ev {
            self.control_locked = locked;
            if let Some(w) = &self.window {
                w.set_cursor(if locked { CursorIcon::NotAllowed } else { CursorIcon::Default });
                w.request_redraw();
            }
            return;
        }
        let newest = self.latest.lock().unwrap().serial;
        if newest != self.shown {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => {
                self.session.bye();
                el.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::Focused(false) => self.session.input(InputEvent::ReleaseAll),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                if !self.input_paused {
                    if let Some((x, y)) = self.normalized(position.x, position.y) {
                        self.session.input(InputEvent::MouseAbs { x, y });
                    }
                }
                if self.control_locked {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.input_paused || (self.control_locked && state == ElementState::Pressed) {
                    return;
                }
                let code = match button {
                    MouseButton::Left => BTN_LEFT,
                    MouseButton::Right => BTN_RIGHT,
                    MouseButton::Middle => BTN_MIDDLE,
                    MouseButton::Back => BTN_SIDE,
                    MouseButton::Forward => BTN_EXTRA,
                    MouseButton::Other(_) => return,
                };
                // Make sure the pointer is where the click is before the click.
                if let Some((x, y)) = self.normalized(self.cursor.0, self.cursor.1) {
                    self.session.input(InputEvent::MouseAbs { x, y });
                }
                self.session.input(InputEvent::Button { code, down: state == ElementState::Pressed });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.input_paused || self.control_locked {
                    return;
                }
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x.round() as i16, y.round() as i16),
                    MouseScrollDelta::PixelDelta(p) => {
                        self.scroll_accum.0 += p.x as f32 / 40.0;
                        self.scroll_accum.1 += p.y as f32 / 40.0;
                        let ix = self.scroll_accum.0.trunc() as i16;
                        let iy = self.scroll_accum.1.trunc() as i16;
                        self.scroll_accum.0 -= ix as f32;
                        self.scroll_accum.1 -= iy as f32;
                        (ix, iy)
                    }
                };
                if dx != 0 || dy != 0 {
                    self.session.input(InputEvent::Wheel { dx, dy });
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // F11 is local: toggle fullscreen instead of forwarding.
                if event.physical_key == PhysicalKey::Code(KeyCode::F11) {
                    if event.state == ElementState::Pressed && !event.repeat {
                        if let Some(w) = &self.window {
                            let on = w.fullscreen().is_none();
                            w.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
                        }
                    }
                    return;
                }
                // Local viewer hotkeys (Ctrl+Shift+...):
                //   Ctrl+Shift+I: toggle local view-only (pause input)
                //   Ctrl+Shift+1: toggle 1:1 original size vs fit-to-window
                //   Ctrl+Shift+Delete: send Ctrl+Alt+Del to the remote host
                if self.modifiers.control_key() && self.modifiers.shift_key() && event.state == ElementState::Pressed && !event.repeat {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::KeyI) => {
                            self.input_paused = !self.input_paused;
                            if self.input_paused {
                                self.session.input(InputEvent::ReleaseAll);
                            }
                            self.update_title();
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Digit1) => {
                            self.original_size = !self.original_size;
                            self.update_title();
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                            return;
                        }
                        PhysicalKey::Code(KeyCode::Delete) => {
                            if !self.input_paused {
                                self.send_ctrl_alt_del();
                            }
                            return;
                        }
                        PhysicalKey::Code(KeyCode::KeyM) => {
                            if let Some(a) = &self.audio {
                                self.muted = a.toggle_mute();
                                self.update_title();
                            }
                            return;
                        }
                        PhysicalKey::Code(KeyCode::KeyR) => {
                            self.recording = self.session.toggle_record(&|_| {});
                            self.update_title();
                            return;
                        }
                        _ => {}
                    }
                }
                if self.input_paused {
                    return;
                }
                let Some(code) = evdev_code(event.physical_key) else { return };
                let state = match (event.state, event.repeat) {
                    (ElementState::Released, _) => 0,
                    (ElementState::Pressed, false) => 1,
                    (ElementState::Pressed, true) => 2,
                };
                self.session.input(InputEvent::Key { code, state });
            }
            _ => {}
        }
    }
}

pub fn run(
    session: Arc<Session>,
    latest: Latest,
    audio: Option<Arc<AudioPlayer>>,
    fullscreen: bool,
    build: impl FnOnce(winit::event_loop::EventLoopProxy<UserEvent>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let el = EventLoop::<UserEvent>::with_user_event().build()?;
    build(el.create_proxy())?;
    let mut app = App {
        session,
        latest,
        audio,
        fullscreen,
        window: None,
        surface: None,
        ctx: None,
        shown: 0,
        cursor: (0.0, 0.0),
        scroll_accum: (0.0, 0.0),
        input_paused: false,
        original_size: false,
        muted: false,
        recording: false,
        modifiers: winit::keyboard::ModifiersState::empty(),
        base_title: "lindesk".into(),
        control_locked: false,
    };
    el.run_app(&mut app)?;
    Ok(())
}

/// Draws a red lock/prohibition badge near the viewer's cursor while physical-mouse
/// lockout is active on the host.
fn draw_lock_badge(buf: &mut [u32], width: usize, height: usize, cx: i32, cy: i32) {
    let r_outer = 11i32;
    let r_inner = 7i32;
    for y in (cy - r_outer)..=(cy + r_outer) {
        if y < 0 || y >= height as i32 {
            continue;
        }
        for x in (cx - r_outer)..=(cx + r_outer) {
            if x < 0 || x >= width as i32 {
                continue;
            }
            let dx = x - cx;
            let dy = y - cy;
            let d2 = dx * dx + dy * dy;
            if d2 <= r_outer * r_outer {
                let on_ring = d2 >= r_inner * r_inner;
                let on_slash = (dx - dy).abs() <= 1 && d2 <= r_inner * r_inner;
                buf[y as usize * width + x as usize] = if on_ring || on_slash { 0x00EF4444 } else { 0x00181820 };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EV_KEY_LEFTCTRL, evdev_code, layout, scale_bilinear};
    use winit::keyboard::{KeyCode, PhysicalKey};

    #[test]
    fn keys_map_to_evdev_codes() {
        let code = |k| evdev_code(PhysicalKey::Code(k));
        assert_eq!(code(KeyCode::Escape), Some(1));
        assert_eq!(code(KeyCode::Enter), Some(28));
        assert_eq!(code(KeyCode::ControlLeft), Some(EV_KEY_LEFTCTRL));
        assert_eq!(code(KeyCode::KeyA), Some(30));
        assert_eq!(code(KeyCode::ArrowUp), Some(103));
    }

    #[test]
    fn bilinear_preserves_solid_and_interpolates_gradient() {
        // 2x2 solid red -> 4x4 must stay solid red.
        let src = vec![0x00ff_0000; 4];
        let mut dst = vec![0u32; 16];
        scale_bilinear(&src, 2, 2, &mut dst, 4, 0, 0, 4, 4);
        assert!(dst.iter().all(|&p| p == 0x00ff_0000));

        // 2x1 black-to-white -> 3x1 middle pixel should be mid-gray (~0x7f7f7f).
        let grad = vec![0x0000_0000, 0x00ff_ffff];
        let mut out = vec![0u32; 3];
        scale_bilinear(&grad, 2, 1, &mut out, 3, 0, 0, 3, 1);
        assert_eq!(out[0], 0x0000_0000);
        assert_eq!(out[2], 0x00ff_ffff);
        let mid_r = (out[1] >> 16) & 0xff;
        assert!((120..=135).contains(&mid_r), "expected mid gray, got {mid_r}");
    }

    #[test]
    fn layout_original_size_centers_without_scaling() {
        assert_eq!(layout((1920, 1080), (1280, 720), true), (320, 180, 1280, 720));
        // When picture is larger than window, falls back to fit-to-window.
        assert_eq!(layout((1280, 720), (1920, 1080), true), (0, 0, 1280, 720));
    }
}

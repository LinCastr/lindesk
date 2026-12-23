//! Extra Wayland overlay cursor for the remote viewer.
//!
//! Uses `zwlr_layer_shell_v1` (Hyprland, Sway, KDE Plasma, Labwc, etc.) to
//! display a tiny click-through 36x36 surface on the `Overlay` layer at the
//! viewer's pointer position, without touching the local physical cursor.
//! Degrades silently on compositors without layer-shell support.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const SIZE: usize = 36;
const STRIDE: usize = SIZE * 4;
const BYTES: usize = STRIDE * SIZE;

enum Cmd {
    Update { x: u16, y: u16, locked: bool },
    Hide,
    Stop,
}

pub struct CursorOverlay {
    tx: Option<Sender<Cmd>>,
}

impl CursorOverlay {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("cursor-overlay".into())
            .spawn(move || {
                if let Err(e) = run_overlay(rx) {
                    log::info!("extra cursor overlay disabled: {e}");
                }
            });
        Self { tx: spawned.ok().map(|_| tx) }
    }

    pub fn update(&self, x: u16, y: u16, locked: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Update { x, y, locked });
        }
    }

    pub fn hide(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Hide);
        }
    }
}

impl Drop for CursorOverlay {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Cmd::Stop);
        }
    }
}

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    out_w: i32,
    out_h: i32,
    out_scale: i32,
    configured: bool,
    closed: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            out_w: 1920,
            out_h: 1080,
            out_scale: 1,
            configured: false,
            closed: false,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind::<wl_compositor::WlCompositor, _, _>(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(reg.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(reg.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(name, version.min(2), qh, ()));
                }
                "wl_output" => {
                    // Bind the first output to learn its logical dimensions.
                    reg.bind::<wl_output::WlOutput, _, _>(name, version.min(2), qh, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(state: &mut Self, _: &wl_output::WlOutput, ev: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let WEnum::Value(f) = flags {
                    if f.contains(wl_output::Mode::Current) && width > 0 && height > 0 {
                        state.out_w = width;
                        state.out_h = height;
                    }
                }
            }
            wl_output::Event::Scale { factor } if factor > 0 => {
                state.out_scale = factor;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        surf: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                surf.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(State: ignore wayland_client::protocol::wl_region::WlRegion);
wayland_client::delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

fn make_shm_buffer(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, pixels: &[u8]) -> anyhow::Result<wl_buffer::WlBuffer> {
    let name = std::ffi::CString::new("lindesk-cursor").unwrap();
    // SAFETY: memfd_create + ftruncate + write on a fresh anonymous fd.
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    anyhow::ensure!(raw >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    unsafe {
        anyhow::ensure!(libc::ftruncate(raw, pixels.len() as libc::off_t) == 0, "ftruncate failed");
        let written = libc::write(raw, pixels.as_ptr().cast(), pixels.len());
        anyhow::ensure!(written == pixels.len() as isize, "shm write failed");
    }
    let pool = shm.create_pool(fd.as_fd(), pixels.len() as i32, qh, ());
    let buf = pool.create_buffer(0, SIZE as i32, SIZE as i32, STRIDE as i32, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buf)
}

/// Renders a 36x36 premultiplied ARGB8888 cursor icon.
/// Normal: blue pointer with dark outline.
/// Locked: dimmed pointer with a red padlock/prohibition badge at bottom-right.
fn render_cursor(locked: bool) -> Vec<u8> {
    let mut buf = vec![0u8; BYTES];
    let put = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x < 0 || y < 0 || x >= SIZE as i32 || y >= SIZE as i32 {
            return;
        }
        let idx = (y as usize * SIZE + x as usize) * 4;
        // Premultiplied ARGB8888 in little-endian memory order: [B, G, R, A].
        let af = a as u16;
        buf[idx] = ((b as u16 * af) / 255) as u8;
        buf[idx + 1] = ((g as u16 * af) / 255) as u8;
        buf[idx + 2] = ((r as u16 * af) / 255) as u8;
        buf[idx + 3] = a;
    };

    // Simple crisp arrow polygon (tip at 1,1; height ~20px).
    let (fill_r, fill_g, fill_b) = if locked { (180, 190, 205) } else { (37, 99, 235) };
    for y in 0..22i32 {
        let max_x = if y < 14 {
            y
        } else if y < 17 {
            14 - (y - 14) * 3
        } else {
            0
        };
        if y < 17 {
            for x in 0..=max_x {
                let border = x == 0 || x == max_x || y == 0 || (y >= 13 && x >= max_x - 1);
                if border {
                    put(&mut buf, x + 1, y + 1, 11, 18, 32, 245);
                } else {
                    put(&mut buf, x + 1, y + 1, fill_r, fill_g, fill_b, 240);
                }
            }
        }
    }
    // Tail stem of the arrow.
    for t in 0..8i32 {
        let x = 6 + t / 2;
        let y = 13 + t;
        put(&mut buf, x - 1, y, 11, 18, 32, 240);
        put(&mut buf, x, y, fill_r, fill_g, fill_b, 240);
        put(&mut buf, x + 1, y, fill_r, fill_g, fill_b, 240);
        put(&mut buf, x + 2, y, 11, 18, 32, 240);
    }

    if locked {
        // Red prohibition / lock badge at (24, 24), radius 9.
        let (cx, cy, r_outer, r_inner) = (24i32, 24i32, 9i32, 6i32);
        for y in (cy - r_outer - 1)..=(cy + r_outer + 1) {
            for x in (cx - r_outer - 1)..=(cx + r_outer + 1) {
                let dx = x - cx;
                let dy = y - cy;
                let d2 = dx * dx + dy * dy;
                if d2 <= r_outer * r_outer {
                    let on_ring = d2 >= r_inner * r_inner;
                    let on_slash = (dx - dy).abs() <= 1 && d2 <= r_inner * r_inner;
                    if on_ring || on_slash {
                        put(&mut buf, x, y, 239, 68, 68, 250);
                    } else {
                        put(&mut buf, x, y, 24, 24, 32, 220);
                    }
                }
            }
        }
    }
    buf
}

fn run_overlay(rx: Receiver<Cmd>) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let display = conn.display();
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let mut state = State::default();

    display.get_registry(&qh, ());
    queue.roundtrip(&mut state)?;
    // Second roundtrip so wl_output Mode/Scale events are delivered.
    queue.roundtrip(&mut state)?;

    let compositor = state.compositor.clone().ok_or_else(|| anyhow::anyhow!("no wl_compositor"))?;
    let shm = state.shm.clone().ok_or_else(|| anyhow::anyhow!("no wl_shm"))?;
    let shell = state.layer_shell.clone().ok_or_else(|| anyhow::anyhow!("compositor has no zwlr_layer_shell_v1"))?;

    let buf_normal = make_shm_buffer(&shm, &qh, &render_cursor(false))?;
    let buf_locked = make_shm_buffer(&shm, &qh, &render_cursor(true))?;
    let buf_hidden = make_shm_buffer(&shm, &qh, &[0u8; BYTES])?;

    let surface = compositor.create_surface(&qh, ());
    // Empty input region makes the overlay 100% click-through.
    let empty_region = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty_region));
    empty_region.destroy();

    let layer = shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "lindesk-cursor".into(),
        &qh,
        (),
    );
    layer.set_size(SIZE as u32, SIZE as u32);
    layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    surface.commit();

    while !state.configured && !state.closed {
        queue.blocking_dispatch(&mut state)?;
    }
    if state.closed {
        return Ok(());
    }

    let mut visible = false;
    let mut last_locked = false;
    let mut last_px = (-1i32, -1i32);

    while !state.closed {
        let cmd = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Non-blocking read, so compositor errors and `closed` are noticed.
        if let Some(guard) = queue.prepare_read() {
            let _ = guard.read(); // WouldBlock when idle; real errors surface in dispatch
        }
        queue.dispatch_pending(&mut state)?;
        if let Some(e) = conn.protocol_error() {
            anyhow::bail!("wayland protocol error: {e}");
        }
        if let Some(mut c) = cmd {
            // Drain queued moves so we always jump straight to the newest position.
            while let Ok(next) = rx.try_recv() {
                c = next;
                if matches!(c, Cmd::Stop) {
                    break;
                }
            }
            match c {
                Cmd::Stop => break,
                Cmd::Hide => {
                    if visible {
                        // A null buffer would unmap the layer surface, which then needs a new
                        // configure before it can be shown again; a transparent one does not.
                        surface.attach(Some(&buf_hidden), 0, 0);
                        surface.damage_buffer(0, 0, SIZE as i32, SIZE as i32);
                        surface.commit();
                        let _ = conn.flush();
                        visible = false;
                    }
                }
                Cmd::Update { x, y, locked } => {
                    let lw = (state.out_w / state.out_scale.max(1)).max(1);
                    let lh = (state.out_h / state.out_scale.max(1)).max(1);
                    let px = ((x as i64 * (lw - 1) as i64) / 65535) as i32;
                    let py = ((y as i64 * (lh - 1) as i64) / 65535) as i32;
                    let mut dirty = false;
                    if !visible || locked != last_locked {
                        let buf = if locked { &buf_locked } else { &buf_normal };
                        surface.attach(Some(buf), 0, 0);
                        surface.damage_buffer(0, 0, SIZE as i32, SIZE as i32);
                        visible = true;
                        last_locked = locked;
                        dirty = true;
                    }
                    if (px, py) != last_px {
                        layer.set_margin(py, 0, 0, px);
                        last_px = (px, py);
                        dirty = true;
                    }
                    if dirty {
                        surface.commit();
                        let _ = conn.flush();
                    }
                }
            }
        }
    }

    layer.destroy();
    surface.destroy();
    buf_normal.destroy();
    buf_locked.destroy();
    buf_hidden.destroy();
    let _ = conn.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a compositor with layer-shell; run it inside a headless one.
    #[test]
    #[ignore]
    fn cursor_comes_back_after_hide() {
        let (tx, rx) = mpsc::channel();
        let overlay = std::thread::spawn(move || run_overlay(rx));
        let step = |cmd| {
            let _ = tx.send(cmd);
            std::thread::sleep(Duration::from_millis(1500));
        };
        step(Cmd::Update { x: 20000, y: 20000, locked: false });
        step(Cmd::Hide);
        step(Cmd::Update { x: 40000, y: 40000, locked: false });
        assert!(!overlay.is_finished(), "overlay died: {:?}", overlay.join());
        step(Cmd::Stop);
        overlay.join().unwrap().unwrap();
    }
}

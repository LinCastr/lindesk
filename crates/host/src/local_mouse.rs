//! Watches physical mice/touchpads on `/dev/input/event*` so the host knows
//! when the person physically sitting at the computer moves the pointer.
//! Virtual devices created by lindesk itself are explicitly ignored.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use evdev::{AbsoluteAxisCode, Device, EventSummary, KeyCode, RelativeAxisCode};

pub struct Monitor {
    base: Instant,
    /// Milliseconds since `base` of the last physical pointer movement (0 = never).
    last_move_ms: Arc<AtomicU64>,
}

impl Monitor {
    pub fn start(stop: Arc<AtomicBool>) -> Self {
        let base = Instant::now();
        let last_move_ms = Arc::new(AtomicU64::new(0));
        let slot = last_move_ms.clone();
        let _ = std::thread::Builder::new().name("local-mouse".into()).spawn(move || {
            watch_loop(base, slot, stop);
        });
        Self { base, last_move_ms }
    }

    /// True if a physical mouse moved within `cooldown`.
    pub fn is_locked(&self, cooldown: Duration) -> bool {
        let last = self.last_move_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = self.base.elapsed().as_millis().max(1) as u64;
        now.saturating_sub(last) < cooldown.as_millis() as u64
    }
}

fn is_physical_pointer(dev: &Device) -> bool {
    let name = dev.name().unwrap_or("");
    if name.starts_with("lindesk ") {
        return false;
    }
    let has_rel = dev
        .supported_relative_axes()
        .is_some_and(|a| a.contains(RelativeAxisCode::REL_X) || a.contains(RelativeAxisCode::REL_Y));
    let has_touchpad = dev
        .supported_absolute_axes()
        .is_some_and(|a| a.contains(AbsoluteAxisCode::ABS_X) && a.contains(AbsoluteAxisCode::ABS_Y))
        && dev.supported_keys().is_some_and(|k| k.contains(KeyCode::BTN_TOUCH) || k.contains(KeyCode::BTN_LEFT));
    has_rel || has_touchpad
}

fn open_pointers() -> Vec<Device> {
    let mut out = Vec::new();
    for (_path, dev) in evdev::enumerate() {
        if !is_physical_pointer(&dev) {
            continue;
        }
        if dev.set_nonblocking(true).is_ok() {
            log::debug!("watching physical pointer: {}", dev.name().unwrap_or("unknown"));
            out.push(dev);
        }
    }
    out
}

fn watch_loop(base: Instant, last_move_ms: Arc<AtomicU64>, stop: Arc<AtomicBool>) {
    let mut devs = open_pointers();
    if devs.is_empty() {
        log::info!("local mouse monitor: no readable physical pointer devices found");
    }
    log::info!("local mouse monitor: watching {} physical pointer device(s)", devs.len());

    while !stop.load(Ordering::Relaxed) {
        if devs.is_empty() {
            std::thread::sleep(Duration::from_secs(1));
            devs = open_pointers();
            continue;
        }
        let mut fds: Vec<libc::pollfd> = devs
            .iter()
            .map(|d| libc::pollfd { fd: d.as_raw_fd(), events: libc::POLLIN, revents: 0 })
            .collect();
        // SAFETY: `fds` is a valid slice of pollfd structs for the duration of the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100) };
        if rc <= 0 {
            continue;
        }
        // An unplugged device reports HUP/ERR forever and would spin this loop: reopen the rest.
        if fds.iter().any(|p| p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0) {
            devs.clear();
            continue;
        }
        let mut moved = false;
        for (dev, pfd) in devs.iter_mut().zip(&fds) {
            if pfd.revents & libc::POLLIN == 0 {
                continue;
            }
            if let Ok(events) = dev.fetch_events() {
                for ev in events {
                    match ev.destructure() {
                        EventSummary::RelativeAxis(_, RelativeAxisCode::REL_X | RelativeAxisCode::REL_Y, v) if v != 0 => {
                            moved = true;
                        }
                        EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_X | AbsoluteAxisCode::ABS_Y, _) => {
                            moved = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if moved {
            let ms = base.elapsed().as_millis().max(1) as u64;
            last_move_ms.store(ms, Ordering::Relaxed);
        }
    }
}

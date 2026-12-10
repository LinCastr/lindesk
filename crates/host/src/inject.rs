//! Input injection through uinput. Works on any Wayland compositor (and X11)
//! because the kernel, not the display server, receives the events. Needs
//! write access to `/dev/uinput` (the `input` group on most distros).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent as Ev, KeyCode, RelativeAxisCode,
    UinputAbsSetup,
};
use lindesk_proto::InputEvent;

const BTN_FIRST: u16 = 0x110;
const BTN_LAST: u16 = 0x11f;
const KEY_MAX_KBD: u16 = 248;
/// Safety cap: if a button-up packet is ever lost, auto-release after 10 s so
/// free pointer moves can never get stuck dragging the host's physical cursor.
const MAX_HOLD_DRAG: Duration = Duration::from_secs(10);

/// 64-packet sliding window to deduplicate reliable input events without
/// dropping out-of-order UDP packets.
#[derive(Default)]
struct SeqWindow {
    max: Option<u32>,
    /// Bit `i` (0..64) is set if `max.wrapping_sub(i)` has been seen.
    mask: u64,
}

impl SeqWindow {
    /// Returns `true` if `seq` is new and should be applied, `false` if duplicate or too old.
    fn accept(&mut self, seq: u32) -> bool {
        let Some(max) = self.max else {
            self.max = Some(seq);
            self.mask = 1;
            return true;
        };
        let ahead = seq.wrapping_sub(max);
        if ahead == 0 {
            return false;
        }
        if ahead < u32::MAX / 2 {
            // Newer than max: advance window.
            self.mask = if ahead >= 64 { 1 } else { (self.mask << ahead) | 1 };
            self.max = Some(seq);
            true
        } else {
            // Older than max: accept if within 64 packets and not seen yet.
            let behind = max.wrapping_sub(seq);
            if behind >= 64 {
                return false;
            }
            let bit = 1u64 << behind;
            if self.mask & bit != 0 {
                return false;
            }
            self.mask |= bit;
            true
        }
    }

    fn reset(&mut self) {
        self.max = None;
        self.mask = 0;
    }
}

pub struct Injector {
    kbd: VirtualDevice,
    ptr: VirtualDevice,
    seen: SeqWindow,
    last_pos: (u16, u16),
    held_keys: HashSet<u16>,
    held_btns: HashMap<u16, Instant>,
}

impl Injector {
    pub fn new() -> Result<Self> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for c in 1..=KEY_MAX_KBD {
            keys.insert(KeyCode::new(c));
        }
        let kbd = VirtualDevice::builder()
            .context("open /dev/uinput (add yourself to the `input` group)")?
            .name("lindesk keyboard")
            .with_keys(&keys)?
            .build()?;

        let mut btns = AttributeSet::<KeyCode>::new();
        for c in BTN_FIRST..=BTN_LAST {
            btns.insert(KeyCode::new(c));
        }
        let mut rel = AttributeSet::<RelativeAxisCode>::new();
        rel.insert(RelativeAxisCode::REL_WHEEL);
        rel.insert(RelativeAxisCode::REL_HWHEEL);
        // Same shape as a QEMU/VM "tablet": absolute axes + buttons + wheel.
        let axis = |a| UinputAbsSetup::new(a, AbsInfo::new(0, 0, 65535, 0, 0, 0));
        let ptr = VirtualDevice::builder()?
            .name("lindesk pointer")
            .with_keys(&btns)?
            .with_relative_axes(&rel)?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
            .build()?;
        Ok(Self { kbd, ptr, seen: SeqWindow::default(), last_pos: (32768, 32768), held_keys: HashSet::new(), held_btns: HashMap::new() })
    }

    fn move_uinput(&mut self, x: u16, y: u16) -> std::io::Result<()> {
        self.ptr.emit(&[
            Ev::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, x as i32),
            Ev::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, y as i32),
        ])
    }

    /// `seq` dedups the redundant copies of key/button events.
    ///
    /// Free pointer motion only updates `last_pos` (rendered by the extra overlay
    /// cursor) so it never steals the host's physical cursor. The kernel pointer
    /// is positioned right before clicks, drags and wheel scrolls.
    /// While `locked` is true (physical mouse cooldown), clicks/drags/scrolls are ignored.
    pub fn apply(&mut self, seq: u32, ev: InputEvent, locked: bool) {
        let reliable = matches!(ev, InputEvent::Button { .. } | InputEvent::Key { .. } | InputEvent::ReleaseAll);
        if reliable && !self.seen.accept(seq) {
            return;
        }
        let r = match ev {
            InputEvent::MouseAbs { x, y } => {
                self.last_pos = (x, y);
                self.expire_stale_buttons();
                // Only drag the system pointer while a remote button is actively held.
                if !locked && !self.held_btns.is_empty() {
                    self.move_uinput(x, y)
                } else {
                    Ok(())
                }
            }
            InputEvent::Button { code, down } if (BTN_FIRST..=BTN_LAST).contains(&code) => {
                if down {
                    if locked {
                        return;
                    }
                    let (x, y) = self.last_pos;
                    let _ = self.move_uinput(x, y);
                    self.held_btns.insert(code, Instant::now());
                    self.ptr.emit(&[Ev::new(EventType::KEY.0, code, 1)])
                } else if self.held_btns.remove(&code).is_some() {
                    self.ptr.emit(&[Ev::new(EventType::KEY.0, code, 0)])
                } else {
                    Ok(())
                }
            }
            InputEvent::Key { code, state } if (1..=KEY_MAX_KBD).contains(&code) && state <= 2 => {
                match state {
                    0 => self.held_keys.remove(&code),
                    1 => self.held_keys.insert(code),
                    _ => false,
                };
                self.kbd.emit(&[Ev::new(EventType::KEY.0, code, state as i32)])
            }
            InputEvent::Wheel { dx, dy } => {
                if locked {
                    return;
                }
                let (x, y) = self.last_pos;
                let _ = self.move_uinput(x, y);
                let mut v = Vec::new();
                if dy != 0 {
                    v.push(Ev::new(EventType::RELATIVE.0, RelativeAxisCode::REL_WHEEL.0, dy as i32));
                }
                if dx != 0 {
                    v.push(Ev::new(EventType::RELATIVE.0, RelativeAxisCode::REL_HWHEEL.0, dx as i32));
                }
                self.ptr.emit(&v)
            }
            InputEvent::ReleaseAll => {
                self.release_all();
                Ok(())
            }
            _ => Ok(()), // out-of-range codes are ignored, never forwarded
        };
        if let Err(e) = r {
            log::warn!("inject: {e}");
        }
    }

    fn expire_stale_buttons(&mut self) {
        let stale: Vec<u16> = self
            .held_btns
            .iter()
            .filter_map(|(&c, t)| (t.elapsed() > MAX_HOLD_DRAG).then_some(c))
            .collect();
        for c in stale {
            self.held_btns.remove(&c);
            let _ = self.ptr.emit(&[Ev::new(EventType::KEY.0, c, 0)]);
        }
    }

    /// Releases any held mouse buttons (used when the physical user takes over).
    pub fn release_buttons(&mut self) {
        let btns: Vec<u16> = self.held_btns.drain().map(|(c, _)| c).collect();
        for c in btns {
            let _ = self.ptr.emit(&[Ev::new(EventType::KEY.0, c, 0)]);
        }
    }

    /// Called on disconnect/timeout so a dropped link never leaves a key stuck.
    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_keys.drain().collect();
        for c in keys {
            let _ = self.kbd.emit(&[Ev::new(EventType::KEY.0, c, 0)]);
        }
        self.release_buttons();
        self.seen.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::SeqWindow;

    #[test]
    fn dedup_and_reordering() {
        let mut w = SeqWindow::default();
        assert!(w.accept(1));
        assert!(!w.accept(1));
        // Packet 3 arrives before 2: both must be accepted once, duplicates rejected.
        assert!(w.accept(3));
        assert!(w.accept(2));
        assert!(!w.accept(2));
        assert!(!w.accept(3));
        // Far jump clears old window; very old seq is rejected.
        assert!(w.accept(100));
        assert!(!w.accept(10));
        assert!(w.accept(99));
        assert!(!w.accept(99));
    }
}

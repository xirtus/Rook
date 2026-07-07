//! Multi-touch pinch-to-zoom input via direct evdev access on Linux.
//!
//! On Linux/X11 and many Wayland compositors, libinput processes trackpad pinch
//! gestures internally but does NOT forward them as gesture events to winit/egui.
//! The net scroll delta is zero during a pinch (fingers move in opposite
//! directions), and native `PinchGesture` events are macOS/iOS only.
//!
//! This module bypasses the compositor/winit layer entirely by reading raw
//! multi-touch events directly from the touchpad's evdev device node.
//! It detects two-finger pinch gestures, computes a zoom delta from the
//! changing inter-finger distance, and exposes it to the UI thread via
//! lock-free atomics.
//!
//! On non-Linux platforms this module provides a stub that always returns
//! identity values (no zoom).

#![allow(dead_code)] // Linux-specific types/fns unused on non-Linux
#![allow(unused_imports)] // libc used only on Linux

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ── Constants ──────────────────────────────────────────────────────────────

/// Maximum number of simultaneous touch slots the touchpad can track.
const MAX_SLOTS: usize = 10;

/// Minimum distance change (in device units) to register a pinch.
const PINCH_THRESHOLD: f32 = 0.5;

/// How many historical delta samples to average for smoothing.
const DELTA_HISTORY: usize = 4;

/// Maximum accumulated zoom delta before clamping.
const MAX_ZOOM_DELTA: f32 = 10.0;
const MIN_ZOOM_DELTA: f32 = 0.1;

// ── evdev event structure (24 bytes on 64-bit Linux) ────────────────────────

#[repr(C)]
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

// ── evdev event type codes ─────────────────────────────────────────────────

const EV_SYN: u16 = 0x00;
const EV_ABS: u16 = 0x03;

// ── evdev absolute axis codes (multi-touch protocol B) ─────────────────────

const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

// ── SYN event codes ────────────────────────────────────────────────────────

const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

// ── Per-slot touch state ───────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct SlotState {
    /// -1 means inactive (finger lifted), >=0 means active touch ID.
    tracking_id: i32,
    x: i32,
    y: i32,
}

impl Default for SlotState {
    fn default() -> Self {
        Self { tracking_id: -1, x: 0, y: 0 }
    }
}

// ── PinchInput ─────────────────────────────────────────────────────────────

/// Shared pinch-to-zoom state, updated by a background thread reading the
/// touchpad evdev device and consumed by the UI thread each frame.
pub struct PinchInput {
    /// Accumulated zoom delta since last read, stored as f32 bits in a u64.
    /// Value of 1.0 means "no zoom". Reset to 1.0 after being read.
    zoom_delta: Arc<AtomicU64>,

    /// Center of the current pinch gesture in device coordinates.
    pinch_center_raw: Arc<Mutex<Option<(f32, f32)>>>,

    /// Signal to stop the background thread.
    stop: Arc<AtomicBool>,

    /// Background thread handle.
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl PinchInput {
    /// Create a new pinch input detector.
    ///
    /// On Linux: spawns a background thread that reads raw touchpad events
    /// from the first multi-touch-capable evdev device found.
    ///
    /// On non-Linux: returns a stub that always reports no zoom.
    pub fn new() -> Self {
        let zoom_delta = Arc::new(AtomicU64::new(f32_to_bits(1.0)));
        let pinch_center_raw = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "linux")]
        let _thread = {
            let zd = Arc::clone(&zoom_delta);
            let pc = Arc::clone(&pinch_center_raw);
            let st = Arc::clone(&stop);
            Some(std::thread::spawn(move || {
                linux_evdev_loop(zd, pc, st);
            }))
        };

        #[cfg(not(target_os = "linux"))]
        let _thread = None;

        Self { zoom_delta, pinch_center_raw, stop, _thread }
    }

    /// Take the accumulated zoom delta, resetting internal state to 1.0.
    ///
    /// Returns 1.0 if no pinch has occurred since the last call.
    /// Values > 1.0 mean zoom in (fingers spread apart).
    /// Values < 1.0 mean zoom out (fingers pinched together).
    pub fn take_zoom_delta(&self) -> f32 {
        let bits = self.zoom_delta.swap(f32_to_bits(1.0), Ordering::AcqRel);
        let delta = f32_from_bits(bits);
        delta.clamp(MIN_ZOOM_DELTA, MAX_ZOOM_DELTA)
    }

    /// Take the center of the current pinch gesture, if any.
    ///
    /// Returns `None` if no pinch is currently active.
    /// Coordinates are in device units (touchpad surface), not screen pixels.
    pub fn take_pinch_center(&self) -> Option<(f32, f32)> {
        self.pinch_center_raw.lock().ok().and_then(|mut g| g.take())
    }
}

impl Drop for PinchInput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self._thread.take() {
            let _ = handle.join();
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn f32_to_bits(v: f32) -> u64 {
    v.to_bits() as u64
}

fn f32_from_bits(b: u64) -> f32 {
    f32::from_bits(b as u32)
}

// ── Linux evdev implementation ─────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn linux_evdev_loop(
    zoom_delta: Arc<AtomicU64>,
    pinch_center: Arc<Mutex<Option<(f32, f32)>>>,
    stop: Arc<AtomicBool>,
) {
    let Some(path) = find_touchpad() else {
        eprintln!("[pinch] No multi-touch touchpad found — pinch-to-zoom disabled");
        return;
    };
    eprintln!("[pinch] Using touchpad: {}", path);

    let mut fd = match open_evdev_nonblock(&path) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("[pinch] Failed to open {}: {}", path, e);
            return;
        }
    };

    let mut slots = [SlotState::default(); MAX_SLOTS];
    let mut current_slot: usize = 0;
    let mut active_fingers: usize = 0;
    let mut prev_distance: Option<f32> = None;
    let mut delta_history: [f32; DELTA_HISTORY] = [1.0; DELTA_HISTORY];
    let mut delta_idx: usize = 0;
    let mut buf = [0u8; 24];

    while !stop.load(Ordering::Acquire) {
        match read_evdev_event(fd, &mut buf) {
            Ok(Some(event)) => {
                match event.type_ {
                    EV_ABS => match event.code {
                        ABS_MT_SLOT => {
                            current_slot = event.value as usize % MAX_SLOTS;
                        }
                        ABS_MT_TRACKING_ID => {
                            if event.value >= 0 {
                                if slots[current_slot].tracking_id < 0 {
                                    active_fingers += 1;
                                }
                                slots[current_slot].tracking_id = event.value;
                            } else {
                                if slots[current_slot].tracking_id >= 0 {
                                    active_fingers = active_fingers.saturating_sub(1);
                                }
                                slots[current_slot] = SlotState::default();
                                if active_fingers < 2 {
                                    prev_distance = None;
                                    zoom_delta.store(f32_to_bits(1.0), Ordering::Release);
                                    if let Ok(mut c) = pinch_center.lock() {
                                        *c = None;
                                    }
                                }
                            }
                        }
                        ABS_MT_POSITION_X => {
                            slots[current_slot].x = event.value;
                        }
                        ABS_MT_POSITION_Y => {
                            slots[current_slot].y = event.value;
                        }
                        _ => {}
                    },
                    EV_SYN if event.code == SYN_REPORT => {
                        if active_fingers == 2 {
                            let mut fingers = [(0i32, 0i32); 2];
                            let mut count = 0;
                            for slot in &slots {
                                if slot.tracking_id >= 0 && count < 2 {
                                    fingers[count] = (slot.x, slot.y);
                                    count += 1;
                                }
                            }

                            if count == 2 {
                                let dx = (fingers[0].0 - fingers[1].0) as f32;
                                let dy = (fingers[0].1 - fingers[1].1) as f32;
                                let distance = (dx * dx + dy * dy).sqrt();
                                let cx = (fingers[0].0 + fingers[1].0) as f32 / 2.0;
                                let cy = (fingers[0].1 + fingers[1].1) as f32 / 2.0;

                                if let Ok(mut c) = pinch_center.lock() {
                                    *c = Some((cx, cy));
                                }

                                if let Some(prev) = prev_distance {
                                    if prev > PINCH_THRESHOLD && distance > PINCH_THRESHOLD {
                                        let raw_delta = distance / prev;

                                        // Exponential smoothing
                                        delta_history[delta_idx] = raw_delta;
                                        delta_idx = (delta_idx + 1) % DELTA_HISTORY;
                                        let smoothed: f32 = delta_history.iter().sum::<f32>()
                                            / DELTA_HISTORY as f32;

                                        let old_bits = zoom_delta.load(Ordering::Acquire);
                                        let old = f32_from_bits(old_bits);
                                        let new = (old * smoothed).clamp(MIN_ZOOM_DELTA, MAX_ZOOM_DELTA);
                                        zoom_delta.store(f32_to_bits(new), Ordering::Release);
                                    }
                                }
                                prev_distance = Some(distance);
                            }
                        } else {
                            prev_distance = None;
                        }
                    }
                    EV_SYN if event.code == SYN_DROPPED => {
                        eprintln!("[pinch] Event queue overflow, resetting state");
                        slots = [SlotState::default(); MAX_SLOTS];
                        active_fingers = 0;
                        prev_distance = None;
                    }
                    _ => {}
                }
            }
            Ok(None) => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(_) => {
                eprintln!("[pinch] Error reading touchpad — retrying in 1s");
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Ok(new_fd) = open_evdev_nonblock(&path) {
                    let _ = unsafe { libc::close(fd) };
                    fd = new_fd;
                    slots = [SlotState::default(); MAX_SLOTS];
                    active_fingers = 0;
                    prev_distance = None;
                }
            }
        }
    }

    unsafe { libc::close(fd) };
}

// ── Device discovery ───────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn find_touchpad() -> Option<String> {
    for i in 0..32 {
        let path = format!("/dev/input/event{}", i);
        if let Ok(fd) = open_evdev_readonly(&path) {
            let is_tp = is_touchpad(fd);
            unsafe { libc::close(fd); }
            if is_tp {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn open_evdev_readonly(path: &str) -> Result<i32, String> {
    let cpath = std::ffi::CString::new(path).map_err(|e| format!("invalid path: {}", e))?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        Err(format!("open failed: errno={}", unsafe { *libc::__errno_location() }))
    } else {
        Ok(fd)
    }
}

#[cfg(target_os = "linux")]
fn open_evdev_nonblock(path: &str) -> Result<i32, String> {
    let cpath = std::ffi::CString::new(path).map_err(|e| format!("invalid path: {}", e))?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
    if fd < 0 {
        let errno = unsafe { *libc::__errno_location() };
        let msg = if errno == libc::EACCES {
            format!("permission denied (add user to 'input' group or run as root)")
        } else {
            format!("open failed: errno={}", errno)
        };
        Err(msg)
    } else {
        Ok(fd)
    }
}

#[cfg(target_os = "linux")]
fn is_touchpad(fd: i32) -> bool {
    let mut name_buf = [0u8; 256];
    let ret = unsafe { libc::ioctl(fd, eviocgname(256), name_buf.as_mut_ptr()) };
    if ret < 0 {
        return false;
    }
    let end = (ret as usize).min(255);
    let name = String::from_utf8_lossy(&name_buf[..end]);
    let lower = name.to_lowercase();
    lower.contains("touchpad") || lower.contains("trackpad")
}

// ── evdev I/O ──────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn read_evdev_event(fd: i32, buf: &mut [u8; 24]) -> Result<Option<InputEvent>, ()> {
    let ret = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, 24) };
    if ret < 0 {
        let errno = unsafe { *libc::__errno_location() };
        if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
            return Ok(None);
        }
        return Err(());
    }
    if ret as usize != 24 {
        return Ok(None);
    }

    let tv_sec = i64::from_ne_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ]);
    let tv_usec = i64::from_ne_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    let type_ = u16::from_ne_bytes([buf[16], buf[17]]);
    let code = u16::from_ne_bytes([buf[18], buf[19]]);
    let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);

    Ok(Some(InputEvent { tv_sec, tv_usec, type_, code, value }))
}

// ── ioctl computation ──────────────────────────────────────────────────────

/// Compute EVIOCGNAME ioctl: _IOC(_IOC_READ, 'E', 0x06, len)
#[cfg(target_os = "linux")]
fn eviocgname(len: usize) -> u64 {
    // _IOC_READ = 2u64 (direction: userspace reads from kernel)
    // _IOC_DIRSHIFT = 30 (on 64-bit: _IOC_SIZESHIFT + _IOC_SIZEBITS = 16+14 = 30)
    // _IOC_TYPESHIFT = 8
    // _IOC_NRSHIFT = 0
    // _IOC_SIZESHIFT = 16
    let dir: u64 = 2;
    let ioc_type: u64 = b'E' as u64;
    let nr: u64 = 0x06;
    let size: u64 = len as u64;
    (dir << 30) | (ioc_type << 8) | (nr << 0) | (size << 16)
}

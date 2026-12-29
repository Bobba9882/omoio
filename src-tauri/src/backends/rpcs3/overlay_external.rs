//! Linux uses normal emulator windows. Native Wayland cannot place them, and
//! macOS has no overlay either.

/// Neither has an overlay to offer.
pub fn available() -> bool {
    false
}

pub fn hide(_window: isize) {}
pub fn show(_window: isize, _activate: bool) {}
pub fn focus(_window: isize) {}
pub fn place(_window: isize, _x: i32, _y: i32, _width: i32, _height: i32) {}
pub fn fullscreen_key_pressed() -> bool {
    false
}
pub fn front_belongs_to(_processes: &[u32]) -> bool {
    false
}

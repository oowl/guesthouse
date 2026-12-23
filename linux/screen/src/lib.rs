//! Pure-Rust Linux screen viewer (`guesthouse-screen`) and Wayland `app_windows` viewer.
//! Zero GTK / Adwaita / GLib / Cairo / Pango dependencies.

pub mod app_windows;
pub mod bar_paint;
pub mod bar_state;
pub mod bench;
pub mod bus;
pub mod frames;
pub mod gpu_reset;
pub mod icons;
pub mod preview_picture;
pub mod probe;
pub mod screen_id;
pub mod session;
pub mod size;
pub mod theme;
pub mod vulkan;
pub mod wayland;
pub mod x11;

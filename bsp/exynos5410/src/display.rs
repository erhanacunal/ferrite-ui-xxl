//! The screen: not yet (docs/plan.md, "The second board", step 3). Until
//! then the shared code's questions get the answers of a board without
//! one: no window in front, each window the screen's size.

/// The panel's size, portrait (S6E8FA0).
pub const WIDTH: usize = 1080;
pub const HEIGHT: usize = 1920;

/// A window of `kind`'s size (`ferrite_format::window`).
pub fn window_size(_kind: u16) -> (usize, usize) {
    (WIDTH, HEIGHT)
}

/// The process whose window is in front.
pub fn focus() -> Option<u32> {
    None
}

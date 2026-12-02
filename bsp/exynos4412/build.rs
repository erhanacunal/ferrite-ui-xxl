//! The image's build script: `bsp/common/build.rs`.

include!("../common/build.rs");

/// Nothing of the tablet's own: its shaders are in `src/shaders.rs`.
fn board(_out: &Path) {}

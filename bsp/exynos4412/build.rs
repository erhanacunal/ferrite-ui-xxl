//! The image's build script: `bsp/common/build.rs`.

include!("../common/build.rs");

/// Nothing of the tablet's own: its shaders are in `src/shaders.rs`.
/// The cores `user/`'s programs are tuned for.
const USER_CPU: &str = "cortex-a9";

fn board(_out: &Path) {}

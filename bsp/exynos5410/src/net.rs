//! The network: not yet (docs/plan.md, "The second board", step 4: WiFi on
//! CPU3, the HTTP API). What the shared code asks of it.

use alloc::string::String;

/// The core the network will run on.
pub const CORE: usize = 3;

/// Whether the network runs (a board without one restarts when its apps
/// have ended).
pub fn active() -> bool {
    false
}

/// Facts by key (`Device.fr`): the WiFi's.
pub fn info(_key: &str) -> Option<String> {
    None
}

/// Standby: the WiFi chip off and CPU3 parked; false when there is none.
pub fn sleep() -> bool {
    false
}

/// After standby.
pub fn unsleep() {}

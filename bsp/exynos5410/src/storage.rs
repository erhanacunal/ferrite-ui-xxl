//! USERDATA on the phone: the eMMC's last partition, ext4 with a journal
//! (`exynos_5410_ext4`), mounted at boot when it is ours: the label
//! `exynos5410` that the HAL's `ext4_test` formats it with
//! (`userdata::inspect`). Anything else is left alone: this firmware never
//! formats. Its files are `bsp/common/files.rs`'s, re-exported here; WiFi's
//! are in `system/`, where the HAL's uart_boot keeps them.

use alloc::boxed::Box;
use core::cell::UnsafeCell;

use exynos_5410_ext4::PartitionBlocks;
use exynos_5410_ext4::ext4_rs::{Ext4, MountOptions};
use exynos_5410_ext4::userdata::{self, Verdict};
use exynos_5410_rs::drivers::mmc::{Mmc, PartitionWriter};
use exynos_5410_rs::gpt::{self, Entry};

use crate::out::say;

pub use crate::files::*;

/// Unaligned transfers go through this.
const BOUNCE_BYTES: usize = 256 * 1024;
const OPTIONS: MountOptions = MountOptions {
    cache_blocks: 1024,
    commit_blocks: 1024,
};
/// The card's address, as SBOOT leaves it.
const RCA: u16 = 1;
/// The GPT's entries read (the phone has 29 partitions).
const MAX_ENTRIES: usize = 40;
const EMPTY: Entry = Entry {
    type_guid: [0; 16],
    first: 0,
    last: 0,
    attributes: 0,
    name: [0; gpt::NAME_LEN],
};

#[repr(C, align(64))]
struct Bounce(UnsafeCell<[u8; BOUNCE_BYTES]>);

// SAFETY: taken once, by `init` (CPU0, at boot).
unsafe impl Sync for Bounce {}

static BOUNCE: Bounce = Bounce(UnsafeCell::new([0; BOUNCE_BYTES]));

/// File times: the wall clock (`clock`), as seconds since 1970.
fn now() -> u32 {
    (crate::clock::now_us().div_euclid(1_000_000) + crate::clock::UNIX_2000).max(0) as u32
}

/// Mounts USERDATA (CPU0, at boot, MMU on). False (printed why) when it
/// isn't there or isn't ours: then nothing is persistent.
pub fn init() -> bool {
    let device = (|| {
        let card = Mmc::new().map_err(|_| "eMMC controller")?;
        let mut entries = [EMPTY; MAX_ENTRIES];
        let (header, count) = gpt::read(|lba, block| card.read_blocks(lba, block), &mut entries)
            .map_err(|_| "no GPT")?;
        let entries = &entries[..count.min(MAX_ENTRIES)];
        let inspection = userdata::inspect(&card, entries).map_err(|_| "USERDATA unreadable")?;
        if inspection.verdict != Verdict::Ours {
            return Err("USERDATA isn't ours (format it with the HAL's ext4_test)");
        }
        let entry = inspection.entry.ok_or("no USERDATA")?;
        let writer = PartitionWriter::new(card, RCA, entry.name(), entry.first, entry.last, header.last_usable)
            .map_err(|_| "USERDATA not writable")?;
        // SAFETY: the only reference ever taken (`init` runs once).
        let bounce: &'static mut [u8] = unsafe { &mut *BOUNCE.0.get() };
        PartitionBlocks::new(writer, bounce, now).ok_or("USERDATA's blocks")
    })();
    let device = match device {
        Ok(d) => d,
        Err(why) => {
            say!("storage: {why}");
            return false;
        }
    };
    match Ext4::mount(device, OPTIONS) {
        Ok(fs) => {
            let s = fs.stats();
            if fs.mount_state().1 {
                say!("storage: journal replayed (a commit was cut)");
            }
            say!(
                "storage: USERDATA ext4, {} MiB, {} MiB free",
                s.blocks / 256,
                s.free_blocks / 256
            );
            *FS.lock() = Some(Box::new(fs));
            true
        }
        Err(e) => {
            say!("storage: USERDATA mount ERROR {e}");
            false
        }
    }
}

/// `GET /api/storage`: where the files are, or that there are none.
pub fn report() -> alloc::string::String {
    match usage() {
        Some((size, free)) => alloc::format!(
            "medium=USERDATA fs=ext4 size_mib={} free_mib={}\n",
            size >> 20,
            free >> 20
        ),
        None => "medium=none: USERDATA not mounted (the boot log says why)\n".into(),
    }
}

/// `POST /api/storage/format`: not on the phone, whose USERDATA the HAL's
/// `ext4_test` formats (after the user's key).
pub fn format() -> Result<alloc::string::String, alloc::string::String> {
    Err("not on the phone: its USERDATA is formatted by the HAL's ext4_test\n".into())
}

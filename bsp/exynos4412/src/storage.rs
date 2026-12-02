//! USERDATA (eMMC p10) on the tablet: ext4 with a journal
//! (`exynos_4412_ext4`), the file system ferrite-ui-xl made there, mounted
//! at boot; its files are `bsp/common/files.rs`'s, re-exported here.

use alloc::boxed::Box;
use core::cell::UnsafeCell;

use exynos_4412_ext4::PartitionBlocks;
use exynos_4412_ext4::ext4_rs::{self, BlockDevice, Ext4, MountOptions};
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Rtc;
use exynos_4412_rs::drivers::mmc::{self, Mmc};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::println;
use exynos_4412_rs::soc;

pub use crate::files::*;

const PARTITION: u32 = 10;
/// Unaligned transfers go through this.
const BOUNCE_BYTES: usize = 256 * 1024;
/// Where the superblock's magic is in block 0, and what it holds for ext2/3/4.
const MAGIC_AT: usize = 1024 + 0x38;
const MAGIC: u16 = 0xEF53;
const OPTIONS: MountOptions = MountOptions {
    cache_blocks: 1024,
    commit_blocks: 1024,
};
/// U-Boot picks the card's address and doesn't say which.
const ADDRESSES: [u16; 2] = [1, 2];


#[repr(C, align(32))]
struct Bounce(UnsafeCell<[u8; BOUNCE_BYTES]>);

// SAFETY: taken once, by `init` (CPU0, at boot).
unsafe impl Sync for Bounce {}

static BOUNCE: Bounce = Bounce(UnsafeCell::new([0; BOUNCE_BYTES]));
/// (unix seconds at boot, MCT count then): file times.
static mut CLOCK: (u32, u64) = (0, 0);

fn now() -> u32 {
    // SAFETY: written once by `init` before the file system exists.
    let (base, at) = unsafe { CLOCK };
    let secs = Mct::new().count().saturating_sub(at) / soc::MCT_CLOCK_HZ as u64;
    base.wrapping_add(secs as u32)
}

/// Mounts USERDATA (CPU0, at boot, MMU on). False (printed why) when it
/// isn't there or holds no ext4: then nothing is persistent.
pub fn init() -> bool {
    let mct = Mct::new();
    let base = Rtc::new(I2c::new(Bus::I2c0))
        .read(mct)
        .ok()
        .and_then(|r| r.time())
        .map_or(0, |t| t.to_unix().max(0) as u32);
    // SAFETY: CPU0 at boot, before anything reads it.
    unsafe { CLOCK = (base, mct.count()) };
    let device = (|| {
        let card = Mmc::new().map_err(|_| "eMMC controller")?;
        match card.read_ext_csd() {
            Ok(ext) if ext.reads_user_area() => {}
            Ok(_) => return Err("eMMC not on its user area"),
            Err(_) => return Err("EXT_CSD read"),
        }
        let rca = ADDRESSES
            .into_iter()
            .find(|rca| {
                card.read_status(*rca)
                    .is_ok_and(|s| mmc::card_state(s) == 4)
            })
            .ok_or("no card in transfer state")?;
        // SAFETY: the only reference ever taken (`init` runs once).
        let bounce: &'static mut [u8] = unsafe { &mut *BOUNCE.0.get() };
        PartitionBlocks::new(card, rca, PARTITION, bounce, now).map_err(|_| "no partition 10")
    })();
    let mut device = match device {
        Ok(d) => d,
        Err(why) => {
            println!("storage: USERDATA: {why}");
            return false;
        }
    };
    let mut block = alloc::vec![0u8; ext4_rs::BLOCK_SIZE];
    if device.read(0, &mut block).is_err()
        || u16::from_le_bytes([block[MAGIC_AT], block[MAGIC_AT + 1]]) != MAGIC
    {
        println!("storage: USERDATA holds no ext4 (format it with ferrite-ui-xl)");
        return false;
    }
    let blocks = device.blocks();
    match Ext4::mount(device, OPTIONS) {
        Ok(fs) => {
            let s = fs.stats();
            if fs.mount_state().1 {
                println!("storage: journal replayed (a commit was cut)");
            }
            println!(
                "storage: USERDATA ext4, {} MiB, {} MiB free",
                blocks / 256,
                s.free_blocks / 256
            );
            *crate::files::FS.lock() = Some(Box::new(fs));
            true
        }
        Err(e) => {
            println!("storage: USERDATA mount ERROR {e}");
            false
        }
    }
}


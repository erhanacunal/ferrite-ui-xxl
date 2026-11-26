//! USERDATA (eMMC p10): ext4 with a journal (`exynos_4412_ext4`), the file
//! system ferrite-ui-xl made there. Names on disk are lower case. Ours:
//!
//! - [`PACKAGES`] (`xxl/packages/<id>.frx`): installed modules, apps and
//!   libraries (`net` saves them, `main` loads them);
//! - [`BOOT_FILE`] in [`DIR`] (`xxl/boot.txt`): the package id of the app to
//!   run at boot;
//! - [`DATA`] (`xxl/data/<id>/`): each app's own files (`Ferrite.Files`,
//!   `BoardFiles` in `main`);
//! - [`SYSTEM_DIR`] (`system/`): the board's WiFi settings and chip firmware,
//!   shared with uart_boot and ferrite-ui-xl (read only here).
//!
//! CPU0, CPU3 and the apps' cores (their files) use it: the mounted file system is behind a spin lock
//! (interrupts are masked on the core that holds it, for the length of one
//! call). Files are replaced whole: written as `NAME.new`, renamed over
//! `NAME`, committed, so a power loss leaves the old file or the new one.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;

use exynos_4412_ext4::PartitionBlocks;
use exynos_4412_ext4::ext4_rs::{self, BlockDevice, Error as E, Ext4, Kind, MountOptions};
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Rtc;
use exynos_4412_rs::drivers::mmc::{self, Mmc};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::println;
use exynos_4412_rs::smp::SpinLock;
use exynos_4412_rs::soc;

pub const DIR: &str = "xxl";
pub const PACKAGES: &str = "xxl/packages";
pub const DATA: &str = "xxl/data";
pub const BOOT_FILE: &str = "boot.txt";
pub const SYSTEM_DIR: &str = "system";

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

type Fs = Ext4<PartitionBlocks<'static>>;

#[repr(C, align(32))]
struct Bounce(UnsafeCell<[u8; BOUNCE_BYTES]>);

// SAFETY: taken once, by `init` (CPU0, at boot).
unsafe impl Sync for Bounce {}

static BOUNCE: Bounce = Bounce(UnsafeCell::new([0; BOUNCE_BYTES]));
static FS: SpinLock<Option<Box<Fs>>> = SpinLock::new(None);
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
            *FS.lock() = Some(Box::new(fs));
            true
        }
        Err(e) => {
            println!("storage: USERDATA mount ERROR {e}");
            false
        }
    }
}

fn path(dir: &str, name: &str) -> String {
    format!("/{dir}/{name}").to_ascii_lowercase()
}

/// `f` on the mounted file system; `Err(None)` when there is none.
fn with<T>(f: impl FnOnce(&mut Fs) -> Result<T, E>) -> Result<T, Option<E>> {
    let mut g = FS.lock();
    let fs = g.as_deref_mut().ok_or(None)?;
    f(fs).map_err(Some)
}

/// Text for an error of [`with`].
pub fn error_text(e: Option<E>) -> String {
    match e {
        None => String::from("no storage (USERDATA not mounted)"),
        Some(e) => format!("{e}"),
    }
}

/// `dir/name` whole, if it is a file of at most `max` bytes.
pub fn read(dir: &str, name: &str, max: usize) -> Option<Vec<u8>> {
    let at = path(dir, name);
    with(|fs| {
        let Some(ino) = fs.lookup(&at)? else {
            return Ok(None);
        };
        let m = fs.metadata(ino)?;
        if m.kind != Kind::File || m.size > max as u64 {
            return Ok(None);
        }
        let mut buf = alloc::vec![0u8; m.size as usize];
        let n = fs.read_at(ino, 0, &mut buf)?;
        buf.truncate(n);
        Ok(Some(buf))
    })
    .ok()
    .flatten()
}

fn ensure_dirs(fs: &mut Fs, dir: &str) -> Result<(), E> {
    let mut at = String::new();
    for c in dir.split('/').filter(|c| !c.is_empty()) {
        at.push('/');
        at.push_str(&c.to_ascii_lowercase());
        match fs.mkdir(&at) {
            Ok(_) | Err(E::Exists) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes `dir/name` whole (directories made as needed) and commits.
pub fn write(dir: &str, name: &str, data: &[u8]) -> Result<(), String> {
    let target = path(dir, name);
    let temporary = format!("{target}.new");
    with(|fs| {
        let r = (|| {
            ensure_dirs(fs, dir)?;
            match fs.remove(&temporary) {
                Ok(()) | Err(E::NotFound) => {}
                Err(e) => return Err(e),
            }
            let ino = fs.create(&temporary)?;
            if fs.write_at(ino, 0, data)? != data.len() {
                return Err(E::NoSpace);
            }
            fs.rename(&temporary, &target)?;
            fs.sync()
        })();
        if r.is_err() {
            let _ = fs.remove(&temporary);
            let _ = fs.sync();
        }
        r
    })
    .map_err(error_text)
}

/// Removes `dir/name`; whether it was there.
pub fn remove(dir: &str, name: &str) -> Result<bool, String> {
    let at = path(dir, name);
    with(|fs| match fs.remove(&at) {
        Ok(()) => fs.sync().map(|_| true),
        Err(E::NotFound) => Ok(false),
        Err(e) => Err(e),
    })
    .map_err(error_text)
}

/// USERDATA's size and what is free of it, in bytes.
pub fn usage() -> Option<(u64, u64)> {
    let s = with(|fs| Ok(fs.stats())).ok()?;
    let block = ext4_rs::BLOCK_SIZE as u64;
    Some((s.blocks * block, s.free_blocks * block))
}

/// The bytes of the files under `dir`, its directories' too (0 when it
/// isn't there).
pub fn tree_size(dir: &str) -> u64 {
    fn walk(fs: &mut Fs, ino: u32, depth: u32) -> Result<u64, E> {
        let mut found = Vec::new();
        fs.read_dir(ino, |e| {
            if e.name != b"." && e.name != b".." && e.kind != Kind::Other {
                found.push((e.ino, e.kind));
            }
            true
        })?;
        let mut total = 0;
        for (ino, kind) in found {
            total += match kind {
                Kind::Dir if depth < 8 => walk(fs, ino, depth + 1)?,
                Kind::Dir => 0,
                _ => fs.metadata(ino)?.size,
            };
        }
        Ok(total)
    }
    let at = format!("/{dir}").to_ascii_lowercase();
    with(|fs| match fs.lookup(&at)? {
        Some(ino) => walk(fs, ino, 0),
        None => Ok(0),
    })
    .unwrap_or(0)
}

/// The files in `dir`: (name, size). Empty when it isn't there.
pub fn list(dir: &str) -> Result<Vec<(String, u64)>, String> {
    let at = format!("/{dir}").to_ascii_lowercase();
    with(|fs| {
        let Some(ino) = fs.lookup(&at)? else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        fs.read_dir(ino, |e| {
            if e.kind == Kind::File {
                names.push((String::from_utf8_lossy(e.name).into_owned(), e.ino));
            }
            true
        })?;
        let mut out = Vec::with_capacity(names.len());
        for (n, ino) in names {
            out.push((n, fs.metadata(ino)?.size));
        }
        Ok(out)
    })
    .map_err(error_text)
}

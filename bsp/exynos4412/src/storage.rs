//! USERDATA (eMMC p10) on the tablet: ext4 with a journal
//! (`exynos_4412_ext4`), mounted at boot when it is ferrite's (the label
//! `ferrite`, ferrite-ui-xl's and [`format`]'s); its files are
//! `bsp/common/files.rs`'s, re-exported here.
//!
//! A USERDATA with no file system, or with an ext4 that isn't ferrite's (a
//! new tablet's: Linux's root), is left alone until [`format`] is asked for
//! (`POST /api/storage/format?confirm=erase`). Meanwhile the board's
//! settings are read from CACHE (p8, FAT32), where uart_boot keeps them
//! until USERDATA is formatted: its `SYSTEM/` stands in for `system/`
//! (`files::STAND_IN`), so the WiFi comes up and the request can be made.
//! [`format`] copies CACHE's `FERRITE/` (the firmware uart_boot boots) and
//! `SYSTEM/` onto the new file system, as ferrite-ui-xl's migration did.
//! A ferrite ext4 that fails to mount is never formatted here.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt::Write;
use core::ops::ControlFlow;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use exynos_4412_ext4::PartitionBlocks;
use exynos_4412_ext4::ext4_rs::{self, BlockDevice, Ext4, FormatOptions, MountOptions};
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Rtc;
use exynos_4412_rs::drivers::mmc::{self, Mmc};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::fat::embedded_sdmmc::{Mode, VolumeIdx, VolumeManager};
use exynos_4412_rs::fat::{self, FixedTime, PartitionDevice};
use exynos_4412_rs::println;
use exynos_4412_rs::smp::SpinLock;
use exynos_4412_rs::soc;

use crate::hal::Blocks;

pub use crate::files::*;

const PARTITION: u32 = 10;
/// CACHE: FAT32, uart_boot's files until USERDATA is formatted.
const CACHE_PARTITION: u32 = 8;
/// CACHE's directories [`format`] copies (uart_boot's names), and the one
/// that stands in for `system/` meanwhile.
const CACHE_DIRS: [&str; 2] = ["FERRITE", "SYSTEM"];
const CACHE_SYSTEM: &str = "SYSTEM";
/// A file of CACHE's read whole, at most (the firmware is a few MiB).
const CACHE_FILE_MAX: u32 = 32 << 20;
/// Unaligned transfers go through this.
const BOUNCE_BYTES: usize = 256 * 1024;
/// CACHE's device: its read-ahead windows and blocks (reads only).
const FAT_BYTES: usize = fat::MIN_BUFFER;
/// Where the superblock's magic is in block 0, and what it holds for ext2/3/4.
const MAGIC_AT: usize = 1024 + 0x38;
const MAGIC: u16 = 0xEF53;
/// The superblock's volume name (16 bytes, NUL padded).
const LABEL_AT: usize = 1024 + 0x78;
const LABEL_LEN: usize = 16;
/// Ferrite's file system's label (ferrite-ui-xl's too).
const LABEL: &[u8] = b"ferrite";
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

#[repr(C, align(32))]
struct FatBuffer(UnsafeCell<[u8; FAT_BYTES]>);

// SAFETY: taken by one caller at a time (`FAT_TAKEN`).
unsafe impl Sync for FatBuffer {}

static FAT_BUFFER: FatBuffer = FatBuffer(UnsafeCell::new([0; FAT_BYTES]));
static FAT_TAKEN: AtomicBool = AtomicBool::new(false);

/// (unix seconds at boot, MCT count then): file times.
static mut CLOCK: (u32, u64) = (0, 0);

/// What [`init`] found on USERDATA ([`Found`] as a byte).
static FOUND: AtomicU8 = AtomicU8::new(Found::Missing as u8);
/// The label of the ext4 found when it wasn't ferrite's, for the report.
static FOREIGN_LABEL: SpinLock<String> = SpinLock::new(String::new());
/// USERDATA's device while it holds no file system of ours: [`format`]'s.
static SPARE: SpinLock<Option<Blocks>> = SpinLock::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Found {
    /// No eMMC, no partition 10: nothing to format either.
    Missing,
    /// Ferrite's ext4, mounted.
    Ours,
    /// No file system at all: [`format`] may make one.
    Blank,
    /// An ext4 that isn't ferrite's: [`format`] may replace it.
    Foreign,
    /// Ferrite's ext4 that failed to mount: left alone (the log says why).
    Broken,
}

fn found() -> Found {
    match FOUND.load(Ordering::Acquire) {
        1 => Found::Ours,
        2 => Found::Blank,
        3 => Found::Foreign,
        4 => Found::Broken,
        _ => Found::Missing,
    }
}

fn set_found(f: Found) {
    FOUND.store(f as u8, Ordering::Release);
}

fn now() -> u32 {
    // SAFETY: written once by `init` before the file system exists.
    let (base, at) = unsafe { CLOCK };
    let secs = Mct::new().count().saturating_sub(at) / soc::MCT_CLOCK_HZ as u64;
    base.wrapping_add(secs as u32)
}

/// The eMMC on its user area, and the card's address.
fn card() -> Result<(Mmc, u16), &'static str> {
    let card = Mmc::new().map_err(|_| "eMMC controller")?;
    match card.read_ext_csd() {
        Ok(ext) if ext.reads_user_area() => {}
        Ok(_) => return Err("eMMC not on its user area"),
        Err(_) => return Err("EXT_CSD read"),
    }
    let rca = ADDRESSES
        .into_iter()
        .find(|rca| card.read_status(*rca).is_ok_and(|s| mmc::card_state(s) == 4))
        .ok_or("no card in transfer state")?;
    Ok((card, rca))
}

/// Mounts USERDATA (CPU0, at boot, MMU on). False (printed why) when it
/// isn't there or isn't ferrite's: then nothing is persistent, and CACHE's
/// `SYSTEM/` stands in for the settings.
pub fn init() -> bool {
    let mct = Mct::new();
    let base = Rtc::new(I2c::new(Bus::I2c0))
        .read(mct)
        .ok()
        .and_then(|r| r.time())
        .map_or(0, |t| t.to_unix().max(0) as u32);
    // SAFETY: CPU0 at boot, before anything reads it.
    unsafe { CLOCK = (base, mct.count()) };
    let device = card().and_then(|(card, rca)| {
        // SAFETY: the only reference ever taken (`init` runs once).
        let bounce: &'static mut [u8] = unsafe { &mut *BOUNCE.0.get() };
        PartitionBlocks::new(card, rca, PARTITION, bounce, now).map_err(|_| "no partition 10")
    });
    let mut device = match device {
        Ok(d) => d,
        Err(why) => {
            println!("storage: USERDATA: {why}");
            return false;
        }
    };
    let mut block = alloc::vec![0u8; ext4_rs::BLOCK_SIZE];
    if block_on(device.read(0, &mut block)).is_err() {
        println!("storage: USERDATA unreadable");
        return false;
    }
    let label = &block[LABEL_AT..LABEL_AT + LABEL_LEN];
    let ours = label[..LABEL.len()] == *LABEL && label[LABEL.len()..].iter().all(|&b| b == 0);
    if u16::from_le_bytes([block[MAGIC_AT], block[MAGIC_AT + 1]]) != MAGIC {
        println!("storage: USERDATA holds no file system (POST /api/storage/format makes ferrite's)");
        set_aside(device, Found::Blank);
        return false;
    }
    if !ours {
        let name = String::from_utf8_lossy(label).trim_end_matches('\0').to_string();
        println!(
            "storage: USERDATA holds an ext4 that isn't ferrite's (label '{name}'): left alone \
             (POST /api/storage/format replaces it)"
        );
        *FOREIGN_LABEL.lock() = name;
        set_aside(device, Found::Foreign);
        return false;
    }
    let blocks = device.blocks();
    match block_on(Ext4::mount(device, OPTIONS)) {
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
            set_mounted(Box::new(fs));
            set_found(Found::Ours);
            true
        }
        Err(e) => {
            println!("storage: USERDATA mount ERROR {e} (not formatted here)");
            set_found(Found::Broken);
            false
        }
    }
}

/// Keeps USERDATA's device for [`format`] and reads CACHE's `SYSTEM/` to
/// stand in for `system/` meanwhile.
fn set_aside(device: Blocks, found: Found) {
    *SPARE.lock() = Some(device);
    set_found(found);
    match cache_files(&[CACHE_SYSTEM]) {
        Ok(files) => {
            let mut stand_in = STAND_IN.lock();
            for (dir, name, data) in files {
                stand_in.push((format!("/{dir}/{name}").to_ascii_lowercase(), data));
            }
            println!("storage: CACHE's {CACHE_SYSTEM}/ stands in: {} files", stand_in.len());
        }
        Err(e) => println!("storage: CACHE: {e}"),
    }
}

/// CACHE's files in `dirs` (not below them): (dir, name, bytes), names as
/// FAT keeps them (`NAME.EXT`). Empty when CACHE holds no FAT32 or a
/// directory isn't there.
fn cache_files(dirs: &[&str]) -> Result<Vec<(String, String, Vec<u8>)>, String> {
    if FAT_TAKEN.swap(true, Ordering::Acquire) {
        return Err("CACHE busy".into());
    }
    let result = (|| {
        let (card, rca) = card().map_err(String::from)?;
        // SAFETY: one caller at a time (`FAT_TAKEN`), for the length of this call.
        let buffer: &mut [u8] = unsafe { &mut *FAT_BUFFER.0.get() };
        let device = PartitionDevice::new(card, rca, CACHE_PARTITION, buffer)
            .map_err(|e| format!("CACHE: {e:?}"))?;
        if !device.probe().map_err(|e| format!("CACHE: {e:?}"))? {
            return Ok(Vec::new());
        }
        let volumes: VolumeManager<_, _, 4, 4, 1> = VolumeManager::new(device, FixedTime::default());
        let fail = |e| format!("CACHE: {e:?}");
        let volume = volumes.open_volume(VolumeIdx(0)).map_err(fail)?;
        let root = volume.open_root_dir().map_err(fail)?;
        let mut out = Vec::new();
        for &dir in dirs {
            let Ok(d) = root.open_dir(dir) else { continue };
            let mut names = Vec::new();
            d.iterate_dir(|e| {
                if !e.attributes.is_directory() && !e.attributes.is_volume() && e.size <= CACHE_FILE_MAX {
                    names.push(e.name.to_string());
                }
                ControlFlow::Continue(())
            })
            .map_err(fail)?;
            for name in names {
                let file = d.open_file_in_dir(name.as_str(), Mode::ReadOnly).map_err(fail)?;
                let len = file.length() as usize;
                let mut data = alloc::vec![0u8; len];
                let mut done = 0;
                while done < len {
                    let n = file.read(&mut data[done..]).map_err(fail)?;
                    if n == 0 {
                        return Err(format!("CACHE: {dir}/{name} ends early"));
                    }
                    done += n;
                }
                file.close().map_err(fail)?;
                out.push((dir.to_string(), name, data));
            }
        }
        Ok(out)
    })();
    FAT_TAKEN.store(false, Ordering::Release);
    result
}

/// `GET /api/storage`: where the files are, or why there are none.
pub fn report() -> String {
    match found() {
        Found::Ours => match usage().wait() {
            Some((size, free)) => format!(
                "medium=USERDATA fs=ext4 size_mib={} free_mib={}\n",
                size >> 20,
                free >> 20
            ),
            None => "medium=USERDATA fs=ext4\n".into(),
        },
        Found::Blank => "medium=none: USERDATA holds no file system; \
             POST /api/storage/format?confirm=erase makes ferrite's\n"
            .into(),
        Found::Foreign => format!(
            "medium=none: USERDATA holds an ext4 that isn't ferrite's (label '{}'); \
             POST /api/storage/format?confirm=erase replaces it (everything on it is lost)\n",
            FOREIGN_LABEL.lock().as_str()
        ),
        Found::Broken => "medium=none: USERDATA holds ferrite's ext4 but it failed to mount \
             (the boot log says why); not formatted here\n"
            .into(),
        Found::Missing => "medium=none: no USERDATA (the boot log says why)\n".into(),
    }
}

/// Before [`format`]: the tablet asks nothing more than the request's
/// `confirm=erase` (the phone waits for a key).
pub async fn confirm() -> bool {
    true
}

/// Makes ferrite's file system on USERDATA (everything there is lost),
/// mounts it and copies CACHE's `FERRITE/` and `SYSTEM/` onto it. Only for
/// a USERDATA [`init`] found blank or not ferrite's; a job of the storage's
/// (CACHE read by polling meanwhile: no other transfer runs), seconds. The
/// report, one line per step.
pub fn format() -> Op<Result<String, String>> {
    op(|fs| work(format_in(fs)))
}

async fn format_in(slot: &mut Slot) -> Result<String, String> {
    match found() {
        Found::Blank | Found::Foreign => {}
        Found::Ours => return Err("USERDATA holds ferrite's file system already\n".into()),
        Found::Broken => {
            return Err("USERDATA holds ferrite's ext4 but it failed to mount: not formatted here\n".into());
        }
        Found::Missing => return Err("no USERDATA\n".into()),
    }
    // Taken out: a second request finds none.
    let Some(mut device) = SPARE.lock().take() else {
        return Err("USERDATA is being formatted\n".into());
    };
    let mut report = String::new();
    // CACHE first: a read error leaves USERDATA as it was.
    let files = match cache_files(&CACHE_DIRS) {
        Ok(f) => f,
        Err(e) => {
            *SPARE.lock() = Some(device);
            return Err(format!("{e}\nUSERDATA left as it was\n"));
        }
    };
    let bytes: usize = files.iter().map(|f| f.2.len()).sum();
    let _ = writeln!(report, "CACHE: {} files, {bytes} bytes to copy", files.len());

    let mut uuid = [0u8; 16];
    if !crate::random::fill(&mut uuid) {
        let mut x = Mct::new().count() | 1;
        for b in uuid.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    // RFC 4122 version 4 (random) and variant bits, as mke2fs makes them.
    uuid[6] = (uuid[6] & 0x0F) | 0x40;
    uuid[8] = (uuid[8] & 0x3F) | 0x80;
    let mut label = [0u8; LABEL_LEN];
    label[..LABEL.len()].copy_from_slice(LABEL);
    let options = FormatOptions { uuid, label, ..FormatOptions::default() };
    let mct = Mct::new();
    let start = mct.count();
    println!("storage: formatting USERDATA");
    if let Err(e) = ext4_rs::format(&mut device, &options).await {
        println!("storage: USERDATA format ERROR {e}");
        set_found(Found::Blank);
        *SPARE.lock() = Some(device);
        return Err(format!("{report}format ERROR {e}\n"));
    }
    let ms = mct.count().saturating_sub(start) / (soc::MCT_CLOCK_HZ as u64 / 1000);
    println!("storage: USERDATA formatted in {ms} ms");
    let _ = writeln!(report, "USERDATA formatted in {ms} ms");
    let blocks = device.blocks();
    match Ext4::mount(device, OPTIONS).await {
        Ok(fs) => {
            *slot = Some(Box::new(fs));
            set_found(Found::Ours);
        }
        Err(e) => {
            println!("storage: USERDATA mount ERROR {e} after formatting");
            set_found(Found::Broken);
            return Err(format!("{report}mount ERROR {e} after formatting\n"));
        }
    }
    let _ = writeln!(report, "mounted: {} MiB", blocks / 256);
    let mut failed = 0;
    for (dir, name, data) in &files {
        match write_in(slot, dir, name, data).await {
            Ok(()) => {
                let _ = writeln!(report, "copied {}/{} ({} bytes)", dir, name, data.len());
            }
            Err(e) => {
                failed += 1;
                let _ = writeln!(report, "copy {dir}/{name} ERROR {e}");
            }
        }
    }
    STAND_IN.lock().clear();
    println!("storage: CACHE's files copied, {failed} failed");
    if failed > 0 { Err(report) } else { Ok(report) }
}

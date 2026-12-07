//! USERDATA on the phone: the eMMC's last partition, ext4 with a journal
//! (`exynos_5410_ext4`), mounted at boot when it is ours: the label
//! `exynos5410` (`userdata::inspect`, the HAL's rule). Its files are
//! `bsp/common/files.rs`'s, re-exported here; WiFi's are in `system/`,
//! where the HAL's uart_boot keeps them.
//!
//! A USERDATA that isn't ours (Android's) is left alone, as the HAL's rule
//! says, until [`format`] is asked for (`POST /api/storage/format
//! ?confirm=erase`) and then confirmed on the phone: volume up within
//! [`CONFIRM_US`] ([`confirm`], `buttons`). Only one where this phone has
//! it (`Verdict::Foreign`); any other layout is refused, and one of ours
//! that fails to mount is never formatted. Meanwhile the image's own copies
//! of the WiFi chip's files, the network and the ES325's firmware
//! ([`BUILT_IN`], `exynos5410.ps1 -Firmware`) stand in for `system/`
//! (`files::STAND_IN`), so the WiFi comes up; [`format`] writes them there.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use embassy_time::{Instant, Timer};
use exynos_5410_ext4::PartitionBlocks;
use exynos_5410_ext4::ext4_rs::{self, Ext4, MountOptions};
use exynos_5410_ext4::userdata::{self, Verdict};
use exynos_5410_rs::drivers::mmc::{Mmc, PartitionWriter};
use exynos_5410_rs::gpt::{self, Entry};
use crate::hal::{Blocks, SpinLock};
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
/// How long [`confirm`] waits for volume up.
pub const CONFIRM_US: u64 = 30_000_000;

/// The image's own files: (name in `system/`, bytes; empty when the build
/// had none), `build.rs`'s from `firmware/`.
const BUILT_IN: [(&str, &[u8]); 3] = [
    ("wififw.bin", include_bytes!(concat!(env!("OUT_DIR"), "/bcmdhd_sta.bin"))),
    ("wifinv.txt", include_bytes!(concat!(env!("OUT_DIR"), "/nvram_net.txt"))),
    (crate::audio::ES325_FILE, include_bytes!(concat!(env!("OUT_DIR"), "/es325_fw.bin"))),
];
/// The network: two lines (name, passphrase) or `ssid=` / `password=`
/// lines, as uart_boot takes it; [`wifi_text`] makes `wifi.txt` of it.
const NETWORK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/network.txt"));
const WIFI_FILE: &str = "wifi.txt";

#[repr(C, align(64))]
struct Bounce(UnsafeCell<[u8; BOUNCE_BYTES]>);

// SAFETY: taken once, by `init` (CPU0, at boot).
unsafe impl Sync for Bounce {}

static BOUNCE: Bounce = Bounce(UnsafeCell::new([0; BOUNCE_BYTES]));

/// What [`init`] found on USERDATA ([`Found`] as a byte).
static FOUND: AtomicU8 = AtomicU8::new(Found::Missing as u8);
/// What USERDATA held when it wasn't ours, for the report.
static FOREIGN: SpinLock<String> = SpinLock::new(String::new());
/// Why it may not be formatted, when the rule refused it.
static REFUSED: SpinLock<String> = SpinLock::new(String::new());
/// USERDATA's device while it isn't ours: [`format`]'s.
static SPARE: SpinLock<Option<Blocks>> = SpinLock::new(None);
/// [`confirm`] waits for volume up until then (`Instant` µs; 0: not asking).
static ASKING_UNTIL: AtomicU64 = AtomicU64::new(0);
static CONFIRMED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Found {
    /// No eMMC, no GPT, unreadable: nothing to format either.
    Missing,
    /// Ours, mounted.
    Ours,
    /// Not ours, where this phone has it: [`format`] may replace it.
    Foreign,
    /// Not where this phone has it: never written.
    Refused,
    /// Ours, but it failed to mount: left alone (the log says why).
    Broken,
}

fn found() -> Found {
    match FOUND.load(Ordering::Acquire) {
        1 => Found::Ours,
        2 => Found::Foreign,
        3 => Found::Refused,
        4 => Found::Broken,
        _ => Found::Missing,
    }
}

fn set_found(f: Found) {
    FOUND.store(f as u8, Ordering::Release);
}

/// File times: the wall clock (`clock`), as seconds since 1970.
fn now() -> u32 {
    (crate::clock::now_us().div_euclid(1_000_000) + crate::clock::UNIX_2000).max(0) as u32
}

/// Mounts USERDATA (CPU0, at boot, MMU on). False (printed why) when it
/// isn't there or isn't ours: then nothing is persistent, and the image's
/// own files stand in for `system/`.
pub fn init() -> bool {
    let device = (|| {
        let card = Mmc::new().map_err(|_| "eMMC controller")?;
        let mut entries = [EMPTY; MAX_ENTRIES];
        let (header, count) = gpt::read(|lba, block| card.read_blocks(lba, block), &mut entries)
            .map_err(|_| "no GPT")?;
        let entries = &entries[..count.min(MAX_ENTRIES)];
        let inspection = userdata::inspect(&card, entries).map_err(|_| "USERDATA unreadable")?;
        match inspection.verdict {
            Verdict::Ours => set_found(Found::Ours),
            Verdict::Foreign => {
                let what = match inspection.superblock {
                    Some(s) if s.blank => "nothing (blank)".to_string(),
                    Some(s) if s.is_ext() => format!("an ext4 labelled '{}'", s.label()),
                    _ => "no ext4 (encrypted, or another file system)".to_string(),
                };
                *FOREIGN.lock() = what;
                set_found(Found::Foreign);
            }
            Verdict::Refused(why) => {
                *REFUSED.lock() = format!("{why:?}");
                set_found(Found::Refused);
                return Err("USERDATA isn't where this phone has it: never written");
            }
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
            if found() == Found::Ours || found() == Found::Foreign {
                set_found(Found::Missing);
            }
            say!("storage: {why}");
            stand_in();
            return false;
        }
    };
    if found() == Found::Foreign {
        say!(
            "storage: USERDATA isn't ours (it holds {}): left alone \
             (POST /api/storage/format, then volume up on the phone, replaces it)",
            FOREIGN.lock().as_str()
        );
        *SPARE.lock() = Some(device);
        stand_in();
        return false;
    }
    match block_on(Ext4::mount(device, OPTIONS)) {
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
            set_mounted(Box::new(fs));
            true
        }
        Err(e) => {
            say!("storage: USERDATA mount ERROR {e} (not formatted here)");
            set_found(Found::Broken);
            false
        }
    }
}

/// `wifi.txt` of [`NETWORK`]: as it is when it has `key=value` lines,
/// else its first two lines as the name and the passphrase.
fn wifi_text(network: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(network);
    if text.contains('=') {
        return network.to_vec();
    }
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    match (lines.next(), lines.next()) {
        (Some(ssid), password) => format!("ssid={ssid}\npassword={}\n", password.unwrap_or("")).into_bytes(),
        _ => Vec::new(),
    }
}

/// The image's own files, those it has: (name in `system/`, bytes).
fn built_in() -> Vec<(&'static str, Vec<u8>)> {
    let mut out: Vec<(&str, Vec<u8>)> = BUILT_IN
        .iter()
        .filter(|(_, d)| !d.is_empty())
        .map(|&(n, d)| (n, d.to_vec()))
        .collect();
    let wifi = wifi_text(NETWORK);
    if !wifi.is_empty() {
        out.push((WIFI_FILE, wifi));
    }
    out
}

/// The image's own files stand in for `system/`.
fn stand_in() {
    let files = built_in();
    let names: Vec<&str> = files.iter().map(|f| f.0).collect();
    say!("storage: the image's files stand in for {SYSTEM_DIR}/: {names:?}");
    let mut stand_in = STAND_IN.lock();
    for (name, data) in files {
        stand_in.push((format!("/{SYSTEM_DIR}/{name}").to_ascii_lowercase(), data));
    }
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
        Found::Foreign => format!(
            "medium=none: USERDATA isn't ours (it holds {}); POST /api/storage/format?confirm=erase, \
             then volume up on the phone, replaces it (everything on it is lost)\n",
            FOREIGN.lock().as_str()
        ),
        Found::Refused => format!(
            "medium=none: USERDATA isn't where this phone has it ({}): never written\n",
            REFUSED.lock().as_str()
        ),
        Found::Broken => "medium=none: USERDATA is ours but it failed to mount \
             (the boot log says why); not formatted here\n"
            .into(),
        Found::Missing => "medium=none: no USERDATA (the boot log says why)\n".into(),
    }
}

/// Before [`format`] (CPU3, the HTTP request): the user's key on the phone,
/// as the HAL's rule asks: volume up within [`CONFIRM_US`]. True at once
/// when there is nothing to format (`format` then says why).
pub async fn confirm() -> bool {
    if found() != Found::Foreign {
        return true;
    }
    CONFIRMED.store(false, Ordering::Release);
    let until = Instant::now().as_micros() + CONFIRM_US;
    ASKING_UNTIL.store(until, Ordering::Release);
    say!(
        "storage: formatting USERDATA ERASES it: press volume up on the phone within {} s",
        CONFIRM_US / 1_000_000
    );
    crate::vibrator::vibrate(400);
    let confirmed = loop {
        if CONFIRMED.load(Ordering::Acquire) {
            break true;
        }
        if Instant::now().as_micros() >= until {
            break false;
        }
        Timer::after_millis(50).await;
    };
    ASKING_UNTIL.store(0, Ordering::Release);
    if !confirmed {
        say!("storage: no volume up: USERDATA left as it was");
    }
    confirmed
}

/// A volume up press (`buttons`, CPU0): whether it confirmed a format
/// [`confirm`] waits for (then it doesn't change the volume).
pub fn confirm_key() -> bool {
    let until = ASKING_UNTIL.load(Ordering::Acquire);
    if until == 0 || Instant::now().as_micros() >= until {
        return false;
    }
    ASKING_UNTIL.store(0, Ordering::Release);
    CONFIRMED.store(true, Ordering::Release);
    say!("storage: volume up: formatting");
    crate::vibrator::vibrate(100);
    true
}

/// Makes our file system on USERDATA (everything there is lost), mounts it
/// and writes the image's own files into `system/`. Only for a USERDATA
/// [`init`] found not ours where this phone has it, after [`confirm`]; a
/// job of the storage's, seconds. The report, one line per step.
pub fn format() -> Op<Result<String, String>> {
    op(|fs| work(format_in(fs)))
}

async fn format_in(slot: &mut Slot) -> Result<String, String> {
    match found() {
        Found::Foreign => {}
        Found::Ours => return Err("USERDATA is ours already\n".into()),
        Found::Refused => return Err(report()),
        Found::Broken => return Err("USERDATA is ours but it failed to mount: not formatted here\n".into()),
        Found::Missing => return Err("no USERDATA\n".into()),
    }
    // Taken out: a second request finds none.
    let Some(mut device) = SPARE.lock().take() else {
        return Err("USERDATA is being formatted\n".into());
    };
    let mut report = String::new();
    let mut uuid = [0u8; 16];
    if !crate::random::fill(&mut uuid) {
        let mut x = Instant::now().as_ticks() | 1;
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
    let options = userdata::format_options(uuid);
    let start = Instant::now();
    say!("storage: formatting USERDATA");
    if let Err(e) = ext4_rs::format(&mut device, &options).await {
        say!("storage: USERDATA format ERROR {e}");
        *SPARE.lock() = Some(device);
        return Err(format!("format ERROR {e}\n"));
    }
    let ms = start.elapsed().as_millis();
    say!("storage: USERDATA formatted in {ms} ms");
    let _ = writeln!(report, "USERDATA formatted in {ms} ms");
    match Ext4::mount(device, OPTIONS).await {
        Ok(fs) => {
            let s = fs.stats();
            let _ = writeln!(report, "mounted: {} MiB", s.blocks / 256);
            *slot = Some(Box::new(fs));
            set_found(Found::Ours);
        }
        Err(e) => {
            say!("storage: USERDATA mount ERROR {e} after formatting");
            set_found(Found::Broken);
            return Err(format!("{report}mount ERROR {e} after formatting\n"));
        }
    }
    let mut failed = 0;
    for (name, data) in built_in() {
        match write_in(slot, SYSTEM_DIR, name, &data).await {
            Ok(()) => {
                let _ = writeln!(report, "wrote {SYSTEM_DIR}/{name} ({} bytes)", data.len());
            }
            Err(e) => {
                failed += 1;
                let _ = writeln!(report, "write {SYSTEM_DIR}/{name} ERROR {e}");
            }
        }
    }
    STAND_IN.lock().clear();
    say!("storage: the image's files written into {SYSTEM_DIR}/, {failed} failed");
    if failed > 0 { Err(report) } else { Ok(report) }
}

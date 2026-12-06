# How ferrite-ui-xxl works

This document follows the device from the moment the power key is pressed
to the moment an app draws a frame: what happens first, what happens next,
and what happens in the end. The details are in the source and in
[plan.md](plan.md); this is the big picture. The names are the same on
both boards (the tablet: eTab 4, Exynos 4412; the phone: Galaxy S4,
Exynos 5410); the differences are in the table at the end.

Türkçesi: [nasil-calisir.md](nasil-calisir.md).

![Layers](images/layers.en.svg)

In short: **Boot ROM → BL1/BL2 → U-Boot (tablet) / SBOOT (phone) →
uart_boot → ferrite.bin**. Each layer loads the next into memory, checks
it and jumps to it, and never comes back. Once ferrite.bin runs, the whole
device is its own: no Linux, no Android, no other operating system
underneath.

---

## 1. What is where on the eMMC

To follow the boot, first what lies where on the disk (the eMMC):

| Where | What | Whose | Changes |
|---|---|---|---|
| The eMMC's boot area | BL1, BL2, U-Boot / SBOOT | Samsung's, signed | Never touched |
| The BOOT partition (Android's `boot.img`) | `uart_boot` | Ours (in the HAL's repository) | Written once: fastboot (tablet), Odin / Heimdall (phone) |
| CACHE (p8, FAT32; the tablet only) | `FERRITE/FERRITE.BIN`, `SYSTEM/` WiFi files | The old layout | Stands in until USERDATA is formatted |
| USERDATA (ext4, label `ferrite` / `exynos5410`) | `ferrite/ferrite.bin` (+ `ferrite.old`), `system/` (WiFi), `xxl/` (packages, settings, the apps' files, the framework's image) | ferrite-ui-xxl | At every `fr firmware`, every install |

So Samsung's parts never change; ours that stay are two: **uart_boot** in
the BOOT partition (rarely written) and **ferrite.bin** on USERDATA (every
new version).

---

## 2. What happens first: Samsung's chain

### ① Boot ROM (iROM)

When the power key is pressed the PMIC brings up the supplies, and of the
four cores only **CPU0** starts, in the ROM inside the chip, which can't
be changed. The other three wait. The ROM reads **BL1** from the eMMC's
boot area, checks its signature and runs it.

### ② BL1 + BL2

Samsung's signed first stages. They set up the clocks and the DRAM
controller (RAM starts at `0x4000_0000`), prepare the secure world
(TrustZone) and load the bootloader proper into DRAM. From here on the
CPU runs in **Non-secure SVC** mode, and ferrite stays there.

### ③ U-Boot (tablet) / SBOOT (phone)

- **Tablet:** a signed U-Boot with no source (its prompt `Willow #`). Its
  `bootcmd` reads ≈10 MiB from the BOOT partition to `0x4000_8000` and
  starts it with `bootm` as a Linux `zImage`. Because of the Android
  header the jump is in fact a page later, at `0x4000_9000`.
- **Phone:** Samsung's **SBOOT**. It too starts the BOOT partition's
  "kernel" at `0x4000_8000`. Download mode (Odin) is SBOOT's, there
  whatever BOOT holds: the phone can always be recovered. A charger
  plugged into a phone that is off makes SBOOT start uart_boot as well
  (`androidboot.mode=charger`), which then shows the charging screen.

These bootloaders leave the UART's clock and pins set up, the panel
running (the screen stays on) and the SMP bit set; the MMU and the caches
are off. `r0`–`r2` hold what they would give Linux, and ferrite passes
them on.

That is why each of our images (uart_boot and ferrite.bin alike) begins
with a **zImage header** (`startup.s`: 8 × `mov r0, r0`, a `b`, the magic
`0x016f2818`): it is the one format the bootloaders are known to take.

---

## 3. What happens next: uart_boot

`uart_boot` is a small loader in the BOOT partition, where Linux would be
(`vendor/exynos_4412_rs/uart_boot`, `vendor/exynos_5410_rs/uart_boot`).
Its purpose: a new build never needs fastboot / Odin, and a broken one
never locks the device out.

At power-on, in order:

1. **The UART alone** (tablet 3 s, phone 2 s): the MMU off, the console
   listened to. `uartboot.py` may send an image meanwhile (`EXYNBOOT`:
   run from RAM, `EXYNSAVE`: save and run, ...).
2. **WiFi:** with `system/wifi.txt` and the chip's firmware it joins the
   network, gets an address by DHCP and listens on HTTP (`POST /boot`,
   `/save`, `/stay`, ...), for 5 s after the address came.
3. **The saved application:** if nothing was sent, it reads
   `ferrite/ferrite.bin` from USERDATA (on the tablet, when USERDATA
   holds no ext4, CACHE's `FERRITE/FERRITE.BIN`) and checks it against
   the CRC-32 at its start.
4. **The jump:** it puts the image at `0x5000_0000` (its stage), powers
   the WiFi chip off, masks the interrupts, turns the MMU and the caches
   off and jumps there with the bootloader's `r0`–`r2`.

Its rules:

- Without the file, or with a bad CRC, it keeps waiting. A broken
  ferrite.bin costs one restart at most.
- **Volume down** held at power-on, or "test mode" on (`ferrite/stay`),
  keeps the saved application from starting.
- On the console `r` restarts, `f` (tablet) into fastboot, `d` (phone)
  into download mode.

The development loop rests on it: `POST /api/restart` to the running
ferrite, the device comes back to uart_boot, and `exynos4412.ps1 http`
sends the new image into RAM with `POST /boot` in 0.4 s. To keep it,
`fr firmware --host ...` hands the image to ferrite itself with `PUT
/api/firmware`; ferrite writes it as `ferrite/ferrite.bin` (the one
before kept as `ferrite.old`), and at the next power-on uart_boot starts
it.

---

## 4. Then: ferrite.bin starts (the kernel)

ferrite.bin is the firmware of `bsp/exynos4412` (or `bsp/exynos5410`):
the HAL + `bsp/common` + the VM + gfx + text + the network, with the user
mode runtime (`user/rt`), the framework (`lib/*.fr`) and the system's apps
(status bar, launcher, Settings, ...) built into it.

### 4.1 `_start` (the HAL's `startup.s`)

- Keeps `r0`–`r2`, leaves HYP mode (on the A15), masks the interrupts.
- Only CPU0 goes on.
- Turns the MMU and the caches off and, wherever the image was started
  (`0x4000_9000` or `0x5000_0000`), **moves itself to its link address,
  `0x4000_8000`**. This step is required: the code isn't
  position-independent.
- A stack per mode, `.bss` zeroed, VFP/NEON on, `main`.

### 4.2 `main` (CPU0), in order

`bsp/exynos4412/src/main.rs` step by step:

| # | What | Why |
|---|---|---|
| 1 | The version line on the console (`ferrite-xxl 2026.12.06.1, image app ...`) | Which version booted |
| 2 | The MCT timer started, the **MMU** on, **L2** on | No lock or allocation before this |
| 3 | The **heap** (`heap::init`) | `say!`, `Vec`, `Arc` from here on |
| 4 | The PMIC's I²C; the CPU clock if asked (`FERRITE_MHZ`) | Voltage / frequency |
| 5 | The wall clock (from the RTC) | `clock.rs` |
| 6 | **Storage**: USERDATA's ext4 mounted (when its label is ours), `xxl/settings.txt` read | Settings, packages, files |
| 7 | The GIC, the sampler, embassy's time, interrupts on | Interrupt-driven tasks |
| 8 | The **screen** (panel, FIMD, a blank buffer), **touch**, **sound** (playing silence) | CPU0's devices |
| 9 | The **network** starts on CPU3 (`net::start`): WiFi, TCP/IP, the HTTP API | Runs on its own from here |
| 10 | The boot app: `xxl/boot.txt`, else the image's | |
| 11 | **CPU1 and CPU2** started (`smp::start_cpu` → `process_core`) | The apps' cores |
| 12 | The **status bar**, the **launcher**, then the boot app run (`procs::run`) | The first processes |
| 13 | CPU0's own executor: `keys_task`, `buttons::task`, `audio::task`, `display::task`, `touch::task` | The system's side, for good |

`main` never returns: its last line, `embassy::run`, gives CPU0 to its
tasks.

### 4.3 What each core does

| Core | What it does |
|---|---|
| **CPU0** | The system: the screen and the window manager, the GPU player, touch, buttons, the console's keys, the sound mixer, battery, clock, settings, standby |
| **CPU1, CPU2** | Processes: each app is a task on one of them (the one with the fewest) and stays there |
| **CPU3** | The network: the WiFi driver, embassy-net, DNS / SNTP, the HTTP API (`fr run`, `fr ps`, `fr firmware`, ...), the processes' TCP connections |

Each core has an **embassy** executor (async tasks). Whatever two cores
share goes through a `SpinLock` or atomics.

---

## 5. Then: an app's process is born

When `procs::run("com.example.app")` is called:

1. **The package is resolved** (`apps.rs`): the installed `.frx`
   (`xxl/packages/`), else the image's. Its modules in order: the
   framework first, then libraries, the app last. The window kind and
   the permissions its manifest asks for are checked.
2. **The core with the fewest** (CPU1 or CPU2) is chosen, the process
   gets a pid and goes to that core's channel.
3. **The zygote** (`userland::spawn_vm`), as Android's:
   - The first time the kernel makes **pid 0**: it loads `user/rt`'s ELF
     (`RUNTIME`) into a user address space (`0x2000_0000`–`0x4000_0000`).
     The runtime links the framework (quickly from its image on
     USERDATA, `xxl/framework.img`, else from scratch) and **freezes** at
     its `ZYGOTE` call.
   - Every app's process is a **copy** of that frozen zygote
     (`Space::fork`): its pages shared, copied when one writes. So an
     app's start doesn't load the framework again.
4. **The process does the rest itself** (`user/rt/src/main.rs`):
   - asks what to run with the `BOOT` call (modules, screen size,
     density),
   - links the app's modules (`link.rs`: every instruction checked at
     load, so the VM stays memory-safe), loads its native libraries
     (`lib/*.so`) if it has any,
   - `Vm::new` → `vm.start()`: `Program.Main()` runs and the app builds
     its tree of views,
   - and enters the **looper**.

From then on a process sees the kernel only through `svc #0` calls:

| Call | For |
|---|---|
| `BOOT` | What to run |
| `MAIL` | The mailbox: touches, keys, messages, the window's state |
| `SHOW` | A frame (a display list, `ferrite_gfx::wire` words) |
| `SLEEP` | Sleep until the next thing is due |
| `CALL` | `Ferrite.System` / `Files`: settings, files, sounds, the clipboard, Binder, ... (`msg` bytes) |
| `CONNECT` / `SEND` / `RECV` | Network connections (HTTPS is in the process, rustls) |
| `THREAD`, `WAIT` / `WAKE`, `SHARE_*`, ... | Threads, futexes, shared memory |

The kernel trusts no process: it checks every call against the
permissions and checks a frame it receives through and through. A
process that faults (an abort, a bad pointer) ends alone; one stuck in a
loop is taken off the core by the 2 ms tick after its 5 ms turn, and one
that leaves its mail unread for 5 s (an ANR) is ended by the kernel.

---

## 6. In the end: running (from a touch to a frame)

Once booted the system lives in a loop. A finger's touch turning into a
change on the screen:

```mermaid
sequenceDiagram
    participant T as Touch (CPU0)
    participant W as Window manager (CPU0)
    participant P as Process (CPU1/2, user mode)
    participant D as Display task (CPU0)
    participant G as GPU / FIMD

    T->>W: mXT interrupt: a finger at (x, y)
    W->>P: under which window? → its mailbox (in that window's coordinates)
    P->>P: MAIL → looper → the views (OnTouch, Button, Scroller…)
    P->>P: Looper.PostFrame: animations step, views that changed record again
    P->>D: SHOW: the display list (unchanged nodes KEEP)
    D->>D: the list checked, the scene set (which window where)
    D->>G: the list played on the GPU (or in software) into the surface's buffer not scanned
    G-->>D: only the tiles that changed drawn
    D->>G: the FIMD's windows updated at once
    G-->>P: vsync interrupt → VSYNC_US / FRAME_US (the next frame's clock)
```

A little more:

- **Views are in the language.** `View`, `ViewGroup`, the layouts,
  `TextView`, `RecyclerView`, the keyboard, dialogs are written in
  `lib/*.fr` and run in the VM. Each `View` has a **render node** in the
  VM: its own display list, box, matrix, alpha. An animation changes only
  the node's matrix / alpha; nothing is recorded again.
- **A frame is a list of words.** When a process calls `Screen.Show()`
  its whole tree is one `ferrite_gfx::List` (u32 words); `wire.rs`
  carries it to the kernel, unchanged nodes as `KEEP`, images once by
  id.
- **The players.** A list is played either on the Mali-400 / SGX
  (`bsp/common/gpu.rs`) or by the software player (`crates/gfx`); the two
  give the same pixels to rounding. The GPU draws only the tiles that
  changed (`Damage`).
- **Composition is the FIMD's.** Each window (the status bar, the app in
  front, an app in a transition) has two buffers of its own; the FIMD
  scans them over each other as hardware windows. Scaled layers (the
  recent apps, the scale transition) are composed on the GPU.
- **The clock is the vsync.** The FIMD's frame interrupt wakes the
  display task and gives the processes the time through the shared page
  (`Shared`); animations step by it.
- **Apps behind** make no frames (theirs are held); while the recent
  apps show, all of them are frozen.

The network has its own loop: CPU3 answers the HTTP API's requests (`fr
run --host` to install and run a package, `fr ps`, `fr stop`, a
screenshot `GET /api/screen`, ...).

---

## 7. And last: off, restarts, faults

| Event | What happens |
|---|---|
| Power key, short | Standby: no frames, CPU1–3 in `wfe`, CPU3 and WiFi off, the GPU off; CPU0 waits for the power key |
| Power key, 2 s | Off. + volume up: a restart, + volume down: fastboot |
| `POST /api/restart`, Ctrl+X on the console | Settings written, a restart → the chain again: ROM → ... → uart_boot |
| An app faults | Only its process ends; the app in front shows an error dialog (`Input.Notice`) |
| A bad ferrite.bin | uart_boot catches it by its CRC and waits; a new image over HTTP / UART |
| No network and no process left | A restart after 15 s (uart_boot starts the saved application) |

---

## 8. The memory map (physical / virtual)

| Address | What |
|---|---|
| `0x2000_0000`–`0x4000_0000` | **The user window** (virtual): each process's own pages, its own ASID. A fault in the kernel |
| `0x4000_0100` | The bootloader's ATAGS |
| `0x4000_8000` | **ferrite.bin**'s link address (code, data) |
| above | The kernel's heap: drivers, surfaces, the page pool (to processes in 16 MiB pieces) |
| `0x5000_0000` | uart_boot's stage (only before the jump) |
| The end of RAM (phone: the last MiB) | `pstore`: a few lines that outlive a restart |

The kernel's sections are open to privileged mode only; a user page is
writable or executable, never both (W^X).

---

## 9. The tablet and the phone

| | Tablet (eTab 4) | Phone (Galaxy S4) |
|---|---|---|
| Bootloader | U-Boot (`Willow #`), fastboot | SBOOT, download mode (Odin / Heimdall) |
| uart_boot's first wait | 3 s UART | 2 s UART |
| Stand-in storage | CACHE (FAT32) until USERDATA is formatted | None; the firmware formats USERDATA (confirmed by volume up) |
| CPU | 4 × A9, 1 GHz | 4 × A15, 1.1 GHz (the A7 cluster off) |
| GPU | Mali-400 MP4 | PowerVR SGX544MP3 (the stock microkernel) |
| Screen | 1280 × 800, density 1 | 1080 × 1920, density 3 (apps see 360 × 640) |
| Keys | power, volume | power, volume, home / menu / back |
| Firmware | `bsp/exynos4412`, `.\exynos4412.ps1` | `bsp/exynos5410`, `.\exynos5410.ps1` |

Everything else (processes, the VM, the framework, the window manager,
the network, storage) is the same on both, through `bsp/common` and
`crates/`.

---

## 10. On the PC: the same system, no device

`fr sim` runs what comes after step 4 of this chain on the PC
(`crates/cc/src/sim.rs`): the processes, the window manager, the software
player, the same framework. It has a clock of its own, so the same inputs
give the same pixels; `tests/golden.rs` is built on it. The boot chain,
the MMU, user mode and native libraries are the device's only.

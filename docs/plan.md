# ferrite-ui-xxl plan

A redesign of ferrite-ui-xl that follows Android's architecture on bare metal
(first target: Exynos 4412 tablet, 1 GiB, 4× Cortex-A9, Mali-400). No backward
compatibility with ferrite-ui / ferrite-ui-xl: no `.fl`, no object pool, no
global variables, no low-end targets.

## Decisions (2026-11-24)

- New repository; ferrite-ui-xl stays the working reference until this one
  overtakes it. Platform code (BSP, HAL, canvas, display lists, GPU player,
  fonts, images, storage, net) is carried over; VM, pool, widget tree and
  runtime are written anew.
- Language: C#-like, classes only. No global variables and no mutable `static`
  fields: state lives in objects. A program is a `Program` class; the runtime
  creates it and calls its instance method `void Main()`.
- Compiler in Rust, in this workspace. Opcodes and the module format are
  defined once in `crates/format`, used by both the compiler and the VM.
- Views (2026-11-25, replacing "views are native Rust classes"): Android's
  own split. `View`, `ViewGroup`, the layouts and the widgets are framework
  classes written in the language (`lib/*.fr`: updated without a firmware,
  and an app writes layouts and views of its own, drawing in
  `OnDraw(Canvas)`); each view has a native render node in the VM (its
  display list and its box), and recording, the frame's snapshot, playing
  and caching stay in Rust.

## Android mapping

| Android | here |
|---|---|
| Linux processes, threads | one executor per core; a process = VM + heap + looper. Isolation by verified bytecode, not the MMU (single address space, software-isolated processes); moving to the MMU's (phase 8). |
| DEX + Dalvik / ART | typed, register-based bytecode (`crates/format`), load-time verifier, later quickening / threaded code |
| ART GC | per-process heap, precise mark-compact; a GC stops only its own process |
| Zygote + boot image | framework classes loaded once, shared read-only |
| Binder | typed messages + service handles between processes |
| system_server | native Rust services first (activity, window, package managers) |
| HWUI UI thread + RenderThread | the process records display lists; CPU0 plays them (one GPU, one player; ferrite-ui-xl's `dl` + player) |
| SurfaceFlinger + HWC | a surface per window: the FIMD's windows scan them, the GPU composes only what they can't show ("Windows and the compositor" below) |
| WindowManager | native Rust on CPU0: windows, order, focus, insets, touch routing, transitions |
| Looper / Activity | `Program.Main()` then the process looper (input, timers, IPC) |
| Launcher, SystemUI, Settings | apps written in the language |

## Design rules

- Registers have one kind (primitive or reference) for a whole method; the
  compiler keeps them apart, so a method's GC map is one bitmap. Frames start
  zeroed (references null).
- References are handles (index into a per-heap table), so compaction moves
  objects without touching anything but the table.
- One thread per process at first; parallelism is between processes.
  Then the language's threads as green threads (docs/threads.md).
- A fault kills its process (a crash dialog), exceptions come later.

## Phases

Order changed from the first draft: the language and VM come before the
platform port, so the render tree is ported once, onto the new view model.

1. **Language + compiler** (`crates/cc`): lexer, parser, type checker,
   register allocation, GC maps, module writer. Host tests.
2. **VM core** (`crates/vm`, `no_std` + alloc): loading, linking, vtables,
   verifier, interpreter, strings, arrays, precise GC, faults, natives.
   Milestone: `Program.Main()` on the host and on the board's console.
3. **Platform port**: workspace crates for the BSP (exynos4412, sim) and the
   device-agnostic platform (types, clip, lcd, canvas, dl, player, fonts,
   images, jpeg, storage, net, perf). Milestone: a native test scene through
   dl + player on the sim and the board.
4. **Processes + scheduler**: process = VM + heap + looper, an executor per
   core, preemption at safepoints (backward branches, calls) by an
   instruction budget, IPC, activity manager (start / kill / crash), boot
   image. Milestone: a program in an endless loop doesn't stall another; a
   crash kills only its process.
5. **UI + window system**: native views per process, invalidate / dirty,
   a display list per window, playback per window on CPU2, compositor,
   input dispatch (touch → gestures → focused window), animations, keyboard.
   Milestone: a launcher and two apps, switching; golden tests per window.
6. **Services + system apps**: files, settings, net / HTTP (the apps'
   requests: `Ferrite.Http`, 2026-12-03), audio, GPS,
   package manager (install = verify + optimize), permissions, status bar,
   Settings, setup.
7. **Performance** (ongoing): inline caches, quickening, threaded code,
   generational / concurrent GC, AOT to ARM (design and steps:
   `docs/aot.md`).
8. **Processes isolated by the MMU** (2026-12-03): each process in user
   mode with its own page tables, the firmware a kernel; then native
   libraries. "Processes isolated by the MMU" below.

## Windows and the compositor (design, 2026-11-25)

Not built: phase 5's second half. Android's split: the window manager
decides (which windows, where, in what order, who has the focus, how a
change is animated), the compositor shows (SurfaceFlinger with its
hardware composer). Both are native Rust on CPU0, beside the touch task.

### A surface

- A window hands over display lists, not pixels: `View.ShowNode` ends a
  frame (an `Arc<List>`, a snapshot with its nodes), as now
  (`procs::show`). Android's buffer queue is one slot here: the newest
  frame wins.
- A surface is that slot, two buffers of pixels and what the player keeps
  for the window. The buffers are premultiplied ARGB, uncached, on whole
  pages, sides multiples of 16: the same block is a GPU target, a FIMD
  window's picture and a texture (the HAL's `Target`, `Overlay`,
  `mali::texture` agree on this). CPU0 plays the window's newest list
  into the buffer not shown, by the GPU, with today's damage (a tile is
  rendered only if its number changed; `Damage::held` is by buffer
  address already), then switches.
- So the system draws a window without its app: a hidden window's
  buffers are freed and made again from its list (one whole frame, 2-15
  ms measured for the examples); a busy, stopped or crashed app's window
  still slides, fades and scales with the pixels it has.
- App windows are always the screen's size (1280x800: 4.1 MB a buffer,
  8.2 MB while shown). Bars and the keyboard lie over the app, which is
  told the insets (Android's edge-to-edge): no surface is resized when
  the keyboard comes. A status bar of 1280x32 is 164 KB a buffer.
- A window is opaque (cleared to its CLEAR, as now) or not (cleared to
  transparent; the GPU's blend is premultiplied already, so the alpha it
  leaves is the window's coverage: to check on the board with our two
  programs).

### Composition: the FIMD first, the GPU when it must

The window manager gives the compositor a scene: layers from the bottom
up, each a surface with its place, crop, alpha, matrix and whether it is
opaque.

- Direct (Android's HWC "device" composition): a layer moved by whole
  pixels, with a plane alpha, cut by the screen's edges is a FIMD window
  scanning the surface's front buffer. Window 0 is the bottom one (a
  screen-sized buffer, `Fimd::show`), windows 1-4 lie above it
  (`Fimd::set_overlay`: premultiplied, a plane alpha, the part off the
  screen cut off; ferrite-ui-xl's `lcd_layers.rs` ran four of them on
  this board). Nothing is drawn: a move or a fade is register writes,
  and a frame's changes go out under one `hold_updates` /
  `release_updates`, so they appear at the same vsync.
- By the GPU ("client" composition): a scene the windows can't show (a
  scale or a turn, more than five layers, a dim or a rounded corner over
  a window). The layers that don't fit, at first all of them, are drawn
  into the screen's two buffers (today's framebuffers, window 0), each
  a quad of its front buffer (`ui_flat`; bilinear when scaled); the
  frame starts at the topmost opaque layer that covers the screen. That
  frame is a gfx list with one new op, `SURFACE id` (under the matrix,
  alpha and clip, as a NODE): a dim, a shadow, a rounded clip are
  ordinary ops between the layers, damage works by tile as for any list
  (a surface's content number is in its draw's number), and the software
  player does the same on the host. (The op is in: both players take the
  nearest pixel, as for images, until images are filtered too.)
- What it costs, from the measurements above: direct, nothing over
  today (a window's frame is its own tiles, once). By the GPU about 3.1
  ms for each changed screen (a whole-screen texture), 1.3 ms more a
  screen of overdraw past two: a flung list would go from 4.35 to about
  7.5 ms a frame if it were composed every frame. So the steady screen
  (an app, the status bar, the keyboard) is never composed by the GPU;
  only a transition is, for as long as it lasts, while the apps mostly
  stand still.
- Without the GPU (its self-test failed): the software player plays into
  the surfaces; a scene the FIMD can't show is changed to one it can (a
  scale becomes a fade).

### Frames in time

- The FIMD's frame interrupt (the HAL sleeps on it in `wait_vsync`)
  wakes the compositor's task at each vsync, instead of the scan address
  polled every 500 us (done in step 2: the VM gets the last vsync's time
  and the period rather than a message per frame). It is also the frame clock: the compositor sends
  the frame's time to each visible process waiting in `Looper.PostFrame`
  (Android's Choreographer; `Vm::frame_us`'s 16.7 ms stays for the host
  and the tests). A hidden window gets none: its animations stand still
  and cost nothing.
- A list is played when it comes, not at the vsync; its window's
  registers are written when it is done and apply at the next vsync. A
  buffer is drawn again only once the FIMD scans the other one, as now.
- A change of several windows (the keyboard comes and the app's insets
  change) is held until each window's frame for it has been played, with
  a time limit.

### The window manager

- A table of windows (pid, type, surface, state), one window a process
  at first; a dialog or a menu inside an app is views in its window.
  Types in order from the bottom: app, keyboard, status bar, system (a
  crash dialog). The type is in the package's manifest; any but `app`
  needs a permission.
- Focus: the top app (keys go to it, later to the keyboard's target).
  A touch goes to the topmost layer under the finger that takes input,
  through the layer's place and matrix, in the window's coordinates, and
  stays with that window until the finger lifts. This replaces
  `procs::foreground`.
- Transitions are the manager's, of layers, not the apps': a slide or a
  fade stays direct; a scale (opening from an icon, the recent apps) is
  composed by the GPU. The curves are `Animation.fr`'s, in Rust.
- To an app: the window's size (`Screen.Width` / `Height`), its insets,
  shown / hidden as messages. Starting, home, back, recent apps are the
  activity manager's (phase 4), which calls the window manager.

### Where the code goes

- `crates/wm` (`no_std`, tested on the host): the windows, their order,
  focus, the hit test, transitions; a scene out of it and which layer
  goes to which FIMD window or to the GPU. With gfx's software player it
  is the host's compositor (the sim; golden tests of a window and of the
  whole screen).
- `crates/gfx`: `op::SURFACE`, `Draw::Surface`.
- `bsp/exynos4412`: `gpu.rs`'s `Player` is split in what all windows
  share (the GPU, the programs, the glyph atlas, images' textures) and
  what a surface keeps (gfx's `Scratch`, the kept shapes, coverages and
  texts, the frame count). Today a kept thing is dropped by the first
  frame that doesn't draw it: two windows through one player would throw
  out each other's. `display.rs`'s task becomes the compositor
  (`compose.rs`), surfaces and their buffers `surface.rs`, `touch.rs`
  asks the manager. `GET /api/screen` blends the scene in software
  (`?pid=` one window).
- The HAL: the frame interrupt as an embassy wake on CPU0; maybe window
  0 placed like an overlay (two apps sliding side by side otherwise take
  windows 1 and 2). Step 3 needed neither: one app moves over the other,
  which stays on window 0.

### Steps

1. Surfaces: the player split, a surface per process, its frames played
   into its own buffers, window 0 showing the top app's. What the screen
   shows doesn't change; hidden windows give their buffers back. Done
   (2026-11-25, below); `SURFACE` of step 4 with it, in gfx and both
   players, drawn by no list on the board yet.
2. A second window: the status bar (an app, `examples/statusbar`) on a
   FIMD window, insets, touches by the hit test, the software screenshot;
   the frame interrupt and the frame clock. Done (2026-11-25, below);
   the windows' bookkeeping is in `procs.rs` until step 3's `crates/wm`.
3. The manager: order, focus, switching between apps with slides and
   fades (registers only). Done (2026-11-25, below): `crates/wm`.
4. `SURFACE` and the GPU's composition: opening and closing by scale,
   the recent apps; the host's compositor with the sim. Done but the sim
   (2026-11-25, below): `ferrite_wm::compose` is the host's compositor
   too (gfx's software player), tested there; a host window for it is
   step 5's.
5. Phase 5's milestone: a launcher and two apps, switching; golden tests
   per window and of the screen. Done (2026-11-25, below): the launcher,
   switching, closing an app in the recent apps, the sim (`fr sim`) and
   its golden tests.

### Open

- Views that cache what they draw: decided 2026-11-25 (the user: view
  layers), done as `View.Layer` (below). Open: playing a layer on the
  GPU (render to texture) instead of in software, worth it when layers
  change often.
- The CPU's part of a frame (`List::render`: 1-8 ms) is all on CPU0.
  When that is short, a window's list could be turned into triangles on
  its process's core, the GPU's frames still one after another.
- A dim behind a dialog as a FIMD window of one colour from a register
  (`WINxMAP` with a plane alpha: no buffer); the HAL has it for window 0
  only, untried for the others.
- How many hidden windows keep a buffer for a quick return (4.1 MB
  each), against playing their list again.

## The second board: Galaxy S4, Exynos 5410 (2026-12-02)

The user's choice: the phone (GT-I9500) as a board of its own, beside the
tablet, integrated whole, step by step, the GPU used. Its HAL is the
user's `exynos-5410-rs` (MIT), here as the submodule
`vendor/exynos_5410_rs` (changed there, its `main` pushed, then the
pointer here, as the 4412's).

What differs from the tablet:

| | tablet (`bsp/exynos4412`) | phone (`bsp/exynos5410`) |
|---|---|---|
| CPU | 4 × Cortex-A9, 1000 MHz | 4 × Cortex-A15 (+ 4 × A7, not coherent with them: unused) |
| RAM | 1 GiB | 2 GiB (0x40000000..0xBFD00000); the GPU reaches the first GiB |
| screen | 1280 × 800, ~149 dpi, LVDS | 1080 × 1920 portrait, ~441 dpi, MIPI DSI (S6E8FA0), FIMD1 |
| GPU | Mali-400 MP4 | PowerVR SGX544MP3 (the stock microkernel, our shaders: `exynos_5410_usc`) |
| touch | Atmel mXT | Synaptics RMI4; touch keys (menu, back); home, power, volume keys |
| audio | WM8758 on I2S0 | WM5102 behind the ES325 on I2S0 (IDMA) |
| power | MAX77686, MAX17040, MAX8903 | S2MPS11 (and its RTC), MAX77803, MAX17048 |
| WiFi | BCM4334 | BCM4335 |
| boot | U-Boot, uart_boot | SBOOT boots uart_boot from BOOT (a boot image) |

Decisions:

- **Code shared, not copied.** What is not the board's (`out`, `version`,
  the image's build script, then storage's files, `procs`, `apps`,
  `settings`, the processes' task, the HTTP API, ...) moves to
  `bsp/common/`, each BSP including it by `#[path]`; the names that
  differ (`SpinLock`, `print!`, `cpu`, the restart's `BootMode`, ...)
  come from the BSP's own `hal` module. Moved when the phone needs it;
  moving changes nothing on the tablet (both build from the same file).
- **Cores as on the tablet:** CPU0 the system (display, touch, keys),
  CPU1-2 the apps, CPU3 the network; the A7 cluster stays off.
- **Density.** The phone's pixels are 3 times as dense: a window is laid
  out in its own units (Android's dp, Flutter's logical pixels), 360 × 640
  on the phone, the screen's pixels on the tablet (density 1), and played
  under a scale of its density, text rasterized at that size (not a
  picture scaled up); touches divided by it. The apps and the framework
  stay in their units; layouts that need it (Settings' two panes) follow
  the width as Android's do (one pane under 600 units).
- **The GPU player.** The Mali player (`bsp/exynos4412/src/gpu.rs`) is
  two things: a GPU-free half (a list's draws into batches of
  triangles, solid or textured, blended over or destination-in; the glyph
  atlas; the tiles' numbers that say what changed; the shapes kept from
  frame to frame) and the Mali's half (textures, programs, frames in
  strips). The first half moves to a crate of its own, tested on the host
  against the software player by a reference device; each board writes
  the second: the Mali's (the tablet measured the same before and after),
  the SGX's. The HAL's SGX API is a small 3D API now (`drivers::gpu`:
  the screen triple buffered, at most 16 draws a frame, textures written
  once); what the player needs is added to it: any buffer as the target
  (a window's surface, a layer), vertices and indices a frame, many
  draws, textures updated in place (the atlas), only the tiles that
  changed (a tile no triangle reaches keeps its pixels).
- **Firmware files** (Broadcom's WiFi, the ES325's, the SGX's
  microkernel): proprietary, never committed. The WiFi's are on USERDATA
  (`system/`, as uart_boot keeps them); the others are copied from the
  HAL's repository into the ignored `bsp/exynos5410/firmware/` and built
  into the image.

Steps (each measured on the phone):

1. **Boot:** console, MMU, the heap over most of DRAM, the image's app on
   the VM, its output on the console. Done 2026-12-02, measured: sent by
   uart_boot's `POST /boot` (1.6 MB in 0.5 s), the heap 2000 MiB, CPU0 at
   SBOOT's 800 MHz, the RTC's time, USERDATA (9160 MiB, ours) mounted,
   `examples/hello` loaded on CPU1 in 38 ms and run right (1 021 362
   steps in 34 ms, 29 steps/us), the restart 15 s after it.
2. **Storage and processes:** USERDATA (`xxl/`), packages, the processes
   on CPU1-2, settings, the RTC's clock.
3. **The screen:** the panel, a surface per window on FIMD1's windows,
   the window manager, the software player; touch, the keys (home: home,
   back key: back, menu: the recent apps); density. The screen came
   2026-12-02: the tablet's `display.rs` is both boards' now
   (`bsp/common/display.rs`: the window manager, the surfaces, the frames
   and the planes), each board's `screen.rs` what differs (the panel,
   the frame interrupt, the FIMD's windows, standby); the phone's HAL
   got `fimd::set_window` (any window a premultiplied ARGB layer with a
   place and a plane alpha) and `hold_updates` / `release_updates`.
   Measured: the panel up again from SBOOT's in 441 ms (its calibration
   read first), a vsync every 16 680 us (the frame interrupt on combiner
   18), the status bar and the launcher drawn at boot and a transition
   played on FIMD1's windows (316 ms, 16 frames); a frame of the launcher
   in software 13 ms. The screen seen over the console: Ctrl+S,
   `tools/screen5410.py`. Then touch and the keys (the HAL's
   `input::Input`: the Synaptics' 1080 x 1920, 10 fingers; home, menu:
   the recent apps, back: out of the recent apps, else Android's back,
   `Window.Back`: a dialog canceled, the keyboard hidden, else the app
   behind the launcher, `Screen.ToBack()`) and density
   (`Vm::density`, the phone's 3: the apps see 360 x 640 units, what
   they record is in pixels, so the lists' fast ways stay and text is
   drawn at its size in pixels; the status bar 32 units, as on the
   tablet). The launcher, the status bar and Settings laid out for a
   narrow screen (2026-12-02, under 600 units as Android's: the bar the
   time and the battery, the phone's keys being home and the recent
   apps; four columns of 56-unit icons; Settings' sections a page each,
   a back arrow and the back key, `Window.OnBack`, its text three
   quarters of the tablet's). Checked on the phone page by page through
   `POST /api/send` (touches and the back key); the tablet's pictures
   the same (the golden tests).
4. **The network:** WiFi on CPU3 (embassy-net over the BCM4335), the
   HTTP API, `fr run --host`; `fr firmware` with uart_boot booting the
   saved firmware from USERDATA.
   The network came 2026-12-02: the tablet's `net.rs` and `settings.rs`
   are both boards' now (`bsp/common/`: the settings, joining, scans,
   DHCP, DNS, SNTP, the HTTP API), each board's `wifi.rs` the chip (the
   tablet's BCM4334 on SDHCI, the phone's BCM4335 on DW MMC: power,
   `bring_up`, the host wake line), `screen::set_backlight` the
   brightness. The phone's HAL got `embassy::wifi` (feature `wifi-net`,
   the tablet HAL's adapter) and the BCM4335's `enable_host_wake` /
   `has_pending`; the host wake line's edges are seen by its EINT
   pending bit, polled every 250 us while it stays masked (EINT16-31
   share an SPI with the keys' handlers). `system/wifi.txt` may be
   uart_boot's two lines (name, password). Measured: joined in 3.3 s
   (WPA2, -46 dBm), DHCP, SNTP; `fr ps`, `fr packages`, `fr run --host`
   (the framework and `examples/list` installed and run over WiFi).
   Then uart_boot boots the saved firmware (the HAL's `uart_boot`:
   `ferrite/ferrite.bin` read and checked in 82 ms, started 5 s after
   WiFi's address unless asked to stay: volume down, the key `s`, an
   image sent, any `POST`; `POST /save`, `httpboot.py --save`), so `fr
   firmware --host 192.168.88.160` replaces what the phone boots; on
   BOOT since 2026-12-02 (a restart: uart_boot's WiFi up in 6.2 s, the
   window, the saved firmware read and started). Left: `GET
   /api/touches` and the sampler not on the phone; the DNS answer from
   the router's server failed once (a second try at the next sync).
5. **The rest of the board:** battery and charger, power key and standby,
   sound (WM5102 + ES325, the mixer), the vibrator, the A15's clock and
   the thermal governor. Came 2026-12-02:
   - The battery: `bsp/common/battery.rs` both boards' (each board's
     `fuel.rs` reads its gauge and charger: the phone's MAX17048 and
     MAX77803); at boot 3780 mV, 40 %, charging.
   - The keys and standby: the phone's `buttons.rs` as the tablet's
     (power: standby, held 2 s off, with volume up a restart, down
     download mode; volume steps; the screen's timeout); standby by the
     HAL's `standby::enter` (panel and touch off, 200 MHz, `wfi` until
     the power key; the shared `standby` parks the cores and puts WiFi
     to sleep), the FIMD's windows set anew after (`screen::standby`
     says so). 40 s asleep 97 %, the panel on again in 420 ms. WiFi
     rejoins after: `net` drops the chip before it starts it again (the
     BCM4335's driver has one frame buffer).
   - Sound: the WM5102 on SPI2, the ES325 in passthrough (Android's
     `es325_fw.bin` from USERDATA's `system/es325fw.bin`, put there by
     uart_boot's `POST /system/`; loaded a piece at a time between the
     tasks: the HAL's `Es325::begin_boot` / `load` / `finish_boot`),
     I2S0 a slave fed by its IDMA from a 4096-frame ring in the audio
     subsystem's RAM; up 4.5 s after boot. The ring is refilled from
     CPU0's MCT local timer interrupt every 10 ms, 43 ms ahead (a task
     was starved by frames drawn in software: heard distorted); a sound
     that starts goes into the ring ahead at once. The speaker muted
     after 1 s of silence (its hiss at a high volume, heard), on again
     with a sound. The speaker only: the headphones wait on the HAL's
     open question about the headset's ground.
   - The vibrator: `Ferrite.Vibrator` (Android's: `HasVibrator`,
     `Vibrate(ms)`, `Cancel`; the `System` trait's `has_vibrator` /
     `vibrate`), a long press's 25 ms buzz (`GestureDetector`); the
     phone's `vibrator.rs` (the MAX77803's haptic driver on PWM 0, a
     CPU0 task). Felt.
   - The clock: voltage scaling on (the ASV table: 800 MHz at 900 mV,
     SBOOT's 1.0 V before), the HAL's thermal `Governor` (the kernel's
     trips) polled by CPU0; SBOOT's voltage back before a restart. The
     ceiling stays SBOOT's 800 MHz: faster needs more voltage than SBOOT
     set, which the HAL doesn't do (the plan's step 7).
6. **The GPU:** the player's shared half out of the Mali player, the
   HAL's SGX API grown, the SGX's half; the GPU composes the scaled
   layers. Done 2026-12-02:
   - The player is one file, `bsp/common/gpu.rs`, over the board's
     `gpu_hw.rs`: the GPU's runtime (the same calls on both), its texel
     formats, whether it renders only the tiles that changed
     (`PARTIAL`), whether its targets keep alpha (`ALPHA`), whether it
     has one-byte texels (`COVERAGE`), its start; the tablet's is the
     Mali as before (built and run unchanged).
   - The HAL's `sgx_ui` (feature `heap`): the Mali runtime's shape on
     the SGX: all of DRAM mapped for it (a target or a texture
     anywhere), a frame one render of the whole surface, more than 64
     draws as further renders over what the one before left, programs
     from `exynos_5410_usc` compiled by the phone's `build.rs` (`ui_flat`
     and `ui_solid`, the tablet's). Its own 96 MiB in `.bss` (DRAM's
     first GiB, the HAL's uncached view), the SGX's stock microkernel
     built into the image from the ignored `firmware/sgx/` (none: the
     software player).
   - Measured on the phone: the self-test passes once the viewport is
     half a pixel up and left (the SGX's pixel corner); Settings and the
     launcher within 8 levels of the software player (98% of pixels
     equal), the recent apps' scaled cards composed by it (minified
     texels sampled nearest: the SGX's strided textures). The
     launcher's frames 9.6 ms to draw against 38 ms in software. A
     cached framebuffer is written out and dropped from the caches when
     made and after the CPU draws (zeroes written back later landed
     over the GPU's pixels).
   - Alpha (2026-12-02): the targets keep it after all (the PBE writes
     four bytes, the blends compute alpha); it was lost where a render
     loaded what the one before left as XRGB. Loaded as BGRA, layers and
     clip paths play on the SGX: `examples/layers` held still the same
     as the software player's to 8 levels but 3 pixels; the no-alpha
     fallback gone.
   - Standby (2026-12-02): the SGX's clocks stopped (its gates closed,
     VPLL off; the domain on, its state kept: the HAL's `power_down`),
     started again on waking: 0 Hz while asleep, frames by the GPU after
     (348 s asleep, 99 % in `wfi`).
   - Only what changed (2026-12-02): the ISP renders only the tiles
     something is binned to when told not to process empty ones (the
     HAL's `Scene::skip_empty`), binning by blocks of 2 x 2 tiles. The
     TA's region clip (GL's scissor) drew nothing with any words tried,
     so the player cuts its triangles to the box of blocks that changed
     (`gpu.rs`'s `cut`, `blocks`; the board's `gpu_hw::BLOCK`) and covers
     the box with the clear first. Measured: a square sliding on a still
     screen 178 tiles a frame of 8160, the GPU 1.1 ms instead of 4.2,
     the CPU 2.2 ms a frame instead of ~9.6; the screen after, Settings
     after a fling, the layers scene after 30 ticks the same as the
     software player's; partial and whole GPU frames of the recent apps
     the same.
7. **Speed:** the VM on the A15 (`examples/bench`). The clock stays
   SBOOT's 800 MHz (the user's choice, 2026-12-02: faster and a higher
   voltage heat the phone).
   - Measured 2026-12-02 at 800 MHz: the bench 1.70-1.85 s, the
     tablet's last at 1000 MHz 1.90 s: the A15 ~1.25 times the A9 a
     cycle. A case's time is steady within a build (a few ns) but moves
     between builds with the code's layout: `static` 4.4 / 11.7 ns,
     `frame` 244 / 186, `virtual` 168 / 172 / 238 (functions aligned to
     64 bytes: no steadier, dropped). The A15's event counters (branch
     mispredictions, refills) read 0 on the S4: its debug signals are
     off (a production phone), only the cycle counter counts. So the
     interpreter has no fault of the A15's own to fix; what would help
     both boards is fewer instructions (the inliner, the threaded
     handlers), measured as before.
   - 1100 MHz (the user's choice, 2026-12-03): the HAL's
     `cpufreq::raise_ceiling` allows a level past SBOOT's only where
     this chip's ASV voltage is no more than SBOOT's (1100 MHz here at
     1.0 V, SBOOT's; below 20 °C the cold offset stays capped at it);
     set at boot (`main.rs`'s `MHZ`), the thermal governor's ceiling
     after. The bench 1.77 -> 1.25 s (35 -> 50 instructions a µs).
   - The VM's share of a real app's frames (2026-12-03, 1100 MHz;
     `/api/status`'s `busy_us`, flings sent as touches): `examples/scroll`
     6 flings, 238 frames: the VM 89.6 ms in all (0.38 ms a frame, 0.7 %
     of a core, 240 K instructions); `examples/list` (RecyclerView, rows
     bound as they come in) 6 flings: 34.8 ms, 397 K instructions. A
     frame is the display's: 6.3 ms on CPU0, 4.5 of it the SGX's run.
     The interpreter's cost per instruction (the bench: a call and its
     return ~145 cycles, nine registers saved and four spilled in
     `call`; `new` ~260; `getf` four dependent loads and five checks)
     matters for apps that compute, not yet for the UI's frames.
   - Cheaper `new`, fields and calls (2026-12-03): `tc`'s `new` reads
     the class's slots from `Vm::slots` (one read; `Table::get` went
     through the base's patches) and zeroes a small object inline (was
     a `memclr` call); `Heap::get` / `set` / `class_of` without the
     arena's bounds checks (a live handle's block lies in the arena,
     which only grows); `call` copies the arguments from the caller's
     registers, one comparison while `regs` fits (it never grows past
     `max_regs`; growing is cold), the frame written before the loops
     (~90 -> ~75 instructions, fewer spilled). Phone at 1100 MHz: `new`
     189 -> 152 ns, `new[2]` 115 -> 92, `field` 46 -> 43, `virtual` 126
     -> 119, `string+` 584 -> 527; `frame` 127-144 (as before, by the
     build's layout); the bench 1.25 -> 1.17 s. What a call costs now is
     its frame through memory (`Vm::frames`, `Vm::code` written and read
     again): a change of the frame's form, not of the handler.
   - The GPU hides what opaque draws cover (2026-12-03). Measured first
     (`gpu_hw::stats`): a scroll frame is one render of ~18 meshes, the
     SGX 5.1 ms for ~2800 tiles, 4.2 ms for a whole empty screen (the
     background object's texel each pixel); at 266 MHz 6.4 ms: ~80 % of
     it the cores' (350 MHz, the driver's default). The draws carried no
     depth, so the ISP shaded every layer of every pixel. Now (the SGX:
     `gpu_hw::DEPTH`) each item has a depth by its place in the list,
     the opaque plain triangles (all three alphas 1; the clear's
     rectangle) go first in one mesh, `Blend::Off`, writing depth
     (`LessEqual`), the rest in the list's order testing it (the HAL's
     `Draw::depth`, the programs' `depth` at pa2): PowerVR's hidden
     surface removal runs no pixel program under an opaque one. Only
     when the frame is one render (`MAX_MESHES`, 64; a second render
     starts from the background's depth). Phone, `examples/scroll`
     flung: the SGX 5.1 -> 2.5 ms a frame, the CPU's frame 7.2 -> 4.8
     ms; the launcher and Settings the same as the software player's
     but for the clock and the battery's figure changing between the
     shots, the layers scene and the recent apps as they were.
   - The rates by load (2026-12-03), as Android's: `dvfs.rs`. The CPUs
     every 20 ms by the busiest core's share awake (the HAL's `load`:
     the time in `wfe` / `wfi`), the rate that makes it 75 % busy, the
     fastest from 90 %, down after 4 samples, 600 MHz the floor; the GPU
     by its share of each 50 ms (`gpu_hw::ran` after each frame, the
     SGX idle then: VPLL relocked, `g3dfreq`), up past 50 %, down under
     35 % as the slower rate would see it, the slowest after a pause; a
     touch holds both at the fastest for 200 ms. Each rate at this
     chip's voltage: the GPU's (ASV `g3d_asv_volt_info`, group 3 here)
     350 MHz at 950 mV, below SBOOT's 1000; 480 and 532 MHz would need
     1062 and 1100 mV, so not allowed (the user's call). Phone:
     `examples/scroll` flung (by `/api/send`, no touch boost): the CPUs
     at 600 MHz, the SGX at 177, every frame at its vsync (8.7 ms to
     draw instead of 4.8); the layers demo 60 frames a second, the SGX
     mostly at 266.

## Processes isolated by the MMU (design, 2026-12-03)

Being built: phase 8 (steps 1-11 done: threads, HTTP in the process, shared memory, Binder, no instruction budget, "Progress" at the end of this
section). Until it is done a process is isolated only by its bytecode
being checked (`link.rs`); everything runs in SVC mode in one address
space. To run native code (an app's own `.so`, Android's NDK) the
isolation has to be the hardware's, as Android's is: each process in
user mode (USR) with its own page tables, the firmware a kernel it
reaches only by `svc`. Native code is the goal; the step there is
moving the whole process (VM, heap, framework, app) into user mode,
Android's way (ART lives in the app's process, not in the kernel).

### The split

| kernel (SVC, privileged, the firmware) | a process (USR, its own address space) |
|---|---|
| drivers, storage, net stack, TLS + HTTP (first; later sockets only) | the VM, its heap and GC, the app's modules |
| the process table, mailboxes, the scheduler, page allocator | the framework (`Base`: first loaded per process from `framework.img`, later shared pages, the zygote) |
| the window manager, surfaces, the players (software, GPU), compositor | recording display lists, measuring text (its own FreeType) |
| the audio mixer, settings, packages, permissions | decoding images (PNG / JPEG) and sounds (WAV): untrusted bytes, so not in the kernel |
| FreeType for the players' TEXT | later: the app's native libraries, its threads |

The boundary is the one the VM already has: `ferrite_vm::System`,
`Files`, `Host` and what `bsp/common/process.rs` / `procs.rs` do for a
process (mail, waits, `show`, HTTP, sounds, the clipboard). Each becomes
a call; the sim keeps calling them directly, so golden tests stay as
they are.

### Memory

- **The user window:** `0x2000_0000..0x4000_0000` (512 MiB of virtual
  addresses a process), on both boards: unused there (the SFRs end
  below; to check against both manuals in step 1). The kernel's map
  stays the identity it is; that range becomes fault in it.
- **Page tables:** a process's L1 table (16 KiB) is a copy of the
  kernel's (global entries) plus its own coarse L2 tables (4 KiB pages,
  non-global, its ASID) over the window, as Linux on ARMv7 without LPAE.
  ASID = the process's slot (16 processes, 8-bit ASIDs: no rollover).
  The switch: Linux's `cpu_v7_switch_mm` (`proc-v7-2level.S`).
- **Kernel memory privileged:** the kernel's sections from AP full
  access to privileged only (AP 01). The A9 has no PXN / PAN: the user
  window in domain 1, the DACR at no access while in the kernel, client
  while in user mode (Linux's `CPU_SW_DOMAIN_PAN`), so the kernel can't
  run or touch user pages by mistake. It reaches them on purpose by
  walking the process's table to the physical page and its identity
  address (`copy_in` / `copy_out`, ranges checked first).
- **Pages:** a page allocator (4 KiB frames) over memory taken from the
  global heap at boot; a process maps by asking (`map`, `unmap`,
  `protect`), a limit each. W^X: a page writable or executable, never
  both; `protect` to executable cleans the D-cache and invalidates the
  I-cache (inner shareable) itself.
- **A process stays on its core** (it does already): its TLB entries
  are that core's, a change to its map invalidates by ASID there.

### Running a process

- **Entering user mode from an embassy task:** a process's task calls
  `enter_user(&mut Context)`: saves the kernel's callee-saved registers
  and stack, restores the process's (r0-r15, CPSR, VFP d0-d31, FPSCR),
  `rfe`. Any exception from USR (SVC, IRQ, abort, undefined) saves the
  process's registers into its context and returns from `enter_user`
  with the reason. The task then handles a call (awaiting if it has to:
  a wait for mail is the task sleeping, as now), kills on a fault, or
  yields when its time is up. The executors, the IRQ handling and every
  kernel task stay as they are.
- **Preemption by time:** the core's timer (MCT) ends a turn after
  ~5 ms of user time, as `SLICE` does by instructions now; a woken
  process takes the core sooner (`procs::woken`). The VM's instruction
  slices stay for the sim (the same inputs, the same pixels).
- **Calls:** `svc #0`, the number in r7, arguments r0-r5, results r0-r1
  (Linux's EABI). Numbers and the structures passed in a crate of their
  own, `crates/abi` (`no_std`), shared by the kernel and the runtime.
  The clock (`VSYNC_US`, `FRAME_US`, the wall offset) on a read-only
  page mapped into every process (Linux's vDSO data page): no call for
  the time.
- **A fault in a process** (abort, undefined, a call with a bad
  pointer) kills it with a notice and its registers in the log, as a
  VM fault does now; never the kernel.
- **Permissions are the kernel's:** native code can make any call, so
  `settings`, `internet`, ... are checked at the call, not in the VM.

### Frames, images, text

- **A frame:** the list's `u32` words, its nodes (box, matrix, alpha,
  the node's list) and the images it draws by id, copied into the
  kernel at `show` (a few KiB a frame), as the frame is today an
  `Arc<List>`. A list's nodes then reference kernel copies, kept while
  unchanged (the layers' and the players' caches stay keyed as they
  are).
- **A list is hostile input now:** `List::render` and both players
  must not panic, loop or allocate without bound on any words (depth
  of nodes, clips, layers; sizes): fuzzed on the host (cargo-fuzz)
  before the switch.
- **Images:** decoded in the process into a buffer the kernel gave it
  (pages mapped in both), sealed read-only at the first `show` that
  draws it: no copy of pixels per frame.
- **Text:** measured in the process (its own FreeType and glyph cache,
  the fonts' pages shared read-only), drawn by the kernel's.

### The runtime

`user/rt` (`ferrite-rt`): the user-space program a process starts as
(Android's `app_process`): the VM, the framework image read, the
intrinsics on calls, an allocator (TLSF) over pages it maps, the looper.
An ELF linked at the window's start for the firmware's target (the
built-in `armv7a-none-eabihf` without frame pointers, build-std; no
privileged instructions), built by the firmware's `build.rs` and carried
in its image (`RUNTIME`); its pages shared by every process (step 7:
each a copy of the zygote). The kernel's loader maps
its segments (`ET_EXEC`, fixed addresses: a few lines, no relocations).

### Native libraries (the goal)

A package's `lib/*.so` (`ET_DYN`, `-fPIC`): loaded by the runtime in
user space (its own small linker: `R_ARM_RELATIVE`, `ABS32`,
`GLOB_DAT`, `JUMP_SLOT`), mapped RW, relocated, `protect` RX. An
`extern` method of the app's classes bound to a symbol of its `.so`
(JNI's `RegisterNatives` by name, as natives are resolved now); the
native gets an `Env` (calls back into the VM) and handles, never heap
addresses (the GC moves objects); arrays pinned for the call. A crate
`ferrite-ndk` for natives in Rust, a header for C. A native that hangs
is preempted; one that faults kills its process.

### Steps

Each step ends working on the tablet, the sim and goldens unchanged; the
phone follows once the tablet runs it (step 9).

1. **User mode in the HAL** (`vendor/exynos_4412_rs`): `mmu`: kernel
   sections privileged, the window fault, per-process L1 tables, L2
   tables, ASIDs, domains / DACR; `user`: `Context`, `enter_user`, the
   exception stubs' path from USR (the banked SP / LR, VFP), the reason
   back. A HAL test (`user_test`): a function copied to a user page
   loops, calls `svc`, is preempted by the timer, reads kernel memory
   and is stopped, while the console keeps going.
2. **Address spaces in the firmware:** the page allocator,
   `AddressSpace` (`map`, `unmap`, `protect`, `copy_in`, `copy_out`,
   drop), the `ET_EXEC` loader, the call table, a vDSO page. A Rust
   test program for USR prints by a call and exits.
3. **The boundary on the host, before the switch:** `crates/abi`; every
   thing a process asks of the host through one interface (the calls'
   requests and answers), in-process for the sim and for today's
   firmware. A refactor only: goldens and the board as they are.
4. **Frames and images across it:** the frame copied in as above,
   image buffers by id, the lists fuzzed and hardened. Still in-process.
5. **`user/rt` and the switch:** the runtime in user mode on the
   tablet, the VM's processes started as ELF processes; both kinds side
   by side behind a setting (`process.isolated`, like the GPU's switch)
   until the new one is as fast (`examples/bench`, the scroll and
   launcher measured both ways). Then the old path goes.
6. **Permissions and limits in the kernel:** every call checked by the
   caller's permissions, each process's pages limited, a fault's report.
7. **The shared framework (zygote):** the `Base` built once into pages
   mapped read-only into every process at the same address (no `Arc`
   counts written there): a process's start and its memory as now.
8. **Native libraries:** the runtime's loader, `extern` methods bound,
   `Env`, the package's `lib/`, `fr build` packing them, `ferrite-ndk`,
   an example (a native that fills a pixel buffer), a native that
   faults or hangs in a test.
9. **The phone:** the same in `vendor/exynos_5410_rs` (the A15 keeps
   the short descriptors; its PXN used besides the domains), then its
   firmware.
10. **Natives and the VM:** a native calls the app's methods and
    reads and writes its fields (JNI's `Call*Method`, `Get*Field`),
    libraries that use each other, an allocator and C's few from the
    runtime, the fault's report naming the library, C built by `fr
    build`.
11. **Later:** threads in a process (several contexts on one address
    space: natives will want them; done first, taking turns on the
    process's core: concurrency, not parallelism; on both process cores
    since docs/threads.md's step 11), TLS and HTTP in the process over
    the kernel's sockets, IPC between processes with shared pages
    (Binder's), the instruction budget gone from the board's VM (all
    done).

### Open

- The cost: a call's round trip (`svc`, the VFP saved) and the frame's
  copy, measured in step 2 and 4; the VFP saved lazily if it counts.
  Step 1 measured the bare round trip: 452 ns (all of d0-d31 saved
  and loaded each way).

### Progress

- 2026-12-03, step 1 done (the HAL's `user`, feature `user`;
  `user_test`, passed on the tablet): the kernel's sections AP 01, the
  window out of the kernel's table; `user::enter(&mut Context) -> Exit`
  (`Call`, `Interrupt`, `Fault`): the exception stubs see an interrupted
  user mode, close domain 1 (DACR), save the process into its context
  and return from `enter` (an interrupt through `handle_irq` first);
  `AddressSpace` (`map` unsafe: the page is the process's, `protect`,
  `unmap`, `translate`, `activate`; ASID 0 reserved, switched through
  it; dropped while active on another core panics). In the Non-secure
  world `CPSR.F` stays masked in user mode (`SCR.FW`): no FIQs used.
- 2026-12-03, step 2 done (tablet, feature `user`): `crates/abi` (the
  calls, the layout: the image at `0x2000_0000`, the stack under
  `0x3FF0_0000`, the shared page at `0x3FFF_F000`; `Shared`, the clocks
  under a sequence count; `elf`, a checked `ET_EXEC` reader, host tests);
  `user/` (its own workspace: `ferrite-sys`, a program's start, the
  calls, `println!`, panics; `user.ld` puts code, constants and data on
  pages of their own; the test programs `hello`, `spin`, `crash`), built
  by the firmware's `build.rs` (a cargo of its own, the firmware's
  environment taken off) into `PROGRAMS`; `bsp/common/userland.rs`: a
  page pool (16 MiB pieces of the heap), `Space` (the HAL's table and
  the pages it owns; `copy_in` / `copy_out` by the physical pages, only
  what the process could itself), the loader, the calls (`EXIT`, `LOG`,
  `TIME`, `SLEEP`, `YIELD`, `MAP`, `UNMAP`, `PROTECT`: made executable,
  the caches synced), the clocks written at each vsync, the local
  timer's 2 ms tick on CPU1-2 while user code runs (a 5 ms turn), the
  process in `procs`' table (`Run::program`), `POST /api/exec?name=`.
  On the tablet: `hello` all its checks (code written then run, twice),
  loaded in ~0.4 ms; `crash` stopped alone (a data abort at the
  kernel's address); `spin` 3 s without a call beside the status bar on
  CPU1, which went on, the API answering.
- 2026-12-03, step 3 done: what a VM process asks of the system as
  bytes. `ferrite_abi::msg` (feature `msg`): `Call` (each of `System`'s
  and `Files`' methods) and `Answer`, encoded whole, decoded checking
  every length (a count can't ask for more than the message holds; not
  UTF-8, short or long refused; host tests); `PackageInfo` moved there.
  `ferrite_vm::sys`: `Client` (`System` + `Files` through a transport,
  `fn(&[u8]) -> Vec<u8>`) and `serve` (bytes run on the host's own
  `System` and `Files`). Who asks is the transport's to say, not the
  call's: the board keeps the process each core runs (`CALLER`, set
  where its task's turn starts, no await until the next), the sim the
  one it runs. Nothing points into a process's memory across it:
  `Process.Send` is a call now (`Vm::send` gone), and a sound is loaded
  once (`SoundLoad`: its frames copied, an id) and played by id; the
  host keeps the frames (the board's `process::SOUNDS`), dropped by
  `SoundUnload` when the collector frees the `Sound` or when the
  process ends. The sim's processes and both boards' go through it;
  goldens unchanged, on the phone a process's settings, packages,
  files, tone and sends answered the same. Left for step 4: frames,
  the console (`Debug`'s natives) and the messages in (they are the
  host's pushes and pulls, not calls).
- 2026-12-03, step 4 done: frames, images, mail and the console as
  data. `ferrite_gfx::wire`: a frame as words, the process's `Encoder`
  and the display's `Decoder` (one a process) each remembering what the
  other has: a node whose list is the one sent before is `KEEP` (the
  decoder's `Arc` again: the players' caches and layers hold), an image
  sent once with its pixels then named by id, dropped when no list of
  the process draws it (its `Weak` gone). The decoder trusts nothing:
  counts against the words, an image's pixels against its size, at
  most 16 Mpx of images a process (`PIXELS_MAX`), a SURFACE refused
  (another window's pixels), the nodes' plays counted (a node drawing
  itself twice is 2^64 plays: at most 16384, `NODE_PLAYS`), layers past
  8 Mpx of boxes drawn as nodes. The players bounded on any list:
  pictures (layers', CLIP_PATHs') at most 4 inside one another and 24
  Mpx a render (`PICTURE_DEPTH`, `PICTURE_PIXELS`), a render's work
  counted (coverage's pixels and rows, triangles, ops; past
  `WORK_MAX`, 1M, nothing more drawn: the goldens' heaviest frame does
  24 thousand), a mesh at most 256K triangles, a bent stroke's joins
  as if magnified 1024 times at most, chords of a tiny arc capped, the
  op reader's sums checked (32-bit `usize`). `crates/gfx/tests/fuzz.rs`:
  random lists (sane and extreme operands, nodes drawing themselves,
  layers, clip paths) through the decoder into every way a player plays
  them, and real frames' words broken: no panic, no unbounded memory,
  40000 of each in release, the worst some 0.15 s a render on the host
  (a hostile frame's; `bisect_seed` finds what costs). The mail
  (`ferrite_abi::msg::Event`: a message, an HTTP outcome, the window's
  state) and `Ferrite.Debug`'s lines (`Call::Log`, `System::log`) as
  bytes too. The board and the sim send every frame and their mail this
  way: goldens unchanged; on the tablet the gallery (a 1600 x 1000
  JPEG), layers at 58 frames a second as before, the phone the same.
  Left for the switch (step 5): the frame copied by a call, images
  decoded into pages both sides map; a process whose renders pass the
  budget stopped (step 6).
- 2026-12-03, step 5 done (tablet): the VM in user mode. `user/rt`
  (`ferrite-rt`, 1.5 MB with FreeType and the decoders): asks what to
  run (`BOOT`: `msg::Boot`, the app's modules and the framework's base
  as an image, `Base::write`, that the kernel keeps for the framework
  it has, `apps::base_image`; its window), links on it, and runs the
  looper: its mail (`MAIL`: `Event`s; r0-r1 its instruction count, for
  `/api/status`), slices of 20000, its frames (`SHOW`: `wire`'s words
  copied in and decoded by the kernel; one refused ends it), waits
  (`SLEEP`: woken by mail as before), and the `System` / `Files` calls
  (`CALL`: `msg` bytes, answered into its buffer or kept for `TAKE`);
  how it ended and the notice for the app in front by `Call::Ended`.
  Its heap: TLSF over 4 MiB pieces it maps from `0x2800_0000` (a piece
  as large as a request and 1/16 more: TLSF looks a size class up).
  The kernel answers its files only as its own app's (the app it names
  replaced, a name with `/` refused), and counts its calls' time in its
  busy time (as the old path its frame's, now). The page pool gives a
  16 MiB piece back to the heap once it is all free (pages from the
  fullest piece). `user/` built as the firmware is (its target spec,
  build-std, `opt-level` 3, NEON, the firmware's `divide.rs`): with the
  built-in target and `opt-level` "s" the bench was 10 % slower (array
  1.8x). A process's table walks cacheable (the HAL's `WALK_CACHED`,
  Linux's `TTB_FLAGS_SMP`: through the PL310): with uncached ones a
  4 KiB page's TLB miss read DRAM twice, the animation 6.6 % slower.
  Measured on the tablet at 1000 MHz, both ways (busy time: the
  process's mail, instructions and frame): `examples/bench` 1858 ->
  1903 ms (its 22 ms load and two log lines counted; each operation
  within 1 %), `examples/animation` 646 -> 657 ms in 20 s (581 frames
  in 10 s both), `examples/scroll` flung each second 1943 -> 1904 ms,
  the launcher's boot 718 -> 766 ms (the runtime loaded in ~40 ms:
  374 pages copied, step 7's to share). `process.isolated` on by
  default where the firmware has user mode (the tablet: the status
  bar, the launcher, every app; Settings, the gallery's JPEG, HTTPS,
  a fault's notice the same); off, the VM in the kernel as before. The
  old path stays for the phone until step 9, then goes (step 9: kept
  while user mode is slower there).
- 2026-12-03, step 6 done: the kernel checks what a process asks.
  `ferrite_vm::sys::permit` (host tests): a call against its app's
  permissions, as the VM's own checks (`apps` to start, bring in front,
  home, the recent apps; `settings` to change one; `packages` to remove
  or stop another app, never itself; `internet` for HTTP), a message to
  another process never of the system's kinds (`what` negative: keys,
  touches, notices), files its own app's (a name, not a path), another
  app's only listed, sized and deleted with `packages` (Settings'
  storage), `Ended` the kernel's alone; `serve_permitted` / `serve_call`.
  Every path goes through it: a process in user mode, the board's VMs in
  the kernel (`procs::set_permissions` / `grants`), the sim's (goldens
  unchanged). At spawn the kernel checks the app's window kind against
  `windows` itself (the link that did is the process's now). What the
  user is told when an app stops is the kernel's: `procs::stopped_notice`
  from the package's label (a process can't put words in a dialog), for
  a VM's fault, an exception, and in user mode a fault of the runtime's
  own or a panic's exit too. Limits: a process's pages (256 MiB, step 2),
  its sounds in the kernel (32 MiB of frames: a load past it refused),
  its frames' images in the kernel (16 Mpx, step 4); a process whose
  frame passes the players' budget is stopped (`Scratch::take_over`,
  sticky across a frame's layers and clips; `procs::kill_for`: its
  reason the result, the user told): on the tablet an app of four
  screen-sized self-crossing paths stopped after its first frame (82
  ms), "Costly has stopped"; canvas, paint, matrix, motion, layers,
  text, widgets, views, animation, gestures, freecell, list ran on; the
  phone (VMs in the kernel) the same.
- 2026-12-03, step 7 done: the zygote, Android's way rather than the
  base in pages of its own (which would have needed a `Base` without
  `Arc` counts written): the kernel starts the runtime once (pid 0, no
  window) with a `BOOT` that names no app, only the framework; it links
  the base (from its image), loads the default font's face and its
  usual sizes, and calls `ZYGOTE`, where the kernel freezes it: its
  pages (`Held`: an `Arc<Page>` and what the process may do with it) and
  registers kept (`ZygoteState::Ready`, by the framework module's key;
  made again when another framework is used). An app's process is a
  copy (`Space::fork`): the same pages, a writable one mapped read-only
  while shared and copied at its first write (`Space::write_fault`, from
  the data abort; the kernel's own writes into it, `copy_out`, the
  same); it returns from `ZYGOTE`, asks its own `BOOT` (its app's
  modules, the framework's not) and links them on the base it has.
  Apps asked for before the zygote is up wait for it; if it fails they
  start step 5's way (`load_vm`). On the tablet: the zygote ready 33 ms
  into its start, 1402 pages; an app a copy in 1.3-4.6 ms and linked in
  1-4 ms (Settings 25 ms: its module is 70 KB), against 40 ms loading
  the runtime and 22 ms reading the base before; `hello`, `bench` 57
  pages of their own, Settings 260, the crash 41 (1400 each before):
  the status bar, the launcher and the zygote 1569 pages together where
  two processes took 2800; `examples/bench` 1880 ms (1903 in step 5,
  1858 in the kernel), the animation 653 ms of CPU in 20 s (657, 646);
  the gallery, a fault's notice as before.
- 2026-12-03, step 8 done (tablet): native libraries. A package's
  `lib/*.so`, and its `native/` Rust crate built by `fr build` (cargo
  in it, its `.cargo/config.toml` naming the NDK's target), go into its
  module (format version 10: `libraries`, as `res/`'s files; 9 still
  read). `ferrite_abi::dylib`: an `ET_DYN` read without trusting it,
  copied into an image at any base, `RELATIVE` / `ABS32` / `REL32` /
  `GLOB_DAT` / `JUMP_SLOT` applied, a symbol it uses and doesn't define
  refused (but a weak one), no `DT_NEEDED`, TLS, `TEXTREL`, `RELA`,
  `RELR`; each page's access from its segments (code read and run, data
  read and write, `GNU_RELRO`'s whole pages read only; a page both
  written and run refused), its exported functions, its initializers
  (host tests: a library built by hand, every byte of it changed, and
  lld's). The runtime (`user/rt/src/native.rs`) loads a module's
  libraries before linking it, one after another from `0x3800_0000`
  (`LIBRARIES_START`: above the heap's 256 MiB): mapped writable,
  loaded, each run of pages `PROTECT`ed (the kernel syncs the caches
  for code), initializers called. An `extern` method the system
  doesn't implement is bound to `fr_Namespace_Class_Method`
  (`ferrite_abi::native::symbol`, JNI's names; `Natives::resolve_method`
  gives the runtime its signature) and called by a trampoline as AAPCS
  says (the `Env` in r0, words in r0-r3 then the stack, floats in
  s0-s15; r0 or s0 back; a handle returned checked live and of its
  kind). `Env` (`ferrite_abi::native::Env`, version 1; `user/ndk`'s
  `Env` for Rust, `include/ferrite.h` for C): an array's length, its
  words or bytes in place (each array once a call: no aliasing), a
  string's text in place, new strings and arrays (`ferrite_vm::hosted`:
  the arena grown, never collected during a host's call, so pointers
  stay until the native allocates), `throw` (a `Ferrite.Exception` with
  its message where it was called), `log`. `user/ndk` (`ferrite-ndk`):
  the target spec (`armv7a-ferrite-ndk.json`: PIC, a shared object, 4
  KiB pages), safe wrappers (slices borrow the `Env`, allocating takes
  it `&mut`), the kernel's calls, a panic handler (logged, exit 101).
  An app with native libraries runs in user mode whatever
  `process.isolated` says; a host that can't (the sim, `fr run`, a VM
  in the kernel) refuses it by name; an install checks its links,
  leaving its own natives to the process. The kernel ends a runtime
  process that runs 5 s of its own time without asking for its mail or
  waiting (`ANR_US`, Android's ANR): a native that never returns.
  `Image.FromPixels` / `SetPixels` (Android's `Bitmap.setPixels`) for a
  picture made by code. On the tablet (1000 MHz), `examples/plasma`:
  `libplasma.so` (13 KB, Rust) loaded in 150 us, 6 natives bound; a
  string made by the native, a float array's average, an exception
  caught in the app; the plasma (256 x 160) filled by the native in
  2.1 ms a frame, 58-60 frames a second, the same code in the VM 33.9
  ms (16x), 29; its Crash button: "Plasma has stopped / data abort
  (write) at 0x38001798, address 0x00000000" (libplasma.so + 0x1798,
  in `Crash`), the launcher and the status bar on; its Hang: ended 5 s
  later ("not responding", its pc in `Hang`), the status bar and the
  API answering meanwhile; with `process.isolated` off it still ran in
  user mode. Sending its picture each frame costs `SHOW` 1.6 ms (160
  KB of pixels copied and decoded): images in pages both sides map
  would take it off (step 4's open point).
- 2026-12-03, step 9 done: the phone. Its HAL's `user` is the tablet's
  (the same stubs, `Context`, `AddressSpace`), the user window's page
  tables PXN besides the closed domain (the A15 has it, `ID_MMFR0`
  0x10201105): a user page run by the kernel with the domain open is a
  permission fault. Its `user_test` passes as the tablet's; a call there
  and back 1177 ns at SBOOT's 800 MHz (942 cycles; the A9 452 ns at
  1000). A HAL test sent over WiFi has no console, so it leaves its
  report in the HAL's `pstore` (the last MiB of DRAM, which a restart
  keeps; the firmware's RAM ends short of it) and restarts; the
  firmware logs it at boot. The firmware's `user` on by default as the
  tablet's: `userland`'s tick by the board's `hal::tick_irq` /
  `tick_enable` (the tablet's a PPI, the phone's each core's own SPI
  through the HAL's `irq::register`); `user/` built for each board's
  cores (`USER_CPU`, `--config` after `user/`'s flags: tuned for the
  A9, the runtime ran `examples/bench` 8 % slower than the kernel's VM
  on the phone, for the A15 4.5 %: 1223 ms against 1163-1180). On the
  phone at 1100 MHz: the zygote ready in 43 ms (1409 pages), an app a
  copy of it in ~3-8 ms; `hello`, `spin` (preempted, the core shared)
  and `crash` (a data abort, only it ended) as on the tablet;
  `examples/plasma`: `libplasma.so` loaded in 171-185 us, the plasma by
  the native 0.97 ms a frame at 60 frames a second, the VM 23 ms at
  43; Crash ended it ("data abort (write) at 0x38001798, address
  0x00000000"), Hang 5 s later ("not responding"), the rest of the
  system on; with `process.isolated` off a VM in the kernel and plasma
  still in user mode. The old path (a VM in the kernel) stays while
  user mode is the slower on the phone.
- 2026-12-04, step 10 done: natives and the VM. `Env` version 2
  (`ferrite_abi::native`, the NDK's wrappers, `ferrite.h`): classes,
  methods and fields by name (ids), `call` (the VM runs the method
  there and then: `Host::call_vm`, the interpreter hands a host's
  native the whole VM, `Vm::invoke` from inside it; a virtual or
  interface method on its receiver's class, `Program::implementation`;
  natives called from natives 16 deep at most), `get_field` /
  `set_field`, `new_object`, arrays of references, an exception a
  method threw pending (caught and `clear`ed, or thrown on where the
  native was called). Every handle a native is given stays valid
  until it returns: the VM keeps them (`Vm::keep` / `release`, roots
  of a collection: a call may collect), and the instruction that
  called the native is where it was when it returns (a fault's place,
  a `catch`). A library's undefined symbols are the loader's
  (`dylib::Library::load`'s `resolve`): the libraries loaded before
  it, then the runtime's (`ferrite_alloc` / `free` / `realloc` for the
  NDK's `Allocator`, C's `malloc` and its kind on the process's TLSF,
  `memcpy` and its kind); `DT_NEEDED` allowed; the libraries loaded in
  the order their needs ask (tried again until none can). The runtime
  tells the kernel where they are (`Call::Libraries`): a fault's or a
  hang's pc named "libplasma.so + 0x3b68". `fr build` builds a
  package's `c/<name>/` into `lib<name>.so` (`arm-none-eabi-gcc`,
  rust-lld, its libgcc). The lang test `natives_call_the_vm` (a host's
  natives calling back, both interpreters). `examples/plasma`: its
  palette by a C library (`c/shade`, malloc / memcpy / free, division
  from libgcc), whose mix the Rust library uses; the program's methods,
  a virtual one, its fields, an exception caught or let through, 40
  arrays kept while the VM collected. On the tablet: libshade.so
  loaded in 93 us, libplasma.so (after it) in 301 us; a native that
  reads a field by name from the VM 3.0 us a call (2.3 on the phone);
  the plasma as before (2.1 ms, 0.97 on the phone); Crash "data abort
  (write) at 0x38008b68 (libplasma.so + 0x3b68)" on both.
- 2026-12-04, step 11's threads: a process's threads take turns on
  its core (its task runs one at a time: `Proc`'s running context and
  the others parked, `Thread` / `State`: run, sleep, a futex's wait,
  a join, ended). Calls (`ferrite_abi::call`): `THREAD` (entry, two
  arguments, a stack in the thread's 1 MiB slot from `THREADS_START`,
  32 at most, its pages counted in the process's limit), `THREAD_EXIT`
  (the first thread's: the process), `JOIN` (its code), `DETACH`,
  `WAIT` / `WAKE` (a futex: the word compared, `Again`; a timeout,
  `TimedOut`), `THREAD_ID`. A slice over, a yield, a sleep or a wait
  gives the core to the process's next thread; none can run: the task
  waits for the earliest time, or its mail when the first thread
  (the looper's) sleeps for it, which then runs first. The ANR is
  the first thread's: its looper quiet 5 s, or waiting 5 s for
  another thread. A thread's fault ends the process ("data abort
  (write) in thread 2 at ... (libplasma.so + 0x2f10)"). `MAP` refuses
  the threads' slots; a process with threads can't be the zygote.
  User side: `ferrite_sys::thread` (`spawn_raw`, `join`, `Lock`:
  Drepper's futex mutex), the runtime's heap under a `Lock`, its
  exports for C (`ferrite_thread_create` / `_join` / `_detach` /
  `_id`, `ferrite_wait` / `_wake`, `ferrite_mutex_lock` / `_unlock`,
  `ferrite_sleep_us`, `ferrite_yield`, `ferrite_time_us`), an `Env`
  used off the thread it was given on ends the process (the VM is the
  first thread's); the NDK's `thread` (`Mutex`, `sleep_us`; feature
  `alloc`: `spawn`, `JoinHandle`, detached when dropped; `Env` not
  `Send`). `user/tests` `threads` (`/api/exec?name=threads`): counting
  under a lock held across yields, joins' codes, a sleeper, waits
  timed out / refused / woken, detached, 100 in a row, 31 at once, a
  turn there and back 14.7 us on the tablet (65 on the phone, whose
  every call costs ~5 us). `examples/plasma`: a Rust thread counts
  the primes under 3 million (216816, 45.6 s on the tablet, 25.9 on the phone) while the
  plasma plays at its 58-59 frames a second, four counting under a
  `Mutex`, three C threads summing, a thread that faults.
  `user.ld`: `.data` on a page of its own even when empty (else
  `.bss` met the constants' page: "segment ... Exists").
- 2026-12-04, step 11's network: a process's HTTP and TLS are its
  own. The kernel makes TCP connections for it (`ferrite_abi::call`:
  `CONNECT` (its DNS too; a name or an IPv4 address), `SEND`, `RECV`,
  `CLOSE`, each bounded by its ms, the calling thread parked
  (`State::Net`) while CPU3 does it; `RANDOM` from the kernel's pool;
  errors `NoHost`, `Refused`, `Unreachable`, `NoNetwork`, `Closed`,
  `TooMany`, `NotPermitted`: the app's `internet` permission; 4 a
  process, `CONNECTIONS`). `net.rs`'s `conn_task`s (6, each with its
  buffers) do a connection's ops as they come, a close racing any
  (`conn_bounded`), the process's task woken by `procs::poke`; a
  failed `CONNECT` lets its connection go; a process's end, all of
  them. The runtime answers the VM's `HttpStart` / `HttpCancel`
  itself (`user/rt/src/http.rs`: the `msg` call intercepted), a
  thread a request (256 KiB stack) running `ferrite_net`'s fetch over
  the calls (rustls with the kernel's randomness, getrandom's custom
  backend; the wall clock from the shared page), the outcome left for
  the looper, which `POKE` wakes (remembered when it wasn't asleep:
  its next `SLEEP` returns at once). `user/tests` `net`: random bytes,
  no such host (70 ms), a GET over plain TCP (190 ms), a connect timed
  out at its 1.5 s, two at once from two threads, four at most. On
  the tablet: https://example.com/ 347 ms, google.com 89 KB 520 ms,
  github.com 537 KB 1.2 s, an expired certificate refused, an unknown
  host named; on the phone example.com 335 ms, github.com 1.7 s. The kernel's own client stays for the VM in the kernel
  (`process.isolated` off).
- 2026-12-04, step 11's shared memory (Android's ashmem; Binder's
  service handles still to come): `Ferrite.SharedMemory` and
  `Process.SendShared` / `Received` (docs/language.md). The VM keeps an
  object's region by its handle (`Vm::regions`: `memory::Region`, an
  `Arc<dyn Memory>` and whether it may write it; atomic bytes and
  words), made by the host's `memory::Shares` (none: `HeapMemory`, to
  itself only), a message's in `Work::External`, `Vm::received` while
  its handler runs. The kernel: `SHARE_NEW` (whole pages, 64 MiB at
  most, counted in the process's `MAP_LIMIT` while it holds them),
  `SHARE_MAP` (read, or write if its handle may), `SHARE_CLOSE`; a
  `Region` is pages (`Arc<Page>`) in every process that maps it, never
  copied on a write (`Held::region`; `PROTECT` can't make one runnable
  or writable past its handle), 64 handles a process. `msg::Call::
  SendShared` (the sender's handle) becomes a `procs::Msg` with the
  region, a handle of the receiver's when its mail is taken
  (`msg::Event::Shared`); a VM in the kernel drops it. The runtime maps
  regions between its program and its heap (`SHARES_START..END`,
  `user/rt/src/shares.rs`: first fit, unmapped and let go when the VM
  drops it). The sim hands regions between its processes (`SimShares`).
  `user/tests` `share`: one region mapped twice is one set of pages,
  never runnable, a closed handle gone while its mappings stay, 64 at
  most. `examples/ping` / `echo`: a 1 MiB region of ints summed by the
  echo where it is, 20 times, then given only to read (the echo can't
  write it): on the tablet 40.6 ms a round (the VM's sum), on the phone
  30.2 ms; messages' round trips 67 us (265 on the phone).
- 2026-12-04, step 11: the instruction budget gone from the board's VM.
  ferrite-vm's feature `preempted` (`user/rt`'s): the threaded handlers
  neither count nor check a budget (`tc::PREEMPTED`), `resume` comes
  back after each of the looper's entries (the frame sent, the mail
  looked at between them, as Android's looper) or when it would wait;
  the kernel's tick preempts it as any process. `steps` counts only
  what `step` runs (the runtime's end line no longer shows it). The sim,
  `fr run`, the lang tests and a VM in the kernel keep the budget
  (the same inputs, the same pixels; slices of 37 compared). Not
  responding (`ANR_US`) is now Android's: 5 s of user time with mail
  waiting it doesn't take (`procs::pending`), so a long computation
  with none is left alone (8 s, done) and a VM looping forever is
  ended once a message waits (before: never, it looked at its mail
  every 20 000 instructions); a native's hang likewise once a touch
  waits. `examples/bench` on the tablet (1000 MHz): arith 66.0 -> 62.4
  ns, branch 50.3 -> 48.2, virtual 175 -> 169, array 117 -> 110, in
  all 1876 -> 1857 ms; on the phone (1100 MHz) loop 30.7 -> 25.7,
  arith 48.4 -> 38.8, branch 36.5 -> 28.5, frame 213 -> 100, in all
  1347 -> 1143 ms, but string+ 529 -> 578 and string[] 101 -> 136
  (the slow path's work unchanged: the A15's code placement, open).
- 2026-12-04, step 11's Binder: `Ferrite.Binder` / `BinderProxy` /
  `IBinder` / `Parcel` / `ServiceManager` (docs/language.md).
  `ferrite_abi::binder`: the calls and events (`msg::Call::Binder`,
  `msg::Event::Binder`) and the `Registry` the kernel (`procs::BINDER`,
  delivered to the mailboxes, never dropped for a full one) and the sim
  each keep: nodes (a process's binders, by a local id its VM gives),
  every process's handles (capabilities: a ref it wasn't given is
  refused), services by name (the package's: `sys::permit`), two-way
  transactions on their way; refs translated between processes (a
  node back home is `local`), counted (`Release` as many times as a
  handle came: a node no one holds is `Free`), a process's end answering
  its callers `Dead` and telling its nodes' holders (`Died`). The VM
  (`crates/vm/src/binder.rs`): a two-way `Transact` sends and faults
  `Fault::Blocked`, the call instruction left where it is, `resume`
  `Wait` till the reply comes (the host doesn't block: the sim stays
  deterministic), then the call runs again and takes it; transactions
  that come meanwhile are entered on top (`serving`: their floor, the
  reply sent when `Binder.Serve` returns or throws), so two processes
  calling each other don't deadlock. Proxies are the VM's (one a
  handle, weak: the collector lets the handle go), nodes roots while
  held. Parcels in the language, bytes copied by `Parcel.CopyBytes`.
  `examples/service` / `client` (golden `binder_between_processes`):
  on the tablet a transaction 81 us (a message's round trip 67), 64 KiB
  there and back 10.7 ms; on the phone 266 us (its message 265), 13.6
  ms; the callback while waiting, the exception, the death on both.
- FreeType twice (process and kernel) or measuring by a call.
- The rules in `CLAUDE.md` once switched: "the VM must stay memory-safe
  on any module" protects a process from itself only; kept anyway.

## Progress

- 2026-11-24: repo, plan, language and bytecode drafts; first vertical slice
  (classes, fields, constructors, single inheritance, static / instance
  methods, int / bool, control flow, natives, precise mark-compact GC)
  compiled and run on the host; 18 tests; the VM builds for
  `armv7a-none-eabihf`.
- 2026-11-24: namespaces (`namespace` / `using`, `Ferrite` always visible)
  and packages: the framework is its own library module; modules import
  classes / methods / fields by name and the loader links them, so a library
  may change its layout under a compiled app. 24 tests.
- 2026-11-24: `virtual` / `override` / `abstract`, interfaces, `: base(...)`,
  `base.F()`, `is` / `as` / casts, C# constructor order; vtables and itables
  built at load (`call.virt`, `call.iface`), so library virtuals link by
  name too. 30 tests.
- 2026-11-24: `float`, `string` (immutable UTF-8, literals shared, `+`
  with conversions, content equality), arrays (prim / ref, jagged,
  initializers), `foreach`, `Debug.Log`; module format v4 (array dims,
  string kind). 37 tests.
- 2026-11-24: properties (accessors as `get_X` / `set_X`), delegates,
  lambdas with C# closures (environment objects per scope), method groups;
  no VM change (delegates are abstract classes, lambdas synthetic
  subclasses). 43 tests.
- 2026-11-24: package manifests (`package.toml`: id, version, label, kind,
  permissions, required libraries); module format v5 records them; the
  loader checks required packages and versions, imports only from required
  packages, and natives fault without the app's permission; `fr` builds
  package directories with `-L` library directories (examples `geo` +
  `shapes`). 50 tests.
- 2026-11-24: `char` (a code point; kind `Char`), strings counted in chars
  (a char count in the header; ASCII fast path), `c2s`; methods of
  primitive types as static methods of framework classes (`s.Trim()` =
  `String.Trim(s)`, `int.Parse`); string / char / parse methods as VM
  intrinsics with checked signatures; `Format` fault. The tests compile the
  real `lib/`. 54 tests.
- 2026-11-24: firmware `bsp/exynos4412` on the HAL (submodule): the app and
  the framework compiled into the image by `build.rs` (package building moved
  into `ferrite_cc::package`), loaded and run on CPU0 with the MMU and L2 on,
  `Debug` on UART2, load / run time and steps per µs reported;
  `exynos4412.ps1` builds and sends it to uart_boot. On the board
  (2026-11-24, CPU0, the clock U-Boot leaves): `examples/hello` prints the
  same as on the host; 2 modules (3.3 KB) load in 0.37 ms; 2.12 M
  instructions in 262 ms = 8 per µs, 31 collections (16 K-word initial
  heap). The baseline for phase 7. The HAL's heap_test `memory.x` (1 GiB
  heap) overruns the board's 1 GiB of DRAM: use ferrite-ui-xl's layout.
- 2026-11-24: measuring: `Debug.Micros()`, `examples/bench` (ns per
  operation, the empty loop subtracted), the VM's `prof` feature (count and
  time per opcode; `fr run --prof`, firmware `-Prof` with the cycle
  counter), firmware `-Mhz`. Board at 1400 MHz: the empty loop pass 376 ns,
  field += 262, static call 507, virtual 593, interface 591, delegate 688,
  array 431, `new` 1179, `"item " + i` 2401 (beyond the loop); 12
  instructions per µs. Every opcode costs ~120-150 cycles, `mov` / `const` /
  `jmp` as much as `add`: the dispatch loop is the cost (ferrite-ui-xl's
  `exec_one` measured ~72 cycles at 1 GHz before its threaded dispatch).
  `const` + `mov` are 28 % of the instructions: the compiler's share.
- 2026-11-24: interpreter speed. Custom target without frame pointers
  (no change alone), then threaded dispatch (`tc.rs`: a handler per hot
  opcode tail-calls the next, `step` the rest), a leaner call, string
  length / index handlers. Board at 1400 MHz: 12 -> 46 instructions per µs;
  empty loop pass 376 -> 57 ns, field 262 -> 78, static call 507 -> 151,
  virtual 593 -> 175, interface 591 -> 184, delegate 688 -> 213, array 431
  -> 125, `new` 1179 -> 395, string index 424 -> 158; `"item " + i` 2401 ->
  2494 (the runtime's formatting and allocation, not dispatch).
- 2026-11-24: fewer instructions. Immediate forms (`addi`... `ushri`),
  compare-and-branch (`jeq`... / `jeqi`...), loops with the test at the
  bottom, `++` as `addi`. The empty loop pass is 2 instructions (was 5);
  bench 113.8 M -> 77.2 M instructions (-32 %), hello 2.12 M -> 1.45 M.
  Board at 1400 MHz: bench 2.44 -> 1.90 s; empty loop pass 57 -> 29 ns,
  arithmetic 107 -> 46, field 78 -> 64, static call 151 -> 135, array 125
  -> 85, `new` 395 -> 323 (each less the faster loop).
- 2026-11-24: calls in one instruction. `call` lists its argument
  registers (any of the caller's: no moves into a block) and a
  destination the callee's `ret` writes (`result` removed); module format
  v6, at most 255 registers. Bench 77.2 M -> 58.2 M instructions. Board at
  1400 MHz: bench 1.90 -> 1.72 s; static call 135 -> 103 ns, instance 146
  -> 105, virtual 174 -> 134, interface 171 -> 131, delegate 197 -> 163.
- 2026-11-24: strings in the heap. `scat` copies both texts inside the
  arena into the new string (byte lengths and char counts from the
  headers: no copies out, no UTF-8 check, no counting); `i2s` / `b2s` /
  `c2s` write digits from a stack buffer (u32 division); `seq` compares
  lengths, then the bytes in place; all four have `tc` handlers (a full
  heap goes to `step`). Board at 1400 MHz: `"item " + i` 2488 -> 706 ns,
  bench 1.72 -> 1.55 s. What's left there is two allocations per `+`
  (the number's string, then the result).
- 2026-11-24: `concat`: a `+` chain's string part is one instruction
  whose parts may be ints / chars / bools / floats (written straight into
  the result: no string per number, none per `+`); `1 + 2 + "x"` still
  adds first. Bench's report line: 9 instructions and 5 intermediate
  strings -> one. Board: `"item " + i` 706 -> 639 ns (one allocation
  left: the cost is the allocation itself, next).
- 2026-11-24: allocation. Measured first (firmware prints the cycles
  spent collecting; bench `new[2]` = allocation alone): 754 collections of
  ~203 K cycles, 6 % of the bench; `newarr` had no `tc` handler. Now:
  `newarr` handler; `Heap::alloc` writes the block unchecked after `fits`;
  the collector takes a class's reference map once per object
  (`Layout::refs`: none / all / bitmap; strings and primitive arrays aren't
  scanned) and frees dead handles in the sliding pass (no table sweep);
  after a collection the arena grows while live data fills over a quarter
  of it. Compiler: constructor arguments where they are (`arg_vals`, no
  argument block), the instance straight into its destination (`retarget`
  moves `new` + the call's receiver, not when an argument reads it),
  `concat` retargets too. Board at 1400 MHz: `new[2]` 216 -> 98 ns,
  `new Node(i, null)` 330 -> 281, a collection 203 K -> 159 K cycles,
  bench 1.55 -> 1.62 s with the new `new[2]` case (was 1.79 with it).
  What's left in `new`: the constructor call (~100 ns, a call's cost) and
  ~50 cycles of collection per object (the sliding pass visits every
  block, dead ones too).
- 2026-11-24: modules from storage and HTTP. Firmware: USERDATA's ext4
  (`storage.rs`, shared by CPU0 and CPU3 behind a spin lock; packages in
  `xxl/packages/<id>.frx`, the boot app in `xxl/boot.txt`), WiFi +
  embassy-net + an HTTP API on CPU3 (`net.rs`: join as uart_boot, settings
  and chip firmware from `system/`), CPU0 a loop that runs one app at a
  time on request (`apps.rs`: a package is the installed module, else the
  image's, dependencies first; an upload is linked before it is saved).
  Output goes to the console and a ring `GET /api/log` reads (`out.rs`).
  VM: `Vm::stop`, asked every ~million instructions (`Fault::Stopped`).
  `fr install / run --host / stop / boot / packages`. Board: `fr run
  --host` of bench (framework + app uploaded, run, output back) in 2.0 s
  against ~50 s for a firmware over UART; stop, faults, a library app,
  a rejected upload and the boot app checked.
- 2026-11-24: xxl is the board's firmware. `PUT /api/firmware` (`fr
  firmware`) saves a `.bin` as `ferrite/ferrite.bin` in uart_boot's format
  (EXYNBOOT header, CRC-32), the one there before kept as
  `ferrite/ferrite.old` (ferrite-ui-xl's, from the first install). CPU0
  idles in `wfi` (CPU3 ticks every 50 ms; the MCT interrupt comes to CPU0)
  and takes uartboot's restart byte (0x18) besides `r`, also while a
  program runs, so `uartboot.py --reset` works as with xl. The saved image
  runs at U-Boot's 1000 MHz (no thermal control yet); measurements still
  go over UART with `-Mhz 1400`.
- 2026-11-24, phase 4a: processes on one core. The VM is resumable:
  `Vm::start` sets the program up (instance, constructor then `Main`
  queued), `Vm::resume(host, budget)` runs about that many instructions
  and comes back `Yield` or `Done` (`run_main` loops on it; the lang tests
  also run every program in slices of 37 and compare). A call a native
  makes still runs to its end. On the board each app is a process (its own
  VM and heap; `procs.rs`: pids, the request queue CPU3 fills, the table
  for `/api/status`), CPU0 round-robins slices of 200k instructions (~5 ms
  at 1400 MHz) and idles in `wfi` when none runs. `POST /api/run` starts
  another process, `POST /api/stop?pid=` ends one; output lines are tagged
  `[pid]` while several run. Board: `app.spin` (endless) running while
  `fr run` of bench completes (its wall-clock timings about double), then
  `fr stop 2` ends only the spin.
- 2026-11-24: CPU0 runs an embassy executor (the HAL's, one per core,
  `WFE` / `SEV`): a task per process (`process_task`, pool of 16: a slice,
  then `yield_now` to the end of the run queue), a control task receiving
  CPU3's requests from an `embassy-sync` channel (a send wakes CPU0), a
  keys task (50 ms; without the network the restart 15 s after the last
  process). `kill` is a flag in the table the task reads after each slice.
  CPU3's 50 ms tick and CPU0's `wfi` loop are gone. Board: bench's own
  time is the same alone and beside two spinning processes (1628 ms), so
  switching costs nothing measurable; stop by pid / all and uartboot's
  reset work. This is where the looper's waits (messages, timers) go.
- 2026-11-24: processes on CPU1 and CPU2, an executor each (a control task
  receiving that core's runs, `procs::RUNS[i]`); a run goes to the core
  with the fewest running processes and the process is created there and
  stays (its heap isn't shared). CPU0 keeps the keys and restarts (a
  restart is a flag its keys task reads); CPU3 the network. `/api/status`
  shows each process's core. Board: bench alone 1627 ms of its own time,
  beside one spin (placed on the other core) the same wall-clock timings,
  beside two spins sharing a core (arith 45.7 -> 92.9 ns); two benches at
  once, one per core, 1646 / 1637 ms each (L2 and the allocator shared:
  ~1%).
- 2026-11-24: the looper. `Ferrite.Looper.Post(Action)`,
  `PostDelayed(ms, Action)`, `Quit()` are VM intrinsics; the queue is the
  VM's (`Vm::messages`, roots for the collector). `Vm::resume` runs the
  constructor, `Main`, then each message as it comes due against
  `Vm::now` (the caller's clock, µs), returning `Slice::Wait(t)` when the
  next isn't due and `Done` when none is left. `run_main` uses virtual time
  (a wait jumps), `fr run` the real clock (it sleeps), the board's process
  task `Timer::at` (a kill seen within 50 ms). Board (`examples/clock`, 10
  ticks of 500 ms): exact alone, 3 ms of CPU in 5 s; beside a spin on the
  same core each tick up to one slice late (drift +30 ms by tick 10); a
  waiting process is killed.
- 2026-11-24: messages from outside into the looper, and a woken process
  first. `Looper.SetHandler(MessageHandler)` (`void (int what, int arg,
  string text)`), `Process.Send(pid, what, arg, text)` and `Process.Id()`
  are VM intrinsics: `Vm::deliver` queues a message (its text a Rust
  string till it runs, so nothing to root), a send to itself goes straight
  in, others through the host's `Vm::send`; with a handler and nothing
  queued `resume` returns `Wait(u64::MAX)`. Board: a mailbox per process
  (`procs::send`, at most 64), filled by `Process.Send`, `POST
  /api/send?pid=&what=&arg=` (`fr send`) and the console's keys (the
  newest process; `r` / `f` restart only while none runs, 0x18 always); a
  waiting task wakes on a message or a kill (no more 50 ms polling). The
  slice runs in chunks of 20000 instructions (~0.5 ms); between them the
  task takes its mail and gives up the rest of its slice when a process
  of its core is due (`procs::NEXT_WAKE` per core: a timer's time, 0 for a
  message), then yields again while that one is due (embassy runs a batch
  newest first). Local `fr run`: stdin lines are messages. Board at 1400
  MHz: clock beside a spin on its core now exact (500 ... 5000 ms; was
  +30 ms); ping/echo round trips (`examples/ping`, 100 each) 11-13 us
  alone (same or other core), 109 us on one core beside a spin, 248 us
  across cores with a spin on each (each wake within a chunk; it was up to
  a 5 ms slice); bench 1644-1650 ms with chunks or without (no cost
  measured; 1627 before is layout noise, per-op times equal). Saved as the
  board's firmware (1000 MHz).
- 2026-11-24: the display side, first slice. `crates/gfx`: a display list
  (`List`, `u32` words: clear, fill rect) and its software player into a
  `Target` (clipped). `Ferrite.Screen` (`Clear`, `FillRect`, `Show`,
  `Width`, `Height`) are VM intrinsics recording a frame; `Vm::take_frame`
  gives the host the one `Show()` ended. `Ferrite.Input` (framework code)
  takes touch messages apart. Board, CPU0 (the system side): the panel at
  boot (FIMD + LVDS + backlight, two uncached framebuffers from the heap),
  a display task playing the foreground's latest frame (`procs::FRAME`
  signal; the foreground is the newest process that has shown a frame,
  else the newest; keys and touches go to it) and switching buffers at
  vsync (polled with timers), a touch task (mXT on its CHG interrupt, async
  I2C) sending -2 / -3 / -4 messages scaled from T9's 4095 ranges.
  `GET /api/screen` reads the scanned buffer back as a BMP; `fr run
  --screen` writes the last frame locally. Board (1400 MHz,
  `examples/paint`): a frame (full clear + rects) draws in 2.2 ms; touches
  sent over `fr send` are drawn, checked by the screenshot.
- 2026-11-24: text with FreeType. `crates/text` builds FreeType 2.13.3
  (submodule, FTL) with `cc`: MSVC on the host, `arm-none-eabi-gcc`
  (Cortex-A9, NEON, hard float) on the board with a tiny libc of our own
  and FreeType's memory from Rust's allocator; Roboto Regular (OFL)
  embedded. Glyphs: light hinting (vertical only), 8-bit coverage, cached
  per (char, size). gfx's `TEXT` op (UTF-8 in the list) blends coverage
  (`Target::blend`; the board reads the row back and writes one span).
  `Screen.DrawText` / `TextWidth` / `TextAscent` / `LineHeight`;
  `examples/text` (sizes 12-90 px, Turkish letters, a paragraph wrapped by
  measuring). The firmware grows 0.6 -> 1.1 MB. FreeType's rasterizer
  needs more than the HAL's 16 KiB SVC stack: overflowing it into .bss
  corrupted the glyph cache, so `memory.x` sets 256 KiB a core. Also:
  firmware sent over WiFi (`exynos4412.ps1 http`, 0.4 s instead of ~100 s
  over UART); started that way the first WiFi join is refused (the access
  point still holds uart_boot's association), so the join is tried up to
  3 times, the chip reset in between. Board (1000 MHz, `examples/text`):
  the screenshot matches the host's; a frame of it draws in 87 ms with an
  empty glyph cache, 26 ms after (most of it reading the uncached
  framebuffer back to blend: draw into a cached buffer, or the GPU, next).
- 2026-11-24: images. `crates/image` decodes PNG and JPEG in software
  (`zune-png` / `zune-jpeg`, as xl's CPU JPEG path; the SoC's codec stays
  out, its crate is GPL) into a `gfx::Image` (ARGB). Modules carry the
  package's `res/` files (format v7, resources section); `Image.Load(name)`
  decodes one. The VM keeps the pixels per `Image` handle and drops them
  after the collection that frees the object; a display list holds the
  images it draws (`Arc`), so a frame on screen outlives them. gfx's
  `IMAGE` op scales (nearest pixel, 16.16 stepped) and blends by alpha;
  `Target` is now `read` / `write` a row (blend built on them). The board's
  backlight is at 6 % while developing. Board (1000 MHz,
  `examples/gallery`: a 1600x1000 JPEG fit to the screen, PNG icons with
  alpha at 1x-3x, text): the three images decode in 110 ms (the JPEG ~105
  ms, the PNGs 1-4 ms), a frame draws in 27-29 ms (145 ms before the
  stepped scaling: a 64-bit division per pixel is a software call on the
  A9).
- 2026-11-24: colors are ARGB (`0xAARRGGBB`, Android's color ints):
  rectangles and text blend by their alpha, a clear is over black. The
  display plays lists on the Mali-400 (`bsp/exynos4412/src/gpu.rs`, after
  xl's player): every op is quads of xl's `ui_flat` (texel x premultiplied
  color); rectangles and text share a glyph atlas (white block + glyphs
  from `ferrite_text`'s cache), so a run of them is one draw; an image is
  a premultiplied texture made when first drawn, kept while it lives; the
  screen goes in 5 strips (1024 tiles each). A self-test at start (texel
  swap, blend, exact coordinates) or a failed frame falls back to the
  software player. The CPU scaler now samples pixel centres as the GPU's
  nearest filter does: the two agree within 2 per channel over the whole
  `examples/gallery` screen. Board (GPU at 400 MHz): a gallery frame in
  6.9 ms (PP 6.2 ms) against 27 ms in software; the first one 46 ms (the
  photo's texture, the atlas).
- 2026-11-24: the Android Canvas core. New list ops (float operands):
  RECT, ROUND_RECT, OVAL, ARC, LINE drawn with the current PAINT (color,
  fill / stroke / both, width, cap) and SHADER (a linear gradient), and
  SAVE / RESTORE / CLIP_RECT. `List::render` resolves the state and
  tessellates shapes into triangles with a coverage fringe (HWUI's vertex
  alpha, as xl's GPU path; curves area-true: chords pushed out by
  sqrt(step / sin step)); the software player fills those triangles at
  pixel centres with a top-left-style rule (each pixel once: tested at
  half alpha), the GPU draws them with `ui_flat` (coverage in the vertex
  colour; gradients as a 256-texel bilinear texture), so both draw the
  same pixels: `examples/canvas` on the board differs by at most 3 per
  channel between them. Framework: `Paint`, `LinearGradient`,
  `Screen.Draw*`. Board (`examples/canvas`, animated, a full-screen
  gradient, cards, pie, ring, chart, translucent circles, a clip): GPU
  16.2 ms a frame (GP 1.5 + PP 7.3 ms, the rest building on the CPU), 58
  frames a second; the software player 598 ms (gradient pixels blended
  through the uncached framebuffer).
- 2026-11-24: paths. `Path` (move / line / quad / cubic / close,
  `AddRect`, `AddCircle`) and a PATH op (verbs and points, the fill rule).
  Curves are flattened to 0.05 px; a fill of one convex contour is
  triangles as the shapes', any other is exact coverage (signed areas
  accumulated along the rows, font-rs's way, folded by the non-zero or
  even-odd rule) over its box in the clip: blended by the software player,
  a texture of the frame for the GPU (white or the gradient x coverage);
  strokes are triangles along each contour. The board: GPU and software
  still within 3 per channel over the whole `examples/canvas` (now with
  an even-odd star, a heart of cubics, a ring with a hole, a wave); the
  display takes 23.8 ms a frame (PP 7.8 ms, the rest on the CPU: masks,
  their textures, flattening), over one vsync, so the example runs at 29
  frames a second (58 before the paths).

- 2026-11-25: the Canvas's matrix and stroke joins. A CONCAT op (six
  floats, put before the matrix there is; SAVE / RESTORE keep it with the
  clip); `Screen.Translate` / `Scale` / `Rotate` (`ScaleAt`, `RotateAt`).
  `List::render` works it out, the players see pixels as before: a
  shape's outline is made in its own coordinates (curves flattened for
  the matrix's stretch) and moved, then tessellated on the pixels (the
  fringe stays a pixel); a stroke is that wide times the matrix's scale
  when it keeps shapes (a hairline always a pixel), and under one that
  bends them (`Scale(2, 1)`) its exact outline is made in its own
  coordinates (the tessellator without a fringe), moved, and drawn as
  coverage (the path fills' mask: non-zero over its triangles). A
  gradient goes through the inverse (`Baked::t` is a plane over the
  pixels); a FILL_RECT is a shape; text is text of the size the matrix
  scales it to, and turned or sheared its glyphs are resampled (bilinear)
  into a mask; an image off the grid is its rectangle's triangles filled
  with it (`Fill::Image`: the nearest pixel through the inverse; the
  GPU: its texture, a texel coordinate per corner); a CLIP_RECT is the
  box around where it lands (the clip stays a rectangle). `Paint.StrokeJoin`
  (miter, round, bevel; PAINT's flags bits 4-5): the tessellator's row
  across a corner splits there, a fan from the inside corner fills the
  outside; a miter past the limit (4) is a bevel (it was cut at 4 half
  widths); a fill-and-stroke's grown outline takes the join too. Fixed
  on the way: a baked gradient was kept between frames by its stops'
  address (a later list at the same address could draw the earlier
  one's colors). The board (`examples/matrix`: a turning card with a
  gradient and text, twelve turned texts, turned and stretched images,
  joins, a clock, strokes under `Scale(2.4, 0.8)`): GPU and software
  within 3 per channel over the whole screen but 7 pixels of a turned
  image (the nearest texel picked differently on a texel's edge); 23.5 ms
  a frame (GP 1.1 + PP 4.4 ms, the rest on the CPU: the turned texts'
  and bent strokes' masks), 29 frames a second.

- 2026-11-25: where a GPU frame's time goes, and less of it. The display's
  log line now splits a frame (us): `List::render` by what it leads to
  and the player's own part of each (rect, text, image, mask, tris), the
  strips, and of those the GPU's run and the cache clean. Before, on
  `examples/matrix` (17.4 ms after the first two below; 23.5 at first):
  the GPU 5.7, making masks 3.8, their textures 1.9, tessellation 1.9,
  cleaning the frames' memory out of the caches 1.4, copying vertices
  into the strips 1.8. Changed: turned text is resampled only over each
  row's span inside the glyph, in 16.16 fixed point; a join at a turn too
  slight to show (a flattened curve's corners) stays a single row; a
  solid mask's texture is one byte a texel (lima's I8, a quarter to write
  and clean: ~140 ns a 32-byte line), a gradient mask skips empty texels;
  the frames' memory is written past the caches (the HAL's
  `set_frame_uncached`, xl's default); the frame starts as the GPU's own
  clear (black, or the list's whole-screen CLEAR) instead of a rectangle
  over everything (a strip with nothing in it still gets one); triangles
  are sorted into their strips as they are built (a strip's attributes
  are slices, no scan and second copy a strip). Board, GPU against
  software unchanged (within 3 per channel, a few pixels of turned
  images apart): `examples/matrix` 13.7 ms a frame (render 5.7, the
  player 2.0, strips 6.0 of which the GPU 5.2), `examples/canvas` 16.1 ms
  (render 3.7, the player 3.0, strips 9.4 of which the GPU 8.5; 23.8
  before): both at the panel's 58 frames a second now.

- 2026-11-25: the GPU's own time, measured with one-shape test apps on
  the board (400 MHz, 5 strips, PP time of a 1280x800 frame). A floor of
  3.0 ms whatever is drawn (clearing and writing the tiles back: 4 MB a
  frame); the fill hides under it up to about two screens of pixels,
  then 1.3 ms a screen with `ui_flat` (2 cycles a pixel a PP: its
  fragment shader is two instructions, the texel and the product);
  ~0.1 us for each triangle in each tile it reaches (345 circles of
  r 20, 24000 triangles: PP 7.1 ms, GP 4.5, and 23 ms of CPU, against
  3.0 / 0.25 / 1 for the same area as squares: the triangle count is
  what costs, most of it on the CPU, ~1 us each); a texture costs
  nothing more (a whole-screen image, mask or gradient: 3.1 ms);
  blending neither. Strips: 9 of 512 tiles are no faster than 5 of 1024
  (PP -0.5 ms, GP +0.7), the whole screen as one frame is slower (PP
  5.6 ms for one layer: 8 tiles share a polygon list). Changed: plain
  colours are drawn with a second program, `ui_solid` (no texel: one
  instruction, half the fill time and a varying less for the GP); a
  plain shape under 4096 pixels after text stays in the text's draw
  (the atlas's white). 4 screens of plain colour 5.5 -> 3.2 ms, 8
  screens 10.6 -> 5.4; `examples/canvas` 16.1 -> 14.9 ms a frame (PP
  6.6 -> 5.6, GP 1.66 -> 1.46), `examples/matrix` 13.7 -> 13.3; GPU
  against software as before.

- 2026-11-25: the CPU no longer waits for each strip. The HAL's frames
  take two sets of memory in turn and `Frame::start` returns once the PPs
  have the strip (HAL commit a5292df, ahead of ferrite-ui-xl's): the
  next strip is put together and goes through the GP while they draw,
  `Gpu::finish` waits for the last. The GP is slower beside the PPs
  (canvas 1.5 -> 4.0 ms, the PPs' 5.6 -> 6.4), but it is hidden under
  them: `examples/canvas` 14.9 -> 13.8 ms a frame, `examples/matrix`
  13.4 -> 12.5; GPU against software as before. (The log's GP and PP
  times now overlap: a strip's PPs are timed to when the next strip saw
  them done.)

- 2026-11-25, phase 5 begins: views. gfx: a list draws another by id
  (`op::NODE`; a `Node` is a list and its box, clipped to it; the frame's
  list carries the table of the nodes it reaches, a snapshot of shared
  `Arc`s, so the display plays a consistent tree while the app goes on).
  VM: a node per `Ferrite.View` object, by its handle (gone with it, as an
  image's pixels): `View.Record` / `Recorded` make what is drawn between
  them the view's list, `Place` its box, `DrawNode` a NODE in the list
  being recorded, `ShowNode` the frame (black, the root's node, the table).
  Framework, in the language: `Canvas` (Screen's calls on an object),
  `MeasureSpec`, `View` (measure / layout, `OnDraw`, `Invalidate`,
  `RequestLayout`, `Background`, `Visible`, `OnClick`, `Pressed`),
  `ViewGroup` (children, touch to the one under the finger, `ChildSpec`),
  `FrameLayout`, `LinearLayout` (weights), `TextView`, `Button`, `Window`
  (the root's box, a traversal a looper turn: layout if asked, the dirty
  views recorded again, the frame shown; touches dispatched, other
  messages to its `Handler`). A view is recorded only when invalidated; a
  parent's list names its children's nodes, so a child that changes or
  moves doesn't touch its parent's. `examples/views` (a column: title,
  status, a dial drawn in `OnDraw`, a row of buttons). Board: taps sent
  with `/api/send` change the dial and the text; a frame only when
  something changed, 3-4 ms each; GPU against software equal.

- 2026-11-25: optional and named arguments (`int F(int a, int b = 2)`,
  `F(1, b: 3)`, `new Box(height: 2, width: 3)`), resolved by the compiler:
  the arguments are put in the parameters' order and a default is an
  ordinary constant argument, so the VM and the instruction set don't
  change. Module format v8: a method records its parameters' names and
  defaults, so a library's (the framework's) work from an app. For
  building view trees readably.

- 2026-11-25: layout is Flutter's, on the retained tree (decided with
  the user: its layout, not its three trees or `build`). Android's
  two passes with `MeasureSpec`, `LayoutWidth` / `Margin` / `Weight` /
  `Padding` and `FrameLayout` / `LinearLayout` are gone: one walk,
  `Layout(minWidth, maxWidth, minHeight, maxHeight)` down, `SetSize` up,
  `MoveTo` by the parent, skipped where neither the constraints nor the
  subtree changed. `lib/Layout.fr`: `Wrapper`, `Padding`, `Align`,
  `Center`, `SizedBox`, `Container`, `Flex` / `Row` / `Column` with
  `Flexible` / `Expanded` / `Spacer`, `Stack` / `Positioned`; trees are
  written as expressions with named arguments (`examples/views`).

- 2026-11-25: what didn't change isn't made or drawn again. gfx
  (`cache.rs`): a shape's triangles and a path's / bent stroke's / turned
  text's coverage are kept by a number of what they depend on (the op's
  operands, the matrix, the clip, the paint's stroke; not its color), from
  the second frame in a row they are drawn until a frame doesn't draw
  them: by content, so it serves a view's list played again and an app
  that draws the same card every frame alike. A kept coverage has an `id`
  and the GPU player keeps its texture. GPU player (`Damage`): each draw
  is numbered (its vertices, colours, what it samples) and folded in
  order into the 16 px tiles it reaches (a shape of small triangles each
  on its own, so an arc that grows changes the tiles at its end); a tile
  whose number the target framebuffer already holds is skipped: the HAL's
  `Frame::only` writes the PPs' tile streams with the others, only the
  triangles reaching them go to the GP, a strip without any isn't a GPU
  frame. Board, GPU = software as before: `examples/views` a tap's frame
  4.5-6 ms -> 2.5-3 (tessellation 0.58 -> 0.1 ms, GPU 3.2 -> 0.5-0.7 ms,
  ~250 of 4000 tiles; numbering costs 0.6 ms); `examples/matrix` (most of
  it turning) 13.3 -> 10.0 ms (tessellation 1.9 -> 0.5, strips ~4 -> 2.6,
  740 tiles). A frame is now mostly CPU: turning shapes into vertices and
  strips again (1.2 ms of the views' 2.7), and in matrix turned text's
  coverage (3.4 + 0.8 ms).

- 2026-11-25: the GPU player keeps what a draw came to. gfx numbers the
  triangles it keeps (`Draw::Tris`'s `id`, as a mask's); the player
  (`Shape`) keeps their vertices and their numbers for `Damage` by that
  and the fill, and a text's quads by its string, place, colour and clip
  from the second frame in a row: drawn again, they aren't converted or
  numbered. A frame is a list of items (vertices an attribute each, in
  the frame or in a kept shape); only the triangles reaching the tiles
  rendered are picked (`gather`) and written once, straight into the GPU
  frame's memory (the HAL's `MeshBuilder::attribute_with`), instead of
  every triangle into its strip and from there into the mesh. Up to 1024
  changed tiles anywhere are one GPU frame of the whole screen instead of
  one a strip (the tiles then share polygon lists, which costs less than
  the frames did); the HAL writes the four PPs' tile streams in one walk
  (`mali::tile_streams`). Board, GPU = software as before (within 4):
  `examples/views` a tap's frame 2.6 -> 1.65 ms (strips 1.81 -> 0.95: the
  GPU's run 0.83 -> 0.58, picking 0.49 -> 0.07, streams 0.24 -> 0.07;
  258 tiles, 1 GPU frame instead of 4.5), `examples/matrix` 10.0 -> 7.8
  ms (strips 3.75 -> 2.85). What is left of a views frame: the GPU 0.58,
  the changed arc's vertices and numbers and the kept shapes' numbers
  0.55, the list's walk 0.15.

- 2026-11-25: scrolling. `ScrollView` (`lib/Scroll.fr`, in the language):
  the child laid out without a limit along the axis and moved by the
  offset (`MoveTo`: its node's box, cut to the view's; nothing recorded
  again). Gestures are Flutter's as ferrite-ui-xl ported them
  (`gesture.rs`), the parts a scroll needs, in the language
  (`lib/Gesture.fr`): the constants (touch slop 18, fling 50 .. 8000
  pixels a second), the velocity tracker (least squares over the last 100
  ms, in floats: times in 100 ms and places from the newest keep it
  well-conditioned), the drag recognizer's rules (the scroll starts where
  the slop is passed; the fling test), xl's fling (the velocity to 1/e
  every 330 ms, an end below 20). The arena is two rules on the views'
  touch dispatch instead of an engine: a group that starts a gesture
  cancels the view that had the touch (`Input.Cancel`), and a view that
  starts one claims the touch from the groups above (`View.Claim`), the
  deepest first; so a tap under a scroll and a scroll inside a scroll
  come out as in the arena. VM: `Looper.Millis`, `Math.Exp` / `Sqrt`.
  `examples/scroll` (40 rows with buttons, a sideways strip of chips
  inside). Board: a fling at the panel's 58 frames a second, 5.5 ms a
  frame of 3200 tiles (the GPU 2.4, shapes made again 0.9 + 0.8: a
  shape's kept triangles are for its place, and every row moved), GPU =
  software within 2. Touches there were sent over HTTP (too far apart in
  time to fling: flung by a message); a finger on the panel is still to
  try.
- 2026-11-25: kept shapes that move. gfx works a shape out in its own
  place: `List::render` takes the whole pixels of the matrix's
  translation off (the clip and the paint's inverse with them) and adds
  them to what comes out, so `cache::key` has neither the place nor the
  clip. `Draw::Tris` / `Mask` carry the place (`dx`, `dy`; the fill is in
  the shape's coordinates), the software player adds it as it fills. A
  kept shape's triangles are the uncut ones, and as one clip cut them: a
  view's box cuts the fringe of a shape that fills it (0.6 of a pixel
  out), and that clip is the same wherever the view is; the clip that
  cuts most keeps its cut (the rows at a list's ends are cut for the
  frame). A coverage serves while its clip leaves it whole or is the
  same. The GPU player keeps vertices in the shape's place too and moves
  them as it copies them into a strip (an item's `off`); a draw's damage
  number has its place in it; a text's name is its string, size and
  colour, its quads from the baseline's start (kept while the clip
  leaves it whole). So forty rows are one card's triangles, and "+ 1" one
  text. Board, `examples/scroll` flung: 5.5 -> 4.35 ms a frame (triangles
  made 0.57 + 0.55 -> 0.22 + 0.20, 30 draws kept of 41); `examples/views`
  a tap 1.7 ms; pixels as before on the host (one of `views` by 1), GPU =
  software within 2 / 4.

- 2026-11-25: more widgets, in the language (`lib/Controls.fr`,
  `lib/ImageView.fr`). `CompoundButton` (a `TextView` with a mark before
  its text, `Checked` / `OnChanged`) under `CheckBox`, `RadioButton` (one
  of a `RadioGroup`'s choices) and `Switch`, each only its `DrawMark`;
  `Slider` (a tap, or a drag past the touch slop that claims the touch, so
  it lives in a `ScrollView` as Flutter's does in the arena),
  `ProgressBar`, `Divider`; `ImageView` with Flutter's `BoxFit` (`Fit`)
  and its sizing (the picture's shape kept within the constraints).
  `View`: `Clickable` and a virtual `PerformClick()`, so a control acts on
  a tap without taking the app's `OnClick`. Nothing new in the VM or gfx.
  `examples/widgets` (all of them on a scrolling page). Board: taps and a
  drag sent over HTTP tick, choose, switch (the card it hides is laid out
  away) and slide; the screen as the host's.

- 2026-11-25: animation. A render node has a matrix and an alpha
  (`gfx::Node`): a NODE plays its list under the matrix (after the move
  to its box's corner; the box's clip is the box around where it lands)
  and every color in it times the alpha (the state's, through nested
  nodes: fills, text, gradients baked with it, images by a new alpha of
  `Draw::Image` / `Fill::Image`); no layer, each thing fades on its own.
  `View.Transform` (VM) makes the matrix: scaled, then turned, about the
  pivot, then moved; a translation alone is rounded to whole pixels, so a
  slide draws the kept shapes, text and images as a scroll does. A frame
  clock in the VM, `Looper.PostFrame` (`Vm::frame_us`, 16.7 ms: what is
  posted before a frame's time runs together at it, then the window's
  traversal posted from there, one frame for all of them; virtual time in
  the tests, so they are exact). Framework, in the language
  (`lib/Animation.fr`): `Animator` (Android's `ValueAnimator`: from / to,
  duration, delay, repeat, reverse, a curve), Flutter's curves (`Cubic`
  by bisection, `Bounce`, `Elastic`, `Flipped`, `Curves`), `View`'s
  `TranslationX/Y`, `ScaleX/Y`, `Rotation`, `PivotX/Y`, `Alpha` (kept in
  a `Motion` object only a view that moves has) and `FadeTo` / `SlideTo`
  / `ScaleTo` / `RotateTo`; a touch goes through a view's motion back
  (`Contains`, `LocalX/Y`), so a view is tapped where it is drawn. The
  switch's thumb slides, `ProgressBar.AnimateTo` / `Indeterminate`, the
  scroll's fling steps by the frame clock. `examples/animation` (six dots
  by six curves, a card that fades, slides, grows and turns, a spinner).
  Board: the example at the panel's 58 frames a second, 1.9 ms a frame
  (95 tiles; 32 draws kept, 5 made: the spinner turned and the bar);
  taps sent over HTTP land on the card where it is drawn, turned and
  slid; GPU = software within 6 but the turned image's edges (the nearest
  pixel, each its own way: as before).

- 2026-11-25: surfaces, the compositor's step 1, and gfx's SURFACE op.
  gfx: `op::SURFACE` (id, box): the picture the player has under the id
  (`Picture`: premultiplied ARGB or opaque), over the box under the
  matrix, the clip and the alpha as an image is (`Draw::Surface`; off
  the grid its rectangle's triangles with `Fill::Surface`, the place in
  the picture as a unit square); the software player takes the pictures
  from the caller (`List::play_over`), the GPU's is told the buffers
  (`set_pictures`: sampled where they are). Board: the GPU player keeps
  nothing of its own from frame to frame any more: gfx's `Scratch`, the
  kept shapes, coverages and texts and the buffers' tiles are a
  surface's (`gpu::Retained`, swapped in for a play); the GPU, the
  programs, the atlas and images' textures stay everyone's. `display.rs`:
  a surface per window (two buffers of the screen's size, its
  `Retained`, the list its front buffer holds); the foreground's newest
  list is played into its own back buffer and the FIMD's window 0
  switched to it; a window behind isn't drawn (its newest list waits in
  `procs`), the two shown last keep their surfaces, older ones give the
  buffers back; with no window, a blank buffer. Board (taps over HTTP):
  views, then animation over it (1.99 ms a frame, 1.9 before), stopped:
  views is back by a switch alone, the screen pixel for pixel what it
  was; taps sent to views while it was behind show when it is back,
  GPU = software within 3; five windows opened and closed one by one,
  the one under each coming back, the first (its buffers given up
  meanwhile, played whole) pixel for pixel what it was. A SURFACE
  hasn't been drawn on the board
  (no list has one before step 4): its GPU path is untested there.
- 2026-11-25: a second window, the compositor's step 2. An app's
  manifest says what its window is (`window = "statusbar"`, with the new
  permission `windows`; default `"app"`): in the module's flags (bits
  0-3, `ferrite_format::window`), checked by the loader (`BadWindow`),
  `Program::window`. `examples/statusbar` (`ferrite.statusbar`: the time
  since the start, its taps counted) is in the image beside the app and
  started at boot; `fr stop` without a pid and the idle restart leave it
  alone. Board: a window's size is its kind's (`display::window_size`:
  the bar 1280 x 32), `Screen.Width` / `Height`; `display.rs` plays the
  newest app's and the bar's lists into their surfaces (one player, a
  `Retained` each) and the FIMD scans them, the bar as its window 1 over
  window 0 (opaque: the software player's target writes alpha 255, the
  GPU's clear has it), both windows' registers written under one hold.
  Insets: `Screen.Inset(edge)` / `InsetTop()`... (`Vm::insets`), a
  message `Input.Insets` (-6) when they change; `Window` lays its content
  out inside them (an app's own drawing is still the whole screen:
  edge to edge). Touches: `procs::send` without a pid sends a touch to
  the window under the finger where it went down (the bar over its
  lines, else the app in front) until it lifts. The screenshot is put
  together from the scanned buffers (the bar's lines its own). The frame
  interrupt (HAL: `Fimd::enable_frame_interrupt` /
  `take_frame_interrupt`; `display::on_interrupt` from `handle_irq`)
  wakes the wait for a switch (no more polling; the scan address is
  looked at for 2 ms after it) and is the frame clock: the last vsync's
  time and the measured period go to every process's VM (`Vm::vsync`,
  `frame_us`), `Looper.PostFrame` posts to the display's ticks; a
  process whose window isn't on the screen has its frames held
  (`Vm::hold_frames`, `procs::set_shown`). If the interrupt doesn't
  clear (1000 in a second) it is turned off: polling and a free clock
  again. Measured (GPU, 1000 MHz): a vsync every 17.234 ms (58.0 Hz);
  `examples/animation` 582 frames in 10 s, each shown at the vsync after
  its tick (1.9 ms to draw, 15.2 ms waiting for the vsync); behind
  `examples/views` its process runs no instruction (10 724 226 steps
  before and after), in front again 582 frames; a tap on the bar counts
  there, one on a button of the app under it there, a finger down in the
  app and lifted over the bar stays the app's; the bar stopped, the app
  lays out to the whole screen again; GPU = software within 3 (but the
  clock's digits, a second apart). Not done: a touch's coordinates are
  the screen's (both windows start at its corner).
- 2026-11-25: the window manager, the compositor's step 3. `crates/wm`
  (`no_std`, 16 tests on the host): the apps' windows a stack (a new one
  on top, `raise` puts one there, one that ends leaves; the top one has
  the focus), the newest status bar over them (its height the apps' top
  inset). A change of the app in front is a `Transition` of one layer
  over the app under it: in from the right or fading in, out to the right
  or fading out, `fast_out_slow_in` over 300 ms, its clock started by its
  first frame shown; a new one ends one running where it was going. The
  `Scene` (layers: pid, place, size, plane alpha, whether it takes
  touches) and `Scene::planes`: the bottom layer on FIMD window 0 when it
  covers the screen as it is, the others on 1-4 (at rest: app 0, bar 1;
  in a transition: the one under 0, the moving one 1, the bar 2), so the
  HAL needed nothing new. Touches: the topmost layer that takes them under
  the finger where it went down (not an app going away), until it lifts,
  in that window's coordinates (as it is now, or as it was when it left
  the screen); this replaces `procs`' `foreground` and finger table, and
  messages without a pid go to the focus. Board: `display::WM`;
  `display.rs` tells it the windows, shows its scene on the five windows
  under one hold, every vsync while it moves (a frame where nothing moved
  waits for the next vsync), keeps the surface of a window whose process
  ended while it slides away, and the screenshot blends the windows by
  their plane alpha. `POST /api/front?pid=N[&anim=slide|fade|none]`,
  `fr front`, `apps` in `/api/status`; a touch over HTTP without a pid
  goes through the hit test as the panel's do. Measured (GPU, 1000 MHz,
  `examples/views` and `examples/animation`): each transition 16-19
  frames in 275-310 ms (one per vsync: 17.4 in 300 ms at 58 Hz), the
  animation app drawing a picture each frame meanwhile; screenshots in the
  middle of a slide, a fade and a close as expected, the bar over all;
  a tap on views' button counts (40 % to 30 %).
- 2026-11-25: a firmware version, `yyyy.mm.dd.n` (the n-th build of the
  day whose image changed): `exynos4412.ps1` writes it into `ferrite.bin`
  after the build over `src/version.rs`'s marker (a new number doesn't
  make cargo build again), counting in the ignored
  `bsp/exynos4412/version.txt`; the boot line, `GET /`, `/api/status`
  and `fr firmware` show it.
- 2026-11-25: the GPU's composition, the compositor's step 4. The window
  manager's transitions are poses now (`Pose`: corner, scale, alpha):
  each layer of a move goes from one to another, so a slide, a fade, a
  scale (`Anim::Scale`: from 0.8 in the middle, fading in; back when it
  goes) and the recent apps are one mechanism. The recent apps
  (`show_recents`, `POST /api/recents`, `fr recents`): the apps as cards
  at half their size side by side, the one in front in the middle (it
  shrinks to its card, the others fade in), a drag scrolls them (no app
  gets it), a tap on a card puts that app in front (it grows from the
  card, the others fade where they are), a tap beside them the one that
  was; the bar stays over them and takes its own touches. A touch on a
  scaled window is in its own coordinates. `Scene::split`: an unscaled
  layer on a FIMD window as before; a scaled one and those under it (and
  the lowest past five windows) composed: `ferrite_wm::compose`, a gfx
  list of the background and a node a layer (one SURFACE, the layer's
  matrix and alpha), from the topmost layer that covers the screen;
  tested on the host by gfx's software player. Board: the composition is
  a surface of its own (pid 0, made when needed, its buffers back after),
  played by the GPU from the windows' front buffers (`set_pictures`, a
  serial a buffer for the damage, sampled bilinear) or else in software,
  only when its layers or pictures changed; window 0 shows it, the
  unscaled layers lie over it. Only the layers seen are drawn and get
  frames (a card off the screen or an app covered waits). Without the
  GPU a scale is a fade and the recent apps come at once (the software
  player composes a frame in ~250 ms). Measured (GPU, 1000 MHz): a scale
  16 frames in 310 ms, the recent apps in and a pick 14-19 frames in
  241-310 ms; the recent apps with the animation example's card moving
  58 frames a second, 4.9 ms a frame to draw (its own 1.9, the
  composition ~2.7 ms, PP mostly); screenshots of a scale, the cards, a
  drag and a pick as expected.
- 2026-11-25: the launcher, the compositor's step 5 begun. A window kind
  `launcher` (`window::LAUNCHER`, with `windows`): an app's window the
  window manager keeps among the apps but not among the recent apps;
  `Manager::home` puts it in front, the app in front shrinking away over
  it (from the recent apps it fades in under the cards); `expect(pid,
  anim)`: an app a launcher started grows in (a scale) instead of
  `open`'s slide. The system's services for apps, `Ferrite.System`
  (`lib/System.fr`, VM intrinsics behind the permission `apps`, the new
  `permissions::APPS`, through `Vm::system`, a `ferrite_vm::System`):
  the apps there are (id, label), start one (or raise it), raise a pid,
  home, the recent apps. Board: `BoardSystem` (`main.rs`; `apps::apps`:
  the image's then the installed modules that are apps of window
  `app`), the image carries the status bar, the launcher
  (`examples/launcher`, `ferrite.launcher`: run at boot after the bar)
  and two apps (`examples/animation`, `examples/views`); the status bar
  has Home and Recents. A program whose installed modules don't link
  (an installed framework older than the image's system apps) is loaded
  from the image's (`apps::program`). On the board: the launcher's
  tiles, a tap grows the app in (13-14 frames in 310-327 ms), Home
  shrinks it away (18 frames in 292 ms), a second app from the launcher,
  the recent apps with the two apps' cards and not the launcher, Home
  from them back to the launcher; screenshots as expected.
- 2026-11-25: closing apps, the sim and golden tests: step 5 done. In the
  recent apps a card dragged up follows the finger, fading; let go past a
  third of its height its app is closed (the card flies on up, the
  others close the gap; the last one gone, the launcher fades in), else
  it goes back; a drag across still scrolls. `Manager::close`,
  `take_closed`: the board kills those processes, the manager doesn't
  take their windows again while they end. The sim (`crates/cc/src/
  sim.rs`): the board's system on the host, single-threaded and by its
  own clock (a process runs when its looper is due or it has mail, a
  frame each 16.7 ms: windows to the manager, each window's newest frame
  played into its pixels, the screen composed by `ferrite_wm::compose`
  and gfx's software player); `Ferrite.System` and `Process.Send`
  through a thread-local the sim answers after each slice. Golden tests
  (`crates/cc/tests/golden.rs`): boot, a launcher's tap opening views
  (and in the middle of its scale), a tap on its button, Home (in the
  middle of the shrink), the animation app from the launcher, the recent
  apps, the animation's card swiped away, views again: 15 pictures
  (screen and windows) by hash, the same in debug and release builds;
  ~10 s in debug, 1.3 s in release. `fr sim`: in a window (`minifb`), by
  the real clock, mouse as the finger. On the board: a card swiped up
  over HTTP touches, its process `killed`, the other card in the middle.
- 2026-11-25: a scroll's stretch and thumb (`lib/Scroll.fr`). Past an
  end a `ScrollView` stretches as Android 12's does: what a finger pulls
  beyond the start or the end (taken back first when it turns, the rest
  scrolling) scales the child along the axis about its edge there, `1 +
  0.2 (1 - 1 / (1 + 2 f))` for `f` the pull over the view's length; let
  go, a critically damped spring (14 rad/s, steps of 4 ms each frame)
  takes it back; a fling that reaches an end goes on as the spring's
  speed. A touch catches a spring as it does a fling. The thumb, a
  `ScrollThumb` child over the content, moves with the offset and fades
  (Alpha, as a node: nothing drawn; an alpha-0 node is skipped by the
  players) 300 ms after the last move. Golden tests of it in the sim
  (`tests/golden/scroll.txt`: a pull, the spring, a scroll and its
  thumb, the thumb faded, a fling into the top: stretched ~5 %,
  springing, at rest); the switching test's pictures unchanged (the
  launcher's scroll view: its thumb hidden). The golden hashes are a file
  a test now (`tests/golden/<test>.txt`, pictures in
  `target/golden/<test>/`). Board: a pull at the top stretches, a fling
  into the top stretches and springs back. Screenshots taken during a
  fling are torn at times, the panel not (looked at): a frame drawn into
  the buffer while CPU3 still reads it, the screenshot isn't held against
  the display's swap (`GET /api/screen` to copy between two frames, if
  it matters).
- 2026-11-25: touches that got lost (the user, on the panel, in the
  scroll example). The touch task already slept on CHG's interrupt with
  async I2C (not polling), but with no backstop: a missed interrupt left
  the controller's messages waiting till the next one, a lift with them.
  Now as ferrite-ui-xl's: it looks every 20 ms anyway, and counts (in
  `/api/status`'s `touch`: messages, I2C errors, wakes by the interrupt
  and by the backstop, backstop looks that found messages, touches no
  window took). A full mailbox (64: the app busy) drops a finger's move
  rather than anything else, and a down or an up takes a queued move's
  place (`dropped` in `/api/status`). A message carries the time it came
  (`procs::Msg::at`, `Vm::deliver_at`; a touch the time it was read), and
  `Input.Time()` gives it to the app: `ScrollView` tracks a finger's
  speed by its touches' times, not by when it handled them (a batch of
  moves handled in one turn made a fling's speed wrong).
  Still sticking on the panel: a trace of the controller's messages
  (`GET /api/touches`: the last 1024, ms, down / move / up, T9 status,
  place, amplitude; the touch line at boot gives T7's intervals: 255,
  free-running) showed no missed interrupt (6 backstop finds in 1500
  messages) but two things of the mXT's. A lift is told 1-54 ms after
  the last move (median ~25): the velocity tracker took a finger resting
  more than 40 ms before its up as stopped, so many flings didn't start;
  now 100 ms. And a light finger (amplitude 4-10) is lost mid-stroke: a
  release, then a press again 1-24 ms later (15 of 93 strokes), which the
  scroll took as a new touch (stopped, the slop again); now a lift is
  held 30 ms in the touch task and a press of that finger meanwhile goes
  on as a move (the up, when it is one, keeps its time).
  The user: better now. (A second trace: 9 of 105 strokes still split
  by the controller, all within the 30 ms held.)
- 2026-11-25: gestures. `GestureDetector` (`lib/Gesture.fr`): tap,
  double tap, long press, scale, after Flutter's recognizers and their
  constants, on the views' touch dispatch (it wraps a child that gets the
  touches as ever, cancels the child's touch and claims it when a long
  press or a scale is recognised). Several fingers reach the views now:
  the `Window` gives fingers past the first, while the first is down, to
  `View.DispatchPointer` along the first finger's path (Android's pointer
  down / up); before, it dropped them. `examples/gestures`: a card to
  pinch, double tap back, long press for a colour.
- 2026-11-25: focus, keys and text input. Views take the keys with the
  focus (`Focusable`, `RequestFocus`, `OnKey`; Tab moves it, Enter
  clicks); `TextField` (caret, scrolling, blink, submit); the soft
  keyboard (`Keyboard`, in the framework: views of buttons, as the app's
  own input method) under the tree while an editor has the focus, the
  tree laid out above it (`WindowRoot`: the window's root is now a group
  of the content and the keyboard: one node more); `Enabled` (no taps,
  faded by its node's alpha). Golden `input`: the keyboard, typing on it,
  console keys, sending.
- 2026-11-25: gravity and alignment. A view's place in a larger box was
  there (`Align`, `Center`, `Stack`, the flex axes); the text's wasn't:
  `TextView` breaks its text into lines (at '\n', between words where
  the parent's width is less, a long word between characters;
  `MaxLines` with "…") and puts them by `AlignX` / `AlignY` (Android's
  gravity; `Centered` is `AlignX` 0). Short text, the usual case, is
  measured once (it fits: one line). `examples/align`.
- 2026-11-25: animation, the framework's part. `Spring` (Android's
  SpringAnimation, its closed-form solution and constants); a `Button`'s
  ripple from the finger (a 48-gon cut to the rounded box by
  Sutherland-Hodgman: one convex path; a rectangle clip would show the
  corners); `ViewGroup.AnimateChanges` (fade in / out, the moved slide
  by their translation) and `Insert`. The frame clock was the panel's
  vsync already (`Vm::vsync`). Left: a faded group as one layer, a clip
  that turns (both in gfx and the GPU player).
- 2026-11-26: text input's rest. Keys: `Input.KeyUp` / `KeyDown` /
  `KeyPageUp` / `KeyPageDown`, modifiers as bits above the key (`Shift`,
  `Ctrl`, `Alt`); Shift+Tab focuses back. `ferrite_wm::keys::Decoder`: a
  terminal's bytes into keys (UTF-8, Ctrl+letter, VT100 / xterm arrows,
  Home, End, Delete, pages, modifiers): the board's console uses it;
  `fr sim`'s window types into the app in front (F1 / F2 for home and
  the recent apps). `Clipboard` (Android's ClipboardManager:
  `System::clipboard` / `set_clipboard`, the board's a spin-locked
  string, the sim's; without a system the VM's own). `TextField`: the
  selection (Shift + moves, Ctrl+A, a double tap, a long press and the
  finger: it `Claim`s the touch from a ScrollView), Ctrl by words, Cut /
  Copy / Paste by keys and by a floating toolbar (`Window.ShowPopup`),
  several lines (`MaxLines`, `MinLines`: broken between words, Up /
  Down, the box grows then scrolls). `View.RequestRectangle` (a
  ScrollView scrolls it in sight) and `RequestVisible`: the window keeps
  the focused view (a field's caret line) in sight after each layout,
  above the soft keyboard. The soft keyboard's Del repeats when held
  (400 ms, then every 50 ms). `examples/input`: notes on several lines in
  a ScrollView; golden steps 4 .. 11.
- 2026-11-26: a scroll frame's GPU, by what doesn't change under it. The
  GPU's time is the tiles it writes (~0.75 us each, clear and write-back,
  whatever is drawn), and in a scroll every tile's draws move. But a tile
  wholly inside an opaque plain fill shows that colour wherever the
  shape is: gfx's `Draw::Tris` says which pixels its triangles cover
  whole (`inside`: a convex fill's inner polygon, coverage 1, a large
  rectangle in it by `tess::inscribed`, kept with the triangles and cut
  by the clip), and the GPU player's `Damage::cover` numbers the tiles
  in it (and in an opaque FILL_RECT) by the colour alone, over what was
  folded into them before. A row's inside keeps its tiles while the row
  is still over them. Board, `examples/scroll` flung (6000 px/s and
  back): 3040 -> 1950 tiles a frame, the GPU's run 2.39 -> 1.77 ms, a
  frame 4.5-4.9 -> 3.9-4.2 ms; after short flings the screen equals a
  whole software redraw within 2.
- 2026-11-26: clips that turn. A CLIP_RECT under a matrix that turns it,
  and a node's box that turns with its view, were the box around the
  turned rectangle. Now the state keeps the turned rectangles' sides
  too (`gfx::turned::Turned`, up to eight, saved and restored with the
  clip) and every draw under them goes through them: one inside them
  as it is (a shape by its corners, its fringe allowed half a pixel past
  a side: kept shapes stay kept), one outside any not at all, one across
  cut: triangles by Sutherland-Hodgman against each side, a half-pixel
  ramp of coverage across it (a shape's own fringe), a coverage times
  the sides' (kept as it is when that changes none of its pixels), and
  text, images, pictures, plain rectangles as those. Both players draw
  the result as they draw anything. `examples/animation`: the card's
  picture is a strip of the star (`Fit.Cover`), cut where the card
  turns. Board: a frame of the turning card 3.2 ms (2.3 at rest).
- 2026-11-26: turned text as glyphs on the GPU. Text under a matrix that
  isn't a translation and one size was a coverage of the frame (each
  pixel through the matrix into the bitmaps, bilinear): now gfx gives it
  to the player as it is (`Draw::Glyphs`: the glyphs' matrix, size,
  colour, text, clip). The software player and a turned clip work its
  coverage out as before (`glyph_coverage`, in the text's own place:
  the pixels as before); the GPU player draws each glyph as a quad
  through the matrix sampling the atlas bilinear (`Tex::Glyphs`; the
  atlas now leaves an empty texel all round each glyph), cut to the
  clip with its texels, kept and moved as upright text is. Board,
  `examples/matrix`: 8.3 -> 6.7 ms a frame (turned text 4.0 -> 0.4 ms).
- 2026-11-26: an upright scaled image filtered in the software player
  too: drawn at another size than its own, its rectangle's triangles
  with the image under a matrix (bilinear, as the GPU samples it; at its
  own size still the exact copy). Board, `examples/gallery` (a photo
  scaled down, icons up): GPU against a whole software redraw within 4
  (182 channel values over 2), where they differed all over the photo.
  Golden `switching` takes the animation card's smoother star.
- 2026-11-26: `ClipPath` (Android's `clipPath`). gfx's CLIP_PATH (PATH's
  operands) cuts what follows it, till the RESTORE of what was saved
  before it (else the list's end), to a path's inside: those ops are
  played in software into a picture of the path's box in the clip (over
  black and over white: its alpha, `unblend`, now shared with layers),
  its alpha times the path's exact coverage (`mask.rs`, non-zero /
  even-odd), and drawn as an image (both players; a turned clip around
  it cuts the image). The picture is kept (`Scratch::clips`) by a number
  of its ops, the path, the state, and the nodes and images under it, as
  a layer's is. Language: `Screen.ClipPath(path)` / `Canvas.ClipPath`
  (`ClipPathData`, as `PathData`); lang test `canvas_clip_path`, gfx
  `clip_paths_cut_what_follows` (a circle's area, nested ones meet, kept
  from frame to frame). Board, `examples/canvas`'s stripes in a star:
  cut, anti-aliased; while the stripes move the picture is played again
  each frame: 19 ms of the A9 (25.6 before `unblend` lost its divisions
  where the alpha is whole); a still one costs nothing. Golden `apps`:
  the framework's size.
- 2026-11-26: layers on the GPU. Before a frame the GPU player asks gfx
  which layers changed (`List::layers_to_play`: those the frame reaches,
  not under another layer, whose kept picture isn't the player's for what
  they are now), plays each (`render_layer`: its list, its box the
  screen) into a buffer of its own (the box rounded up to 16, cleared
  transparent, premultiplied; its own `Retained`, so only its changed
  tiles are rendered) and gives gfx the picture (`set_layer`: an
  `Image::elsewhere`, no pixels, whose texture is that buffer, of a new
  number each time). gfx draws it as it drew the software one (under the
  node's matrix and alpha, bilinear); the software player plays a
  layer the GPU made again itself (`Scratch::elsewhere`), and the GPU
  one the software made. A layer under another is in the other's
  picture (software, as before). Board, `examples/layers` (now with a
  count ticking inside the turning group): 10 layers played a second,
  2.2 ms a frame; the frame's "tris" time, which held the layer's
  software play, went from 4.6-5.5 ms to 0.2 ms. Software and GPU
  pictures alike. The notches seen on the discs' edges were the
  screenshot's: `GET /api/screen` read the scanned buffers while the
  next frames were drawn into them; no frame is played while one is
  taken now. `POST /api/gpu?damage=0` renders every tile every frame (to
  tell the damage's faults from the drawing's).
- 2026-11-26: a `ClipPath`'s picture on the GPU. gfx finds the
  CLIP_PATHs whose pictures the player hasn't by a run that only follows
  the state (`List::clips_to_play`, `Scratch::dry`: the draws and layers
  skipped; only when a list of the frame has a CLIP_PATH), each with its
  ops (a list of their words and the images), the state at it, the box
  and the path's coverage (`PlayClip`). The GPU plays each into a buffer
  of its own (`render_clip`; a spare of its size, two taking turns when
  it changes every frame), its last draw the coverage blended
  "destination in" (the HAL's new `Blend::DestinationIn`: source ZERO,
  destination SRC_ALPHA, 0x0C03_80D2), and gives gfx the picture
  (`set_clip`). Board, `examples/canvas` (the stripes in the star move
  every frame): 10.7 ms of work a frame (29.7 before), a clip played each
  frame, every vsync shown; a still test (stripes and text in a star, an
  even-odd ring, a turned circle): GPU against software within 8 (714
  pixels over 2: the turned text and edges).
- 2026-11-26: pictures in pictures on the GPU too. gfx's
  `layers_to_play` / `clips_to_play` look in `Of` the frame, a layer or a
  CLIP_PATH's picture (`List::start`: its list, state, depth, where its
  draws go; the walk for layers skips what a CLIP_PATH cuts: those are in
  its picture), and the player plays those of each picture before it
  (`play_parts`, recursively, each with its own `Retained`). gfx test
  `pictures_in_pictures_are_the_players_too` (a stand-in player: a layer
  in a layer, a CLIP_PATH in a layer, both in a CLIP_PATH; each asked
  for where it is, the picture the software player's exactly). Board,
  `examples/layers` (the count a layer of its own in the group, a badge
  of stripes cut to a circle in it): 20 layers and 10 clips played a
  second, 0.2 ms of the frame's render, GPU and software alike.
- 2026-11-26: Settings: Battery (Android's). `battery.rs` (CPU0's
  `keys_task`): the MAX17040 gauge on I2C3 and the MAX8903's pins read
  every 2 s into atomics, the level sampled every 5 minutes (a day kept,
  in RAM: it starts again at boot). `Device` keys `battery.level` / `mv`
  / `status` / `interval` / `history`; `lib/Battery.fr` (Android's
  BatteryManager: Level, Millivolts, Status, History, MinutesLeft at the
  last hour's pace). Settings: the level, what it does or how long it
  lasts, the last 24 hours as bars (green while charging), the status
  bar's percentage (`battery.percent`, kept), voltage, charger. The
  status bar: a battery icon (a bolt while charging, red under 15 %),
  the level as a number. On the board: 53 %, charging, 3.95 V.
- 2026-11-26: Settings, section 6: About tablet (Android's). `Device`
  keys `device.model` / `cpu` / `mhz` (`cpufreq::arm_hz`) / `gpu` /
  `firmware` (`version::get`) / `uptime`, `memory.total` (the DRAM) /
  `heap` / `used` (`heap::stats`: the apps' VMs live in it); the
  framework's version from the PackageManager, the IP and MAC as the
  network page has them, the licenses (FreeType's FTL credit, Roboto's
  OFL, zune's, Embassy's). On the board: 27.1 MB used of the 960 MB heap.
  The Settings app has its six sections.
- 2026-11-26: Settings, section 5: Storage (Android's). `Device` keys
  `storage.total` / `storage.free` (KiB: the ext4's own counts,
  `storage::usage`) and `storage.system` (`system/` and `ferrite/`,
  `storage::tree_size`); the apps and their data from the
  PackageManager, Other the rest (the journal, xl's files). A bar of the
  parts, a row each; Apps / App data open the apps by what they take,
  one opens its info in Apps. On the board: 102.8 MB used of 13.5 GB.
- 2026-11-26: the PackageManager (Android's), and Settings' section 4:
  Apps. `System` (Rust) has `packages()` / `package(id)` (a
  `ferrite_vm::PackageInfo`, `PackageInfo::of` a module) / `uninstall` /
  `stop` instead of `apps()`; `Files::size`. Intrinsics
  `Ferrite.PackageManager` (`Ids`, `Describe`: a package as lines,
  `UninstallPackage`, `ClearPackageData`, `StopPackage`; the last three
  under the permission `packages`, not on the caller).
  `lib/PackageManager.fr` parses them into `PackageInfo`; `System.Apps`
  / `Label` are built on it. The board: `apps.rs`'s `ids` / `info` /
  `stop` / `uninstall` (installed only; one in the image goes back to
  it, one only installed takes its `xxl/data/<id>/` along and isn't
  removed while another requires it; `DELETE /api/packages/<id>` the
  same). A package installed or removed is told to every process
  (`procs::packages_changed`, `Input.PackagesChanged` -8): the launcher
  fills again. Settings: the apps (launchable first, then the system's,
  by label; letter icons), an app's info (Open, Force stop, Uninstall /
  Uninstall updates, version, source, processes, sizes, Clear storage,
  permissions, requires; dialogs first). Golden test `apps`.
- 2026-11-26: DNS servers chosen (the user's ask: the network's may be
  blocked or wrong; here DHCP gave 8.2.2.4, which never answers).
  `net.dns`: "auto" or up to three IPv4 addresses (`settings.rs`, kept);
  `net.rs` asks them with its own DNS client (an A query over UDP, RFC
  1035: embassy-net's can't be given other servers than DHCP's, so its
  `dns` feature is off), the chosen ones else DHCP's, one after another.
  `Device.WifiDns` the ones asked. Settings: a DNS servers row under
  the network (Automatic / These servers). `GET|POST /api/setting` reads
  and changes a setting from the host (curl).
- 2026-11-26: Settings, section 3: Date & time. The wall clock: UTC as
  µs since 2000, an offset from the MCT's count (`Vm::now`, every core's)
  in `clock.rs` (an atomic: any core reads it); read from the MAX77686's
  RTC at boot (from 2020 on, else 2000-01-01 at boot, source "none"),
  set by hand (`time`) or from the network (`net`'s `sntp_task`: SNTP to
  pool.ntp.org, time.google.com's address when the name isn't found,
  every 6 h, a minute after a failure, at once when `time.auto` is
  turned on) and written back to the RTC by CPU0. `System::wall_offset_us`;
  `Ferrite.Clock.Seconds` / `Fraction` (seconds since 2000 in an int:
  till 2068). `lib/Clock.fr`: `Clock` (the zone, `time.zone` minutes
  east of UTC; `time.auto`; `time.24h`; `Set`) and `DateTime` (civil
  dates by Howard Hinnant's algorithms, in the language). The status bar
  shows the time (the zone, 12 / 24 hours) instead of the time since
  boot. The page: Set time automatically, Date and Time (pickers; dimmed
  while automatic), Time zone (a list with a place in each), 24-hour
  format. The sim's clock: 2026-11-26 09:41 UTC at start, UTC+03:00.
- 2026-11-26: Settings: joining and forgetting networks, live (the
  user's choice: as Android, no restart; the network saved in
  `system/wifi.txt` itself, uart_boot's and xl's too, so forgetting
  asks first and says the boot loader loses it). The HAL's
  `wifi::port` / `Port::serve`: the stack made once with its link down,
  a chip served while joined until it is lost or told to stop, so
  `embassy_net` (sockets, DHCP) outlives the networks. `net.rs`: CPU3
  runs the chip whenever its firmware is there (a network or none),
  `wifi_task` scans, joins, serves, leaves and joins again as asked
  (`net::scan` / `connect` / `forget` from any core: a flag and a
  `Signal`); a failed join says why ("not found", "check the
  password") and is tried again 30 s later; a lost one at once.
  `wifi.txt` rewritten keeping its other lines. The commands are
  settings (`wifi.scan`, `wifi.connect`, `wifi.forget`: the permission
  `settings`), the results facts (`wifi.networks`, `wifi.scanning`,
  `wifi.scans`, `wifi.error`, `wifi.available`); `lib/Wifi.fr`
  (`Ferrite.Wifi`, `WifiNetwork`: Android's WifiManager) on them. The
  page: the saved network (Forget; a tap when it failed asks the
  password again), Available networks (Refresh; a lock on secured ones,
  the ones it can't join dimmed), the details below; Android's
  password dialog (`TextField.Password`, Show password). The sim's
  WiFi: four networks, `ferrite123` the password; golden `settings`
  forgets, fails with a wrong password, joins.
- 2026-11-26: Settings, section 2: Network & internet. `Ferrite.Device`
  (`lib/Device.fr`: facts by key, any app reads them; `System::info`):
  the WiFi's state, network, address, signal and channel when it joined,
  the chip's MAC, the host name (`net::info`: what `join` and the DHCP
  task found, in atomics). The page: the network with Android's WiFi
  glyph lit by the signal (its thresholds), then the network's details
  and the HTTP API's address; read again every two seconds while it
  shows. The sim's WiFi is a fixed one. Next: Date & time (the RTC, the
  offset from UTC, kept), then apps, storage, about.
- 2026-11-26: Settings, its first section (the user's choice: like
  Android's, section by section). `Ferrite.Settings` (`lib/Settings.fr`,
  Android's Settings.System: values by key, any app reads them, changing
  one needs the permission `settings`): `System::setting` /
  `set_setting`. On the board `settings.rs`: `brightness` (0-100 %, the
  backlight, applied by CPU0, the PWM being its) and `gpu` (on / off,
  `display::GPU`; on only if the GPU passed its self-test,
  `gpu.available`), in `xxl/settings.txt`, read at boot (the backlight
  6 % until one is set, as before), written a second after the last
  change (a slider sets many). The sim keeps a brightness of its own
  and no GPU. `examples/settings` (`ferrite.settings`, in the image's
  `SYSTEM`): Android's tablet layout, Material 3's dark colors, the
  sections on the left (a round icon drawn in the language, a title, a
  summary; the chosen one in a pill), the page on the right (category
  headers, preference rows: a switch row toggles from anywhere on it, a
  slider row). Section 1: Display (the brightness slider, the GPU
  switch). Golden test `settings`, lang test `settings_service`. Next
  sections: network, apps, storage, about.
- 2026-11-26: phase 6 begun: the apps' own files (the user's choice).
  `Vm::files` (`ferrite_vm::Files`: read, write, delete, list, by the
  app's package id, the last module loaded): `Ferrite.Files`
  (`lib/Files.fr`, Android's internal storage, whole files only, at most
  1 MiB; names 1-64 of `a-z 0-9 . _ -`, not `.x` nor `x.new`, checked in
  the language (an `ArgumentException`) and again by the VM; no
  permission: an app reaches only its own) and `Ferrite.Preferences` on
  it (`lib/Preferences.fr`, SharedPreferences without the editor: a
  `NAME.prefs` of `key=value` lines, `\` as `\\`, a line break as `\n`
  and a key's `=` as `\=`; `Save()` writes it whole if anything changed). On the board
  USERDATA's `xxl/data/<id>/` (`BoardFiles`, `storage::write`: written
  as `NAME.new`, renamed, committed, on the app's core under the file
  system's lock); on the host `ferrite_cc::files`: in memory for the
  run (the sim's: the same inputs, the same pixels), or `--data DIR`
  (`fr run`, `fr sim`). FreeCell keeps its games played and won in
  `stats.prefs`; the golden test ends it and starts it again. Lang
  test `app_files`. Not yet: an app's files removed with the app, a
  look at them over HTTP.
- 2026-11-25: FreeCell from ferrite-ui-xl (the user's choice,
  `examples/freecell`): the same rules, numbered deals, taps, drags, runs,
  cards that go home by themselves and undo; here each card is a view
  drawn in the language (xl's `make_assets.py` faces, no images), the
  game's piles the model, `Table.Sync` sliding every card from where it
  shows to its place (in front, in the piles' order); the win, a new
  game and a restart through dialogs. Statistics only for the session
  (xl kept them in the EEPROM; apps here have no storage of their own
  yet: kept since 2026-11-26, `stats.prefs`). Found: text under a rotation (xl's cards' turned-round index) is
  drawn glyph by glyph as coverage: 52 cards of it ran the GPU's frame
  memory out (`Gpu(OutOfMemory)`, the frame in software, 56 ms) - left
  out of the cards; turned text on the GPU is to be made cheap (a
  glyph atlas quad turned, as upright text is). Golden test `freecell`.
- 2026-11-25: Dialog (the user's choice). `lib/Dialog.fr`: AlertDialog's
  API and Android's two switches (`Cancelable`,
  `CanceledOnTouchOutside`), plus a veto (`ShouldCancel`, Compose's
  `onDismissRequest` / Flutter's `PopScope` in spirit) and a pulse when a
  cancel is refused. In the window's root over everything (snackbars
  stay under dialogs); modal for keys. Golden test `dialogs`. Then the
  standard dialogs (an icon each, drawn: `DialogIcon`; `Dialog.Error` /
  `Warning` / `Info` / `Success` / `Ask`), and an app that stops is told
  by an error dialog, not a snackbar (the user's choice: `Input.Notice`
  with `NoticeError`, its text the title and the reason; golden test
  `errors`, was `snackbars`).
- 2026-11-25: Snackbar (the user's choice, for an app that stops). In the
  framework (`lib/Snackbar.fr`): Android's API (`Make`, `SetAction`,
  `Show`, `Dismiss`; not a view, it shows a `SnackbarView` in the
  window's root, laid out above the keyboard). An app that stops by a
  fault or an uncaught exception: the board (`procs::notice`, after
  its window has left the window manager) and the simulator send the
  app then in front `Input.Notice` with `Vm::stopped_notice` (`Errors has
  stopped.`), its `Window` shows it as a Snackbar (Android shows a
  dialog of the system's; ours has no window over the apps but the
  status bar's strip). Golden test `snackbars` (now `errors`).
- 2026-11-25: exceptions (the user's choice). A method's handlers (format
  9: start, end, target, class, register; the first that takes it) and
  `throw`; the VM's faults that a program can survive are thrown as the
  framework's classes (found by name at the throw; without the framework
  they stay faults). Unwinding is `step`'s: an exception leaves frames
  down to the run's depth (a native's call into the VM gets it back as
  `Fault::Thrown`, which goes on in the frames outside); a frame's
  instruction is `at` for the top one, its call (pc - 1) for the others.
  The compiler copies a `finally` onto every way out (javac's way) and
  keeps the copies out of the `try`s they leave, so a `finally`'s own
  exception doesn't run it again. `Vm::fault_text` reports an uncaught
  one. `examples/errors`.
- 2026-11-25: `byte` and packed `byte[]` (the user's choice). A kind of
  its own (`Kind::Byte` 7), a built-in class `ARRAY_BYTE` (slot 0 the
  length, the bytes four to a word), `newarr` imm 2 and two instructions
  (`bget` / `bput`: the compiler knows the element type, so word arrays
  keep their `aget` / `aput` unchanged and each checks its array's
  class); the compiler masks with `andi 255` where C# wraps (`(byte)`,
  `++`, `op=`). `ToUtf8` / `FromUtf8`, `Image.FromBytes`,
  `Resource.Read`. `examples/bytes`: on the board (1000 MHz) a CRC-32 in
  the language over a 5633-byte PNG takes 1.6 ms (3.5 MB/s, a table
  lookup, two shifts and an xor a byte).
- 2026-11-25: string formatting (the user's choice: interpolation and
  `StringBuilder`). `$"..."` is lexed into text and holes (each hole's
  expression lexed on its own, at its column), the parser makes
  `{e:f}` into `e.ToString(f)` and `{e,w}` into `PadLeft` / `PadRight`
  of the hole's text, the compiler joins the parts in one `concat` (an
  object's `ToString()` called on the way, null ""): no new instruction.
  Number formats are VM intrinsics (`Int.Format` / `Float.Format`, .NET's
  D, X, F, N, P, G; a half away from zero from the f32's exact decimals);
  `StringBuilder` is the framework's, in the language (pieces joined once
  by `string.Join`). `examples/format`.
- 2026-11-25: view layers (the user's choice among layers, clips that
  aren't rectangles and the language's next items). `View.Layer`, a
  node's `layer`: gfx plays the node's list (and its nodes) in software
  into an image of its box, over black and over white (the software
  player blends over opaque pixels; the two give each pixel's alpha),
  keeps it in the `Scratch` while its lists' `Arc`s and its nodes'
  fields stay, and draws it as an IMAGE would be under the node's matrix
  and alpha: both players draw images already, the GPU keeps their
  textures by `Arc`. Images under a matrix are now sampled bilinear in
  both players (turned text in a layer was jagged). On the board
  (`examples/layers`: discs and text turning and fading for ever): with
  the layer 1.77 ms a frame to draw, made once; without, 2.83 ms (the
  turned text a coverage mask each frame), and the overlaps show
  through.
- 2026-11-26: the board's keys and sleep (the user's next step, from
  xl's). `buttons.rs`: CPU0 reads the three keys every 10 ms (GPX1-3
  power, GPX3-4 / GPX3-3 volume, active low). Power, a short press: the
  screen sleeps or wakes (`display::set_asleep`); held 2 s: off once the
  keys are up, with volume up a restart, with volume down fastboot (the
  HAL's `PowerKeys` rules; the settings saved first). The volume keys
  step (at the press, then every 100 ms after 400 ms held): for the
  audio, next. Asleep (standby, as xl's; first it was a lighter
  one, the user wanted xl's): the display task gives no app frames,
  parks the other cores (`standby.rs`: a task on each process core
  waits in `wfe` with its interrupts masked, the processes stopping
  where they are; CPU3's WiFi task leaves the network, turns the chip
  off and parks the same; let go, the chip from reset, it joins
  again), turns the GPU's power domain off, every interrupt but the
  power key's off at the GIC, then the HAL's `standby::enter`: the
  backlight, the LVDS and the FIMD off, the CPU at 200 MHz, CPU0 in
  `wfi` until the power key; then all back in the reverse order (the
  timers' comparator armed again: the HAL's `embassy::rearm`), a long
  press asleep powers off. (xl powered CPU3 off and started it again:
  its tasks held nothing; here they do.) Touches kept by the
  controller meanwhile are dropped for 300 ms. The screen also
  sleeps after `screen.timeout` seconds (`Settings.ScreenTimeout`,
  default 300, 0 never; Settings > Display > Screen timeout; golden
  `settings`) without a touch or a key; `POST /api/sleep` for tests
  (only the power key wakes it). Board: 31 minutes asleep, 99 % of it
  in `wfi` (40 wakes), 1000 -> 200 -> 1000 MHz; awake, the GPU drew
  again, the network joined in 2.5 s, the status bar's clock right.
- 2026-11-26: sound (the user's next step). `crates/audio` (`no_std`):
  WAV (PCM 8 to 32 bits, mono / stereo, any rate) decoded at 48 kHz
  (linear between samples), tones (a sine faded in and out over 5 ms),
  the `Mixer` (16 voices, each at its gain, looping or not, by owner:
  a process's stop when it ends). The language: `Sound` (SoundPool's:
  `Load` / `FromBytes` / `Tone`, `Play(volume, loop)` a stream id,
  `Stop`, `IsPlaying`), the frames kept by the object's handle as an
  image's pixels; `System::sound_play` / `sound_stop` / `sound_playing`.
  The board (`audio.rs`, xl's way): the WM8758 up at boot (its 500 ms
  VMID charge, the pop then), the DMA looping a ring of two 85 ms halves
  from then on; CPU0's task fills each half that has played from the
  mixer (`pdma0`'s interrupt, the HAL's async `wait_events`); a sound
  that starts is added at once into what the ring holds ahead of the
  DMA (128 frames past where it reads to the next half's end), so it
  isn't two halves late. The volume (`Settings.Volume`, saved, 50):
  the codec's (1 to 100 is -48 to 0 dB, 0 mutes); the volume keys step
  it by 15ths with a 40 ms beep, every process told
  (`Input.VolumeChanged`): the status bar shows it two seconds,
  Settings has a Sound section (the volume's slider follows the keys).
  Speakers while no jack is in (looked at each half). Standby silences
  the ring first. `screen.stay_awake` (on): the screen's timeout doesn't
  put the board to sleep while charging (it had, with the WiFi off: no
  firmware could be sent). `examples/sounds`: a piano of tones, a bell
  and a drum (WAVs at 22 kHz), a chord looping (stereo 44.1 kHz), the
  app's own volume. Board: all heard at once, at once, with headphones
  and without; the keys' volume and the app's both work.
- 2026-11-26: an IME's composing text (the user's next step). The soft
  keyboard edits a view's text through an `InputConnection` (Android's
  subset: `ComposingText`, `SetComposingText`, `FinishComposingText`,
  `CommitText`, `TextBeforeCursor`; `View.OnCreateInputConnection`): a
  TextField is its own (not a password's: the keyboard sends keys
  there). The word being typed is composed, underlined, Del takes from
  it; a space, a sign or Enter finishes it; anything else that edits or
  moves (keys from elsewhere, touches, handles, Cut / Paste, `Text`, the
  focus) ends it and tells the keyboard (`Window.InputChanged`, as
  `InputMethodManager.updateSelection`). A suggestion strip over the
  keys (always there, Gboard's: the keyboard 44 px taller, the dialogs
  over it higher, the `settings` test's taps moved): the word and two
  learned words that begin with it (words finished on the keyboard, the
  field's text before the caret when it gets the keyboard; 256, the
  newest first); a tap commits one with a space. Golden `input`:
  `19-composing`, `20-picked`. Caps lock (the user's ask): Shift held
  (`HoldKey`) or tapped twice quickly locks it ("CAPS") until a tap;
  ?123 and back keeps it (`21-caps`, `22-caps-off`).
- 2026-11-26: small methods inlined at load (`crates/vm/src/inline.rs`,
  dex2oat's): a direct `call` to a body of at most 8 straight-line
  instructions (moves, fields, `new`, arithmetic, calls; nested ones too)
  becomes that body in the caller, its registers the call's (new ones for
  the temporaries). The receiver's null check stays as `jnei` + `throw`
  unless the `new` before or the body's first `getf` / `putf` / call on it
  makes it; handlers and branches moved, the method checked again; faults
  at the module's offsets (`Program::origin`). No new instruction, no
  compiler change. 1283 sites in the framework and an app; the apps run
  ~20% fewer instructions (`widgets` 22904 to 18425, `scroll` 162500 to
  132637); bench on the host: `new` 16.9 to 11 ns, `call` 6.1 to 2.2 ns,
  `static` 6.4 to 0.3 ns (`frame`: a call that isn't inlined, 6.8 ns).
  Board at 1400 MHz: static call 103 -> 6.8 ns, instance call 105 ->
  23.3, `new Node(i, null)` 281 -> 205; `frame` (a call kept) 119 ns;
  bench 1565 ms with the new `frame` section (~1450 without it; was
  ~1630).
- 2026-11-26: class hierarchy analysis (RyuJIT's / NativeAOT's
  devirtualization): once the program is whole (`Vm::new`), a
  `call.virt` / `call.iface` that can reach one method only on the
  classes that can be made becomes a `call` of it (same length) and the
  methods are inlined again. Framework + bench: 12 of 64 virtual sites,
  11 of 11 interface sites. Apps ~0.3% fewer instructions (the UI's hot
  virtual calls, `Measure` / `Draw` / `OnTouch`, have many overrides: an
  inline cache would be for those); bench on the host: `interface` 8.8 to
  2.2 ns, `delegate` (one lambda) 11.2 to 1.8 ns.
  Board at 1400 MHz: `interface` 128.8 -> 21.8 ns, `delegate` 158.3 ->
  34.6; bench 1565 -> 1321 ms. The cost: a process loads ~8 ms slower
  (the second inlining pass over every method; 76-83 -> 86-95 ms at
  1000 MHz): the framework's could be done once, at its install.
- 2026-11-26: a generational collector, tried and dropped. Two
  generations in the one arena (survivors old at once, a young
  collection sliding only what is above them, a remembered set from a
  barrier on every write into an old object). The apps hardly collect
  (the golden tests' runs: 0-4 collections in millions of instructions,
  views are kept, not rebuilt as Flutter's widgets are), and it made more
  of them: settings 177 -> 220 us of GC on the host, scroll 19 -> 36.
  Dart's (`runtime/vm/heap`) would differ in what made it lose: a copying
  young space (costs the survivors only), promotion at the second
  survival (early tenuring past 66 %), a barrier only for an old object
  newly pointing at a young one (none for Smis / constants / a fresh
  object). Worth it again only when apps allocate per frame.
- 2026-11-26: collections while idle (Flutter's engine's
  `Dart_NotifyIdle`, Dart's `Heap::NotifyIdle`): a looper idle 51 ms
  since it last ran something, with the heap over half full, collects
  then (`Vm::idle`, from `resume`'s wait; the wait ends at that time so
  the host wakes it) rather than in the next animation, if the last
  collection's pace (`clock_per_us`, the board's CPU clock) has it done
  before the next message is due (100 ms at most); a heap a quarter full
  of live data grows, as after an allocation's collection. A frame or
  timer due sooner is work: never during an animation. Board at 1000
  MHz: Settings collected while idle twice after starting (384, 282 us,
  630 objects live), the input app once (401 us).
- 2026-11-26: a scroll frame's GPU, measured (a knob for the run, not
  kept: the most changed tiles of one GPU frame). Board, `examples/scroll`
  flung at 6000 px/s, ~2100 tiles a frame: in strips of 1024 tiles (as
  is) 5 GPU frames, GP 1.1 ms, the GPU's run 1.84-1.92 ms; as one frame
  of 2048 / 4096 the GP 0.5-0.8 / 0.30 ms but the run 2.14-2.24 ms (the
  strips' PPs ran while the next strip was made and went through the
  GP), a frame the same 3.9-4.4 ms. The PPs alone: ~1.85 ms, ~0.87 us a
  tile, the write-back (xl's notes: an empty tile ~1100 cycles a PP, the
  DRAM's timing not ours to change). So a scroll's GPU time goes down
  only with fewer tiles written: the pixels that move must not be
  written again (a FIMD window scanning a surface of the scroll's
  content, its start address moved), the CPU's part (list walk, shapes,
  numbering, streams: ~2 ms) is the rest.
- 2026-11-26: CPU0 sampled (`sampler.rs`, `tools/samples.py`: its MCT
  local timer every 50 us, the PC and SVC mode's LR, named from the ELF).
  A fling's frame, of CPU0's busy time: `wait_gp` 27 % (the CPU spins
  while the strip's GP runs, ~208 us a strip, ~5 us a draw: the PPs of
  the strip before run meanwhile), the PPs' waits and starts 18 %,
  `Player::strip` 12.5 %, `Damage::strip` 7.8 %, `Damage::add` 5 %. Now
  the tiles are compared once a frame (`Damage::compare`: row by row, a
  count and span a row; a strip's box from those) and a draw that covers
  tiles (an opaque fill, a shape's `inside`) doesn't number them before
  `cover` fills them (`Damage::skip`). Board: `draw rect` 139 -> 32 us,
  `Damage` 3.2 % -> 0.9 % of the samples (~0.35 ms a frame), the screen
  after a fling the same as every tile rendered (`damage=0`), byte for
  byte. The frame is still ~4.0 ms: in the strips the CPU now waits for
  the GPU instead (`wait_gp` 6.6 -> 7.2 %); the strips are the GPU's
  (the PPs, ~1.85 ms, and each strip's GP before its PPs). What is the
  CPU's alone: the list's render and draws (~0.65 ms) and the rest of
  the display's loop (~0.5 ms).
- 2026-11-27: a scroll frame's rest, as Android has it. Android
  (frameworks/base, Lollipop's HWUI; hardware/samsung exynos4's HWC)
  doesn't shift pixels: a scroll moves RenderNodes (`View.scrollTo`, a
  ListView's `offsetChildrenTopAndBottom` -> `RenderNode.offsetTopAndBottom`,
  nothing recorded again), and the window's dirty rectangle is drawn again
  every frame (`CanvasContext::draw`, `EGL_BUFFER_PRESERVED`); exynos4's
  HWC gives the FIMD's windows only to YUV video, the UI is composed by
  the GPU. A FIMD window scanning a band of the content (its address
  moved) was dropped: beyond Android, a big change for power only (a
  frame is ~4 ms of 16.7). What a long scroll costs is elsewhere: its
  child records and lays out everything; Android's answer is
  RecyclerView (views only for the items in sight, recycled). Step 1:
  `Scroller`, ScrollView's touch, fling, stretch and thumb as a base
  class (`MoveBy`, `Position`, `Scrollable`; `PlaceThumb`, `Shown`), the
  ScrollView on it: the golden tests' pictures the same (`apps`: the
  framework's size, 149 -> 150 KB).
- 2026-11-27: RecyclerView (`lib/Recycler.fr`, Android's with a
  LinearLayoutManager). An `Adapter` (`Count`, `ViewType`, `Create`,
  `Bind`, `NotifyChanged` / `ItemChanged` / `Inserted` / `Removed`;
  `ItemAdapter` of lambdas); the list on a `Scroller` keeps views only
  for the items in sight, one after the other along the axis. A scroll
  moves them (`MoveTo`: nothing recorded), puts aside those wholly out
  of the room by type (up to the most ever shown, and four) and binds
  one to each item that comes in (bound and laid out before it is
  attached: `ViewGroup.AttachChild` / `DetachChild`, Android's
  attachViewToParent, ask no layout of the views above). Where it is is
  an item and its edge, not an offset (items of any size, measured when
  they show); a fling counts from the pixels it has moved in all; the
  thumb from the shown items' size times `Count` (exact at the end). A
  change of the data binds what shows again at the next layout, the
  first item staying where it is (one inserted or removed before it
  moves the index, not the picture). `examples/list`: 10,000 rows whose
  names and counts are the app's; golden `recycler`: dragged, flung far
  (8 views made in all), a row's button, a row removed above it, one
  inserted out of sight (the screen the same), the end stretched, the
  start, the tapped row again with its count. Host, instructions: the
  list's start 87.5 k (the 41-row ScrollView of `examples/scroll` 134 k),
  a fling's frame 1.7 k (0.9 k: the rows that come in bound and recorded
  again). Not yet: a grid, items' animations, smooth scrolling to an
  item, binding ahead while idle (Android's GapWorker).
- 2026-11-27: RecyclerView on the board (1000 MHz, flung at 6000 px/s
  and back by messages). First run: the list 4.9-5.2 ms a frame against
  the ScrollView's 3.7-4.4, gfx's shapes made again every frame (3 GPU
  draws kept of 34; CPU0's samples: `tess::clip`, `fill_convex`). A
  count of gfx's cache on the board showed the misses' matrix scaled
  1.007 down: a `Scroller` bug, ScrollView's before it. A fling started
  (`Fling()`, as `fr send` does) while a stretch sprang back stopped the
  spring and left the stretch on for good, so every shape was scaled.
  Now the stretch springs back during the fling (`Step` runs both);
  golden `recycler` 7a. Again, away from the ends: the list 3.43 ms a
  frame (render tris 204 us, gfx's cache 0 misses, 29 draws kept of 39),
  the ScrollView 3.76-4.03 ms (365-554 us); the GPU the same (~2.0 ms,
  ~2250 tiles): the list walks the 8 rows in sight, the ScrollView all
  41.
- 2026-11-27: Settings' lists on RecyclerView, as Android's Settings
  (a PreferenceFragment is a RecyclerView): Network & internet, Apps
  (the list and an app's info) and Storage are a RecyclerView each,
  their rows a `PageRows` adapter: the page's own views (title,
  categories, preferences: a view type each, the same view back) and,
  among them, the networks', apps' and apps-by-size rows (`NetRow`,
  `AppRow`, `SizeRow`) bound to an item and recycled. The time zones'
  dialog: RadioButtons recycled (`RadioButton.Value` settable), the
  chosen one shown by `ScrollToPosition(at, 160)`. RecyclerView: an
  offset for `ScrollToPosition` (Android's WithOffset), the room filled
  before the first item too, a view not `Visible` takes no room. The
  short pages stay ScrollViews. Golden `settings` the same pixels;
  `apps` only the sizes.
- 2026-11-27: FreeCell's cards going home by themselves stalled on the
  board. A frame whose draws didn't fit a GPU frame's memory (the HAL's
  4 MiB arena) failed (`OutOfMemory`) and was played whole in software
  (~0.5 s; said once in the log, then not). It was the "one GPU frame of
  the changed tiles" path: a card's place and where it goes are a few
  tiles far apart, the box around them most of the screen, so the GP
  took nearly every draw (16-50k vertices). Now that path is only for a
  box of at most 1024 tiles, else strips; a frame the memory can't hold
  goes as two (halves, and so on: `Player::rows`), the PPs' frame before
  landed first (a failed frame took the other set's memory). The cards
  going home: 274 frames in 10 s at 26 ms each to draw -> 527 at 8.4 ms,
  none in software (nor FreeCell's deal, which failed too).

- 2026-11-27: multicast delegates and events, without a VM change.
  Every delegate type derives from `Ferrite.Delegate` (`lib/Delegate.fr`:
  the invocation list, `Combine` / `Remove` as C#'s, `Matches`); `d += f`
  / `d -= f` call them with a new object of the module's multicast class
  of that type (`Outer<multiN>`, made by the compiler: its `Invoke` runs
  the list in a loop, the last result returned). A method group's class
  is one per (delegate type, method), with a `Matches` of class and
  target, so `-= obj.M` takes out what `+= obj.M` put in. `event`
  fields: other classes only `+=` / `-=` (`field_flags::EVENT` in the
  module). Golden `apps`: the sizes only. 3 lang tests (96).
- 2026-11-27: `?.` and `??`, in the compiler only. A postfix chain with
  a `?.` is a `NullCond`, the object before each `?.` a `NullCheck`
  (`jeqi` to the chain's one null label: the rest skipped, the result
  null); `??` jumps over its right side when the left isn't null, and
  takes a primitive `?.` chain's give-out as null (`s?.Length ?? 0`, as
  there are no nullable value types). 97 lang tests. Then assigning
  through one (C# 14's `a?.b = v`): the parser puts the assignment
  inside the chain, so the null label skips it whole. `a?[i]` (a
  `NullCheck` under an `Index`) and `a ??= b` (`CoalesceAssign`: a load,
  `jnei` over the value and the store). 99 lang tests.
- 2026-11-27: the framework's handlers as events (21: `OnClick`, the
  controls', `TextField`'s, `OnScroll`, the gestures', the animations',
  the dialogs' and the snackbar's); the apps `+=` them. Reading one from
  outside is gone with it: `View.IsClickable` (Window's Enter / Space,
  Settings' `Tile`). Settings' `NetRow` set or cleared its `OnClick` on
  each bind: now `-=` / `+=` of a handler it keeps. Golden: the same
  pixels but `apps`' sizes.
- 2026-11-27: the framework linked once, shared by every process
  (Android's zygote, without the fork). Before, each process read, linked,
  analysed and inlined the whole framework into a `Program` of its own
  (189 classes, 1288 methods: ~0.5 MB on the board each). Now a `Base`
  (`link.rs`) holds them read only behind an `Arc`; a process's
  `Program::on(base)` keeps its tables as `Table`s (`table.rs`: the
  base's entries, then its own; one it changes is copied for it).
  Class hierarchy analysis is done once on the base's classes, keeping
  what each virtual / interface call reached, which methods have which,
  and what was inlined where; an app's `finish` asks again only the calls
  whose classes it extends, and redoes, in its own copies, the base
  methods where the answer changed and those they were inlined into:
  0 to 7 of the 1288 for the examples. The lang tests run every program
  on a base too and compare output, fault, instruction count and heap
  (one difference found: the base's methods inlined as loaded, not as
  analysed: `Program::body_source`); `programs_on_a_shared_base` checks
  the copies. The board (`apps::program`, `Bases` behind a lock, made
  again when the framework module changes) and the sim (the golden tests:
  the same pixels) use it. Measured on the board (`/api/status`'s new
  `heap`): with the bar, the launcher and six apps 88.4 MB -> 84.9 MB of
  heap, ~0.5 MB a process. The interpreter reads a method through
  `Table::seal`'s pointers (set at `Vm::new`); the bench at 1000 MHz is
  ~1 % slower overall (1820 -> 1839 ms; `frame` 167 -> 181 ns, `string+`
  898 -> 943 ns, the rest the same).
- 2026-11-27: an inline cache for `call.virt` / `call.iface`
  (`tc::Dispatch`, Smalltalk-80's method cache): per process (the code
  is shared, read only), 256 entries of (receiver class, method) ->
  target, direct-mapped by a hash of the two, so a site with several
  targets keeps one entry per class; filled on a miss by the lookup that
  was there (the parameter count checked once), `Vm::step` unchanged.
  Board at 1000 MHz: `virtual` 195.1 -> 192.1 ns, a call whose body is
  `Kept`'s over a receiver of one class 217 -> 215, of three in turn
  47 -> 42 ns over a direct one. Small: a vtable read was already cheap;
  what is left is the frame (`frame` 180.8 ns), the receiver's class
  through the handle table and, at a site with several targets, the
  interpreter's mispredicted jumps into each target's code. A line per
  site by its address (read while the class is), two classes a line:
  one class 213 ns, but three in turn 79 (three misses in four): dropped.
- 2026-11-27: a cheaper frame. `tc`'s call and return read a method
  through `Vm::rt` (`Rt`: its code, register count and flags, 8 bytes a
  method, made at `Vm::new`; ART's `ArtMethod` entry point) instead of
  `Table::sealed` (a bounds check, a pointer, then fields of the
  116-byte `Method`, three times a call); a frame keeps where its
  registers end (`Frame::end`: the callee's base without its caller's
  method); the frame written in place (`frames` holds `max_frames`).
  `Vm::prog` is read only from `Vm::new` on (`Vm::prog()`), so those
  places stay. Board at 1000 MHz: `frame` 180 -> 160-168 ns, `virtual`
  192 -> 174-181 (the same code in two builds: 8 ns apart, steady
  within a build; functions aligned to 32 bytes didn't change it), the
  rest the same; it takes back what the shared base cost. Tried: the
  `max_regs` check only when `regs` grows: 6 ns slower, dropped.
  Measured for what's next (the golden tests, 53.8 M instructions):
  492 K frames (9 a thousand instructions, ~5 % of the time at 120
  cycles each), 55 K of them virtual or interface calls, ~6 K of those
  to a small body (empty `OnDraw` / `DrawChildren`, `ChildRectangle`):
  guarded inlining of a site's usual target isn't worth it yet. The
  direct calls to small bodies that branch are (`Math.Abs`, `Int.Max`,
  `View.Clamp`, `ChildAt`, `get_TranslationX` / `Y`, `Flex.Length` /
  `Across`, `DrawChild`, ...: ~110 K, a fifth).
- 2026-11-27: small bodies that branch inlined (`inline.rs`): forward
  branches only (a loop isn't), a return before the end a `mov` into
  the call's destination and a `jmp` past the site, a register read only
  where it is written on every way there (what is written is met at each
  branch's target), `alen` / `aget` allowed, a body up to 10
  instructions (was 8, straight). A site's branches are labels until
  it is emitted; the null checks a site drops are worked out up to the
  first label. Golden tests: 492 K -> 331 K frames (6.2 a thousand
  instructions), instructions 53.78 -> 53.61 M, the pixels the same.
  Board at 1000 MHz: `branch` (the body `frame` had) 168 -> 49 ns; bench
  2.03 -> 1.90 s (`frame` kept: a longer body the same way). Loading:
  the apps on the base the same (34-36 ms), the base made at boot and a
  process that redoes base methods ~12 ms longer (status bar 92 -> 104
  ms, launcher 98 -> 111): the framework's could be done once, at its
  install.
- 2026-11-27: the base's image (ART's boot image, `image.rs`). The cost
  above was the base itself, not the processes' redoing: on the host the
  framework's load (link, checks, the first inlining) is 4 ms and its
  analysis and inlining 1.75 ms, a process's `finish` 0.01-0.5 ms; on
  the board the status bar (CPU1) makes the base at boot and the
  launcher (CPU2) waits for it on `BASES`, both ~70 ms more than an app
  after them (34-36 ms). Now the base is written as an image (all its
  tables, what its analysis assumed, the methods as loaded; 265 KB) when
  the framework is installed (`net::install` -> `apps::prepare_base`)
  or when a firmware first meets it, `xxl/framework.img`, and read at
  boot: host 0.7 ms against 5.7 ms. Trusted as the firmware is (the
  VM's own output on its storage; the checks ran when it was made): a
  checksum, the module's key, the firmware's version as the stamp (a
  `dev` build keeps none), the natives resolved again by name. The lang
  tests run every program on a base read back from its image (and
  written again the same bytes); `base_image_checked`. Board at 1000
  MHz, a boot that reads it: status bar 104 -> 70 ms, launcher 111 -> 62
  (hello after them 35-40); the first boot of a firmware writes it
  (166 / 172 ms, once).

- 2026-12-03: HTTP and HTTPS for the apps (`Ferrite.Http`, OkHttp's
  way: a request, its answer or error on the looper; permission
  `internet`). `crates/net`: URLs, HTTP/1.1 (chunked, by length, to the
  end; redirects, 5 at most; `Connection: close`; 8 MB a body), and the
  fetch over a host's connections, TLS 1.2 / 1.3 by rustls' unbuffered
  client with RustCrypto's algorithms and Mozilla's roots (all pure
  Rust, MIT / Apache / ISC / CDLA-Permissive), the certificates' dates
  the wall clock. The VM: `HttpCall`'s intrinsics, the calls kept
  (`Vm::http`, actions as roots), the looper waits while one is on its
  way; `System::http_start` / `http_cancel`, `Vm::http_done`. The
  boards: two `client_task`s on CPU3 (embassy-net's TCP, our DNS),
  outcomes through the mailboxes (`procs::http_done`); randomness from
  `random.rs` (SHA-256 pool: a seed file kept on USERDATA, the MAC, the
  scan, timer jitter, events' times; getrandom's custom backend). The
  firmware grows 2.5 MB -> 3.8 MB (tablet). The host: `fr run` / `fr sim`
  fetch on threads (std's sockets, the same client and TLS); tests: the
  crate's (a fake connection: redirects, errors), the host's against a
  local server, `fetches_over_https` (ignored: needs the internet:
  example.com, an expired certificate refused), lang `http_requests`.
  `examples/http`. A board needs `fr firmware` before the framework (an
  older firmware can't link `HttpCall`'s natives). On the phone: every
  fetch took 3.4 s, plain HTTP too: the network's DHCP gives a DNS
  server that never answers (8.2.2.4) first, and `resolve` asked one
  after another, 3 s each. Now every server at once, the first answer
  taken, and answers cached for their TTL (30 s to an hour, 32 names):
  https://example.com 0.36 s, http 0.19 s, https://www.google.com (88
  KB) 0.5 s; an expired certificate refused.
- 2026-12-03 / 04: processes isolated by the MMU, steps 1-10 (each app
  in user mode, a copy of the zygote; native libraries in Rust and C
  calling back into the VM): "Processes isolated by the MMU" above.
- 2026-12-04: RecyclerView's grid, smooth scrolling, items' animations
  (`lib/Recycler.fr`). `spans` (`Spans`, Android's GridLayoutManager):
  the items in lines of that many across, each its share of the width
  less `spacing`, a line as long as its longest; `first` a line's first,
  lines filled, recycled and measured whole (the thumb by lines). One
  span is the list as before (golden `recycler`'s first steps the same
  pixels). `SmoothScrollToPosition` (LinearSmoothScroller's): 6.4 px a
  ms until the item is in sight (half the room a step at most, so a late
  frame can't pass it), slowing down to as little as shows it whole; one
  more than four rooms' lines away jumped near first; a touch stops it.
  `ItemAnimations` (on; DefaultItemAnimator's): at the first
  `NotifyItemChanged` / `NotifyInserted` / `NotifyRemoved` since the
  last layout the views shown are snapped (item, where drawn), the
  items remapped by each change, the runs that came kept; at the layout
  the views of items that went stay where they were, fading out (150
  ms), then are put aside; those still shown slide from where they were
  (250 ms), those that came fade in, one moved into sight from beyond an
  end slides as its neighbour does (in a grid: fades in). `NotifyChanged`
  isn't animated. A view taken from the pool has its animations stopped
  (`View.StopAnimations`). Golden `recycler`: steps 10-17 (a removal
  caught halfway, smooth near and far, the grid, an insert in it); the
  sim's `settle` waits only for the window manager, so the app's
  animations are run for. Tablet and phone: the same through `fr send`
  (`examples/list`: `what` 5 smooth, 6 spans).
- 2026-12-04: small shapes as coverage, not triangles (`crates/gfx`,
  `bsp/common/gpu.rs`). A fill or a stroke whose box on the screen is at
  most `SMALL` (64 px) a side and has no shader is worked out as exact
  coverage (`mask.rs`), kept in the `Scratch`'s cache as a glyph's would
  be, and drawn as one `Draw::Mask` (a small convex fill too, no longer
  tessellated; a small stroke: its mesh with no fringe, covered,
  `cover_mesh`). The GPU puts a plain colour's mask of that size in the
  glyph atlas (`Atlas::shape`, by its content: the same suit on many
  cards one place) and draws it as one textured quad, kept from frame to
  frame by the op's id (`again` / `keep`). A coverage the clip cut to
  nothing (a view still sliding in from off the screen) isn't kept as
  the op's: else it stayed drawn as nothing once in sight
  (`cache::cut_away`; `small_shapes_are_coverage`). Goldens: only the
  edges' anti-aliasing (55 a channel at most, a few dozen pixels). A
  FreeCell drag, every tile rendered (`damage=0`), a frame: tablet strips
  20.3 -> 17.4 ms, 80k -> 57k vertices, GP 1.92 -> 1.55 ms, PP 3.81 ->
  3.29 ms; phone strips 25 -> ~21 ms, meshes 16.7 -> 12.4 ms, 40k -> 31k
  (and ~20k now) vertices.
- 2026-12-06: where the instructions go. Raising the inline limit (10
  instructions) measured on the golden tests' run: 16, 24, 32 take 4%,
  26%, 35% of the calls away but 0.2% of the instructions, the
  framework's code 7-30% bigger: kept at 10. `aput` inlined now
  (`array_stores_inlined`), `Path.Verb` / `Point` short with their
  growing apart (were 15% of the calls left). By method: a `Button`'s
  ripple was 55% of the run's 84 M instructions (its 48-gon cut by the
  24 edges of the rounded box, every frame of the press): the circle's
  points from a table, an edge that cuts nothing skipped, the whole
  outline when the circle holds it, the arrays in locals, swapped not
  copied: 46 M to 9 M, the run 84 M to 48 M, the pixels the same. Most
  of what is left is the tests' own work (`examples/echo` summing a
  megabyte).
- 2026-12-06: the storage and Files, the system's file manager.
  `Ferrite.Storage` (`lib/Storage.fr`, Android's shared storage and
  java.io.File on it): paths from `/`, the shared volume (the permission
  `storage`; the board's USERDATA `xxl/shared/`, the host's `@shared/`),
  `/Ferrite/data/<id>/` each app's own files (`Files`' are its top; its
  own free, every app's with the new permission `all_files`, Android's
  MANAGE_EXTERNAL_STORAGE); folders, parts of files as `Files`, whole
  ones written aside and moved over, `Move` (across volumes too), `Copy`,
  `Delete(recursive)`. `crates/vm/src/storage.rs` says what a path names
  (`/`, `/Ferrite`, `/Ferrite/data` the VM's own lists; else a volume and
  a path in it); `Files` has `entries` / `entry` / `read_in` / `write_in`
  / `set_len_in` / `sync_in` / `make_dir` / `remove` / `rename` / `apps`,
  `msg::Call::Storage*` with `Answer::Entries` / `Entry` (`FileEntry`:
  name, folder, size, when it changed), `permit` checking the volume and
  each part again. The host's files in memory got folders (`--data`
  too), the board's ext4 whole paths with their case
  (`files::entries_path`, ...). `examples/files` (in the image, `fr sim`'s
  default): places on the left, the folder with its path over it, a
  long press selects: Copy / Move then Paste, Rename, Info (a folder's
  size counted), Delete asked; New folder; a text's lines or a file's
  bytes as hex, a picture (zoom), a sound (play, how far). Lang test
  `shared_storage`, golden `files`. On the boards: the tablet's ext4
  (folders, case, a 3 MB file in parts, moves across volumes), the
  phone's narrow layout. A process in user mode now falls back to the
  image's modules as the kernel's VM did when an installed framework
  lacks what they import (`apps::modules_to_run`, checked by name): the
  phone's older installed framework had no `Storage`.
- 2026-12-06: GIF. `crates/image/src/gif.rs` reads GIF 87a / 89a (no
  `no_std` GIF crate exists: `gif` needs std; its LZW, `weezl`, doesn't,
  and is ours to use): the file read through once for its frames (place,
  delay, disposal, transparent colour, NETSCAPE2.0's loop count), a frame
  composed when asked for from the last one (going back: from the first),
  a row of LZW at a time (a frame's box larger than the screen is never
  kept), interlaced rows, a frame or a file cut short showing what it has
  as browsers do. `Image.Load` / `FromBytes` take GIFs; an animated one
  keeps its `Gif` by the image's handle (`Vm::gifs`, swept with the
  images): `Image.Frame` / `FrameCount` / `FrameDelay` / `LoopCount` /
  `Duration`; `ImageView` plays it while drawn (`Animating`). Files shows
  `.gif`; `examples/gif`; lang test `images_animated`.
- 2026-12-08: `async` / `await`, as the Dart VM does them since 2.19
  (suspend / resume stubs, not the state machine of C#'s compiler, nor
  Dart 1's): an `await` of a task not completed copies the method's
  frame into a `Ferrite.Continuation` (opcode `suspend`: the registers
  into a reference array and a word array by the method's map, the
  method and the pc to go on at the VM's, `Vm::suspended`, by handle),
  gives it to the task and returns the method's own task; the frame
  goes on as a microtask (`Vm::micro`, Dart's: before the looper's next
  message) as frame 0 of the looper's thread, its registers back. So
  `await` is anywhere (loops, `try` / `catch` / `finally`, `1 + await`)
  with nothing hoisted, a `try`'s handlers cover the frame that goes on
  as they did, and the collector traces a waiting frame through its
  arrays. The compiler's part: a task made at the start, `return` its
  `SetResult`, a catch-all its `SetException`; `await` a test of
  `IsCompleted`, `suspend`, `OnCompleted`, `ret`, then `Result`. `tc`
  and compiled code leave `suspend` to `step`; a method with it is
  never inlined. `lib/Task.fr` (`Task`, `Task<T>`, `Delay`, `Yield`,
  `WhenAll`, `WhenAny`, `Run`, ...), `Looper.PostMicrotask`,
  `Http.GetAsync`; async lambdas. Lang tests `async_*`.
- 2026-12-09: stack traces, `catch ... when`, `using` (language.md's
  "Not yet"). A module (format 14) carries each method's source file
  (its name, no folders) and lines: pairs (offset, line) where the line
  changes, LEB128 differences (`module::lines`), written by the
  compiler (`Fx::mark`: a statement's start, a loop's condition and
  step, a field's initializer, a method's or lambda's start), kept by
  the loader (the file a literal) and the base's image (version 4).
  At an exception's first throw `Vm::catch` writes the frames into its
  hidden `trace` (`int[]` of (method, the module's offset), at most 64:
  `note_trace`); `Exception.StackTrace` makes the text when asked
  (`   at App.Program.Main in main.fr:line 12`, an intrinsic), and a
  host logs an uncaught one's after its `fault_text` (`Vm::fault_trace`:
  `fr run`, the sim, both kinds of processes on the board). A method
  inlined at load has no frame (its caller's line is the call's), as in
  a .NET release build. Modules grow by the lines: the framework 272 ->
  302 KB, Settings 70 -> 75 KB (golden `apps` shows the sizes).
  A filter is its `catch`'s first code: false, a `throw` of the
  exception from where the later `catch`es and the `finally` cover it
  (an exception in the filter: a catch-all to that `throw`), so the VM
  is unchanged; unlike C# the frames above are left (their `finally`s
  run) before it is asked. `using` (both forms, `using var` to the
  block's end) is a `try` / `finally` calling `Dispose()` unless null,
  checked to be an `IDisposable` (`lib/Disposable.fr`;
  `SqliteDatabase` / `SqliteStatement` are). Lang tests `stack_traces`,
  `exception_filters`, `using_statement`.
- 2026-12-09: permissions the user allows (language.md's "Not yet";
  language.md, "Permissions"). The manifest's `[permissions]` table, a
  reason each (`name = "why"`; none without one: the manifest, the
  compiler's `Options::reasons`, the loader's `BadPermissions`); format
  15, `Module::reasons` (a string a bit set). The board keeps the user's
  decisions (`apps::GRANTS`, `xxl/grants.txt`: allowed, asked; the
  image's packages theirs): a process has its module's permissions only
  as far as `apps::granted` (`Program::grant`; in user mode `Boot`'s
  `granted`, the kernel's `procs` the same). `System::set_permission` /
  `Call::SetPermission` (`packages`, never itself; the app stopped);
  `PackageInfo`'s reasons, granted, asked (`Answer::Package` boxed). The
  launcher asks (`PackageManager.StartApp`: a dialog, each permission's
  title and reason, Allow / Don't allow, then `System.Start`); Settings'
  app info a switch each. `PUT /api/packages/<id>?grant=1`: `fr install`
  / `fr run --host` print them with their reasons and allow them
  (`--ask`: the launcher asks). The sim the same (`SystemView::decided`).
  Lang test `loader_checks_packages`, golden `permissions`.
  On the boards: an installed package from before the reasons (the
  loader refuses it) gives way to the image's (`apps::find`); and
  `apps::imports_found` resolves a generic class's instantiations (it
  said no to every module set since the framework had generics, so an
  older installed framework was never set aside for the image's: the
  new launcher failed on it, `MissingMethod`). Tablet: Shapes installed
  with `--ask`, the launcher asked, Allow: started, not asked again.
- 2026-12-09: several compile errors a run, and warnings (language.md's
  "Not yet"; language.md, "Errors and warnings"). The parser notes an
  error and goes on at the next statement or member (`Parser::failed`,
  `skip`: from where it began to its `;` or its `{ }`, an `else` /
  `catch` / `finally` after it); with syntax errors nothing else is
  told. The compiler goes on at the next statement (`Gen::block`: the
  `Fx`'s stacks back to where the statement began, `checkpoint`), with
  every method; a failed `T x = ...` declares `x` anyway, a failed `var`
  poisons the name (errors in statements naming it aren't told); the
  same error twice (a `finally`'s copies) once; 100 at most. Warnings
  (`Fx::warnings`, through `Gen::finish`): locals never read (`watch` /
  `note_use`; not captured ones, not `_...`), unreachable code, a
  `catch` shadowed by one before, `x = x`, `async` without `await`.
  `compile_all` gives them all (`Compiled`); `compile` the first error,
  as before; `fr` prints them. The framework's and the examples' warnings
  fixed (unreachable `return`s after endless loops, unused `catch`
  names, a local). Lang tests `several_errors`, `warnings`.
- 2026-12-10: notifications (the user's choice; framework.md,
  "Notifications"). Android's NotificationManager: `Notifications.Notify`
  / `Cancel` / `CancelAll` with the permission `notifications` (bit 9,
  the user allows it: Android 13's POST_NOTIFICATIONS); the system keeps
  them (`ferrite_vm::notify`: one per app and id, newest first, 24 an
  app, 64 in all; the board's `process.rs`, the sim's `SystemView`), the
  calls `msg::Call::Notify` ... (`permit`: posting with
  `notifications`, the rest the status bar's, `windows`), every process
  told (`Input.NotificationsChanged`), gone with a force stop or the
  package. The status bar (Android's SystemUI) lists them in a panel
  pulled down from its strip: its window is now the screen's size, the
  window manager shows its first rows (`Layer::rows`, `Plane::rows`,
  `Manager::expand_bar`, asked by `StatusBar.Expand`; the board's FIMD
  window that high, `screen::Plane::rows`; `compose` clips its node), so
  pulling it moves no pixels: the panel is drawn once and shown further
  down; the bar animates the rows itself. Opened (`Notifications.Open`):
  its app in front, started if it doesn't run, told
  (`Input.NotificationOpened`); home, the recent apps and back close the
  panel (`Input.CollapsePanels`). `examples/notify`; golden test
  `notifications` (posted, pulled down, updated, opened, the bell, back,
  the app started again, cancelled); `switching`'s bar window and
  `apps`' sizes blessed again (the screens the same). Tablet (RAM boot):
  posted, the panel dragged by `/api/send` touches (half way: the app
  under it), a card tapped opens the app.
- 2026-12-10: quick settings (the user's ask: Android's control panel).
  At the top of the status bar's panel (wide: on the left of the
  notifications, Android 13's split shade; narrow: over them): the
  brightness's slider, tiles (`QsTile`: Wi-Fi, Sound, Stay awake,
  Battery %; a tap switches one), the gear to Settings; the bar asks for
  `settings`. The Wi-Fi's switch is new: `wifi.enabled`
  (`Settings.WifiEnabled`, `Wifi.Enabled` / `SetEnabled`; the board's
  `settings::WIFI_ON`, saved; `net`'s `wifi_task` leaves the network and
  waits while it is off, the chip up; `connect` turns it on; the sim's
  `wifi_off`); Settings says "Off". Golden test `quick_settings`; the
  others' bar window and sizes blessed again. Phone (RAM boot): the
  narrow panel, Sound and Battery % switched and back, the gear; the
  Wi-Fi tile not tried on a board (off ends the HTTP API).
- 2026-12-10: the power menu (the user's ask: Android's global actions).
  The power key held half a second, the screen on (both boards'
  `buttons.rs`, `MENU_US`): `display::power_menu` sends the status bar
  `Input.PowerMenu` (-13) and the press doesn't sleep the screen; the bar
  shows its whole window, Power off and Restart, which ask the system
  (`PowerManager`, the permission `power`, bit 10; `msg::Call::Power`,
  `System::power`; the board's `buttons::ask`: CPU0's task does it
  300 ms later, the settings saved). Power with a volume key held 2 s is
  as before (a restart, fastboot / download); with no status bar the
  power key alone still turns it off at 2 s, and with the menu up at 8 s.
  The sim keeps what was asked (`Sim::power_asked`), `fr sim`'s F4 the
  key. Golden test `power_menu`. Phone (RAM boot): the menu by the
  key's message, closed by a tap, Restart restarted it.
  The window is shown whole only two frames after the menu is made
  visible (`Looper.PostFrame` twice: a frame's work runs before its
  drawing), and shrinks first when it closes: on the phone the panel
  under the strip showed a moment before the menu (the window manager
  shows the rows at once, the bar's frame with the menu comes at its
  next vsync; the sim's comes in the same turn, so no test sees it).
- 2026-12-06: past an end a `Scroller` bounces instead of stretching
  (the user: the stretch looked bad): the content goes on along the axis
  by its `TranslationY` / `TranslationX`, UIScrollView's rubber band
  (`Resistance` 0.55: `room * (1 - 1 / (1 + 0.55 * over / room))`), and
  springs back critically damped, a little stiffer (`Spring` 18, back in
  ~0.5 s); a fling goes on past an end by its speed. `MaxStretch` gone.
  Goldens `scroll`, `recycler`.

## Next steps

1. Views next: (done: RecyclerView's grid, smooth scrolling to an
   item, items' animations; `Scroller`, RecyclerView, measured on the
   board, Settings' lists on it; a node whose box is outside the clip
   skipped in gfx's walk: it was, every view's node clips (`View.Place`)
   and `List::run` plays nothing of a node whose clip meets to nothing,
   turned or not; `nodes_outside_the_clip_are_not_played` keeps it);
   (done: sound, the volume keys; the selection's handles; an
   IME's composing text). The display side:
   (done: the triangle count: small shapes as cached coverage, like
   glyphs, in the GPU's atlas); (done: layers and `ClipPath`s on the GPU,
   inside one another too). Later
   for speed: (done: small methods inlined at load, calls that reach one
   method made direct, an inline cache for the rest (small gain);
   collections while idle; a generational collector measured, no gain
   while the apps allocate this little; a cheaper frame, ~165 ns at
   1000 MHz; small bodies that branch inlined, a third fewer frames).
   Guarded inlining only when virtual calls to small bodies are many;
   (done: the base made once, at the framework's install, an image read
   at boot).
2. (Done: interpolation, `StringBuilder`, packed `byte[]`.)
   (Done 2026-11-26: the recent apps freeze the apps: `procs::set_frozen`
   from the display task while `wm.recents()`, a frozen process's task
   waits without taking its mail or its timers, the cards show their last
   pictures; they go on when one is chosen or the recent apps close. The
   sim the same; the `switching` test: a second in the recent apps, the
   screen and the animation's instruction count the same. Board: the
   status bar went on, the animation stood still, then went on.)
3. (Done 2026-11-27: multicast delegates, events, `?.` / `?[` / `??` /
   `??=`, `a?.b = v`, the framework's handlers as events;
   the framework shared by the processes: `Base`.)
4. Generics: designed (docs/generics.md, 2026-12-07): C#'s, checked
   where declared; one body for reference arguments (shared), one per
   primitive shape made by the loader; then `Ferrite.Collections`.
   Built so far: the format and the loader (step 1), generic classes and
   interfaces (step 2), generic methods and delegates with inference
   (step 3), `Ferrite.Collections` with indexers and `foreach` over
   enumerators (step 4), types at run time (`x is Bag<View>`, `o is T`,
   `(T)o`: a generic object's hidden `<type>`, generic code's hidden
   context, the VM's `types.rs`), measured (step 5, `examples/genbench`:
   a `List<T>` costs what the same class by hand does; docs/generics.md,
   Progress), which found compiled code running a method with a loop
   inside an `if` in `step` (docs/aot.md, 2026-12-07); lambdas and method groups
   in generic code (2026-12-08: their classes generic over the type
   parameters in scope); generic virtual and interface methods (each
   class's implementation in its itable) and variance (`in` / `out`),
   2026-12-08.
5. Threads in the language: designed (docs/threads.md, 2026-12-07):
   green threads the VM schedules on the process's core (M:1), then
   blocking calls off it (Phase 1.5), several cores only if needed
   (Phase 2). Built: the VM's threads, `Ferrite.Thread` / `Lock`, the
   `lock` statement (steps 1-6), the board's preemption (step 7:
   the runtime's ticker, a check where loops turn; `examples/threads`);
   drawing the looper's alone (step 8), `Ferrite.Concurrent`
   (step 9: handlers, an executor, futures, ...), slow work off the
   VM's thread (Phase 1.5, part A: images, SQLite), the kernel's file
   calls off the process's task (part B); a process's threads on both
   process cores (step 11); code of the language on several cores as
   isolates (Dart's: a VM each, messages between them; steps 12-13,
   `Ferrite.Isolate`, 2026-12-08), in place of one heap shared across
   cores. `async` / `await` (2026-12-08), Dart's way: the frame saved at
   an `await`, gone on as a microtask.

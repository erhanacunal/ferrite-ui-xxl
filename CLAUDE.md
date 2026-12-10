# CLAUDE.md — ferrite-ui-xxl

A redesign of ferrite-ui-xl that follows Android's architecture on bare metal
(Exynos 4412 tablet: 1 GiB, 4× Cortex-A9, Mali-400): a C#-like, class-only
language, a register-based VM with a precise GC, processes on several cores,
native views, display lists played on a render core. No compatibility with
ferrite-ui / ferrite-ui-xl. Plan and progress: `docs/plan.md`.

Working branch: `main`.

## Docs

- `docs/plan.md` — decisions, Android mapping, phases, progress.
- `docs/language.md` — the language: what is implemented, what is next.
- `docs/framework.md` — the framework's APIs (`lib/*.fr`): the looper,
  processes, services, the screen, sound, HTTP, views.
- `docs/how-it-works.md` (Turkish: `docs/nasil-calisir.md`) — the boot
  chain and the system at run time, layer by layer.
- `docs/bytecode.md` — module format and instruction set.
- `docs/aot.md` — compiling to ARM on the device: design, steps.
- `docs/generics.md` — generics: design, steps.
- `docs/threads.md` — the language's threads: design, steps.
- Reference implementation for the platform (BSP, HAL, display lists, GPU
  player, fonts, storage, net): `../ferrite-ui-xl` and its `docs/notes/`.

## Layout

- `crates/format` — module format + opcodes (`no_std`). The single
  definition: the compiler and the VM both use it, nothing is duplicated.
- `crates/gfx` — display lists (`List`: a frame as `u32` words) and the
  software player into a `Target` (`no_std`). The VM records an app's
  `Ferrite.Screen` calls into one; the board / `fr run --screen` play it.
  `List::render` works out the state (clip stack, matrix, paint, gradient: a
  player gets pixels; a clip turned by the matrix: the box around it, and
  its sides cut every draw under it, `turned.rs`; a CLIP_PATH: what
  follows played in software into a picture of the path's box, times its
  coverage, kept in the `Scratch` like a layer's, `clip_layer`; the GPU
  plays it itself: `clips_to_play` / `render_clip` / `set_clip`) and
  turns shapes into anti-aliased triangles (`tess.rs`: a 1 px coverage
  fringe, area-true curves; a shape at most `SMALL` px a side with no
  shader is exact coverage instead, a `Draw::Mask`, kept as a glyph's,
  `fill_small` / `cover_mesh`; the GPU puts a plain one in its glyph
  atlas, `Atlas::shape`) for both players: the software one fills them
  (`raster.rs`), the GPU draws them, so the two agree to rounding. A
  path's fill (unless one convex contour) is exact coverage (`mask.rs`,
  font-rs's accumulation, non-zero / even-odd): blended in software, a
  texture of the frame on the GPU. `wire.rs`: a frame as words across the
  process boundary (`Encoder` / `Decoder`: unchanged node lists `KEEP`,
  images once by id; the decoder checks everything, refuses SURFACE,
  bounds node plays and layer area); a list is a process's, so the
  players are bounded on any words (`PICTURE_DEPTH`, `PICTURE_PIXELS`,
  `WORK_MAX`, `tess::TRIS_MAX`): `tests/fuzz.rs` (`FUZZ_ROUNDS`,
  `FUZZ_SEED`, `bisect_seed`) plays random and broken ones; keep it
  passing after any change to the player; a render past `WORK_MAX`
  (`Scratch::take_over`) has its process stopped by the display
  (`procs::kill_for`, the user told). A SURFACE op draws a picture the
  player has under an id (a window's pixels, for the compositor's lists):
  `List::play_over` takes the software player's, `gpu::Player::set_pictures`
  the GPU's. `cache.rs`: what a shape renders to
  (triangles, coverage) is kept in the player's `Scratch` by a number of
  what it depends on, while it is drawn every frame; anything new that
  changes a shape's triangles or coverage must be in `cache::key`. Not
  where it is: a shape is worked out with the whole pixels of the
  matrix's translation taken off (`Draw::Tris` / `Mask`'s `dx`, `dy` say
  where it is drawn; the fill is in the shape's coordinates), nor the
  clip (kept uncut, and as one clip cut it). A layer node (`Node::layer`, a view's
  `Layer`) is played by the software player into an `Image` of its box
  (over black and over white: the difference gives the alpha), kept in
  the `Scratch` by node id while its lists (`Arc`s) and nodes stay, and
  drawn as an image under the node's matrix and alpha; the GPU plays a
  layer that changed into a buffer of its own first
  (`List::layers_to_play` / `render_layer` / `set_layer`, an
  `Image::elsewhere` its texture); images under a
  matrix are sampled bilinear in both players.
- `crates/text` — text: FreeType (`vendor/freetype`, 2.13.3, FTL) built by
  its build.rs with `cc` (TrueType, sfnt, autofit, smooth only; our
  `c/ftsystem.c`: memory from Rust's allocator, no files; on the board
  `arm-none-eabi-gcc` on PATH, no C library: `c/ferrite_ftstdlib.h` +
  `c/ferrite_libc.c`), `c/ferrite_ft.c` the few calls Rust makes; a glyph
  cache behind a spin lock (any core). Default font Roboto Regular
  (`fonts/`, OFL 1.1). gfx's TEXT op plays through it.
- `crates/sqlite` — SQLite (`vendor/sqlite`, the 3.54.1 amalgamation,
  public domain, checked in) built by its build.rs with `cc` for
  `SQLITE_OS_OTHER` (`c/ferrite_sqlite.c`: memory from Rust's allocator,
  the VFS, time, randomness, `localtime_r` by the zone; on the
  board `arm-none-eabi-gcc`, no C library: `c/ferrite_sqlite_libc.c`
  (weak), the math functions renamed to Rust's libm, `src/bare.rs`); FTS5,
  JSON, math in; no threads, WAL, extensions. A database is a file of a
  `Store` (`Database::open(name, store, limit)`; `memory()`), read and
  written a page at a time (the VFS's `file_*` call Rust's
  `ferrite_sqlite_file_*` by a number per open file; a call's store is
  its `Database` / `Statement`'s, set by `with`), its rollback journal
  `NAME-journal` beside it (`journal_mode=TRUNCATE`), locks between
  connections of one store id (`Locks`, os_unix's), temp files in memory;
  every call behind a spin lock (`with`; nothing may drop a `Database` /
  `Statement` inside it; a `Store` must not call SQLite). The VM's
  `sql.rs` (`Ferrite.SqliteDatabase` / `SqliteStatement` by object handle,
  swept as images): `AppFiles`, the app's files by `Files::read_at` /
  `write_at` / `set_len` / `sync` (a database's names only: `db_file_ok`),
  up to 2 GiB.
- `crates/image` — PNG / JPEG / GIF decoding in software (`zune-png` /
  `zune-jpeg`, no_std, MIT / Apache-2.0 / Zlib; `gif.rs` ours, its LZW
  `weezl`'s, no_std, MIT / Apache-2.0) into `ferrite_gfx::Image`
  (ARGB, straight alpha). The VM keeps an `Image` object's pixels by its
  handle (`Vm::images`), dropped after the collection that frees it; an
  animated GIF's `Gif` beside them (`Vm::gifs`: the frame shown, the next
  composed from it as `Image.Frame` asks; `ImageView` plays it); a
  package's `res/` files are module resources (`Program::resource`).
- `crates/audio` — sounds (`no_std`): a WAV decoded or a tone made at
  the output's 48 kHz (`Pcm`: frames packed as I2S0 takes them), the
  `Mixer` that plays several at once (`Ferrite.Sound`: the board's
  `audio.rs`, the sim's unheard).
- `crates/net` — HTTP for `Ferrite.Http` (`no_std`): `Request` /
  `Response` / `Outcome` (the VM's types: `System::http_start`, the
  outcome back by `Vm::http_done`), `url.rs`, `http.rs` (a request's
  head, an answer read: `Content-Length`, chunked, to the end); feature
  `client`: `client::fetch` over a host's connections (`Net` / `Io`:
  embassy-net's TCP and `net.rs`'s DNS on the boards, std's sockets on
  the host, `crates/cc/src/net.rs`), HTTPS by rustls' unbuffered client
  (`rustls-rustcrypto`, pure Rust; `webpki-roots`), redirects followed,
  one connection a request. A board's randomness is its own
  (`bsp/common/random.rs`, getrandom's custom backend: the BSPs'
  `.cargo/config.toml` set `getrandom_backend="custom"`).
- `crates/abi` — what a process in user mode and the kernel agree on
  (`no_std`; docs/plan.md, "Processes isolated by the MMU"): the calls
  (`svc #0`, r7 the number), their errors, the user window's layout, the
  shared page (`Shared`: the clocks), `elf` (a checked `ET_EXEC` reader),
  `dylib` (a native library: a checked `ET_DYN` loaded into an image at
  any base, relocated, what it doesn't define the loader's `resolve`,
  its `DT_NEEDED`, its pages' access, its symbols and exports), `native`
  (what a native and the runtime agree on: `Env` version 2: arrays,
  strings, the app's classes / methods / fields by name, `call` into the
  VM, a pending exception; `symbol`: an `extern` method's
  `fr_Namespace_Class_Method`; `EXPORTS`: the runtime's symbols for
  libraries),
  `msg` (feature `msg`: a VM process's `System` / `Files` calls and their
  answers as bytes, `Call` / `Answer`, decoding checked; `PackageInfo`;
  `Event`, its mail: messages, HTTP outcomes, its window's state).
- `user/` — programs for user mode (their own workspace, the firmware's
  target spec without frame pointers, build-std, `opt-level` 3: as fast
  as the kernel's code): `sys` (`ferrite-sys`: `_start`, the calls,
  `println!`, panics, the firmware's `divide.rs`; `user.ld`), `tests`
  (`hello`, `spin`, `crash`, `threads`, `net`, `share`), `rt` (`ferrite-rt`, Android's
  `app_process`: a VM's process; `BOOT` its modules and the framework's
  base image, the looper on `MAIL` / `SHOW` / `SLEEP` / `CALL` (`msg`
  bytes), a TLSF heap over pages it maps; `native.rs`: a module's
  native libraries loaded from `LIBRARIES_START` in the order their
  needs ask (each one's undefined symbols from those before it, then
  the runtime's: `ferrite_alloc`, `malloc`, `memcpy`, ...; where they
  are told the kernel, `Call::Libraries`, which names a fault's place
  by them), its `extern` methods bound and called by an AAPCS
  trampoline with the VM at hand (`Host::call_vm`: the `Env`'s calls
  run `Vm::invoke` with this runtime, 16 deep at most; handles kept,
  `Vm::keep`)), the runtime's heap under a futex lock, its HTTP and TLS its own
  (`http.rs`: the VM's `HttpStart` answered there, a thread a request
  running `ferrite_net`'s fetch over the kernel's connections), its
  isolates (`isolate.rs`: a kernel thread each, its compiled code in a
  slice of the code region of its own, `code::take`), threads for C
  (`ferrite_thread_create`, ...; an `Env` only on the thread it was
  given on), `ndk` (`ferrite-ndk`, Android's NDK:
  `armv7a-ferrite-ndk.json`, the target a library is built for; `Env`'s
  safe wrappers, `Allocator` for `alloc`, `thread` (`Mutex`; feature
  `alloc`: `spawn`); `include/ferrite.h` for C),
  built by the firmware's
  `build.rs` (each package on its own: features) into `PROGRAMS` and
  `RUNTIME` (feature `user`).
- `crates/vm` — loader / checks (`link.rs`), small methods inlined at
  load (`inline.rs`: straight or branching forward, up to 10
  instructions; faults reported at the module's offsets,
  `Program::origin`; `Program::finish` at `Vm::new`: virtual / interface
  calls that reach one method made direct, class hierarchy analysis),
  the framework shared: `Base` (linked once, its analysis done on its
  own classes and what each call reached kept; read only, an `Arc`),
  `Vm::density` (a whole one, the host's: the phone's 3): the app lays
  out and draws in units, the intrinsics record pixels (coordinates,
  sizes, text sizes times it; text measured at its drawn size, in units),
  `screen`, `insets` and touches in units;
  `Program::on(base)` a process's program on it: its tables
  (`table.rs`, `Table`: the base's entries, then its own; a base entry
  changed is copied, `get_mut`), `finish` asks again only the calls
  whose classes the app extends and redoes those base methods (and
  those they were inlined into) in its own copies; `Bases` keeps the
  one base of a host (the board's `apps::program`, the sim), made again
  when the framework module changes; its image (`image.rs`, ART's boot
  image: `Base::write` / `read`, trusted as the firmware is, a checksum,
  the module's key and the host's stamp, the natives resolved again by
  name; `Images`, `Bases::link_with`) kept by the board in
  `xxl/framework.img`, written when the framework is installed or a
  firmware first meets it, read at boot; `Table::seal` at `Vm::new`: a
  method by one read in the interpreter, its calls by `Vm::rt` (`Rt`:
  code, registers, flags; `Vm::prog()` read only after `new`),
  `sys.rs`: the VM's `System` and `Files` as `msg` bytes (`Client`
  through a transport; `serve`, the host's side, for the caller the
  transport names: the board's per-core `CALLER`, the sim's running
  process; `permit` first, every host: a call against its app's
  permissions, its files its own app's, `what` < 0 the system's; sounds loaded by id, `Process.Send` a `System::send`),
  `hosted.rs`: what a host's native does with the heap during its call
  (arrays and strings in place, new ones; never a collection, unless
  it runs the VM again: `Host::call_vm`, `Vm::invoke`, what it holds
  kept by `Vm::keep`),
  `generic.rs`: generics at load (docs/generics.md: templates, a
  module's `Syms`, a class / method made per shape of its arguments as
  modules name them, the placeholders written; kept in the base and its
  image), `threads.rs`: the language's threads (docs/threads.md: green,
  the VM's contexts taking turns, `SLICE` counted instructions or a
  wait; `schedule` in `resume`, the running one's `regs` / `frames` the
  VM's, the others' swapped out, `switch_to`; a wait an intrinsic's
  `Fault::Blocked`; `Ferrite.Lock`'s holder in its fields; a
  `preempted` build's slices by the host's word, `SWITCH` /
  `request_switch`: `tc`'s `branch!` and calls, compiled code's loop
  heads and method starts read it; `user/rt`'s `ticker.rs` sets it),
  `isolate.rs`: isolates (docs/threads.md, steps 12-13; `Ferrite.Isolate`:
  a class of the app run by a VM of its own on the program's `Arc`,
  messages copied both ways through a `Link`, its preemption word its
  own, `threads::Switch`; a host's `Runner` runs one on a thread of its
  own, `Job::run`, else the parent's `resume` runs it in turns),
  `offload.rs`: an intrinsic's slow work (an image decoded, SQLite's
  steps) on the host's thread (`Vm::offload`, `user/rt`'s `offload.rs`)
  while its green thread waits, `Block::Job`,
  `types.rs`: types at run time (`x is Bag<View>`, `o is T`: a
  generic class's objects' hidden `<type>` field set by `newt`, generic
  code's context as hidden parameters; `type` / `view` / `ist` / ...,
  `step`'s only),
  heap + GC (`heap.rs`; a collection also when the looper is idle 51 ms
  with the heap over half full, `Vm::idle`, Flutter's `NotifyIdle`),
  interpreter: threaded handlers (`tc.rs`, `become`; `Dispatch`: an
  inline cache of `call.virt` / `call.iface` targets) for the hot opcodes,
  `Vm::step` (`lib.rs`) for the rest and the reference semantics. `aot/`
  (docs/aot.md): an A32 assembler (`asm.rs`, checked against GNU as')
  and the template compiler (`compile.rs`: each opcode the code's own, a
  helper's (`aot::helper`: allocations, strings, as `tc`'s handlers; a
  division on the A9, no `sdiv`: `Compiler::kind`) or
  `step`'s; calls and returns in the code, frames in `Vm::frames` in
  place; frame registers' values and checked objects' blocks kept in
  registers (`POOL`, `Fact`; floats in s2-s15, `Fact::Float`; written
  back only where the frame is read:
  an exit, a helper, a call, `State::dirty`), across branches too (a
  target assumes what its furthest-down way holds, the method compiled
  again for it, `ROUNDS`; other ways through a `fixup`), a resume's way
  in (`pad`) loading them; a compiled call's frame keeps where its
  return goes on (`Frame::back`: the value in r0), a `call.virt` /
  `call.iface` its last class's target and code (`sites`); a callee's code
  starts with its way in for a compiled call (`called`: its registers
  past the arguments zeroed); every uncommon case an exit to
  `step`; the loops compiled as
  they first run, what compiled code calls as it first calls it, into a
  host's `CodeMem` (`user/rt`'s `code.rs`, setting `vm.aot`; each VM
  its own pages: a page is written or run, never both); feature
  `aot`, ARM only; a call from `tc` into a loop leaves for `step`,
  `COMPILED`; `tc`'s return into a compiled caller leaves too,
  `Exit::Again`). `no_std` +
  alloc; must build for `armv7a-none-eabihf`. Feature `prof`: per-opcode
  counts and time (`fr run --prof`, firmware `-Prof`); feature
  `preempted` (`user/rt`'s: the kernel's tick preempts it): no
  instruction budget, `resume` back after each looper entry, `steps`
  only `step`'s; the sim and tests keep the budget.
- `crates/wm` — the window manager (`no_std`, tested on the host): the
  apps' order (a stack, the one in front has the focus), the status bar
  (its window the screen's size, its first rows shown: `Layer::rows`,
  `expand_bar`, its notifications' panel pulled down, its quick
  settings on it),
  transitions as layers moving between `Pose`s (corner, scale, alpha;
  slide / fade / scale, `fast_out_slow_in`, 300 ms), the recent apps
  (cards: drag, tap), the `Scene` it shows and `Scene::split` (an unscaled
  layer on a FIMD window; a scaled one and those under it composed by
  the GPU: `compose`, a gfx list of SURFACE nodes, the host's software
  player the same), touches by window in its coordinates. The board's
  `display::WM`.
- `crates/cc` — compiler (lexer, parser, `codegen.rs`, disassembler;
  every error a run (`compile_all`: the parser on at the next statement
  or member, `Parser::skip`; the code at the next statement,
  `Gen::block` / `Fx::checkpoint`) and warnings (`Fx::warnings`),
  `manifest.rs`, `package.rs`: a package's `res/`, its `lib/*.so`, its
  `native/` crate built by cargo and its `c/<name>/` C by
  `arm-none-eabi-gcc` and rust-lld (`lib<name>.so`, in its
  `target/c/`) into the module's `libraries`) and the `fr` command (`lib`, `build`, `run`,
  `dis`, `sim`). Host only. `sim.rs`: the board on the host (the apps as
  processes, `ferrite_wm`, windows played and the screen composed by the
  software player, `Ferrite.System`) by a clock of its own (a busy
  turn takes its instructions' time, `STEPS_PER_US`): the same
  inputs give the same pixels. `tests/golden.rs` drives it (launcher, two
  apps, switching, the recent apps, a close) against hashes of the screen
  and the windows in `tests/golden/<test>.txt` (`switching`, `scroll`,
  `recycler`, `errors`, `dialogs`, `freecell`, `settings`, `apps`, `files`,
  `shared_memory_between_processes`, `binder_between_processes`, `worker`,
  `permissions`, `notifications`, `quick_settings`, `power_menu`); a
  difference writes the pictures into `target/golden/<test>/`,
  `FERRITE_BLESS=1` takes new ones (look first).
  `fr sim` shows it in a window (`minifb`; mouse = finger, keys to the
  app in front (`ferrite_wm::keys`), F1 home, F2 the recent apps, F3 back,
  F4 the power key held (the power menu); `--release` for the real pace).
- `bsp/common` — what the boards' firmware share, each BSP including it
  by `#[path]` (`out`, `version`, `build.rs`, `files`: USERDATA's files (async `ext4_rs`: each call a
  job, an `Op` awaited, `wait`ed or taken; the jobs driven by
  `storage_task` on CPU0, the eMMC's DMA awaited on its interrupt;
  a process's file call parks only its thread, `State::File`),
  `userland` (feature `user`, both boards': processes in user
  mode, the HAL's `user`: a page pool (16 MiB pieces, given back when
  empty), `Space`, the ELF loader, the calls, the clocks' shared page,
  CPU1-2's tick while user code runs (the BSP's `hal::tick_irq` /
  `tick_enable`); `POST /api/exec?name=`;
  a process's threads (`THREAD` ... `THREAD_ID`: on both process cores,
  its task's on its own and, from its second thread, a `helper`'s on the
  other (docs/threads.md, step 11: `Process`, its `Proc` behind an async
  lock while an exit is answered, `State::Running`, `kick`); a futex's
  `WAIT` / `WAKE`; the first thread's the looper, the ANR's, the mail's,
  only on its own core), its connections (`CONNECT` / `SEND` / `RECV` /
  `CLOSE`: `net.rs`'s `conn_task`s on CPU3, the thread parked till
  `procs::poke`; `RANDOM`; `POKE`), shared regions (`SHARE_NEW` /
  `SHARE_MAP` / `SHARE_CLOSE`: `Region`'s pages in every process that
  maps it, never copied; given with a message, `msg::Call::SendShared`
  → `Event::Shared`),
  `spawn_vm`: an app run by `RUNTIME` when `process.isolated` is on, a
  copy of the zygote (pid 0: the runtime with the framework linked,
  frozen at its `ZYGOTE` call; `Space::fork`, pages shared until
  written, `write_fault`; else `load_vm`),
  the default with user mode (else `process.rs`'s VM in the kernel): its `BOOT`, its frames decoded, its files only its own
  app's, its calls' time in its busy time and by number at its end),
  `apps`, `procs`, `process`: the processes' tasks and `BoardFiles`,
  `clock`, `standby`, `battery` (the board's `fuel.rs` reads), `display`: the tablet's below, the window manager,
  the surfaces, the frames, the planes; `net`, `settings`: the tablet's
  below, the chip from the BSP's `wifi.rs`: power, `bring_up`, the host
  wake line; `net`'s `client_task`s: the apps' HTTP requests, two at a
  time, each outcome to its process's mailbox, `procs::http_done`;
  `random`: TLS's randomness, a SHA-256 pool seeded from
  `xxl/random.seed`, the MAC, the scan, timer jitter); the names that differ come from
  the BSP's `hal.rs`, the screen's from its `screen.rs` (the panel up,
  `WIDTH` / `HEIGHT` / `BAR_HEIGHT`, the frame interrupt into
  `display::vsync_began`, `set_plane` on a FIMD window, `standby`). Moved here as the phone needs them (docs/plan.md, "The second
  board").
- `bsp/exynos5410` — the Galaxy S4's firmware (GT-I9500, its own
  workspace as the tablet's, tuned for the Cortex-A15, `memory.x`: a
  heap up to the HAL's `pstore`, the last MiB, whose record (a HAL
  test's report: `user_test`) it logs at boot and keeps in
  `xxl/pstore.txt`, `GET /api/pstore`): so far the console, USERDATA (ours only: label
  `exynos5410`), the processes on CPU1-2 (in user mode as the tablet's,
  feature `user`; `user/` built for the A15: the BSP's `USER_CPU`, the
  tablet's the A9), USERDATA formatted by the firmware when it isn't ours, where the phone
  has it (`storage.rs`: `POST /api/storage/format?confirm=erase`, then
  volume up on the phone within 30 s; the image's WiFi, network and ES325
  files, `build.rs`'s `BUILT_IN` from the ignored `firmware/`, stand in
  for `system/` until then and are written there), the screen (`screen.rs`: the
  S6E8FA0 on FIMD1, the HAL's `fimd::set_window`; `framebuffer.rs`; frames
  played by the shared GPU player, `bsp/common/gpu.rs`, on the SGX:
  `gpu_hw.rs`, the HAL's `sgx_ui`, programs compiled by `build.rs`, the
  stock microkernel from the ignored `firmware/sgx/`, only the 32-pixel
  blocks that changed (the player cuts its draws to them: `BLOCK`);
  the opaque plain triangles drawn first writing depth, the rest testing
  it, so the ISP shades nothing they cover (`gpu_hw::DEPTH`, one render
  a frame only); density 3: the apps see
  360 x 640; `input.rs`: the HAL's `input::Input`, touches as the
  tablet's, home / menu (the recent apps) / back (out of the recent apps,
  else `Input.KeyBack`: `Window.Back` cancels a dialog, hides the
  keyboard, else the app's `Window.OnBack` (Android's
  OnBackPressedCallback), else `Screen.ToBack()`, Android's
  moveTaskToBack); Ctrl+S on the console
  prints the screen: `python tools/screen5410.py --port COM8 shot.png`);
  `wifi.rs`: the BCM4335 for `bsp/common/net.rs` (the HAL's
  `embassy::wifi`, feature `wifi-net`; the host wake's edge latched
  by its EINT pending bit, its interrupt (SPI 32, shared with the keys:
  `irq::register_shared`) waking the runner), so the HTTP API and `fr run --host
  192.168.88.160` work; the HAL's uart_boot boots `ferrite/ferrite.bin`
  5 s after its WiFi is up unless asked to stay (volume down, `s`, an
  image sent), so `fr firmware --host 192.168.88.160` replaces it;
  `fuel.rs` (the MAX17048 and MAX77803 for `bsp/common/battery.rs`),
  `buttons.rs` (power: standby, held off; volume), `screen::standby`
  (the HAL's `standby::enter`), `audio.rs` (the WM5102, the ES325 in
  passthrough: its firmware `system/es325fw.bin` on USERDATA, I2S0's
  IDMA ring refilled in CPU0's MCT local timer interrupt; the speaker
  muted while idle), `vibrator.rs` (`Ferrite.Vibrator`), voltage scaling;
  `dvfs.rs`: the A15s' and the GPU's rates by load (Android's
  `interactive` and the SGX driver's `sec_dvfs`: the busiest core's share
  awake, the HAL's `load`; the GPU's share of each 50 ms, `gpu_hw::ran`
  after each GPU frame; a touch boosts both for 200 ms), the thermal
  governor's trips the ceiling, every rate at this chip's voltage (the
  HAL's `cpufreq`, `g3dfreq`), never above SBOOT's; `sampler.rs` stands in
  until the plan's step 7.
  `.\exynos5410.ps1 [build|uart|http] [-Firmware]` (`-Firmware` copies the
  SGX's, the ES325's and the WiFi's files (`wifi/`: the image then holds the passphrase) from `../exynos-5410-rs/firmware` into the
  ignored `bsp/exynos5410/firmware/`; never commit them).
- `bsp/exynos4412` — the firmware (its own cargo workspace, custom target
  `armv7a-ferrite-eabihf.json`: no frame pointers, build-std, `divide.rs`): `build.rs` compiles `lib/`, the image's app
  and the system's packages (`SYSTEM`: status bar, launcher, Settings,
  two apps)
  into the image; `main.rs`'s `BoardSystem` is `Ferrite.System`
  (`Vm::system`: the apps, start, front, home, recents); `main.rs` runs apps as processes (`procs.rs`: a task each
  on CPU1-2's executors, mailboxes for their loopers; CPU0 keys/restarts;
  the apps frozen while the recent apps show: `set_frozen`),
  `display.rs` (`bsp/common`; the board's `screen.rs`) (CPU0: the panel; a surface per window, two buffers of the
  window's size and the player's `Retained`; the window manager `WM`'s
  scene each frame (each vsync while a transition runs): each layer's
  newest list played into its surface, the FIMD's windows set to them
  under one hold (at rest the app in front on window 0, the status bar's
  (`examples/statusbar`, in the image, run at boot; manifest `window =
  "statusbar"`) on window 1 over it; the launcher (`examples/launcher`,
  `window = "launcher"`, in the image, run at boot after the bar) is
  under the apps, `System.Home()` brings it in front; in a transition the app under on 0,
  the moving one on 1, the bar on 2; scaled layers composed into the
  composition surface (pid 0) by the GPU from the windows' front buffers,
  on window 0; only seen layers are drawn and get frames); the two apps behind keep
  theirs, older ones are played whole when they show again; the FIMD's
  frame interrupt (`on_interrupt`) is the frame clock: `procs::VSYNC_US` /
  `FRAME_US` to each VM, frames held for windows not on the screen;
  `GET /api/screen[?scale=N]` a BMP of it), `gpu.rs` (`bsp/common`,
  both boards': the board's `gpu_hw.rs` its GPU's runtime and formats; the Mali-400
  player, one for all windows: what it keeps from frame to frame is the
  surface's, `Retained`, swapped in for a play: a list as `ui_flat` quads, a glyph atlas, image textures, in
  strips of 1024 tiles; `Damage`: only the tiles whose draws changed are
  rendered (as one GPU frame if their box is small, else in strips; a
  frame the GPU's memory can't hold goes as halves, `rows`), so
  whatever changes a draw's pixels must change its number
(a tile wholly under an opaque plain fill, `Draw::Tris`'s `inside` or a
FILL_RECT, is numbered by the colour alone: `Damage::cover`); `Shape`:
  a kept draw's vertices and numbers, in its own place (an `Item`'s `off`
  is added as they are copied), so what they depend on, but where they are, must be
  in its name; self-tested at start, else the software player;
  `POST /api/gpu?on=0|1` switches it, the two agree to rounding;
  `&damage=0` renders every tile every frame; a layer that changed is
  played into a buffer of its own, `play_layers`, a ClipPath's picture
  too, `play_clips`: cut by its coverage, the HAL's
  `Blend::DestinationIn`; those inside one of these first, into their
  own, `play_parts`, gfx's `Of`),
  `shaders.rs` (generated from `shaders/*.vert|frag` by the HAL's
  `tools/shaderc` in WSL: `shaderc.py -o src/shaders.rs shaders/ui_flat.vert
  shaders/ui_solid.vert`, then the header by hand; `ui_flat` is xl's,
  `ui_solid` the same without the texel, for plain colours), `touch.rs` (CPU0: mXT
  touches as messages to the window under the finger, in its coordinates:
  `display::touch`, the manager's hit test; `procs` keeps the windows'
  state for the VMs: kind, shown, insets),
  `audio.rs` (the WM8758 on I2S0, up from boot playing silence; CPU0's
  task fills each half of the DMA ring that has played from the
  `ferrite_audio::Mixer`; a sound that starts, any core, is added at
  once ahead of where the DMA reads: heard ~3 ms later; the volume,
  `Settings.Volume`, the codec's; speakers while no jack is in),
  `buttons.rs` (CPU0: the power and volume keys every 10 ms; volume:
  the system's volume a step of 15, a beep; power
  a short press: standby, `display::set_asleep` (xl's: no frames, the
  other cores parked in `wfe`, `standby.rs`, CPU3 with the WiFi chip
  off; the GPU off; the HAL's `standby::enter` on CPU0 until the power
  key); held half a second: the status bar's power menu
  (`display::power_menu`; `buttons::ask` does what it chose), 8 s: off;
  + volume up 2 s a restart, + down fastboot; the
  screen's timeout, `screen.timeout`, not while charging with
  `screen.stay_awake`; `POST /api/sleep`),
  `battery.rs` (CPU0: the MAX17040 gauge on I2C3, the MAX8903's pins,
  every 2 s; the level every 5 minutes for a day: `Ferrite.Battery`),
  `clock.rs` (the wall clock: the RTC's at boot, an offset from the
  MCT any core reads, set by hand or by `net`'s SNTP, written back to
  the RTC by CPU0),
  `settings.rs` (`Ferrite.Settings`: the backlight, the GPU switch, the
  time's settings, `xxl/settings.txt`, applied at boot, the backlight by CPU0's
  `keys_task`, saved a second after the last change),
  `storage.rs` (USERDATA ext4: `xxl/packages/<id>.frx`, `xxl/boot.txt`,
  the apps' own files in `xxl/data/<id>/` (`bsp/common/process.rs`'s
  `BoardFiles`);
  `system/` WiFi files shared with uart_boot and ferrite-ui-xl; mounted
  only when its label is `ferrite`; a USERDATA with no file system or
  another's ext4 is kept aside, CACHE's `SYSTEM/` (FAT32, the HAL's `fat`)
  standing in for `system/` (`files::STAND_IN`) so the WiFi comes up,
  until `POST /api/storage/format?confirm=erase` (`storage::format`:
  ferrite's ext4, CACHE's `FERRITE/` and `SYSTEM/` copied onto it; never
  one of ours that failed to mount; the phone's the same after volume up
  on it, `storage::confirm`, the HAL's rule); `GET /api/storage`), `net.rs`
  (CPU3: WiFi + the HTTP API, table in its header; `wifi_task` scans,
  joins, leaves as Settings asks: `net::scan` / `connect` / `forget`,
  the network in `system/wifi.txt`; the stack outlives the networks:
  the HAL's `wifi::port`), `apps.rs` (package
  resolution: installed, else the image's; the image's when an installed
  framework lacks what they import, `modules_to_run` / `program`; the framework's base and its
  image, `BaseImage`, `prepare_base` after an install; what `PackageManager`
  asks of them kept, `apps::known`, dropped when a package changes; what
  isn't known read by the storage's task, as a file call, `info_in`),
  `out.rs` (console + log ring; the console the HAL's buffered one on both
  boards, `buffer_console`: sent by the UART's interrupt on CPU0, so a line
  costs its core a copy, not 87 us a byte),
  `sampler.rs` (CPU0 sampled by its MCT local timer: PC and SVC's LR,
  `POST /api/sample?us=N`, `GET /api/samples`; `python tools/samples.py
  --seconds S` runs it and names the samples by function from the ELF).
  Code on both cores shares state only through `smp::SpinLock` / atomics;
  nothing may take a `SpinLock` or allocate before `mmu::enable` and
  `heap::init`.
- `vendor/exynos_4412_rs` — the HAL (git submodule, MIT; ours: change it
  there, commit and push its `main`, then the pointer here; now ahead of
  ferrite-ui-xl's). Its `jpeg` / `mfc` crates are GPL: never depend on them.
- `vendor/exynos_5410_rs` — the phone's HAL (git submodule, the user's
  `exynos-5410-rs`, MIT; changed there, its `main` pushed, then the
  pointer here). Its `user` is the tablet's, its page tables PXN too;
  a HAL test sent over WiFi has no console: it leaves its report in
  `pstore` and restarts, the firmware logs it (`GET /api/log`).
- `vendor/freetype` — FreeType (git submodule, tag VER-2-13-3), used under
  the FreeType License (FTL, credit in the docs), not its GPL option.
- `lib/*.fr` — the framework (namespace `Ferrite`), its own library module
  (`ferrite.framework`); apps import from it and the loader links them.
  `String.fr`, `Numbers.fr` (`ToString(format)`: the VM's `Format`
  intrinsics; `Byte`), `StringBuilder.fr`, `Resource.fr` (`res/` files as
  `byte[]`: packed, `ARRAY_BYTE`, `bget` / `bput`), `Files.fr` (the
  app's own files, whole or a part at a time (`ReadAt` / `WriteAt` /
  `SetLength`: `Files::read_at` / `write_at` / `set_len` / `sync`,
  `msg::Call::FileReadAt` ...), by `Vm::files`: `ferrite_vm::Files`, the
  board's USERDATA (`files.rs`' `write_at`: in place, committed by
  `sync`), the host's `ferrite_cc::files` in memory or `--data DIR`),
  `Preferences.fr` (SharedPreferences on a `NAME.prefs`), `Storage.fr`
  (Android's shared storage: paths from `/`, the permission `storage`;
  `/Ferrite/data/<id>/` an app's own files, every app's with
  `all_files`; `crates/vm/src/storage.rs` what a path names, `Files`'
  `entries` / `read_in` / ... by a volume, `msg::Call::Storage*`; the
  board's `xxl/shared/`, `files::entries_path` ...), `Settings.fr`
  (the system's settings by key: `System::setting` / `set_setting`, the
  permission `settings` to change one), `Device.fr` (facts by key:
  `System::info`, the WiFi's from `net::info`, the storage's from
  `storage::usage` / `tree_size`), `SharedMemory.fr` (Android's SharedMemory: bytes two processes see,
  `Process.SendShared` / `Received`; `crates/vm/src/memory.rs`: the
  host's `Shares`, `Vm::regions`), `Binder.fr` (Android's Binder:
  `Binder`, `BinderProxy`, `Parcel`, `ServiceManager`; a two-way
  transaction waits as `Fault::Blocked`, what comes in meanwhile served
  on top: `crates/vm/src/binder.rs`; the registry
  `ferrite_abi::binder`, the kernel's `procs::BINDER`, the sim's own;
  `examples/service` / `client`), `Wifi.fr` (Android's
  WifiManager on those keys: scan, networks, connect, forget),
  `PackageManager.fr` (Android's: `System::packages` / `package` /
  `uninstall` / `stop`, the board's `apps.rs`; `System.Apps` is built on
  it; `Input.PackagesChanged` to every process; permissions the user
  allows: the manifest's `[permissions]` a reason each, format 15's
  `Module::reasons`, the board's `apps::GRANTS` (`xxl/grants.txt`; the
  image's packages theirs), a process's only as far as
  `apps::granted` (`Program::grant`, `Boot::granted`),
  `System::set_permission`; the launcher asks, `PackageManager.StartApp`;
  Settings' app info a switch each; golden `permissions`), `Clock.fr`
  (`Clock`: the wall clock, `System::wall_offset_us`, the zone, 24-hour;
  `DateTime`: dates in the language),
  `Thread.fr` (`Thread`, `Lock`: `threads.rs`; `lock (x)` the
  parser's), `Concurrent.fr` (`Ferrite.Concurrent`, in the language on
  `Lock`: `Handler`, `HandlerThread`, `Executor`, `Future<T>`,
  `CountDownLatch`, `Semaphore`, `BlockingQueue<T>`), `Task.fr`
  (`async` / `await`, Dart's way: `Task`, `Task<T>`, `Continuation`: an
  `await` copies the method's frame into one, opcode `suspend`,
  `Vm::suspended`; it goes on as a microtask, `Vm::micro`,
  `Looper.PostMicrotask`, before the looper's next message; the
  compiler's `async_begin` / `async_end` / `await_expr`), `Delegate.fr` (every delegate type's base: the invocation list of a
  multicast one, `+=` / `-=`; `event` fields), `Exception.fr`
  (exceptions: a method's `handlers` and `throw`; `Vm::catch` unwinds, the
  VM's faults thrown as these classes; the compiler's `try_stmt`, `leave`
  copies a `finally` onto `return` / `break` / `continue`; a `catch`'s
  `when` filter its code's first, a no thrown again from where the later
  `catch`es cover; `StackTrace`: `Vm::note_trace` at the first throw,
  the module's lines, format 14's `MethodDef::source` / `lines`, written
  by the compiler's `Fx::mark`; `Disposable.fr`: `IDisposable`, the
  compiler's `using` on `try_stmt`); `$"..."` is the compiler's (lexer:
  `Tok::Interp`, parser: `interp`, codegen: `interp` into one `concat`).
  Views are here, in the language (`View.fr`, `ViewGroup.fr`, `Layout.fr`:
  Flutter's layout protocol and layouts (`Row`, `Column`, `Expanded`,
  `Padding`, `Stack`, ...) on the one retained tree, `Widgets.fr` with
  `TextView` (lines broken between words, `MaxLines`, `AlignX` /
  `AlignY`), `Button`, `Window`, `Controls.fr`: `CheckBox`, `RadioButton`,
  `Switch`, `Slider`, `ProgressBar`, `Divider`, `ImageView.fr`, `Canvas.fr`,
  `Scroll.fr`: `Scroller` (the touch, fling, a bounce past an
  end, a fading thumb; a subclass moves its content: `MoveBy`,
  `Position`) and `ScrollView` on it, `Recycler.fr`: `RecyclerView`
  (Android's, with a LinearLayoutManager, or `spans` across: a
  GridLayoutManager's lines: views only for the items in
  sight, an `Adapter`'s `Create` / `Bind`, recycled by `ViewType`, moved
  without a layout asked for: `ViewGroup.AttachChild` / `DetachChild`;
  where it is an item and its edge; `Notify*` keep the first item where
  it is, item by item animated (`ItemAnimations`: slide, fade in, fade
  out); `SmoothScrollToPosition`; `ItemAdapter` of lambdas;
  `examples/list`, golden `recycler`),
  `Animation.fr`: `Animator`, Flutter's curves, `Spring`
  (Android's SpringAnimation; a `Button`'s ripple and
  `ViewGroup.AnimateChanges` are in `Widgets.fr` / `ViewGroup.fr`)
  (a view's `TranslationX` / `Scale` / `Rotation` / `Alpha` and `FadeTo` /
  `SlideTo` / ... are in `View.fr`),
  `Gesture.fr`: Flutter's constants and velocity tracker, from
  ferrite-ui-xl's `gesture.rs`, and `GestureDetector`: tap, double tap,
  long press, scale; fingers past the first reach views through
  `View.DispatchPointer`; `TextField.fr`, `Keyboard.fr`: text to edit
  (one line or several, the selection, Cut / Copy / Paste through
  `Clipboard.fr`: `System::clipboard`, the toolbar a `Window` popup, the selection's and the caret's handles
  `TextHandle` popups too) and
  the soft keyboard the `Window` shows under the tree while a view that
  wants it has the focus (it composes the word being typed through the
  view's `InputConnection.fr`, Android's; a strip of learned words) (the focused view kept in sight above it:
  `View.RequestRectangle`, a ScrollView scrolls); keys with modifiers
  (`Input.Shift` / `Ctrl` / `Alt`), a terminal's bytes into keys:
  `ferrite_wm::keys::Decoder` (the board's console); `Json.fr`: JSON (Newtonsoft's `JsonReader` /
  `JsonWriter`, a `JsonNode` tree); `Xml.fr`: XML (.NET's `XmlReader` /
  `XmlWriter`, an `XmlElement` tree); no reflection, so no serializer
  (lang tests `json_...`, `xml_...`); `Sqlite.fr`: SQLite
  (Android's SQLiteDatabase: `SqliteDatabase`, `SqliteStatement`,
  `SqliteException`; `crates/sqlite`; lang test `sqlite_databases`);
  `Collections.fr`: C#'s generic collections (`Ferrite.Collections`:
  `List`, `Dictionary`, `HashSet`, `Queue`, `Stack`; `foreach` by their
  `GetEnumerator()`; lang test `collections`; `Action<T>` / `Func<...>`
  in `Action.fr`);
  `Notifications.fr`: Android's NotificationManager (`Notify`, the
  permission `notifications`; the system keeps them, `ferrite_vm::notify`,
  the board's `process.rs`; `StatusBar.Expand`: the bar's panel; the
  status bar's `Active` / `Open` / `Dismiss`, `windows`;
  `examples/notify`); `Power.fr`: `PowerManager` (`PowerOff` / `Restart`,
  the permission `power`; the status bar's power menu, `Input.PowerMenu`
  from the boards' `buttons.rs` when the power key is held);
  `Snackbar.fr`: Material's snackbar; `Sound.fr`: sounds (SoundPool's); `Http.fr`: HTTP / HTTPS (OkHttp's way: `Http.Get` / `Post` / `Send`, the callbacks on the looper, `HttpCall.Cancel`; permission `internet`; the VM keeps the calls, `Vm::http`, their actions roots; `examples/http`); `Vibrator.fr`: the motor (`System::vibrate`, a long press's buzz);
  `Dialog.fr`: modal dialogs over a scrim (`Cancelable`,
  `CanceledOnTouchOutside`, `ShouldCancel`), the standard ones with an
  icon (`Dialog.Error` / `Info` / ..., `DialogIcon`); the system's
  notices (`Input.Notice`: an app stopped, told to the app in front as
  an error dialog); focus, keys and `Enabled` in `View.fr`);
  the VM keeps a render node per `View` object (`Vm::nodes`: its display
  list, its box, its matrix and alpha; `View.Record` / `Recorded` /
  `Place` / `Transform` / `DrawNode` / `ShowNode` in `intrinsics.rs`), gfx
  plays a node inside a list (`op::NODE`, the frame's list carrying the
  table; under the node's matrix, every color times its alpha: an
  animation records nothing). Animations step by the VM's frame clock
  (`Looper.PostFrame`, `Vm::frame_us`); `Looper.Millis()` reads the
  host's clock live (`Vm::time_us`: the rt's `time_us`, the kernel's
  `Instant`, `fr run`'s; the sim none: the turn's `now`). A board keeps the
  framework it has installed: after changing `lib/`, `fr run --host`
  installs the new one.
- `examples/` — programs. The system's apps follow the width as
  Android's do (narrow: under 600 units, the phone's 360): the status bar
  (the time left, the battery right), the launcher (4 columns, 56-unit
  icons), `examples/settings`: the system's Settings app
  (Android's tablet layout: sections on the left, a section's preferences
  on the right; narrow: the sections, a section a page of its own with a
  back arrow, `Window.OnBack`, text at three quarters, `C.T`: Network & internet, Display, Date & time, Apps, Battery,
  Storage, About tablet; the pages with lists (networks, apps, apps by
  size) a RecyclerView of `PageRows`: the page's views and recycled
  rows; golden tests `settings`, `apps`). `examples/plasma`: a native
  library (`native/`, Rust on `user/ndk`) filling a picture each frame
  (`Image.FromPixels` / `SetPixels`), the VM's same code beside it, a C
  one (`c/shade`: the palette, a mix the Rust one uses), natives calling
  the program's methods and fields, natives that fault and hang (board
  only: the sim and `fr run` refuse native libraries). `examples/counters`: calls
  measured by the core's performance monitors (a native library
  programs and reads them in user mode; the firmware lets it after
  `POST /api/counters?on=1`, `userland::COUNTERS`, `PMUSERENR`; its
  answer gives `DBGAUTHSTATUS`: the phone's SBOOT forbids events, only
  the cycle counter counts; the tablet's count, its A9's own events).
  `examples/files`: Files, the system's file manager (in the image;
  `Ferrite.Storage`: places on the left, a long press selects, Copy /
  Move / Paste, Rename, Info, Delete, New folder; text / hex, picture,
  sound viewers; golden `files`).

## Commands

- Tests: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets` (keep it at zero warnings)
- VM for the board's target: `cargo build -p ferrite-vm --release --target armv7a-none-eabihf`
- Run a program: `cargo run -p ferrite-cc --bin fr -- run examples/hello`
  (a package directory; loose `.fr` files work too; `-L DIR` for libraries;
  `--screen shot.bmp` writes the last frame it showed; `--data DIR` keeps
  the apps' files there, else in memory for the run); `fr sim
  [<package>...]` the system on the host in a window
  (`dis` disassembles, `dis --framework` the framework; `build -o x.frx` and
  `lib -o framework.frx` write modules)
- Firmware: `.\exynos4412.ps1` (build), `.\exynos4412.ps1 http -BoardHost
  BOARD -Wait 30` (send over WiFi to uart_boot's `POST /boot`: 0.4 s; the
  board restarted first with `POST /api/restart`), `.\exynos4412.ps1 uart
  -Port COMx` (send over UART2, ~100 s, and print the output), `-App examples\shapes -Libs
  examples\geo` for another app; runs from RAM and restarts the board 15 s
  after the app ends (uart_boot then boots the saved application). `-Mhz
  1400` sets the CPU clock first, `-Prof` prints the opcode profile;
  `examples/bench` times the basic operations (compare on the board at 1400
  MHz). Once that firmware runs with WiFi: `fr run --host BOARD <package>`
  installs the package and what it requires (the framework too), runs it
  and prints its output (seconds instead of a firmware over UART); apps
  run as processes side by side (`fr ps`: a table, each one's threads: the
  kernel's, the VM's, its isolates; `fr stop [<pid>]`, `fr send
  <text> [--pid N --what N --arg N]` a message to a looper, `fr front <pid>
  [--anim slide|fade|scale|none]` an app's window in front, `fr recents`
  the recent apps (again: back), `fr packages`,
  `fr boot [<id>]`, all `--host BOARD`)
  (`FERRITE_HOST` instead of `--host`). Board at home: 192.168.88.120.
  The firmware's version is `yyyy.mm.dd.n` (the n-th build of the day
  whose image changed): the script writes it into `ferrite.bin` after the
  build (`src/version.rs`'s marker; the count in the ignored
  `bsp/exynos4412/version.txt`); the boot line, `GET /` and `/api/status`
  show it, `fr firmware` prints the one it sends.
  The board boots xxl (`ferrite/ferrite.bin` on USERDATA, 1000 MHz, the
  image's app `examples/hello`); `fr firmware --host BOARD [file.bin]`
  replaces it (default: the last firmware build), keeping the previous one
  as `ferrite/ferrite.old` (the first was ferrite-ui-xl's; to go back to
  xl: `uartboot.py --save` its `.bin`). A firmware over UART
  (`.\exynos4412.ps1 uart`, `uartboot.py --reset`) still runs from RAM
  until the next restart. Needs
  `git submodule update --init` and rust-objcopy (cargo-binutils).

## Rules

- No global state in the language: no `static` fields; `Program.Main()` is an
  instance method.
- A register has one kind (primitive or reference) for a whole method: the
  compiler reuses a freed register only for the same kind. The GC map relies
  on it.
- The VM must stay memory-safe on any module that passes `link.rs`: check
  operands at load, handles at use. Don't add an instruction without its
  load-time check.
- A new opcode or format field: `crates/format`, the VM (`link.rs`
  relocation and checks, the interpreter), the compiler, the disassembler,
  `docs/bytecode.md`. Module-local indices never reach the interpreter: the
  loader rewrites them.
- Compiled code (`aot/compile.rs`) does only what `Vm::step` does on its
  happy path; every fault and uncommon case exits to `step`; a new opcode
  is the compiler's too, or the methods with it stay interpreted. The lang
  tests run each program compiled under `qemu-arm` too (counting and not,
  `Vm::uncounted`: the phone's way):
  `wsl -e sh tools/qemu-lang.sh` after a change to the compiler or `tc`.
- A `tc.rs` handler does only what `Vm::step` does on its happy path; every
  fault and uncommon case goes to `step` (`slow!`), so the two can't
  disagree. The lang tests run each program both ways and compare output,
  fault location, instruction count and heap: keep it that way.
- Natives are resolved by the class's full name (`Ferrite.Debug` + `Print`).
- A language change: `docs/language.md` and a test in `crates/cc/tests/lang.rs`.
- A framework API added or changed: `docs/framework.md`.
- Toolchain is pinned in `rust-toolchain.toml` (same nightly as ferrite-ui-xl).
- Don't link GPL code into the firmware.

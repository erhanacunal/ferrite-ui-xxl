# ferrite-ui-xxl

An operating system for old Android hardware, written from scratch in Rust and
modeled on Android's architecture. It runs on bare metal with no Linux kernel
underneath:

- **Apps in a language of their own.** It is C#-like and has only classes
  (`lib/*.fr`, `examples/`). Apps are compiled to typed, register-based
  bytecode (Android's DEX) and run by a VM with a precise, compacting GC
  (Dalvik / ART). Small methods are inlined, and hot opcodes go through
  threaded handlers.
- **Processes.** Each app is a process in user mode, isolated by the MMU and
  copied from a zygote that already has the framework linked. Processes run
  on two cores and have threads, a looper, Binder, shared memory and native
  libraries in Rust or C (an NDK).
- **Views written in the language.** `View`, `ViewGroup`, Flutter-style
  layouts, widgets, `RecyclerView`, the soft keyboard, dialogs and animations
  are all part of the framework. Every view has a native render node, and its
  display list is played on the GPU (Mali-400 or PowerVR SGX) or by the
  software player. The two players agree to rounding.
- **A system around the apps.** A window manager with transitions and recent
  apps, a status bar, a launcher, a Settings app, WiFi, HTTPS, sound, a
  battery gauge, standby, and an HTTP API to install and run apps from a PC.

The design, the mapping to Android and the progress are in
[docs/plan.md](docs/plan.md). The language is described in
[docs/language.md](docs/language.md), the framework's APIs in
[docs/framework.md](docs/framework.md), the bytecode in
[docs/bytecode.md](docs/bytecode.md), and the planned ARM compiler in
[docs/aot.md](docs/aot.md).
How the device boots and runs, layer by layer, from the power key to a
frame, is in [docs/how-it-works.md](docs/how-it-works.md) (Turkish:
[docs/nasil-calisir.md](docs/nasil-calisir.md)).

ferrite-ui-xxl is a redesign of
[ferrite-ui-xl](https://github.com/erhanacunal/ferrite-ui-xl). It reuses xl's
platform code (drivers, display lists, the GPU player) but is not compatible
with it.

## Devices

| | Tablet | Phone |
|---|---|---|
| | ![tablet](docs/images/etab4.png) | ![Galaxy S4](docs/images/galaxys4_frame.png) |
| Board | eTab 4 (Exynos 4412) | Samsung Galaxy S4 (GT-I9500) |
| CPU | 4 × Cortex-A9, 1 GHz | 4 × Cortex-A15, up to 1.1 GHz (the A7 cluster stays off) |
| RAM | 1 GiB | 2 GiB |
| Screen | 1280 × 800, LVDS (density 1) | 1080 × 1920, MIPI DSI (density 3: apps see 360 × 640) |
| GPU | Mali-400 MP4 | PowerVR SGX544MP3 |
| Input | Atmel mXT touch, power and volume keys | Synaptics touch, home / menu / back, power and volume keys |
| Audio | WM8758 | WM5102 behind the ES325 |
| WiFi | BCM4334 | BCM4335 |
| Firmware | [`bsp/exynos4412`](bsp/exynos4412) | [`bsp/exynos5410`](bsp/exynos5410) |
| HAL | [exynos-4412-rs](https://github.com/erhanacunal/exynos-4412-rs) (`vendor/exynos_4412_rs`) | [exynos-5410-rs](https://github.com/erhanacunal/exynos-5410-rs) (`vendor/exynos_5410_rs`) |

Both boards run the same system. Shared code is in `bsp/common`, and only
what belongs to the board is in its BSP. The cores are split the same way on
both: CPU0 handles the display, touch and keys, CPU1-2 run the apps, and CPU3
runs the network.

## Getting started on the PC

You don't need a device to start: `fr sim` runs the whole system on the PC
in a window.

```sh
git clone --recursive https://github.com/erhanacunal/ferrite-ui-xxl
cd ferrite-ui-xxl
cargo test --workspace                                       # the toolchain is pinned in rust-toolchain.toml
cargo run -p ferrite-cc --bin fr -- run examples/hello       # one program, its output on the console
cargo run -p ferrite-cc --bin fr --release -- sim            # the system: status bar, launcher, apps
cargo run -p ferrite-cc --bin fr --release -- sim examples/freecell
```

In the simulator the mouse acts as a finger and the keyboard types into the
app in front. F1 is home, F2 the recent apps and F3 back.

Other `fr` commands: `fr build` writes a module (`.frx`), `fr dis`
disassembles a module, `fr run --screen shot.bmp` saves the last frame and
`fr run --prof` prints the opcode profile.

## Preparing a device

On both devices the phone's or tablet's own bootloader starts the HAL's
**`uart_boot`** from the boot partition, the way it would start a Linux
kernel. `uart_boot` accepts images over the UART or WiFi, and once nothing
asks for it, it boots the saved firmware, `ferrite/ferrite.bin` on USERDATA.
After the first install you never need a cable again: firmware, the framework
and apps all go over WiFi.

The steps are only summarized here. The details are in each HAL's README,
which is the reference.

### Tablet (eTab 4, Exynos 4412)

From [exynos-4412-rs](https://github.com/erhanacunal/exynos-4412-rs) (see
"Flashing the board", "Loading over UART", "Loading over WiFi"):

1. **Install `uart_boot`** (once). In `vendor/exynos_4412_rs`, run
   `.\make.ps1 img -App uart_boot`, then in fastboot mode
   `fastboot flash <boot partition> uart_boot.img`. U-Boot itself is not
   touched. To go back to Linux, flash the old `boot.img`.
2. **Console:** UART2, 115200 8N1 (`tools/uartboot.py --port COMx`).
3. **WiFi settings:** `SYSTEM/WIFI.TXT` (`ssid=`, `password=`) and the
   BCM4334's firmware and NVRAM files. Send them once over the UART:
   `uartboot.py --port COMx --wait 30 --system wifi.txt --system brcmfmac4334-sdio....bin --system brcmfmac4334-sdio....txt`.
   After a restart `uart_boot` joins the network and accepts images over HTTP
   too (`POST /boot`, `/save`).
4. **Format USERDATA** (once). USERDATA (p10) must hold ferrite's ext4.
   Installed apps, app data and settings live under `xxl/` on it, and
   `uart_boot` boots `ferrite/ferrite.bin` from it. On a new tablet it still
   holds Linux's root file system. xxl's firmware leaves that alone until
   asked, and meanwhile reads its WiFi settings from CACHE's `SYSTEM/`, as
   `uart_boot` does:
   1. Build xxl's firmware (`.\exynos4412.ps1`) and save it on CACHE as the
      one to boot: `httpboot.py --host <tablet> --wait 30 --save ferrite.bin`
      (`uart_boot` saves it as `FERRITE/FERRITE.BIN` and starts it).
   2. `curl http://<tablet>/api/storage` says what USERDATA holds.
   3. Ask the firmware to format it:
      `curl -X POST "http://<tablet>/api/storage/format?confirm=erase"`.
      Everything on USERDATA is lost. The firmware makes ferrite's ext4
      (label `ferrite`), mounts it and copies CACHE's `FERRITE/` (the
      firmware) and `SYSTEM/` (the WiFi settings) onto it. It takes a few
      seconds and answers with a report. `GET /api/storage` then shows
      `medium=USERDATA`. A USERDATA that already holds ferrite's file system
      is never formatted.
   4. Restart the tablet (`POST /api/restart`). From then on `uart_boot`
      reads USERDATA first, and boots the firmware from there.

### Phone (Galaxy S4, GT-I9500)

From [exynos-5410-rs](https://github.com/erhanacunal/exynos-5410-rs) (see
"The console", "Installing uart_boot", "Over WiFi"):

1. **Console:** UART2 at 1.8 V, either through a jig on micro-USB (619 kΩ
   between ID and ground) or on the AP JTAG connector's pads (pin 11 TX,
   pin 17 RX, pins 19-20 ground).
2. **Install `uart_boot`** (once). Make a backup of the stock BOOT partition
   first. Then run `.\make.ps1 img -App uart_boot` (or `tar` for Odin), enter
   download mode (volume down + home + power, then volume up) and run
   `heimdall flash --BOOT uart_boot.img`, or put `uart_boot.tar.md5` in
   Odin's AP slot. To go back to Android, flash the saved `BOOT.img` the same
   way.
3. **WiFi and firmware files:** in `../exynos-5410-rs/firmware/`, which is
   not in git: `sgx/` (the SGX microkernel), `audio/es325_fw.bin`, and
   `wifi/` with `bcmdhd_sta.bin` and `nvram_net.txt` (from the stock
   system) and `network.txt` (the network's name and passphrase on two
   lines). Build them into `uart_boot` too (its `firmware/wifi/`), so it
   joins the network. `.\exynos5410.ps1 build -Firmware` copies them into
   the ignored `bsp/exynos5410/firmware/` and builds them into the
   firmware. The image then holds the passphrase, so don't publish it.
4. **Format USERDATA** (once). The firmware only mounts a USERDATA labelled
   `exynos5410`. On a new phone it holds Android's data, which the firmware
   leaves alone until asked. Meanwhile the image's own WiFi and ES325 files
   stand in for `system/`, so the WiFi comes up:
   1. Save the firmware for `uart_boot` to boot:
      `httpboot.py --host <phone> --wait 30 --save ferrite.bin`.
   2. `curl http://<phone>/api/storage` says what USERDATA holds.
   3. `curl -X POST "http://<phone>/api/storage/format?confirm=erase"`,
      then press **volume up on the phone** within 30 s (it buzzes when it
      asks). This is the HAL's rule: nothing is erased without a key pressed
      on the phone. Everything on USERDATA is lost. The firmware makes the
      ext4, mounts it and writes the image's WiFi and ES325 files into
      `system/`. A USERDATA that isn't where this phone has it (another
      partition table) is never written, and neither is one that is already
      ours.
   4. Restart the phone. `fr firmware` (below) then saves the firmware on
      USERDATA, where `uart_boot` looks first.

### Installing and updating the firmware

Each board's PowerShell script builds the firmware (`ferrite.bin`) and sends
it to `uart_boot` to run from RAM. `fr firmware` saves it as the firmware to
boot (it needs a firmware that is already running and on WiFi):

```powershell
# tablet
.\exynos4412.ps1                                          # build
.\exynos4412.ps1 http -BoardHost 192.168.88.120 -Wait 30  # run from RAM once
fr firmware bsp\exynos4412\target\armv7a-ferrite-eabihf\release\ferrite.bin --host 192.168.88.120

# phone
.\exynos5410.ps1 build
.\exynos5410.ps1 http -PhoneHost 192.168.88.160
fr firmware bsp\exynos5410\target\armv7a-ferrite-eabihf\release\ferrite.bin --host 192.168.88.160
```

The previous firmware is kept as `ferrite/ferrite.old`. Holding volume down
at power-on keeps `uart_boot` waiting, so a broken firmware can always be
replaced.

The firmware needs: the pinned nightly (with `rust-src`, for build-std),
`cargo-binutils` (`rust-objcopy`), `arm-none-eabi-gcc` on PATH (for
FreeType), Python 3 with pyserial (the HAL's `tools/`), and the submodules
(`git submodule update --init`).

### Running apps on a device

Once the firmware is running on WiFi, apps are installed and run from the PC
in seconds. `fr` installs the framework too when it has changed:

```sh
fr run examples/freecell --host 192.168.88.120   # install, run, print its output
fr ps --host 192.168.88.120                      # the processes
fr front 3 --anim scale --host 192.168.88.120    # bring an app's window to the front
fr stop 3 --host 192.168.88.120
```

`FERRITE_HOST` can be set instead of `--host`. The firmware's HTTP API also
serves `GET /api/screen` (a screenshot), `GET /api/log` and `/api/status`.

## Example apps

`examples/` has more than thirty programs. The system's own apps are among
them: `statusbar`, `launcher` and `settings`. A few others:

| Example | What it shows |
|---|---|
| `hello` | classes, loops, the GC (console output) |
| `freecell` | a whole game: drawing, dragging, animation |
| `http` | `Http.Get` over HTTPS, a `TextField`, a `ScrollView` |
| `list` | `RecyclerView`: an adapter, recycling, animated changes |
| `gallery` | PNG and JPEG from the package's `res/` |
| `service` / `client` | Binder between two processes |
| `plasma` | native libraries in Rust and C, called from the VM and calling back into it |
| `widgets`, `dialogs`, `gestures`, `animation`, `sounds` | the framework, piece by piece |

A package is a directory with a `package.toml` and its `.fr` files:

```toml
id = "com.example.http"
version = 1
label = "HTTP"
permissions = ["internet"]
```

A minimal program has no global state. The runtime creates `Program` and
calls its instance method `Main()`:

```csharp
namespace Hello;

class Program {
    void Main() {
        Debug.Print(Fib(20));   // 6765
    }

    static int Fib(int n) {
        return n < 2 ? n : Fib(n - 1) + Fib(n - 2);
    }
}
```

A screen built from views (from `examples/http`, shortened). Events come back
on the looper:

```csharp
namespace HttpDemo;

using Ferrite;

class Program {
    Window window;
    TextField url;
    TextView body;

    void Fetch() {
        Http.Get(url.Text.Trim(),
            r => { body.Text = r.Status + "\n" + r.Text; },
            error => { body.Text = error; });
    }

    void Main() {
        url = new TextField("https://example.com/", onSubmit: t => Fetch());
        body = new TextView("", size: 20, color: 0xffe0e0e0);
        window = new Window(new Container(
            color: 0xff11171a,
            padding: 24,
            child: new Column(
                crossAxis: CrossAxis.Stretch,
                spacing: 16,
                children: new View[] {
                    new Ferrite.Row(spacing: 16, children: new View[] {
                        new Expanded(url),
                        new Button("Fetch", v => Fetch())
                    }),
                    new Expanded(new ScrollView(body))
                })));
        Fetch();
    }
}
```

```sh
fr run examples/http                          # on the PC
fr run examples/http --host 192.168.88.160    # on the phone
```

## Repository layout

| Path | Contents |
|---|---|
| `crates/format` | module format and opcodes, shared by the compiler and the VM |
| `crates/cc` | the compiler and the `fr` command, the simulator, golden tests |
| `crates/vm` | loader and verifier, interpreter, GC, intrinsics, Binder |
| `crates/gfx` | display lists, tessellation, the software player, the wire format |
| `crates/text`, `image`, `audio`, `net` | FreeType, PNG / JPEG, sound mixing, HTTP / TLS |
| `crates/wm` | the window manager |
| `crates/abi` | the system calls between user mode and the kernel, ELF, native libraries |
| `user/` | user-mode programs: the runtime (`rt`, Android's `app_process`), `sys`, the NDK |
| `lib/` | the framework (`Ferrite.*`), in the language |
| `bsp/` | firmware: `common`, `exynos4412` (tablet), `exynos5410` (phone) |
| `vendor/` | the two HALs and FreeType (submodules) |
| `examples/` | apps |

`CLAUDE.md` has a more detailed map.

## License

MIT, see [LICENSE](LICENSE). FreeType is used under the FreeType License
(FTL). Roboto is under OFL 1.1. The HALs' GPL crates (`jpeg`, `mfc`) are
never linked into the firmware.

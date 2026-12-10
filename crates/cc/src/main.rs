//! `fr`: the compiler's command line.
//!
//! ```text
//! fr lib   [-o framework.frx]                       compile the framework (lib/)
//! fr build <package> [-o out.frx] [-L DIR]...       compile an app or a library
//! fr run   <package> | <app.frx> [-L DIR]...        build if needed, load, run Main()
//! fr dis   <package> | <module.frx> [-L DIR]...     disassemble (`fr dis --framework`)
//! fr install <package> --host H [-L DIR] [--ask]    upload it and what it requires to a board
//! fr run   <package> --host H [-L DIR] [--ask]      install, run on the board, print its output
//! fr stop [<pid>] --host H | fr ps --host H | fr boot [<id>] --host H | fr packages --host H
//! fr send <text> [--pid N] [--what N] [--arg N] --host H    a message to a process's looper
//! fr front <pid> [--anim slide|fade|scale|none] --host H   that app's window in front
//! fr recents --host H                               the recent apps (again: back)
//! fr firmware [ferrite.bin] --host H                save a firmware for uart_boot to boot
//! fr sim [<package>...] [--screen shot.bmp]         the board on the host, in a window
//! ```
//!
//! `--host` (or `FERRITE_HOST`) is a board running the firmware with WiFi
//! (`name` or `address[:port]`; see `board.rs`). `install` and `run --host`
//! print the permissions an app asks for, each with its reason, and allow
//! them (you are its user); with `--ask` they are left to the board, whose
//! launcher asks at the app's first start.
//!
//! A package is a directory (or its `package.toml`): the manifest and every
//! `.fr` below it (docs/language.md "Packages"). Loose `.fr` files also work:
//! an app `app.<first file's stem>` version 1 (`--package ID` renames it).
//! Required libraries other than the framework are compiled modules found as
//! `<id>.frx` in the `-L` directories. `run --prof` prints the opcode
//! profile (counts and time per opcode). `--lib DIR` sets the framework's
//! package directory (default: `lib/`). A local `run` passes each line of
//! stdin to the app's `MessageHandler` (`Looper.SetHandler`) as a message
//! (what 0, arg 0, the line); an app waiting only for messages ends at the
//! end of stdin. `run --screen shot.bmp` writes the last frame it showed
//! (`Ferrite.Screen`, 1280x800) as an image. The apps' own files
//! (`Ferrite.Files`) are kept in memory for the run, or with `--data DIR`
//! (`run`, `sim`) in `DIR/<app id>/`.
//!
//! `fr sim` runs the board's system on the host (`ferrite_cc::sim`): the
//! status bar, the launcher, Settings and the example apps (views,
//! animation) plus the packages given, in a window: the mouse is a finger,
//! keys to the app in front, F1 the home screen, F2 the recent apps, F3
//! back (a phone's key), the
//! window's close button ends it (`--screen`: the last
//! screen into an image).

mod board;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ferrite_cc::package::{FRAMEWORK, Libraries, build_package, compile_files, requires_ids};
use ferrite_cc::{Options, dis, sim};
use ferrite_format::{Module, module::NONE};
use ferrite_vm::{Fault, Heap, Host, Limits, Native, Natives, Program, Slice, Vm};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

struct Args {
    cmd: String,
    inputs: Vec<PathBuf>,
    out: Option<PathBuf>,
    lib: PathBuf,
    lib_dirs: Vec<PathBuf>,
    package: Option<String>,
    framework: bool,
    prof: bool,
    /// `install` / `run --host`: the permissions left to the board to ask
    ask: bool,
    host: Option<String>,
    /// `send`'s `--pid`, `--what`, `--arg` as `key=value`
    msg: Vec<String>,
    /// `run --screen`: where the last frame goes
    screen: Option<PathBuf>,
    /// `front --anim`: how the app comes
    anim: Option<String>,
    /// `run` / `sim --data`: where the apps' files are kept (else in
    /// memory, for the run)
    data: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let Some(cmd) = args.first() else {
        return Err(
            "usage: fr lib|build|run|dis <package dir | files.fr | module.frx> \
                    [-o out.frx] [-L DIR]... [--package ID] [--lib DIR]"
                .into(),
        );
    };
    let mut a = Args {
        cmd: cmd.clone(),
        inputs: vec![],
        out: None,
        lib: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib"),
        lib_dirs: vec![],
        package: None,
        framework: false,
        prof: false,
        ask: false,
        host: std::env::var("FERRITE_HOST").ok().filter(|h| !h.is_empty()),
        msg: vec![],
        screen: None,
        anim: None,
        data: None,
    };
    let mut it = args[1..].iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-o" => a.out = Some(it.next().ok_or("-o needs a file")?.into()),
            "-L" => a
                .lib_dirs
                .push(it.next().ok_or("-L needs a directory")?.into()),
            "--lib" => a.lib = it.next().ok_or("--lib needs a directory")?.into(),
            "--package" => a.package = Some(it.next().ok_or("--package needs an id")?.clone()),
            "--framework" => a.framework = true,
            "--prof" => a.prof = true,
            "--ask" => a.ask = true,
            "--screen" => a.screen = Some(it.next().ok_or("--screen needs a file")?.into()),
            "--data" => a.data = Some(it.next().ok_or("--data needs a directory")?.into()),
            "--host" => a.host = Some(it.next().ok_or("--host needs a board")?.clone()),
            "--anim" => a.anim = Some(it.next().ok_or("--anim needs slide, fade, scale or none")?.clone()),
            "--pid" | "--what" | "--arg" => {
                let v = it.next().and_then(|v| v.parse::<i32>().ok());
                let v = v.ok_or(format!("{x} needs a number"))?;
                a.msg.push(format!("{}={v}", &x[2..]));
            }
            _ => a.inputs.push(PathBuf::from(x)),
        }
    }
    Ok(a)
}

fn run(args: &[String]) -> Result<(), String> {
    let a = parse(args)?;
    let host = || {
        a.host
            .clone()
            .ok_or("give `--host BOARD` (or FERRITE_HOST)")
    };
    match a.cmd.as_str() {
        "stop" => {
            let path = match a.inputs.first() {
                Some(pid) => format!("/api/stop?pid={}", pid.display()),
                None => String::from("/api/stop"),
            };
            return board::simple(&host()?, "POST", &path);
        }
        "ps" => return board::ps(&host()?),
        "recents" => return board::simple(&host()?, "POST", "/api/recents"),
        "front" => {
            let pid = a.inputs.first().ok_or("fr front <pid> [--anim slide|fade|scale|none]")?;
            let mut path = format!("/api/front?pid={}", pid.display());
            if let Some(anim) = &a.anim {
                path += &format!("&anim={anim}");
            }
            return board::simple(&host()?, "POST", &path);
        }
        "send" => {
            let text: Vec<String> = a.inputs.iter().map(|p| p.display().to_string()).collect();
            let path = format!("/api/send?{}", a.msg.join("&"));
            return board::send(&host()?, &path, text.join(" ").as_bytes());
        }
        "packages" => return board::simple(&host()?, "GET", "/api/packages"),
        "firmware" => {
            let path = a.inputs.first().cloned().unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../bsp/exynos4412/target/armv7a-ferrite-eabihf/release/ferrite.bin")
            });
            let bin = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            // what exynos4412.ps1 wrote into it (bsp/exynos4412/src/version.rs)
            let marker = b"FERRITE-VERSION:";
            if let Some(at) = bin.windows(marker.len()).position(|w| w == marker) {
                let v = bin.get(at + marker.len()..at + marker.len() + 24).unwrap_or(&[]);
                let v = String::from_utf8_lossy(v);
                println!("version {}", if v.trim().is_empty() { "dev" } else { v.trim() });
            }
            return board::firmware(&host()?, &bin);
        }
        "boot" => {
            let id = a
                .inputs
                .first()
                .map_or(String::new(), |p| p.display().to_string());
            return board::simple(&host()?, "POST", &format!("/api/boot?app={id}"));
        }
        _ => {}
    }
    let (framework, man) = build_package(&a.lib, None)?;
    if man.id != FRAMEWORK {
        return Err(format!(
            "{}: the framework's id is `{FRAMEWORK}`",
            a.lib.display()
        ));
    }
    let libs = Libraries {
        framework,
        dirs: &a.lib_dirs,
    };
    match a.cmd.as_str() {
        "lib" => {
            let out = a.out.unwrap_or_else(|| PathBuf::from("framework.frx"));
            write(&out, &libs.framework)
        }
        "build" => {
            let (m, out) = module(&a, &libs)?;
            let out = a.out.clone().or(out).ok_or("give `-o out.frx`")?;
            write(&out, &m)
        }
        "dis" => {
            let m = if a.framework {
                libs.framework.clone()
            } else {
                module(&a, &libs)?.0
            };
            print!("{}", dis::module(&m));
            Ok(())
        }
        "install" => {
            let m = module(&a, &libs)?.0;
            let mut mods = libs.closure(&requires_ids(&m))?;
            mods.push(m);
            board::install(&host()?, &mods, !a.ask)
        }
        "run" if a.host.is_some() => {
            let m = module(&a, &libs)?.0;
            if m.entry == NONE {
                return Err(format!("`{}` is a library: nothing to run", m.str(m.name)));
            }
            let id = m.str(m.name).to_string();
            let mut mods = libs.closure(&requires_ids(&m))?;
            mods.push(m);
            let h = host()?;
            board::install(&h, &mods, !a.ask)?;
            board::run(&h, &id)
        }
        "sim" => sim(&a),
        "run" => {
            let app = module(&a, &libs)?.0;
            if app.entry == NONE {
                return Err(format!(
                    "`{}` is a library: nothing to run",
                    app.str(app.name)
                ));
            }
            let mut host = Console;
            let mut prog = Program::new();
            let deps = libs.closure(&requires_ids(&app))?;
            ferrite_cc::package::no_natives(&deps)?;
            ferrite_cc::package::no_natives(std::slice::from_ref(&app))?;
            for m in deps {
                let id = m.str(m.name).to_string();
                prog.load(m, &mut host)
                    .map_err(|e| format!("load {id}: {e:?}"))?;
            }
            prog.load(app, &mut host)
                .map_err(|e| format!("load: {e:?}"))?;
            let mut vm = Vm::new(prog, Limits::default());
            vm.files = Some(&ferrite_cc::files::HOST_FILES);
            vm.system = Some(&ferrite_cc::net::NET_ONLY);
            if let Some(d) = &a.data {
                ferrite_cc::files::use_dir(d.clone());
            }
            if a.prof {
                vm.prof.clock = Some(nanos);
            }
            let r = run_real_time(&mut vm, &mut host);
            if a.prof {
                print_profile(&vm);
            }
            if let Some(path) = &a.screen {
                match vm.take_frame() {
                    Some(f) => write_bmp(path, &f, vm.screen)?,
                    None => eprintln!("no frame shown: {} not written", path.display()),
                }
            }
            let st = vm.heap.stats();
            eprintln!(
                "[{} steps, {} objects live, {} collections]",
                vm.steps, st.live_objects, st.collections
            );
            r.map_err(|f| {
                let trace = vm.fault_trace(f);
                match trace.is_empty() {
                    true => vm.fault_text(f),
                    false => format!("{}\n{trace}", vm.fault_text(f)),
                }
            })
        }
        c => Err(format!("unknown command `{c}`")),
    }
}

fn write(out: &Path, m: &Module) -> Result<(), String> {
    std::fs::write(out, m.write()).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{}: {} v{}, {} classes, {} methods",
        out.display(),
        m.str(m.name),
        m.package_version,
        m.classes.len(),
        m.methods.len()
    );
    Ok(())
}

/// The module the inputs name (a compiled `.frx`, a package, loose files)
/// and its default output path.
fn module(a: &Args, libs: &Libraries) -> Result<(Module, Option<PathBuf>), String> {
    let Some(first) = a.inputs.first() else {
        return Err("no input files".into());
    };
    if a.inputs.len() == 1 && first.extension().is_some_and(|e| e == "frx") {
        let b = std::fs::read(first).map_err(|e| format!("{}: {e}", first.display()))?;
        let m = Module::read(&b).map_err(|e| format!("{}: {e:?}", first.display()))?;
        return Ok((m, None));
    }
    if a.inputs.len() == 1 && (first.is_dir() || first.ends_with("package.toml")) {
        let dir = if first.is_dir() {
            first.clone()
        } else {
            first.parent().map_or(PathBuf::from("."), Path::to_path_buf)
        };
        let (m, man) = build_package(&dir, Some(libs))?;
        return Ok((m, Some(dir.join(format!("{}.frx", man.id)))));
    }
    // loose files: an app against the framework
    let stem = first
        .file_stem()
        .map_or("app".into(), |s| s.to_string_lossy().to_lowercase());
    let package = a.package.clone().unwrap_or_else(|| format!("app.{stem}"));
    let opts = Options::new(&package, 1, a.cmd != "dis");
    let m = compile_files(&a.inputs, std::slice::from_ref(&libs.framework), &opts)?;
    Ok((m, Some(first.with_extension("frx"))))
}

/// Frame `f` played on a `size` screen, as a 32-bit BMP.
fn write_bmp(path: &Path, f: &ferrite_gfx::List, size: (u32, u32)) -> Result<(), String> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut px = vec![0u32; w * h];
    let mut s = ferrite_gfx::Surface::new(&mut px, w, h, w).ok_or("bad screen size")?;
    f.play(&mut s);
    std::fs::write(path, sim::bmp(&px, w, h)).map_err(|e| format!("{}: {e}", path.display()))
}

/// `fr sim`: the board's system on the host in a window, by the real
/// clock.
fn sim(a: &Args) -> Result<(), String> {
    use ferrite_wm::keys;
    use minifb::{Key, KeyRepeat, MouseButton, MouseMode, Window, WindowOptions};
    use sim::{HEIGHT, WIDTH};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut dirs: Vec<PathBuf> = ["statusbar", "launcher", "settings", "files", "views", "animation"]
        .iter()
        .map(|d| root.join(d))
        .collect();
    dirs.extend(a.inputs.iter().cloned());
    let mut s = sim::Sim::new(Box::new(sim::Dirs::new(&a.lib, &dirs)?));
    if let Some(d) = &a.data {
        ferrite_cc::files::use_dir(d.clone());
    }
    s.echo = true;
    s.boot(&[])?;
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let mut win = Window::new("ferrite sim", w, h, WindowOptions::default()).map_err(|e| e.to_string())?;
    win.set_target_fps(60);
    let t0 = std::time::Instant::now();
    let mut down = false;
    let mut last = (0, 0);
    // the characters typed (the window's input callback)
    let typed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
    win.set_input_callback(Box::new(Typed(typed.clone())));
    while win.is_open() {
        // the mouse as a finger
        let at = win.get_mouse_pos(MouseMode::Clamp).map(|(x, y)| (x as i32, y as i32));
        let pressed = win.get_mouse_down(MouseButton::Left);
        if let Some((x, y)) = at {
            match (down, pressed) {
                (false, true) => s.touch(-2, x, y),
                (true, true) if (x, y) != last => s.touch(-3, x, y),
                (true, false) => s.touch(-4, x, y),
                _ => {}
            }
            last = (x, y);
        }
        down = pressed;
        // keys to the app in front: characters as typed, the others
        // with their modifiers; F1 home, F2 the recent apps, F3 back, F4
        // the power key held (the power menu)
        let held = |a: Key, b: Key| win.is_key_down(a) || win.is_key_down(b);
        let mods = if held(Key::LeftShift, Key::RightShift) { keys::SHIFT } else { 0 }
            | if held(Key::LeftCtrl, Key::RightCtrl) { keys::CTRL } else { 0 }
            | if held(Key::LeftAlt, Key::RightAlt) { keys::ALT } else { 0 };
        for k in win.get_keys_pressed(KeyRepeat::Yes) {
            let key = match k {
                Key::F1 => {
                    s.home();
                    continue;
                }
                Key::F2 => {
                    s.recents();
                    continue;
                }
                Key::F3 => {
                    s.back();
                    continue;
                }
                Key::F4 => {
                    s.power_menu();
                    continue;
                }
                Key::Left => keys::LEFT,
                Key::Right => keys::RIGHT,
                Key::Up => keys::UP,
                Key::Down => keys::DOWN,
                Key::Home => keys::HOME,
                Key::End => keys::END,
                Key::PageUp => keys::PAGE_UP,
                Key::PageDown => keys::PAGE_DOWN,
                Key::Delete => keys::DELETE,
                Key::Backspace => keys::BACKSPACE,
                Key::Enter | Key::NumPadEnter => keys::ENTER,
                Key::Tab => keys::TAB,
                Key::Escape => keys::ESCAPE,
                // Ctrl+letter (the callback gets no character for it)
                k if mods & keys::CTRL != 0 && (k as u32) >= Key::A as u32 && (k as u32) <= Key::Z as u32 => {
                    ('a' as u32 + (k as u32 - Key::A as u32)) as i32
                }
                _ => continue,
            };
            s.send(None, -1, key | mods, None);
        }
        for c in typed.lock().unwrap().drain(..) {
            if c >= 32 && c != 127 && mods & keys::CTRL == 0 {
                s.send(None, -1, c as i32, None);
            }
        }
        // the sim's clock follows the real one (at most 100 ms a turn)
        let now = t0.elapsed().as_micros() as u64;
        s.run_for(now.saturating_sub(s.now).min(100_000));
        win.update_with_buffer(s.screen(), w, h).map_err(|e| e.to_string())?;
    }
    if let Some(path) = &a.screen {
        std::fs::write(path, sim::bmp(s.screen(), w, h)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// `fr sim`'s window's characters typed, for its loop.
struct Typed(std::sync::Arc<std::sync::Mutex<Vec<u32>>>);

impl minifb::InputCallback for Typed {
    fn add_char(&mut self, c: u32) {
        self.0.lock().unwrap().push(c);
    }
}

/// A nanosecond clock for the profile (wraps).
fn nanos() -> u32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u32
}

/// What `run_real_time` waits for.
enum Event {
    /// a line of stdin
    Line(String),
    /// stdin's end
    Eof,
    /// an HTTP request's outcome (`ferrite_cc::net`)
    Net,
}

/// `start`, then `resume` with the real clock: a looper's wait sleeps, or
/// takes a line of stdin as a message, or an HTTP request's outcome.
fn run_real_time(vm: &mut Vm, host: &mut Console) -> Result<(), ferrite_vm::FaultAt> {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};
    /// When the run began: `vm.now` and `vm.time_us` count from it.
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let t0 = *T0.get_or_init(Instant::now);
    vm.time_us = Some(|| T0.get().map_or(0, |t| t.elapsed().as_micros() as u64));
    let (tx, rx) = channel();
    let net = std::sync::Mutex::new(tx.clone());
    ferrite_cc::net::on_done(Box::new(move || {
        let _ = net.lock().unwrap().send(Event::Net);
    }));
    let mut stdin = Some(tx);
    // stdin's end: only the posted messages and the requests are left
    let mut eof = false;
    vm.start()?;
    loop {
        vm.now = t0.elapsed().as_micros() as u64;
        for d in ferrite_cc::net::take(Some(vm.pid)) {
            vm.http_done(d.id, d.outcome);
        }
        let wait = match vm.resume(host, 1 << 24)? {
            Slice::Yield => None,
            Slice::Wait(t) => Some(t),
            Slice::Done => return Ok(()),
        };
        if let Some(tx) = stdin.take() {
            stdin_lines(tx);
        }
        let got = match wait {
            None => rx.try_recv().ok(),
            Some(u64::MAX) if eof && !vm.http_waiting() => return Ok(()),
            // a sender is ours: it never disconnects
            Some(u64::MAX) => rx.recv().ok(),
            Some(t) => rx.recv_timeout(Duration::from_micros(t.saturating_sub(vm.now))).ok(),
        };
        match got {
            Some(Event::Line(line)) => {
                vm.now = t0.elapsed().as_micros() as u64;
                vm.deliver(0, 0, Some(&line));
            }
            Some(Event::Eof) => eof = true,
            Some(Event::Net) | None => {}
        }
    }
}

/// Stdin's lines to `tx`, from a thread, then its end.
fn stdin_lines(tx: std::sync::mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(Event::Line(line)).is_err() {
                return;
            }
        }
        let _ = tx.send(Event::Eof);
    });
}

fn micros() -> u32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u32
}

/// The opcodes by time: count, share of instructions, time, ns each.
fn print_profile(vm: &Vm) {
    let top = vm.prof.top();
    let (n, t): (u64, u64) = top.iter().fold((0, 0), |(n, t), x| (n + x.1, t + x.2));
    eprintln!(
        "{:<10} {:>12} {:>6} {:>10} {:>6} {:>8}",
        "opcode", "count", "%", "ms", "%", "ns each"
    );
    for (o, c, ns) in top {
        let name = ferrite_format::op::info(o).map_or("?", |(_, n)| n);
        eprintln!(
            "{name:<10} {c:>12} {:>5.1}% {:>10.2} {:>5.1}% {:>8.1}",
            c as f64 * 100.0 / n.max(1) as f64,
            ns as f64 / 1e6,
            ns as f64 * 100.0 / t.max(1) as f64,
            ns as f64 / c as f64
        );
    }
}

/// Natives of the host runner: `Ferrite.Debug.Print(int)`, `Log(string)`,
/// open to every app.
struct Console;

const PRINT: u32 = 1;
const LOG: u32 = 2;
const MICROS: u32 = 3;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(MICROS)),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => {
                println!("{}", args[0] as i32);
                Ok(0)
            }
            LOG => {
                let text = if args[0] == 0 {
                    Some(String::new())
                } else {
                    ferrite_vm::read_str(heap, args[0])
                };
                println!("{}", text.ok_or(Fault::BadAccess)?);
                Ok(0)
            }
            MICROS => Ok(micros()),
            _ => Err(Fault::Native(id)),
        }
    }
}

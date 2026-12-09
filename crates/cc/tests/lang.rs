//! Language tests: compile a program, run it on the VM, check what it
//! printed (`Debug.Print`), the fault it raised, or the compile error.

use ferrite_cc::{Options, Source, compile, compile_all};
use ferrite_format::Module;
use ferrite_format::op;
use ferrite_format::permissions;
use ferrite_vm::{
    Base, Bases, Fault, FaultAt, Heap, Host, Limits, LoadError, Native, Natives, PackageInfo, Program, Slice, Vm,
};

/// The framework the tests compile against: the real one (`lib/`), plus a
/// native that needs a permission.
const TEST_LIB: &str = "namespace Ferrite;
    public class Net {
        public static extern int Ping();
    }";

fn framework_sources() -> Vec<(String, String)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../lib");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "fr"))
        .collect();
    files.sort();
    let mut out: Vec<(String, String)> = files
        .iter()
        .map(|p| (p.display().to_string(), std::fs::read_to_string(p).unwrap()))
        .collect();
    out.push(("test_lib.fr".into(), TEST_LIB.into()));
    out
}

#[derive(Default)]
struct Rec {
    out: Vec<i32>,
    log: Vec<String>,
}

impl Natives for Rec {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(1)),
            ("Ferrite.Debug", "Log") => Some(Native::open(2)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(4)),
            // a host's natives that run the VM again (`natives_call_the_vm`)
            ("Calls", "Apply") => Some(Native::open(10)),
            ("Calls", "Hold") => Some(Native::open(11)),
            ("Calls", "Inner") => Some(Native::open(12)),
            ("Calls", "Rethrow") => Some(Native::open(13)),
            ("Ferrite.Net", "Ping") => Some(Native {
                id: 3,
                permission: permissions::INTERNET,
            }),
            _ => None,
        }
    }
}

impl Host for Rec {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        if id == 3 {
            return Ok(77);
        }
        if id == 4 {
            return Ok(0);
        }
        if id == 2 {
            let text = if args[0] == 0 {
                "null".to_string()
            } else {
                ferrite_vm::read_str(heap, args[0]).unwrap()
            };
            self.log.push(text);
        } else {
            self.out.push(args[0] as i32);
        }
        Ok(0)
    }

    fn call_vm(&mut self, id: u32, args: &[u32], vm: &mut Vm) -> Result<u32, Fault> {
        let method = |vm: &Vm, class: &str, name: &str| {
            let p = vm.prog();
            p.class(class).and_then(|c| p.find_method(c, name)).unwrap()
        };
        match id {
            // Apply(Shape s, int v): s.Scale(v), its receiver's class's
            10 => {
                let m = method(vm, "Shape", "Scale");
                let k = vm.heap.class_of(args[0]).ok_or(Fault::NullReference)?;
                let t = vm.prog().implementation(k, m).ok_or(Fault::BadAccess)?;
                vm.invoke(self, t, &[args[0], args[1]]).map_err(|f| f.fault)
            }
            // Hold(Program p, int n): a string made and kept while p.Churn(n) collects
            11 => {
                let s = ferrite_vm::hosted::new_string(&mut vm.heap, "held").ok_or(Fault::OutOfMemory)?;
                vm.keep(s);
                let m = method(vm, "Program", "Churn");
                vm.invoke(self, m, &[args[0], args[1]]).map_err(|f| f.fault)?;
                Ok(u32::from(ferrite_vm::hosted::text(&vm.heap, s) == Some("held")))
            }
            12 => Ok(5),
            // Rethrow(Program p): p.Fail()'s exception goes on
            13 => {
                let m = method(vm, "Program", "Fail");
                vm.invoke(self, m, &[args[0]]).map_err(|f| f.fault)
            }
            _ => self.call(id, args, &mut vm.heap),
        }
    }
}

/// Compile a library from `src` (on top of `libs`).
fn build_lib(src: &str, libs: &[Module], package: &str) -> Module {
    let opts = Options::new(package, 1, false);
    compile(
        &[Source {
            name: "lib.fr",
            text: src,
        }],
        libs,
        &opts,
    )
    .unwrap_or_else(|d| panic!("lib: {d}"))
}

fn build_app(src: &str, libs: &[Module]) -> Result<Module, String> {
    build_files(&[src], libs)
}

/// An app of several files (one namespace per file).
fn build_files(srcs: &[&str], libs: &[Module]) -> Result<Module, String> {
    let opts = Options::new("test.app", 1, true);
    let sources: Vec<Source> = srcs
        .iter()
        .map(|t| Source {
            name: "test.fr",
            text: t,
        })
        .collect();
    compile(&sources, libs, &opts).map_err(|d| d.msg)
}

fn framework() -> Module {
    let files = framework_sources();
    let sources: Vec<Source> = files
        .iter()
        .map(|(name, text)| Source { name, text })
        .collect();
    compile(&sources, &[], &Options::new("ferrite.framework", 1, false))
        .unwrap_or_else(|d| panic!("framework: {}", d.render(&[])))
}

fn build(src: &str) -> Result<Module, String> {
    build_app(src, &[framework()])
}

/// Run a several-file app against the framework.
fn run_files(srcs: &[&str]) -> Vec<i32> {
    let fw = framework();
    let app = build_files(srcs, std::slice::from_ref(&fw))
        .unwrap_or_else(|e| panic!("compile error: {e}"));
    let (host, r, _) = run_both(vec![fw, app], Limits::default());
    r.unwrap();
    host.out
}

/// Load `modules` in order (each through the file format, as the board
/// will read them).
fn load(modules: Vec<Module>) -> Result<Program, LoadError> {
    let mut prog = Program::new();
    for m in modules {
        let m = Module::read(&m.write()).unwrap();
        prog.load(m, &mut Rec::default())?;
    }
    Ok(prog)
}

/// Executable memory on ARM Linux (the tests under `qemu-arm`): pages mapped, written,
/// made runnable.
#[cfg(all(target_arch = "arm", feature = "aot"))]
mod code_mem {
    use core::ffi::c_void;
    unsafe extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i32) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn __clear_cache(start: *mut c_void, end: *mut c_void);
    }
    const READ: i32 = 1;
    const WRITE: i32 = 2;
    const EXEC: i32 = 4;
    const PRIVATE: i32 = 2;
    const ANONYMOUS: i32 = 0x20;

    pub struct Mem;

    impl ferrite_vm::aot::CodeMem for Mem {
        fn place(&self, code: &[u8]) -> Option<*const u8> {
            let len = code.len().div_ceil(4096) * 4096;
            // SAFETY: fresh pages, this one's until made runnable
            unsafe {
                let p = mmap(core::ptr::null_mut(), len, READ | WRITE, PRIVATE | ANONYMOUS, -1, 0);
                if p as isize == -1 {
                    return None;
                }
                core::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
                if mprotect(p, len, READ | EXEC) != 0 {
                    return None;
                }
                __clear_cache(p, (p as *mut u8).add(len) as *mut c_void);
                Some(p as *const u8)
            }
        }
    }
}

/// Run `modules` both ways: threaded dispatch and every instruction in
/// `Vm::step` (the reference) must agree on the output, the fault and where,
/// the instruction count and the heap. The threaded run is returned.
/// The host's threads for the VM's slow work (`Vm::offload`), as a test
/// has them: a job run at once, the thread that asked waiting all the same
/// (what it changes is only the order the threads take turns in).
struct AtOnce;

/// The jobs `AtOnce` has run.
static JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl ferrite_vm::Offload for AtOnce {
    fn start(&self, job: ferrite_vm::offload::Job) -> Result<(), ferrite_vm::offload::Job> {
        JOBS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        job();
        Ok(())
    }
}

static AT_ONCE: AtOnce = AtOnce;

fn run_both(modules: Vec<Module>, limits: Limits) -> (Rec, Result<(), FaultAt>, Vm) {
    let bytes: Vec<Vec<u8>> = modules.iter().map(|m| m.write()).collect();
    // `slice`: run in `resume`s of that many instructions
    // the libraries as a shared base (as the board's processes have the
    // framework), the app on it; the base through its image, as the board
    // reads it at boot
    let (libs, app) = bytes.split_at(bytes.len() - 1);
    let base = {
        let mut prog = Program::new();
        for b in libs {
            prog.load(Module::read(b).unwrap(), &mut Rec::default())
                .unwrap();
        }
        let image = Base::new(prog).write(7, "test");
        let base = Base::read(&image, 7, "test", &mut Rec::default()).expect("the base's image");
        assert!(base.write(7, "test") == image, "the image read back");
        base
    };
    // `compiled`: the methods `Vm::compile` takes run as ARM code (on ARM, feature `aot`);
    // 2: not counting instructions, as a preempted build's (no budget); 3: for a CPU without
    // `sdiv` (the tablet's A9: a division the helper's)
    let go_with = |base: Option<&std::sync::Arc<Base>>, threaded: bool, slice: Option<u64>, compiled: u8| {
        let (mut prog, mods) = match base {
            Some(b) => (Program::on(b), app),
            None => (Program::new(), &bytes[..]),
        };
        for b in mods {
            prog.load(Module::read(b).unwrap(), &mut Rec::default())
                .unwrap();
        }
        let mut vm = Vm::new(prog, limits);
        vm.threaded = threaded;
        vm.offload = Some(&AT_ONCE);
        #[cfg(all(target_arch = "arm", feature = "aot"))]
        if compiled > 0 {
            vm.compile(&code_mem::Mem, compiled != 3);
            if compiled == 2 {
                vm.uncounted();
            }
        }
        #[cfg(not(all(target_arch = "arm", feature = "aot")))]
        let _ = compiled;
        let mut host = Rec::default();
        let r = match slice {
            None => vm.run_main(&mut host),
            Some(n) => (|| {
                vm.start()?;
                loop {
                    match vm.resume(&mut host, n)? {
                        Slice::Yield => {}
                        Slice::Wait(u64::MAX) | Slice::Done => return Ok(()),
                        Slice::Wait(t) => vm.now = t,
                    }
                }
            })(),
        };
        (host, r, vm)
    };
    let go_on = |base: Option<&std::sync::Arc<Base>>, threaded: bool, slice: Option<u64>| {
        go_with(base, threaded, slice, 0)
    };
    let go = |threaded: bool, slice: Option<u64>| go_on(None, threaded, slice);
    let (h0, r0, v0) = go(false, None);
    let (h1, r1, v1) = go(true, None);
    let (h2, r2, v2) = go(true, Some(37));
    let (h3, r3, v3) = go(false, Some(37));
    let (h4, r4, v4) = go_on(Some(&base), true, None);
    let (h5, r5, v5) = go_with(None, true, None, 1);
    let (h6, r6, v6) = go_with(None, true, Some(37), 1);
    if cfg!(all(target_arch = "arm", feature = "aot")) {
        let (h7, r7, _) = go_with(None, true, None, 2);
        assert_eq!((&h0.out, &h0.log), (&h7.out, &h7.log), "output, uncounted");
        assert_eq!(&r0, &r7, "fault, uncounted");
        let (h8, r8, v8) = go_with(None, true, None, 3);
        assert_eq!((&h0.out, &h0.log), (&h8.out, &h8.log), "output, no sdiv");
        assert_eq!(&r0, &r8, "fault, no sdiv");
        assert_eq!(v0.steps, v8.steps, "instructions, no sdiv");
    }
    for (h, r, v) in [
        (&h1, &r1, &v1),
        (&h2, &r2, &v2),
        (&h3, &r3, &v3),
        (&h4, &r4, &v4),
        (&h5, &r5, &v5),
        (&h6, &r6, &v6),
    ] {
        assert_eq!((&h0.out, &h0.log), (&h.out, &h.log), "output");
        assert_eq!(&r0, r, "fault");
        assert_eq!(v0.steps, v.steps, "instructions");
        assert_eq!(v0.heap.stats(), v.heap.stats(), "heap");
        assert_eq!(v0.now, v.now, "time");
    }
    let r1 = r1.map_err(|f| FaultAt {
        fault: plain(&v1, f.fault),
        ..f
    });
    (h1, r1, v1)
}

/// A fault of the VM's that it threw as the framework's exception and no
/// one caught, back as that fault (`Ferrite.NullReferenceException`:
/// `NullReference`); anything else as it is.
fn plain(vm: &Vm, f: Fault) -> Fault {
    let Fault::Thrown(h) = f else {
        return f;
    };
    let name = vm
        .heap
        .class_of(h)
        .and_then(|c| vm.prog().classes.get(c as usize))
        .map(|c| c.name.as_str());
    match name {
        Some("Ferrite.NullReferenceException") => Fault::NullReference,
        Some("Ferrite.DivideByZeroException") => Fault::DivideByZero,
        Some("Ferrite.InvalidCastException") => Fault::InvalidCast,
        Some("Ferrite.IndexOutOfRangeException") => Fault::IndexOutOfRange,
        Some("Ferrite.OverflowException") => Fault::NegativeSize,
        Some("Ferrite.FormatException") => Fault::Format,
        _ => f,
    }
}

fn exec_with(libs: Vec<Module>, src: &str, limits: Limits) -> (Vec<i32>, Result<(), Fault>, Vm) {
    let app = build_app(src, &libs).unwrap_or_else(|e| panic!("compile error: {e}"));
    let mut modules = libs;
    modules.push(app);
    let (host, r, vm) = run_both(modules, limits);
    (host.out, r.map_err(|f| f.fault), vm)
}

fn exec(src: &str, limits: Limits) -> (Vec<i32>, Result<(), Fault>, Vm) {
    exec_with(vec![framework()], src, limits)
}

/// Run a program; it must not fault.
fn run(src: &str) -> Vec<i32> {
    let (out, r, _) = exec(src, Limits::default());
    r.unwrap();
    out
}

/// `Main`'s body inside a Program.
fn main(body: &str) -> Vec<i32> {
    run(&format!("class Program {{ void Main() {{ {body} }} }}"))
}

fn fault(src: &str, limits: Limits) -> Fault {
    exec(src, limits).1.unwrap_err()
}

fn error(src: &str) -> String {
    build(src).expect_err("expected a compile error")
}

#[test]
fn arithmetic_and_precedence() {
    assert_eq!(
        main("Debug.Print(1 + 2 * 3); Debug.Print((1 + 2) * 3); Debug.Print(7 / 2); Debug.Print(-7 % 3);
              Debug.Print(10 - 2 - 3); Debug.Print(1 << 4 | 1); Debug.Print(-16 >> 2); Debug.Print(-16 >>> 28);
              Debug.Print(6 & 3 ^ 1); Debug.Print(~0); Debug.Print(-(3));"),
        vec![7, 9, 3, -1, 5, 17, -4, 15, 3, -1, -3]
    );
}

#[test]
fn int_wraps_and_extremes() {
    assert_eq!(
        main(
            "int m = -2147483648; Debug.Print(m); Debug.Print(m - 1); Debug.Print(2147483647 + 1);
              Debug.Print(0xFFFFFFFF); Debug.Print(m / -1);"
        ),
        vec![i32::MIN, i32::MAX, i32::MIN, -1, i32::MIN]
    );
}

#[test]
fn comparisons_and_logic() {
    assert_eq!(
        main(
            "bool t = 3 < 4; bool f = 4 <= 3;
              if (t && !f) Debug.Print(1);
              if (f || t) Debug.Print(2);
              if (!(t && f)) Debug.Print(3);
              if (3 == 3 && 3 != 4 && 5 > 4 && 5 >= 5) Debug.Print(4);
              bool b = t == f; if (!b) Debug.Print(5);"
        ),
        vec![1, 2, 3, 4, 5]
    );
}

#[test]
fn short_circuit_skips_side_effects() {
    let out = run("class Program {
        int calls;
        bool Hit(bool r) { calls++; return r; }
        void Main() {
            if (Hit(false) && Hit(true)) Debug.Print(99);
            Debug.Print(calls);
            if (Hit(true) || Hit(true)) Debug.Print(1);
            Debug.Print(calls);
            bool v = Hit(false) || Hit(true) && Hit(false);
            if (!v) Debug.Print(2);
            Debug.Print(calls);
        }
    }");
    assert_eq!(out, vec![1, 1, 2, 2, 5]);
}

#[test]
fn loops_break_continue() {
    assert_eq!(
        main(
            "int s = 0;
              for (int i = 0; i < 10; i++) { if (i == 7) break; if (i % 2 == 0) continue; s += i; }
              Debug.Print(s);
              int n = 0; while (true) { n++; if (n >= 5) break; } Debug.Print(n);
              int c = 0;
              for (int i = 0; i < 3; i++) for (int j = 0; j < 4; j++) { if (j == 2) break; c++; }
              Debug.Print(c);
              int k = 10; for (;;) { k--; if (k == 3) break; } Debug.Print(k);"
        ),
        vec![9, 5, 6, 3]
    );
}

#[test]
fn ternary_and_compound_assign() {
    assert_eq!(
        main(
            "int a = 5; int b = a > 3 ? 10 : 20; Debug.Print(b);
              a += 2; a *= 3; a -= 1; a /= 4; a <<= 2; a |= 1; Debug.Print(a);
              int x = 1; int y = x++ + ++x; Debug.Print(x); Debug.Print(y);
              int z = 5; z--; --z; Debug.Print(z);
              int w = 1; int v = w + (w = 10); Debug.Print(v);"
        ),
        vec![10, 21, 3, 4, 3, 11]
    );
}

#[test]
fn var_inference_and_scopes() {
    assert_eq!(
        main(
            "var a = 3; var t = a == 3; if (t) { var a2 = a * 2; Debug.Print(a2); }
              { int q = 1; Debug.Print(q); } { int q = 2; Debug.Print(q); }"
        ),
        vec![6, 1, 2]
    );
}

#[test]
fn objects_fields_constructors() {
    let out = run("
        class Point {
            public int x; public int y = 7;
            public Point(int x0) { x = x0; }
            public int Sum() { return x + y; }
            public void Move(int d) { this.x += d; y++; }
        }
        class Program {
            Point p = new Point(3);
            int untouched;
            void Main() {
                Debug.Print(p.x); Debug.Print(p.y); Debug.Print(p.Sum());
                p.Move(10); Debug.Print(p.x); Debug.Print(p.y);
                p.x++; ++p.y; Debug.Print(p.x * 100 + p.y);
                Debug.Print(untouched);
                Point q = p; q.x = 0; Debug.Print(p.x);
                Debug.Print(new Point(4).Sum());
            }
        }");
    assert_eq!(out, vec![3, 7, 10, 13, 8, 1409, 0, 0, 11]);
}

#[test]
fn inheritance_fields_methods_and_base_constructor() {
    let out = run("
        class Animal {
            public int legs = 4; public int born;
            public Animal() { born = 1; }
            public int Legs() { return legs; }
        }
        class Bird : Animal {
            public int wings = 2;
            public Bird() { legs = 2; }
        }
        class Program {
            void Main() {
                Bird b = new Bird();
                Debug.Print(b.born); Debug.Print(b.Legs()); Debug.Print(b.wings);
                Animal a = b; Debug.Print(a.legs);
                Animal n = null; if (n == null && a != null && a == b) Debug.Print(1);
            }
        }");
    assert_eq!(out, vec![1, 2, 2, 2, 1]);
}

#[test]
fn a_virtual_call_site_meeting_several_classes() {
    // one `call.virt` in a loop seeing classes in turn, again and again, and a null
    let out = run("
        class Shape { public virtual int Area(int k) { return k; } }
        class Square : Shape { public int s = 3; public override int Area(int k) { return s * s + k; } }
        class Wide : Square { public override int Area(int k) { return 2 * s * s + k; } }
        class Program {
            void Main() {
                Shape[] all = new Shape[] { new Shape(), new Square(), new Square(), new Wide(), new Shape(), new Wide() };
                int sum = 0;
                for (int round = 0; round < 50; round++) {
                    for (int i = 0; i < all.Length; i++) { sum = sum + all[(i + round) % all.Length].Area(i); }
                }
                Debug.Print(sum);
                Shape none = null;
                try { all[2] = none; for (int i = 0; i < 3; i++) { sum = sum + all[i].Area(1); } }
                catch (NullReferenceException) { Debug.Print(sum); }
            }
        }");
    // each round: the k's 0..5 (15) and the areas 9 + 9 + 18 + 18 (54); then 1 and 10
    assert_eq!(out, vec![50 * 15 + 50 * 54, 50 * 15 + 50 * 54 + 1 + 10]);
}

#[test]
fn a_called_method_whose_first_instruction_is_a_loop_head() {
    // `Spin`'s loop starts at pc 0 (its back edge's way there holds `n` in a register):
    // a compiled call enters there with nothing held; `Fill`'s registers past its
    // arguments start zeroed (a reference null) whoever calls it
    let out = run("
        class Box { public int v; }
        class Program {
            static int Spin(int n) { while (true) { n = n + 3; if (n > 100) { return n; } } }
            static int Fill(int a) { Box b; int k; if (a > 1000) { b = new Box(); k = 5; } else { b = null; k = 0; } return b == null ? k + a : -1; }
            void Main() {
                int sum = 0;
                for (int i = 0; i < 40; i++) { sum = sum + Spin(i) + Fill(i); }
                Debug.Print(sum);
            }
        }");
    let spin: i32 = (0..40).map(|i| { let mut n = i; loop { n += 3; if n > 100 { break n; } } }).sum();
    assert_eq!(out, vec![spin + (0..40).sum::<i32>()]);
}

#[test]
fn static_methods_and_recursion() {
    let out = run("
        class MathX { public static int Fact(int n) { return n <= 1 ? 1 : n * Fact(n - 1); } }
        class Program {
            void Main() { Debug.Print(MathX.Fact(10)); Debug.Print(Gcd(1071, 462)); Debug.Print(Twice()); }
            static int Gcd(int a, int b) { while (b != 0) { int t = a % b; a = b; b = t; } return a; }
            int Twice() { return Helper() * 2; }
            int Helper() { return 21; }
        }");
    assert_eq!(out, vec![3628800, 21, 42]);
}

#[test]
fn returns_from_every_path() {
    let out = run("
        class Program {
            void Main() { Debug.Print(Sign(-5)); Debug.Print(Sign(0)); Debug.Print(Sign(9)); Debug.Print(Loop(3)); }
            int Sign(int v) { if (v < 0) return -1; else if (v == 0) return 0; else return 1; }
            int Loop(int n) { int i = 0; while (true) { i++; if (i == n) return i * 10; } }
        }");
    assert_eq!(out, vec![-1, 0, 1, 30]);
}

#[test]
fn gc_keeps_reachable_objects() {
    let src = "
        class Node { public int v; public Node next; public Node(int x, Node n) { v = x; next = n; } }
        class Program {
            Node keep;
            void Main() {
                for (int i = 0; i < 20000; i++) {
                    Node g = new Node(i, null);
                    g.next = new Node(-i, g);          // a cycle, garbage at once
                    if (i % 100 == 0) keep = new Node(i, keep);
                }
                int s = 0; int n = 0;
                for (Node p = keep; p != null; p = p.next) { s += p.v; n++; }
                Debug.Print(n); Debug.Print(s);
            }
        }";
    // a small heap: forces many collections
    let limits = Limits {
        heap_initial_words: 256,
        heap_limit_words: 4096,
        ..Limits::default()
    };
    let (out, r, vm) = exec(src, limits);
    r.unwrap();
    assert_eq!(out, vec![200, 1990000]);
    let st = vm.heap.stats();
    assert!(st.collections > 10, "{st:?}");
    assert!(st.arena_words <= 4096);
}

#[test]
fn faults() {
    let null_field =
        "class P { public int x; } class Program { void Main() { P p = null; p.x = 1; } }";
    assert_eq!(fault(null_field, Limits::default()), Fault::NullReference);
    let null_call =
        "class P { public void F() {} } class Program { void Main() { P p = null; p.F(); } }";
    assert_eq!(fault(null_call, Limits::default()), Fault::NullReference);
    let div = "class Program { void Main() { int z = 0; Debug.Print(1 / z); } }";
    assert_eq!(fault(div, Limits::default()), Fault::DivideByZero);
    let deep =
        "class Program { void Main() { Deep(0); } static int Deep(int n) { return Deep(n + 1); } }";
    assert_eq!(fault(deep, Limits::default()), Fault::StackOverflow);
    let oom = "class N { public N next; } class Program { N head;
        void Main() { while (true) { N n = new N(); n.next = head; head = n; } } }";
    let small = Limits {
        heap_initial_words: 64,
        heap_limit_words: 1024,
        ..Limits::default()
    };
    assert_eq!(fault(oom, small), Fault::OutOfMemory);
}

#[test]
fn compile_errors() {
    let cases: &[(&str, &str)] = &[
        ("class A {}", "no `class Program`"),
        ("class Program { void Main(int x) {} }", "`void Main()`"),
        ("class Program { static void Main() {} }", "`void Main()`"),
        (
            "class Program { static int n; void Main() {} }",
            "static fields are not allowed",
        ),
        (
            "class Program { void Main() { int x = true; } }",
            "expected `int`, found `bool`",
        ),
        (
            "class Program { void Main() { Foo(); } }",
            "unknown method `Foo`",
        ),
        (
            "class Program { void Main() { y = 1; } }",
            "unknown name `y`",
        ),
        (
            "class Program { void Main() {} int F() { } }",
            "not all code paths return a value",
        ),
        ("class Program { void Main() { break; } }", "outside a loop"),
        (
            "class Program { void Main() { var v = null; } }",
            "can't infer",
        ),
        (
            "class Program { void Main() { int a = 1; int a = 2; } }",
            "already declared",
        ),
        (
            "class Program { void Main() { if (1) {} } }",
            "expected `bool`, found `int`",
        ),
        (
            "class P { private int x; } class Program { void Main() { P p = new P(); p.x = 1; } }",
            "private",
        ),
        (
            "class Program { void Main() { 1 + 2; } }",
            "can be statements",
        ),
        (
            "class A : B {} class B : A {} class Program { void Main() {} }",
            "inherits from itself",
        ),
        (
            "class Program { void Main() { Missing m = null; } }",
            "unknown type `Missing`",
        ),
        (
            "class Program { int x; static void S() { x = 1; } void Main() {} }",
            "static method",
        ),
        (
            "class Program { void Main() { int x = 1 @ 2; } }",
            "unexpected character",
        ),
        // switch
        (
            "class Program { void Main() { switch (1) { case 1: Debug.Print(1); case 2: break; } } }",
            "can't run on into the next",
        ),
        (
            "class Program { void Main() { switch (1) { case 1: break; default: } } }",
            "can't run on into the next",
        ),
        (
            "class Program { void Main() { switch (1) { case 1: case 1: break; } } }",
            "has a label already",
        ),
        (
            "class Program { void Main() { switch (1) { default: break; default: break; } } }",
            "a second `default`",
        ),
        (
            "class Program { void Main() { int k = 1; switch (1) { case k: break; } } }",
            "a label is a constant",
        ),
        (
            "class Program { void Main() { switch (1) { case \"a\": break; } } }",
            "expected `int`, found `string`",
        ),
        (
            "class Program { void Main() { switch ('a') { case 97: break; } } }",
            "expected `char`, found `int`",
        ),
        (
            "class Program { void Main() { switch (1.5) { default: break; } } }",
            "not `float`",
        ),
        (
            "class Program { void Main() { switch (1) { case null: break; } } }",
            "never null",
        ),
        (
            "class Program { void Main() { while (true) { switch (1) { default: break; } } } } class X { void F() { switch (1) { default: continue; } } }",
            "`continue` outside a loop",
        ),
        (
            "class Program { void Main() { int x = 1 switch { 1 => 2 }; } }",
            "needs a `_` arm",
        ),
        (
            "class Program { void Main() { int x = 1 switch { _ => 2, 1 => 3 }; } }",
            "never reached",
        ),
        (
            "class Program { void Main() { var x = 1 switch { 1 => 2, _ => \"a\" }; } }",
            "the arms of a switch expression differ",
        ),
        (
            "class Program { void Main() {} int F(int x) { switch (x) { case 1: return 1; } } }",
            "not all code paths return a value",
        ),
    ];
    for (src, want) in cases {
        let got = error(src);
        assert!(got.contains(want), "{src}\n  got: {got}\n  want: {want}");
    }
}

const SHAPES: &str = "namespace Shapes;
    public class Square {
        public int side;
        public Square(int s) { side = s; }
        public int Area() { return side * side; }
    }";

const GEO: &str = "namespace Geo;
    public class Square {
        int s;
        public Square(int x) { s = x; }
        public int Side() { return s; }
    }";

const HELPER: &str = "namespace App;
    public class Helper { public static int Twice(int v) { return v * 2; } }";

#[test]
fn namespaces_and_usings() {
    let program = "
        namespace App.Ui;
        using Shapes;
        class Program {
            void Main() {
                Square s = new Square(3);                // via `using Shapes`
                Debug.Print(s.Area());                   // Ferrite.Debug: implicit
                Ferrite.Debug.Print(Helper.Twice(4));    // App.Helper: a parent namespace
                Geo.Square g = new Geo.Square(2);        // qualified, no using
                Debug.Print(g.Side());
                Shapes.Square t = s;
                Debug.Print(t.side);
            }
        }";
    assert_eq!(run_files(&[program, SHAPES, GEO, HELPER]), vec![9, 8, 2, 3]);
}

#[test]
fn namespace_errors() {
    let fw = [framework()];
    let ambiguous = "using Shapes; using Geo; class Program { void Main() { Square s = null; } }";
    let e = build_files(&[ambiguous, SHAPES, GEO], &fw).unwrap_err();
    assert!(e.contains("ambiguous"), "{e}");
    // without a `using` the class isn't visible
    let unseen = "class Program { void Main() { Square s = null; } }";
    let e = build_files(&[unseen, SHAPES], &fw).unwrap_err();
    assert!(e.contains("unknown type `Square`"), "{e}");
    // the same full name twice (the same simple name in two namespaces is fine)
    let twice = "namespace Shapes; class Square {} class Program { void Main() {} }";
    let e = build_files(&[twice, SHAPES], &fw).unwrap_err();
    assert!(e.contains("`Shapes.Square` is declared twice"), "{e}");
    // an app can't redefine a framework class
    let e = build_files(
        &["namespace Ferrite; class Debug {} class Program { void Main() {} }"],
        &fw,
    )
    .unwrap_err();
    assert!(e.contains("declared twice"), "{e}");
    assert!(
        build_files(
            &["using A; namespace B; using C; class Program { void Main() {} }"],
            &fw
        )
        .is_ok()
    );
    let e = build_files(&["class Program { void Main() {} } namespace X;"], &fw).unwrap_err();
    assert!(e.contains("go first"), "{e}");
}

/// A library of the tests' own, between the framework and the app.
const WIDGETS: &str = "namespace Widgets;
    public class Widget {
        public int x = 5;
        private int secret = 9;
        public int Secret() { return secret; }
        public int X() { return x; }
    }";

#[test]
fn app_extends_a_library_class() {
    let fw = framework();
    let widgets = build_lib(WIDGETS, std::slice::from_ref(&fw), "test.widgets");
    let app = "using Widgets;
        class Knob : Widget {
            public int pressed = 1;
            public int Both() { return x * 10 + pressed; }
        }
        class Program {
            void Main() {
                Knob b = new Knob();
                Debug.Print(b.Both());        // library field + own field
                Debug.Print(b.Secret());      // a library method on its private field
                b.x = 7;
                Debug.Print(b.X());
                Widget w = b;
                Debug.Print(w.x);
            }
        }";
    let (out, r, vm) = exec_with(vec![fw, widgets], app, Limits::default());
    r.unwrap();
    assert_eq!(out, vec![51, 9, 7, 7]);
    assert_eq!(
        vm.prog()
            .packages
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["ferrite.framework", "test.widgets", "test.app"]
    );
}

#[test]
fn library_private_members_are_hidden() {
    let fw = framework();
    let widgets = build_lib(WIDGETS, std::slice::from_ref(&fw), "test.widgets");
    let app =
        "using Widgets; class Program { void Main() { Widget w = new Widget(); w.secret = 1; } }";
    let e = build_app(app, &[fw, widgets]).unwrap_err();
    assert!(e.contains("private"), "{e}");
}

/// Field accesses are linked by name, so a library may change its layout
/// under a compiled app; a missing member is a load error, not a crash.
#[test]
fn linking_survives_layout_changes_and_reports_missing_members() {
    let fw = framework();
    let lib = |src: &str| build_lib(src, std::slice::from_ref(&fw), "test.lib");
    let v1 =
        lib("namespace Lib; public class Box { public int a; public int Get() { return a; } }");
    let app = build_app(
        "using Lib; class Program {
            void Main() { Box b = new Box(); b.a = 42; Debug.Print(b.Get()); Debug.Print(b.a); }
        }",
        &[fw.clone(), v1],
    )
    .unwrap();
    // v2: a field in front of `a`, a new method first
    let v2 = lib("namespace Lib; public class Box {
        public int pad; public int a;
        public int Zero() { return 0; }
        public int Get() { return a + pad; }
    }");
    let mut vm = Vm::new(
        load(vec![fw.clone(), v2, app.clone()]).unwrap(),
        Limits::default(),
    );
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.out, vec![42, 42]);

    let no_get = lib("namespace Lib; public class Box { public int a; }");
    let e = load(vec![fw.clone(), no_get, app.clone()]).err().unwrap();
    assert_eq!(e, LoadError::MissingMethod("Lib.Box.Get".into()));
    let no_a =
        lib("namespace Lib; public class Box { public int b; public int Get() { return b; } }");
    let e = load(vec![fw.clone(), no_a, app.clone()]).err().unwrap();
    assert_eq!(e, LoadError::MissingField("Lib.Box.a".into()));
    // another package without the class
    let other = build_lib(
        "namespace Other; public class X {}",
        std::slice::from_ref(&fw),
        "test.lib",
    );
    assert_eq!(
        load(vec![fw.clone(), other, app.clone()]).err().unwrap(),
        LoadError::MissingClass("Lib.Box".into())
    );
    assert_eq!(
        load(vec![fw, app]).err().unwrap(),
        LoadError::MissingPackage("test.lib".into())
    );
}

#[test]
fn failed_load_leaves_the_program_unchanged() {
    struct NoNatives;
    impl Natives for NoNatives {
        fn resolve(&mut self, _: &str, _: &str) -> Option<Native> {
            None
        }
    }
    let fw = framework();
    let mut bad = Program::new();
    assert!(matches!(
        bad.load(fw.clone(), &mut NoNatives),
        Err(LoadError::MissingNative(_))
    ));
    assert_eq!(bad.classes.len(), 0);
    assert!(bad.class("Ferrite.Debug").is_none());

    let app = build_app(
        "class Thing {} class Program { void Main() {} }",
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut prog = Program::new();
    prog.load(fw, &mut Rec::default()).unwrap();
    let n = prog.classes.len();
    prog.load(app.clone(), &mut Rec::default()).unwrap();
    assert_eq!(prog.classes.len(), n + 2);
    // the same classes again (another package): rolled back
    let mut again = app.clone();
    again.name = again.strings.len() as u32;
    again.strings.push("test.again".into());
    assert_eq!(
        prog.load(again, &mut Rec::default()).err(),
        Some(LoadError::DuplicateClass("Thing".into()))
    );
    assert_eq!(prog.classes.len(), n + 2);
}

#[test]
fn virtual_override_and_base_calls() {
    let out = run("
        abstract class Shape {
            public int id;
            public Shape(int id) { this.id = id; }
            public abstract int Area();
            public virtual int Sides() { return 0; }
            public int Describe() { return id * 1000 + Area() * 10 + Sides(); }
        }
        class Rect : Shape {
            int w; int h;
            public Rect(int w, int h) : base(1) { this.w = w; this.h = h; }
            public override int Area() { return w * h; }
            public override int Sides() { return 4; }
        }
        class Square : Rect {
            public Square(int s) : base(s, s) { id = 2; }
            public override int Sides() { return base.Sides() + 100; }
        }
        class Dot : Shape {
            public Dot() : base(3) {}
            public override int Area() { return 0; }
        }
        class Program {
            void Main() {
                Shape a = new Rect(2, 3);
                Shape b = new Square(4);
                Shape c = new Dot();
                Debug.Print(a.Describe()); Debug.Print(b.Describe()); Debug.Print(c.Describe());
                Rect r = new Square(5);
                Debug.Print(r.Area()); Debug.Print(r.Sides());
            }
        }");
    assert_eq!(out, vec![1064, 2264, 3000, 25, 104]);
}

#[test]
fn constructor_order_is_initializers_base_body() {
    let out = run("
        class A {
            int a = Log(1);
            public A() { Log(3); Hook(); }
            public virtual void Hook() { Log(100); }
            public int Log(int v) { Debug.Print(v); return v; }
        }
        class B : A {
            int b = Log(0);
            int seen = 5;
            public B() { Log(4); }
            // runs from A's constructor: B's initializers already ran
            public override void Hook() { Log(200 + seen); }
        }
        class Program { void Main() { new B(); } }");
    assert_eq!(out, vec![0, 1, 3, 205, 4]);
}

#[test]
fn interfaces() {
    let out = run("
        interface INamed { int Name(); }
        interface IShape : INamed { int Area(); }
        interface ICounter { int Next(); }
        class Base { public int Name() { return 7; } }
        class Sq : Base, IShape, ICounter {
            int s; int n;
            public Sq(int s) { this.s = s; }
            public int Area() { return s * s; }
            public int Next() { n++; return n; }
        }
        class Circle : IShape {
            public int Name() { return 9; }
            public int Area() { return 3; }
        }
        class Program {
            int Total(IShape a, IShape b) { return a.Area() + b.Area(); }
            void Main() {
                IShape x = new Sq(3);
                INamed y = x;
                ICounter c = (ICounter)x;
                Debug.Print(Total(x, new Circle()));
                Debug.Print(y.Name());
                c.Next(); Debug.Print(c.Next());
                Debug.Print(new Circle().Name());
            }
        }");
    assert_eq!(out, vec![12, 7, 2, 9]);
}

#[test]
fn type_tests_and_casts() {
    let out = run("
        interface IFly { int Fly(); }
        class Animal { }
        class Bird : Animal, IFly { public int Fly() { return 5; } }
        class Dog : Animal { public int Bark() { return 3; } }
        class Program {
            void Main() {
                Animal a = new Bird();
                Animal d = new Dog();
                Animal n = null;
                Debug.Print(a is Bird ? 1 : 0); Debug.Print(a is Dog ? 1 : 0);
                Debug.Print(a is IFly ? 1 : 0); Debug.Print(d is IFly ? 1 : 0);
                Debug.Print(n is Animal ? 1 : 0);
                Debug.Print(((Dog)d).Bark());
                IFly f = a as IFly; Debug.Print(f.Fly());
                Debug.Print(d as Bird == null ? 1 : 0);
                Dog z = (Dog)n; Debug.Print(z == null ? 1 : 0);
                Bird b = (Bird)a; Animal up = (Animal)b; Debug.Print(up == a ? 1 : 0);
            }
        }");
    assert_eq!(out, vec![1, 0, 1, 0, 0, 3, 5, 1, 1, 1]);
    let bad = "class A {} class B : A {} class C : A {}
        class Program { void Main() { A a = new B(); C c = (C)a; } }";
    assert_eq!(fault(bad, Limits::default()), Fault::InvalidCast);
}

#[test]
fn class_model_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "abstract class S { public abstract int F(); } class Program { void Main() { new S(); } }",
            "abstract class: it can't be created",
        ),
        (
            "interface I { int F(); } class Program { void Main() { new I(); } }",
            "an interface",
        ),
        (
            "abstract class S { public abstract int F(); } class T : S {} class Program { void Main() {} }",
            "doesn't override abstract `S.F`",
        ),
        (
            "interface I { int F(); } class T : I {} class Program { void Main() {} }",
            "doesn't implement `I.F`",
        ),
        (
            "interface I { int F(); } class T : I { public bool F() { return true; } } class Program { void Main() {} }",
            "doesn't match `I.F`",
        ),
        (
            "class A { public int F() { return 1; } } class B : A { public override int F() { return 2; } } class Program { void Main() {} }",
            "isn't virtual",
        ),
        (
            "class A { public virtual int F() { return 1; } } class B : A { public int F() { return 2; } } class Program { void Main() {} }",
            "hides an inherited method",
        ),
        (
            "class A { public virtual int F() { return 1; } } class B : A { public override bool F() { return true; } } class Program { void Main() {} }",
            "different signature",
        ),
        (
            "class A { } class B : A { public override int F() { return 1; } } class Program { void Main() {} }",
            "no inherited method to override",
        ),
        (
            "class S { public abstract int F(); } class Program { void Main() {} }",
            "isn't abstract",
        ),
        (
            "interface I { int F(); } class A {} class B : I, A {} class Program { void Main() {} }",
            "must come first",
        ),
        (
            "class A {} interface I : A {} class Program { void Main() {} }",
            "extends interfaces only",
        ),
        (
            "interface I { int x; } class Program { void Main() {} }",
            "methods only",
        ),
        (
            "class A { public A(int x) {} } class B : A { } class Program { void Main() {} }",
            "`: base(...)`",
        ),
        (
            "class A {} class B {} class Program { void Main() { A a = new A(); B b = (B)a; } }",
            "never a `B`",
        ),
        (
            "class A {} class Program { void Main() { A a = new A(); int x = (int)a; } }",
            "can't convert",
        ),
        ("class Program { void Main() { base.Main(); } }", "`base.`"),
        (
            "class Program { void Main() { int x = 1; bool b = x is Program; } }",
            "not an object",
        ),
        (
            "abstract class A { public abstract int F(); } class B : A { public override int F() { return base.F(); } } class Program { void Main() {} }",
            "is abstract",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}\n  expected `{want}`, got: {e}");
    }
}

/// Vtable slots and itables are built at load, so a library may add virtual
/// methods under a compiled app; an interface gaining a method fails the load.
#[test]
fn library_virtuals_and_interfaces_link_by_name() {
    let fw = framework();
    let lib = |src: &str| build_lib(src, std::slice::from_ref(&fw), "test.lib");
    let v1 = lib("namespace Lib;
        public interface IValue { int Value(); }
        public class Base { public virtual int Get() { return 1; } public int Call() { return Get(); } }");
    let app = "using Lib;
        class Mine : Base, IValue {
            public override int Get() { return 42; }
            public int Value() { return 7; }
        }
        class Program { void Main() {
            Base b = new Mine(); IValue v = new Mine();
            Debug.Print(b.Call()); Debug.Print(b.Get()); Debug.Print(v.Value());
        } }";
    let app = build_app(app, &[fw.clone(), v1]).unwrap();
    // v2: a virtual method in front of `Get`, so `Get` moves to slot 1
    let v2 = lib("namespace Lib;
        public interface IValue { int Value(); }
        public class Base {
            public virtual int Extra() { return 0; }
            public virtual int Get() { return 1; }
            public int Call() { return Extra() + Get(); }
        }");
    let mut vm = Vm::new(
        load(vec![fw.clone(), v2, app.clone()]).unwrap(),
        Limits::default(),
    );
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.out, vec![42, 42, 7]);
    let v3 = lib("namespace Lib;
        public interface IValue { int Value(); int More(); }
        public class Base { public virtual int Get() { return 1; } public int Call() { return Get(); } }");
    let e = load(vec![fw, v3, app]).err().unwrap();
    assert_eq!(e, LoadError::Unimplemented("Mine.More".into()));
}

/// Run a program; what it logged (`Debug.Log`).
/// An app with the framework, run both ways (`run_both`).
fn run_src(src: &str) -> (Rec, Result<(), FaultAt>, Vm) {
    let fw = framework();
    let app =
        build_app(src, std::slice::from_ref(&fw)).unwrap_or_else(|e| panic!("compile error: {e}"));
    run_both(vec![fw, app], Limits::default())
}

fn logs(src: &str) -> Vec<String> {
    let fw = framework();
    let app =
        build_app(src, std::slice::from_ref(&fw)).unwrap_or_else(|e| panic!("compile error: {e}"));
    let (host, r, _) = run_both(vec![fw, app], Limits::default());
    r.unwrap();
    host.log
}

fn main_logs(body: &str) -> Vec<String> {
    logs(&format!("class Program {{ void Main() {{ {body} }} }}"))
}

#[test]
fn floats() {
    let out = main_logs(
        "float a = 1.5; float b = 2;          // an int widens
         Debug.Log(\"\" + (a + b)); Debug.Log(\"\" + a * 4); Debug.Log(\"\" + (7 / 2.0f));
         Debug.Log(\"\" + -a); Debug.Log(\"\" + 1e3); Debug.Log(\"\" + 10 % 3.5);
         float z = 0; Debug.Log(\"\" + 1 / z);
         int n = (int)2.9; Debug.Log(\"\" + n); Debug.Log(\"\" + (int)-2.9f);
         float f = (float)7 / 2; Debug.Log(\"\" + f);
         a += 1; a++; Debug.Log(\"\" + a);
         Debug.Log(a > 3 ? \"gt\" : \"le\"); Debug.Log(\"\" + (2 == 2.0f));",
    );
    assert_eq!(
        out,
        [
            "3.5", "6", "3.5", "-1.5", "1000", "3", "inf", "2", "-2", "3.5", "3.5", "gt", "true"
        ]
    );
}

#[test]
fn strings() {
    let out = logs(
        "class Program {
            string name = \"ferrite\";
            string Greet(string who) { return \"hi \" + who + \"!\"; }
            void Main() {
                Debug.Log(Greet(name));
                Debug.Log(\"n=\" + 42 + \", ok=\" + true + \", f=\" + 0.25);
                string s = \"ab\"; s += \"c\"; s += 1;
                Debug.Log(s); Debug.Print(s.Length);
                Debug.Print(s[0]); Debug.Print('c');
                string t = \"abc1\"; string n = null;
                Debug.Log(\"\" + (s == t) + (s != t) + (s == \"x\") + (n == null) + (n == s));
                Debug.Log(n + \"|\" + null);
                Debug.Log(\"tab\\there \\\"q\\\" é\"); Debug.Print(\"é\".Length);
            }
        }",
    );
    assert_eq!(
        out,
        [
            "hi ferrite!",
            "n=42, ok=true, f=0.25",
            "abc1",
            "truefalsefalsetruefalse",
            "|",
            "tab\there \"q\" é"
        ]
    );
    let nums = run(
        "class Program { void Main() {
            string s = \"abc1\"; Debug.Print(s.Length); Debug.Print(s[0]); Debug.Print('c'); Debug.Print(\"é\".Length);
        } }",
    );
    // lengths and indices count chars (code points)
    assert_eq!(nums, vec![4, 97, 99, 1]);
}

#[test]
fn arrays() {
    let out = main(
        "int[] a = new int[5];
         for (int i = 0; i < a.Length; i++) a[i] = i * i;
         a[1] += 10; a[2]++; ++a[3];
         Debug.Print(a.Length); Debug.Print(a[1]); Debug.Print(a[2]); Debug.Print(a[3]); Debug.Print(a[4]);
         int[] b = new int[] { 3, 1, 4, 1, 5 };
         int sum = 0; foreach (int x in b) sum += x; Debug.Print(sum);
         int[][] grid = new int[3][];
         grid[1] = new int[] { 7, 8 };
         Debug.Print(grid[1][1]); Debug.Print(grid[0] == null ? 1 : 0);
         float[] fs = new float[] { 1, 2.5f }; float t = 0; foreach (var f in fs) t += f; Debug.Print((int)(t * 10));
         bool[] flags = new bool[2]; flags[1] = true; Debug.Print(flags[0] ? 1 : 0); Debug.Print(flags[1] ? 1 : 0);
         int n = 0; foreach (var c in \"hey\") { if (c == 'e') continue; n += c; } Debug.Print(n);
         int k = 0; foreach (int x in b) { if (x == 4) break; k++; } Debug.Print(k);
         int i2 = 0; int[] arr = b; arr[i2++] = 9; Debug.Print(b[0]); Debug.Print(i2);",
    );
    assert_eq!(
        out,
        vec![5, 11, 5, 10, 16, 14, 8, 1, 35, 0, 1, 225, 2, 9, 1]
    );
}

#[test]
fn object_arrays_and_gc() {
    let out = run(
        "class Node { public int v; public Node(int v) { this.v = v; } }
        class Program {
            Node[] keep = new Node[100];
            void Main() {
                for (int round = 0; round < 50; round++) {
                    for (int i = 0; i < 100; i++) {
                        Node[] tmp = new Node[10];      // garbage
                        tmp[0] = new Node(i);
                        if (round == 49) keep[i] = tmp[0];
                    }
                    string s = \"r\" + round;           // garbage strings
                }
                int sum = 0;
                foreach (Node n in keep) sum += n.v;
                Debug.Print(sum);
                string[] names = new string[] { \"a\", \"b\" };
                Debug.Print(names[1] == \"b\" ? 1 : 0);
            }
        }",
    );
    assert_eq!(out, vec![4950, 1]);
}

#[test]
fn value_faults() {
    let f = |body: &str| {
        fault(
            &format!("class Program {{ void Main() {{ {body} }} }}"),
            Limits::default(),
        )
    };
    assert_eq!(f("int[] a = new int[2]; a[2] = 1;"), Fault::IndexOutOfRange);
    assert_eq!(
        f("int[] a = new int[2]; int x = a[-1];"),
        Fault::IndexOutOfRange
    );
    assert_eq!(f("int[] a = new int[-1];"), Fault::NegativeSize);
    assert_eq!(f("int[] a = null; int x = a.Length;"), Fault::NullReference);
    assert_eq!(
        f("string s = \"ab\"; int x = s[2];"),
        Fault::IndexOutOfRange
    );
    assert_eq!(
        f("string s = null; int x = s.Length;"),
        Fault::NullReference
    );
    let small = Limits {
        heap_initial_words: 64,
        heap_limit_words: 256,
        ..Limits::default()
    };
    assert_eq!(
        fault(
            "class Program { void Main() { int[] a = new int[1000]; } }",
            small
        ),
        Fault::OutOfMemory
    );
}

#[test]
fn value_type_errors() {
    let cases: &[(&str, &str)] = &[
        ("int x = 1.5;", "expected `int`, found `float`"),
        ("string s = 1;", "expected `string`, found `int`"),
        (
            "int x = 1 << 2.0f;",
            "can't apply `<<` to `int` and `float`",
        ),
        ("bool b = \"a\" < \"b\";", "can't apply `<`"),
        ("bool b = \"a\" == 1;", "can't apply `==`"),
        (
            "int[] a = new int[2]; float[] f = a;",
            "expected `float[]`, found `int[]`",
        ),
        ("string s = \"ab\"; s[0] = 1;", "strings are immutable"),
        ("int[] a = new int[2]; a.Length = 3;", "read-only"),
        ("int x = 1; int y = x[0];", "`int` can't be indexed"),
        (
            "int[] a = new int[] { 1, true };",
            "expected `int`, found `bool`",
        ),
        (
            "foreach (int x in 5) {}",
            "`foreach` goes over an array, a string or an object",
        ),
        (
            "int[] a = new int[1]; foreach (bool x in a) {}",
            "expected `bool`, found `int`",
        ),
        (
            "string s = \"a\" + new Program();",
            "can't add a `Program` to a string",
        ),
        ("int[] a = new int[2] { 1, 2 };", "not both"),
        ("var v = new void[2];", "no arrays of `void`"),
    ];
    for (body, want) in cases {
        let e = error(&format!("class Program {{ void Main() {{ {body} }} }}"));
        assert!(e.contains(want), "{body}\n  expected `{want}`, got: {e}");
    }
}

/// Arrays, strings and floats cross module boundaries in signatures.
#[test]
fn library_values() {
    let fw = framework();
    let lib = build_lib(
        "namespace Lib; public class Text {
            public static string Join(string[] parts, string sep) {
                string out = \"\";
                for (int i = 0; i < parts.Length; i++) { if (i > 0) out += sep; out += parts[i]; }
                return out;
            }
            public static float Avg(int[] xs) { float s = 0; foreach (int x in xs) s += x; return s / xs.Length; }
        }",
        std::slice::from_ref(&fw),
        "test.lib",
    );
    let app = build_app(
        "using Lib; class Program { void Main() {
            Debug.Log(Text.Join(new string[] { \"a\", \"b\", \"c\" }, \", \"));
            Debug.Log(\"\" + Text.Avg(new int[] { 1, 2, 4 }));
        } }",
        &[fw.clone(), lib.clone()],
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, lib, app]).unwrap(), Limits::default());
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.log, ["a, b, c", "2.3333333"]);
}

#[test]
fn properties() {
    let out = run("
        interface IArea { int Area { get; } }
        abstract class Shape : IArea {
            public string Name { get; private set; } = \"shape\";
            public abstract int Area { get; }
            public virtual int Sides => 0;
            protected void Rename(string n) { Name = n; }
        }
        class Rect : Shape {
            int w;
            public int H { get; set; }
            public int W { get { return w; } set { w = value < 0 ? 0 : value; } }
            public Rect(int w, int h) { W = w; H = h; Rename(\"rect\"); }
            public override int Area => W * H;
            public override int Sides { get { return base.Sides + 4; } }
        }
        class Counter {
            int n;
            public int Next { get { n++; return n; } }
            public int Total { set { n += value; } }
            public static int Zero => 0;
        }
        class Program {
            int Count { get; set; }
            void Main() {
                Rect r = new Rect(3, 4);
                Debug.Print(r.Area); Debug.Print(r.Sides);
                r.W = -5; Debug.Print(r.W);
                r.W = 2; r.H += 3; r.H++; ++r.W; Debug.Print(r.W * 100 + r.H);
                Shape s = r; IArea a = r;
                Debug.Print(s.Area); Debug.Print(a.Area); Debug.Print(s.Name == \"rect\" ? 1 : 0);
                Counter c = new Counter();
                int t = c.Next; c.Total = 10; Debug.Print(c.Next);
                Debug.Print(Counter.Zero);
                Count = 5; Count *= 2; Count--; Debug.Print(Count);
            }
        }");
    assert_eq!(out, vec![12, 4, 0, 308, 24, 24, 1, 12, 0, 9]);
}

#[test]
fn property_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "class A { public int X => 1; } class Program { void Main() { A a = new A(); a.X = 2; } }",
            "read-only",
        ),
        (
            "class A { int v; public int X { set { v = value; } } } class Program { void Main() { A a = new A(); int y = a.X; } }",
            "no getter",
        ),
        (
            "class A { public int X { get; private set; } } class Program { void Main() { A a = new A(); a.X = 2; } }",
            "private",
        ),
        (
            "class A { public int X { get { return 1; } set; } } class Program { void Main() {} }",
            "every accessor a body",
        ),
        (
            "class A { public int X { set; } } class Program { void Main() {} }",
            "needs `get`",
        ),
        (
            "class A { public int X { get { return 1; } } = 3; } class Program { void Main() {} }",
            "only an auto-property",
        ),
        (
            "interface I { int X { get; } } class A : I { } class Program { void Main() {} }",
            "doesn't implement `I.get_X`",
        ),
        (
            "class A { public static int X { get; set; } } class Program { void Main() {} }",
            "static fields are not allowed",
        ),
        (
            "class A { public int X => 1; } class Program { void Main() { int y = A.X; } }",
            "classes have no static fields",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}\n  expected `{want}`, got: {e}");
    }
}

#[test]
fn delegates_and_lambdas() {
    let out = run("
        delegate int Op(int a, int b);
        delegate void Handler(int v);
        class Calc {
            int bias = 100;
            public int Add(int a, int b) { return a + b + bias; }
            public static int Mul(int a, int b) { return a * b; }
        }
        class Program {
            int field = 7;
            Op stored = (a, b) => a - b;
            int Apply(Op f, int x, int y) { return f(x, y); }
            int Twice(int a, int b) { return 2 * (a + b); }
            void Main() {
                Op add = (a, b) => a + b;
                Debug.Print(add(2, 3));
                Debug.Print(Apply((int a, int b) => a * 10 + b, 4, 2));
                Debug.Print(Apply(Calc.Mul, 6, 7));
                Calc c = new Calc();
                Debug.Print(Apply(c.Add, 1, 2));
                Debug.Print(Apply(Twice, 1, 2));
                Debug.Print(stored(10, 3));
                Op uses_this = (a, b) => a + field;
                field = 8;
                Debug.Print(uses_this(1, 0));
                Handler h = v => Debug.Print(v * 2);
                h(21);
                Op[] ops = new Op[] { add, (a, b) => a % b };
                Debug.Print(ops[1](17, 5));
                Action noop = () => { };
                noop();
                Op nul = null;
                Debug.Print(nul == null ? 1 : 0);
            }
        }");
    assert_eq!(out, vec![5, 42, 42, 103, 6, 7, 9, 42, 2, 1]);
}

#[test]
fn closures_capture_variables() {
    let out = run("
        delegate int Get();
        class Counter { public Action Inc; public Get Read; }
        class Program {
            Counter Make(int start) {
                int n = start;                       // shared by both lambdas
                Counter c = new Counter();
                c.Inc = () => n++;
                c.Read = () => n;
                return c;
            }
            void Main() {
                Counter a = Make(10); Counter b = Make(100);
                a.Inc(); a.Inc(); b.Inc();
                Debug.Print(a.Read()); Debug.Print(b.Read());
                int x = 1;
                Get gx = () => x * 10;
                x = 5;                               // by reference, as C#
                Debug.Print(gx());
                // a new variable per loop pass
                Get[] fs = new Get[3];
                for (int i = 0; i < 3; i++) { int j = i; fs[i] = () => j; }
                foreach (int k in new int[] { 7, 8 }) { if (k == 8) fs[2] = () => k; }
                Debug.Print(fs[0]() * 100 + fs[1]() * 10 + fs[2]());
                // nested lambdas see the outer ones' variables
                int total = 0;
                Action outer = () => {
                    int inner = 3;
                    Action add = () => { total += inner; inner++; };
                    add(); add();
                };
                outer(); outer();
                Debug.Print(total);
                // a captured parameter
                Get g = Capture(41);
                Debug.Print(g());
            }
            Get Capture(int p) { p++; return () => p; }
        }");
    assert_eq!(out, vec![12, 101, 50, 18, 14, 42]);
}

#[test]
fn delegate_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "class Program { void Main() { var f = () => 1; } }",
            "needs a delegate type",
        ),
        (
            "delegate int Op(int a); class Program { void Main() { Op f = (a, b) => a; } }",
            "takes 1 parameter(s), the lambda 2",
        ),
        (
            "delegate int Op(int a); class Program { void Main() { Op f = (bool a) => 1; } }",
            "is a `int` here",
        ),
        (
            "delegate int Op(int a); class Program { void Main() { Op f = a => true; } }",
            "expected `int`, found `bool`",
        ),
        (
            "delegate int Op(int a); class Program { bool F(int a) { return true; } void Main() { Op f = F; } }",
            "doesn't match the delegate `Op`",
        ),
        (
            "delegate int Op(int a); class Program { void Main() { Op f = new Op(); } }",
            "abstract",
        ),
        (
            "class Program { void Main() { int x = 1; x(); } }",
            "a `int` can't be called",
        ),
        (
            "delegate void A(); class Program { void Main() { A f = () => { return 1; }; } }",
            "returns no value",
        ),
        (
            "delegate int G(); class Program { void Main() { G f = () => { }; } }",
            "not all code paths",
        ),
        (
            "delegate int G(int x); class Program { void Main() { int x = 1; G f = x => x; } }",
            "already declared",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}\n  expected `{want}`, got: {e}");
    }
}

#[test]
fn multicast_delegates() {
    let out = run("
        delegate int Op(int a);
        class Calc {
            public int k;
            public int Add(int a) { Debug.Print(a + k); return a + k; }
            public static int Neg(int a) { Debug.Print(-a); return -a; }
        }
        class Program {
            Op field;
            void Main() {
                Calc c = new Calc(); c.k = 10;
                Calc e = new Calc(); e.k = 20;
                Op f = null;
                f += c.Add;
                f += Calc.Neg;
                f += e.Add;
                f += a => a * 100;
                Debug.Print(f(1));                       // each in order, the last's result
                f -= c.Add;                              // the same method on the same object
                Debug.Print(f(2));
                f -= Calc.Neg;
                f -= e.Add;
                Debug.Print(f(3));                       // one left: itself
                Debug.Print(f.GetInvocationList().Length);
                f -= c.Add;                              // not in it: as it was
                Debug.Print(f(4));
                // removes the last occurrence; nothing left is null
                Action x = () => Debug.Print(7);
                Action y = () => Debug.Print(8);
                Action z = x;
                z += y; z += x;
                z -= x;
                z();
                z -= y; z -= x;
                Debug.Print(z == null ? 1 : 0);
                // a list removes as a run of it
                Action xy = x; xy += y;
                Action all = xy; all += xy; all += x;
                all -= xy;
                all();
                // on fields and elements; a handler changing the list during
                // a call doesn't change that call
                field += a => a + 1;
                field += a => { field += b => b * 1000; return a + 2; };
                Debug.Print(field(1));
                Debug.Print(field.GetInvocationList().Length);
                Op[] ops = new Op[1];
                ops[0] += Calc.Neg;
                ops[0] += c.Add;
                Debug.Print(ops[0](5));
            }
        }");
    assert_eq!(
        out,
        vec![
            11, -1, 21, 100, // f(1)
            -2, 22, 200, // f(2)
            300, 1, 400, // f(3), one, f(4)
            7, 8, 1, // z
            7, 8, 7, // all
            3, 3, // field
            -5, 15, 15, // ops
        ]
    );
}

#[test]
fn events() {
    let out = run("
        delegate void Changed(int v);
        class Model {
            public event Changed OnChanged;
            public void Set(int x) { if (OnChanged != null) OnChanged(x); }
            public void Clear() { OnChanged = null; }
        }
        class Program {
            int total;
            void Add(int v) { total += v; }
            void Main() {
                Model m = new Model();
                m.OnChanged += Add;
                m.OnChanged += v => Debug.Print(v);
                m.Set(5);
                m.OnChanged -= Add;
                m.Set(7);
                m.Clear();
                m.Set(9);
                Debug.Print(total);
            }
        }");
    assert_eq!(out, vec![5, 7, 5]);
    let cases: &[(&str, &str)] = &[
        (
            "class M { public event Action E; } class Program { void Main() { M m = new M(); m.E(); } }",
            "only `+=` / `-=` here",
        ),
        (
            "class M { public event Action E; } class Program { void Main() { M m = new M(); m.E = null; } }",
            "only `+=` / `-=` here",
        ),
        (
            "class M { public event Action E; } class N : M { void F() { E(); } } class Program { void Main() { } }",
            "only `+=` / `-=` here",
        ),
        (
            "class M { public event int E; } class Program { void Main() { } }",
            "an event's type is a delegate",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}\n  expected `{want}`, got: {e}");
    }
}

#[test]
fn null_conditional_and_coalescing() {
    let out = run("
        delegate void Changed(int v);
        class Node {
            public int v;
            public Node next;
            public string name;
            public event Changed OnChanged;
            public Node(int v) { this.v = v; }
            public Node Next() { Debug.Print(100 + v); return next; }
            public void Set(int x) { v = x; OnChanged?.Invoke(x); }
            public int Get() { return v; }
        }
        class Program {
            int Side(int k) { Debug.Print(k); return k; }
            void Main() {
                Node a = new Node(1);
                a.next = new Node(2);
                Node n = null;
                Debug.Print(a?.next?.v ?? -1);
                Debug.Print(a.next?.next?.v ?? -2);
                Debug.Print(n?.next.next.v ?? -3);      // the rest of the chain isn't evaluated
                Debug.Print(n?.Get() ?? Side(9));
                Debug.Print(a?.Get() ?? Side(8));       // `??`'s right only when needed
                Debug.Print(a?.Next()?.Next() == null ? 1 : 0);
                n?.Set(Side(77));                        // nor the arguments
                a?.Get();                                // a statement: the result dropped
                a.Set(5);
                a.OnChanged += v => Debug.Print(v * 10);
                a.Set(6);
                Debug.Print((n?.name)?.Length ?? 0);
                a.name = \"xy\";
                Debug.Print(a?.name.Length ?? 0);
                Node c = n ?? a;
                Debug.Print(c.v);
                Node d = n ?? n ?? new Node(42);        // from the right
                Debug.Print(d.v);
                Debug.Print(a?.next != null ? 1 : 0);
                Debug.Print(n?.next == null ? 1 : 0);
                Action f = null;
                (f ?? (() => Debug.Print(3)))();
            }
        }");
    assert_eq!(
        out,
        vec![2, -2, -3, 9, 9, 1, 101, 102, 1, 60, 0, 2, 6, 42, 1, 1, 3]
    );
    let cases: &[(&str, &str)] = &[
        (
            "class P { public int x; } class Program { void Main() { P p = null; int y = p?.x; } }",
            "a `int` can't be",
        ),
        (
            "class Program { void Main() { int a = 1; int b = a ?? 2; } }",
            "`??` takes something that can be null",
        ),
        (
            "class Program { void Main() { int a = 1; int b = a?.Foo; } }",
            "it is never null",
        ),
        (
            "class P { } class Q { } class Program { void Main() { P p = null; P r = p ?? new Q(); } }",
            "expected",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}
  expected `{want}`, got: {e}");
    }
}

/// `a?.b = v` (C# 14): nothing of the assignment runs when `a` is null.
#[test]
fn null_conditional_assignment() {
    let out = run("
        class Box {
            public int v;
            public string s;
            public int[] arr = new int[3];
            public Box inner;
            public event Action OnTap;
            public void Tap() { OnTap?.Invoke(); }
        }
        class Program {
            int Side(int k) { Debug.Print(k); return k; }
            void Main() {
                Box a = new Box();
                Box n = null;
                a?.v = 10;
                n?.v = Side(99);               // not evaluated
                Debug.Print(a.v);
                a?.v += 5;
                n?.v += Side(98);
                Debug.Print(a.v);
                a?.arr[1] = 7;
                n?.arr[Side(97)] = 7;
                Debug.Print(a.arr[1]);
                a.inner = new Box();
                a?.inner?.v = 3;
                a?.inner.inner?.v = 4;         // inner.inner is null
                Debug.Print(a.inner.v);
                a?.OnTap += () => Debug.Print(55);
                n?.OnTap += () => Debug.Print(56);
                a.Tap();
                string r = a?.s = \"x\";
                Debug.Print(r == \"x\" ? 1 : 0);
                string q = n?.s = \"y\";
                Debug.Print(q == null ? 1 : 0);
                int w = (a?.v = 1) ?? -1;
                Debug.Print(w);
                Debug.Print((n?.v = 1) ?? -1);
            }
        }");
    assert_eq!(out, vec![10, 15, 7, 3, 55, 1, 1, 1, -1]);
    let b = "class B { public int v; } class Program { void Main() { B b = null; ";
    let e = error(&format!("{b} int x = b?.v = 1; }} }}"));
    assert!(e.contains("a `int` can't be"), "{e}");
    let e = error(&format!("{b} b?.v++; }} }}"));
    assert!(e.contains("can be statements"), "{e}");
}

/// `a?[i]` and `a ??= b`.
#[test]
fn null_conditional_index_and_coalescing_assignment() {
    let out = run("
        class Box {
            public int[] arr;
            public Box[] kids;
            public string name;
            public Action OnTap;
            string label;
            public string Label { get { return label; } set { Debug.Print(1000); label = value; } }
        }
        class Program {
            int Side(int k) { Debug.Print(k); return k; }
            string Make(string s) { Debug.Print(s.Length); return s; }
            void Main() {
                int[] xs = new int[] { 4, 5 };
                int[] none = null;
                Debug.Print(xs?[1] ?? -1);
                Debug.Print(none?[Side(9)] ?? -1);          // the index isn't evaluated
                Box b = new Box();
                b.kids = new Box[2];
                b.kids[0] = new Box();
                b.kids[0].arr = new int[] { 7 };
                Debug.Print(b?.kids?[0]?.arr?[0] ?? -2);
                Debug.Print(b?.kids?[1]?.arr?[0] ?? -3);
                none?[0] = Side(8);                         // nothing
                xs?[0] = 40;
                xs?[1] += 2;
                Debug.Print(xs[0] + xs[1]);
                Box n = null;
                Debug.Print(n?.kids[0] == null ? 1 : 0);
                // ??=
                string s = null;
                s ??= Make(\"abc\");
                s ??= Make(\"never\");
                Debug.Print(s.Length);
                b.name ??= \"x\";
                b.name ??= Make(\"no\");
                Debug.Print(b.name.Length);
                b.Label ??= \"p\";                          // the setter once
                b.Label ??= \"q\";
                n?.name ??= Make(\"skip\");
                b?.kids[1] ??= new Box();
                Debug.Print(b.kids[1] != null ? 1 : 0);
                b.OnTap ??= () => Debug.Print(77);
                b.OnTap();
                string t = null;
                string u = (t ??= \"zz\");
                Debug.Print(u.Length + t.Length);
            }
        }");
    assert_eq!(out, vec![5, -1, 7, -3, 47, 1, 3, 3, 1, 1000, 1, 77, 4]);
    let e = error("class Program { void Main() { int a = 0; a ??= 1; } }");
    assert!(e.contains("`??=` assigns what can be null"), "{e}");
    let e = error("class Program { void Main() { int a = 0; int b = a?[0] ?? 1; } }");
    assert!(e.contains("it is never null"), "{e}");
}

/// A shared base (the libraries linked once, `Base`): class hierarchy
/// analysis ran on its own classes. A program on it whose classes change
/// what a base call reaches gets its own copies of the methods with such
/// calls (and those they were inlined into), done again; the rest stays
/// shared.
#[test]
fn programs_on_a_shared_base() {
    let fw = framework();
    let lib = build_lib(
        "namespace Lib;
        public class Shape {
            public virtual int Area() { return 1; }
        }
        public abstract class Op {
            public abstract int Apply(int x);
        }
        public class Use {
            // one Area among the base's classes: a direct call, inlined
            public static int Twice(Shape s) { return s.Area() * 2; }
            public static int Quad(Shape s) { return Twice(s) * 2; }
            // no Apply among them: stays virtual
            public static int Run(Op o) { return o.Apply(20); }
            public static int Other() { return 7; }
        }",
        std::slice::from_ref(&fw),
        "test.lib",
    );
    let app = "using Lib;
        class Square : Shape { public override int Area() { return 5; } }
        class Inc : Op { public override int Apply(int x) { return x + 1; } }
        class Program {
            void Main() {
                Debug.Print(Use.Twice(new Shape()));
                Debug.Print(Use.Twice(new Square()));
                Debug.Print(Use.Quad(new Square()));
                Debug.Print(Use.Run(new Inc()));
                Debug.Print(Use.Other());
            }
        }";
    let (out, r, _) = exec_with(vec![fw.clone(), lib.clone()], app, Limits::default());
    r.unwrap();
    assert_eq!(out, vec![2, 10, 20, 21, 7]);

    let base = {
        let p = load(vec![fw.clone(), lib.clone()]).unwrap();
        Base::new(p)
    };
    let app = build_app(app, &[fw, lib]).unwrap();
    let on = |src: Module| {
        let mut p = Program::on(&base);
        p.load(Module::read(&src.write()).unwrap(), &mut Rec::default())
            .unwrap();
        Vm::new(p, Limits::default())
    };
    let vm = on(app.clone());
    let m = |name: &str| {
        let c = vm.prog().class("Lib.Use").unwrap();
        vm.prog().find_method(c, name).unwrap() as usize
    };
    assert!(m("Twice") < vm.prog().methods.shared(), "a base method");
    // Twice (its Area now reaches two), Quad (Twice was inlined in it), Run
    // (Apply now reaches one): copies; Other and the rest: shared
    assert_eq!(vm.prog().methods.copied(), 3);
    assert_eq!(vm.prog().classes.copied(), 0);
    let mut vm = vm;
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.out, vec![2, 10, 20, 21, 7]);
    // a program that extends nothing of the base's copies nothing
    let plain = build_app(
        "class Program { void Main() { Debug.Print(1); } }",
        &[framework()],
    )
    .unwrap();
    let base_fw = Base::new(load(vec![framework()]).unwrap());
    let mut p = Program::on(&base_fw);
    p.load(Module::read(&plain.write()).unwrap(), &mut Rec::default())
        .unwrap();
    let vm = Vm::new(p, Limits::default());
    assert_eq!(vm.prog().methods.copied(), 0);
}

/// A library's event: its own handlers and an app's in one list (each
/// module's multicast class), the event flag kept in the module.
#[test]
fn events_across_packages() {
    let fw = framework();
    let lib = build_lib(
        "namespace Lib;
        public delegate void Tick(int n);
        public class Ticker {
            public event Tick OnTick;
            public Ticker() { OnTick += n => Debug.Print(n); }
            public void Fire(int n) { OnTick(n); }
        }",
        std::slice::from_ref(&fw),
        "test.lib",
    );
    let app = "using Lib;
        class Program {
            void Twice(int n) { Debug.Print(n * 2); }
            void Main() {
                Ticker c = new Ticker();
                c.OnTick += Twice;
                c.OnTick += n => Debug.Print(n * 3);
                c.Fire(1);
                c.OnTick -= Twice;
                c.Fire(2);
            }
        }";
    let (out, r, _) = exec_with(vec![fw.clone(), lib.clone()], app, Limits::default());
    r.unwrap();
    assert_eq!(out, vec![1, 2, 3, 2, 6]);
    let e = build_app(
        "using Lib; class Program { void Main() { Ticker c = new Ticker(); c.OnTick(1); } }",
        &[fw, lib],
    )
    .unwrap_err();
    assert!(e.contains("is an event"), "{e}");
}

/// Lambdas survive collections: environments and delegate objects are
/// ordinary heap objects.
#[test]
fn closures_under_gc() {
    let src = "
        delegate int Get();
        class Program {
            void Main() {
                Get[] keep = new Get[50];
                for (int round = 0; round < 40; round++) {
                    for (int i = 0; i < 50; i++) {
                        int v = round * 1000 + i;
                        Get g = () => v;
                        if (round == 39) keep[i] = g;
                    }
                }
                int sum = 0;
                foreach (Get g in keep) sum += g() - 39000;
                Debug.Print(sum);
            }
        }";
    let small = Limits {
        heap_initial_words: 256,
        heap_limit_words: 4096,
        ..Limits::default()
    };
    let (out, r, vm) = exec(src, small);
    r.unwrap();
    assert_eq!(out, vec![1225]);
    assert!(vm.heap.stats().collections > 0);
}

/// Compile `src` as package `id` (an app if it has a `Program`) with the
/// manifest extras.
fn build_pkg(
    id: &str,
    src: &str,
    libs: &[Module],
    permissions: u32,
    requires: &[(String, u32)],
) -> Result<Module, String> {
    // (each permission with its reason)
    let reasons: Vec<String> = (0..permissions.count_ones()).map(|i| format!("why {i}")).collect();
    let opts = Options {
        permissions,
        reasons: &reasons,
        requires,
        label: Some("Label"),
        ..Options::new(id, 1, src.contains("class Program"))
    };
    compile(
        &[Source {
            name: "p.fr",
            text: src,
        }],
        libs,
        &opts,
    )
    .map_err(|d| d.msg)
}

const POINT_LIB: &str = "namespace Geo; public class Point { public int X; }";
const USES_POINT_LIB: &str = "using Geo; class Program { void Main() { Point p = new Point(); p.X = 5; Debug.Print(p.X); } }";

#[test]
fn packages_record_what_they_need() {
    let fw = framework();
    let mut geo = build_pkg("com.geo", POINT_LIB, std::slice::from_ref(&fw), 0, &[]).unwrap();
    geo.package_version = 4;
    // only the framework is used by geo: nothing required
    assert!(geo.requires.is_empty());
    let libs = vec![fw.clone(), geo.clone()];
    let app = build_pkg(
        "com.app",
        USES_POINT_LIB,
        &libs,
        permissions::INTERNET,
        &[("com.geo".into(), 2)],
    )
    .unwrap();
    let req: Vec<(&str, u32)> = app
        .requires
        .iter()
        .map(|r| (app.str(r.name), r.version))
        .collect();
    // the manifest's minimum first, then what the code imports from (at the
    // version compiled against)
    assert_eq!(req, vec![("com.geo", 2), ("ferrite.framework", 1)]);
    assert_eq!(app.str(app.label), "Label");
    let prog = load(vec![fw.clone(), geo.clone(), app.clone()]).unwrap();
    assert_eq!(prog.permissions, permissions::INTERNET);
    let ids: Vec<(&str, u32)> = prog
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p.version))
        .collect();
    assert_eq!(
        ids,
        vec![("ferrite.framework", 1), ("com.geo", 4), ("com.app", 1)]
    );
    let mut vm = Vm::new(prog, Limits::default());
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.out, vec![5]);

    // compile errors
    let e = build_pkg(
        "com.app",
        USES_POINT_LIB,
        &libs,
        0,
        &[("com.geo".into(), 5)],
    )
    .unwrap_err();
    assert!(
        e.contains("`com.geo` version 5 is required, version 4 is available"),
        "{e}"
    );
    let e = build_pkg(
        "com.app",
        USES_POINT_LIB,
        &libs,
        0,
        &[("com.other".into(), 1)],
    )
    .unwrap_err();
    assert!(
        e.contains("required library `com.other` isn't available"),
        "{e}"
    );
    let e = build_pkg("com.geo", USES_POINT_LIB, &libs, 0, &[]).unwrap_err();
    assert!(e.contains("package `com.geo` is given twice"), "{e}");
}

#[test]
fn loader_checks_packages() {
    let fw = framework();
    let geo = build_pkg("com.geo", POINT_LIB, std::slice::from_ref(&fw), 0, &[]).unwrap();
    let app = build_pkg(
        "com.app",
        USES_POINT_LIB,
        &[fw.clone(), geo.clone()],
        0,
        &[],
    )
    .unwrap();
    // geo isn't loaded
    assert_eq!(
        load(vec![fw.clone(), app.clone()]).err(),
        Some(LoadError::MissingPackage("com.geo".into()))
    );
    // an older geo
    let geo_req = |m: &Module| {
        m.requires
            .iter()
            .position(|r| m.str(r.name) == "com.geo")
            .unwrap()
    };
    let mut old = app.clone();
    let k = geo_req(&old);
    old.requires[k].version = 3;
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), old]).err(),
        Some(LoadError::PackageTooOld {
            name: "com.geo".into(),
            loaded: 1,
            required: 3
        })
    );
    // the same package twice
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), geo.clone()]).err(),
        Some(LoadError::DuplicatePackage("com.geo".into()))
    );
    // importing from a package not declared
    let mut sneaky = app.clone();
    sneaky.requires.retain(|r| app.str(r.name) != "com.geo");
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), sneaky]).err(),
        Some(LoadError::NotRequired("Geo.Point".into()))
    );
    // permissions: libraries have none, bits must be known
    let mut bad = geo.clone();
    bad.permissions = permissions::AUDIO;
    assert_eq!(
        load(vec![fw.clone(), bad]).err(),
        Some(LoadError::BadPermissions)
    );
    let mut bad = app.clone();
    bad.permissions = 1 << 31;
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), bad]).err(),
        Some(LoadError::BadPermissions)
    );
    // each with its reason (version 15), a string, not empty; the user is
    // shown it
    let asks = build_pkg("com.app", USES_POINT_LIB, &[fw.clone(), geo.clone()], permissions::INTERNET, &[]).unwrap();
    assert_eq!(asks.str(asks.reasons[0]), "why 0");
    let again = Module::read(&asks.write()).unwrap();
    assert_eq!(again.reasons, asks.reasons);
    // (none: a module before them; one past the strings)
    for reasons in [vec![], vec![9_999]] {
        let bad = Module { reasons, ..asks.clone() };
        assert_eq!(load(vec![fw.clone(), geo.clone(), bad]).err(), Some(LoadError::BadPermissions));
    }
    let mut blank = asks.clone();
    blank.strings[blank.reasons[0] as usize] = String::from("  ");
    assert_eq!(load(vec![fw.clone(), geo.clone(), blank]).err(), Some(LoadError::BadPermissions));
    // none without one: the compiler refuses it
    let opts = Options { permissions: permissions::INTERNET, ..Options::new("com.app", 1, true) };
    let e = compile(&[Source { name: "p.fr", text: USES_POINT_LIB }], &[fw.clone(), geo.clone()], &opts).unwrap_err();
    assert!(e.msg.contains("needs its reason"), "{}", e.msg);
    // what the user allowed: the program's only as far as that
    let mut prog = load(vec![fw.clone(), geo.clone(), asks.clone()]).unwrap();
    prog.grant(0);
    assert_eq!(prog.permissions, 0);
    // a window: a known one, an app's own, with the permission
    let mut bar = app.clone();
    bar.window = ferrite_format::window::STATUS_BAR;
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), bar.clone()]).err(),
        Some(LoadError::BadWindow)
    );
    bar.permissions |= permissions::WINDOWS;
    bar.strings.push(String::from("To be the status bar"));
    bar.reasons.push(bar.strings.len() as u32 - 1);
    let prog = load(vec![fw.clone(), geo.clone(), bar.clone()]).unwrap();
    assert_eq!(prog.window, ferrite_format::window::STATUS_BAR);
    // (it is in the module as written)
    let again = Module::read(&bar.write()).unwrap();
    assert_eq!(again.window, bar.window);
    bar.window = 9;
    assert_eq!(
        load(vec![fw.clone(), geo.clone(), bar]).err(),
        Some(LoadError::BadWindow)
    );
    let mut lib = geo.clone();
    lib.window = ferrite_format::window::STATUS_BAR;
    assert_eq!(
        load(vec![fw.clone(), lib]).err(),
        Some(LoadError::BadWindow)
    );
    // a failed load leaves the program as it was: loading the right one works
    let mut prog = load(vec![fw, geo]).unwrap();
    let mut missing = app.clone();
    let k = geo_req(&missing);
    missing.requires[k].version = 9;
    assert!(prog.load(missing, &mut Rec::default()).is_err());
    assert_eq!(prog.packages.len(), 2);
    prog.load(app, &mut Rec::default()).unwrap();
}

#[test]
fn natives_check_permissions() {
    let src = "class Program { void Main() { Debug.Print(Net.Ping()); } }";
    let fw = framework();
    let run_with = |perms: u32| {
        let app = build_pkg("com.app", src, std::slice::from_ref(&fw), perms, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        (host.out, r)
    };
    assert_eq!(run_with(0), (vec![], Err(Fault::PermissionDenied)));
    assert_eq!(run_with(permissions::INTERNET), (vec![77], Ok(())));
    // through a method group / delegate the check is the same: per process
    let src2 =
        "delegate int P(); class Program { void Main() { P p = Net.Ping; Debug.Print(p()); } }";
    let app = build_pkg("com.app", src2, std::slice::from_ref(&fw), 0, &[]).unwrap();
    let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
    assert_eq!(
        vm.run_main(&mut Rec::default()).map_err(|f| f.fault),
        Err(Fault::PermissionDenied)
    );
}

#[test]
fn natives_call_the_vm() {
    // a host's native runs the program's methods (`Host::call_vm`, `Vm::invoke`): a virtual
    // one on its receiver's class, one that calls a native in turn, one that collects while
    // the native holds a string (`Vm::keep`), one that throws through the native
    let src = r#"
        class Calls {
            public static extern int Apply(Shape s, int v);
            public static extern int Hold(Program p, int n);
            public static extern int Inner();
            public static extern int Rethrow(Program p);
        }
        class Shape { public virtual int Scale(int v) { return v; } }
        class Big : Shape { public override int Scale(int v) { return v * 10 + Calls.Inner(); } }
        class Program {
            public void Churn(int n) {
                for (int i = 0; i < n; i++) {
                    int[] a = new int[100];
                    a[0] = i;
                }
            }
            public void Fail() { throw new Exception("from Fail"); }
            void Main() {
                Debug.Print(Calls.Apply(new Shape(), 3));
                Debug.Print(Calls.Apply(new Big(), 3));
                Debug.Print(Calls.Hold(this, 2000));
                try {
                    Calls.Rethrow(this);
                    Debug.Print(0);
                } catch (Exception e) {
                    Debug.Log(e.Message);
                    Debug.Print(-1);
                }
                Debug.Print(7);
            }
        }"#;
    let limits = Limits { heap_initial_words: 4096, heap_limit_words: 64 * 1024, ..Limits::default() };
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap_or_else(|e| panic!("compile error: {e}"));
    let (host, r, vm) = run_both(vec![fw, app], limits);
    r.unwrap();
    assert_eq!(host.out, [3, 35, 1, -1, 7]);
    assert_eq!(host.log, ["from Fail"]);
    assert!(vm.heap.stats().collections > 0, "Churn collected while Hold held its string");
}

/// What `system_services` sees: (home, recents) calls.
static SYSTEM_CALLS: std::sync::Mutex<(u32, u32)> = std::sync::Mutex::new((0, 0));

struct FakeSystem;

impl ferrite_vm::System for FakeSystem {
    /// two apps (com.b installed over the image's, running as 3 and 4),
    /// a library they require, a status bar
    fn packages(&self) -> Vec<String> {
        ["com.a", "com.lib", "com.bar", "com.b"].map(String::from).to_vec()
    }
    fn package(&self, id: &str) -> Option<PackageInfo> {
        let mut p = PackageInfo {
            id: id.into(),
            label: id.into(),
            version: 1,
            app: true,
            system: true,
            size: 1500,
            ..PackageInfo::default()
        };
        match id {
            "com.a" => {
                p.label = "App A".into();
                p.permissions = permissions::INTERNET | permissions::SETTINGS;
                p.requires = vec![("com.lib".into(), 2)];
            }
            "com.b" => {
                p.installed = true;
                p.version = 3;
                p.size = 2_500_000;
                p.pids = vec![3, 4];
            }
            "com.lib" => p.app = false,
            "com.bar" => p.window = ferrite_format::window::STATUS_BAR,
            _ => return None,
        }
        Some(p)
    }
    fn uninstall(&self, id: &str) -> Result<(), String> {
        if id == "com.b" { Ok(()) } else { Err(format!("{id} is part of the system")) }
    }
    fn stop(&self, id: &str) -> u32 {
        if id == "com.b" { 2 } else { 0 }
    }
    fn start(&self, id: &str) -> Option<u32> {
        (id == "com.a").then_some(7)
    }
    fn front(&self, pid: u32) -> bool {
        pid == 7
    }
    fn home(&self) {
        SYSTEM_CALLS.lock().unwrap().0 += 1;
    }
    fn recents(&self) {
        SYSTEM_CALLS.lock().unwrap().1 += 1;
    }
    fn info(&self, key: &str) -> Option<String> {
        Some(match key {
            "wifi.channel" => "11".into(),
            // charged to 90, then 3 points in the last 15 minutes
            "battery.level" => "84".into(),
            "battery.mv" => "3912".into(),
            "battery.status" => "discharging".into(),
            "battery.history" => "60+,75+,90+,90,89,88,87".into(),
            _ => return None,
        })
    }
    fn setting(&self, key: &str) -> Option<String> {
        (key == "brightness").then(|| SETTING.lock().unwrap().clone())
    }
    /// 2026-11-26 14:05:09.250 UTC when `Vm::now` is 0
    fn wall_offset_us(&self) -> i64 {
        849_017_109_250_000
    }
    /// (its frames' count kept: a sound's id is where)
    fn sound_load(&self, _pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
        let mut l = LOADED.lock().unwrap();
        l.push(pcm.frames.len());
        l.len() as u32
    }
    /// (stream 5 plays, whatever is asked)
    fn sound_play(&self, pid: u32, sound: u32, volume: f32, looping: bool) -> u32 {
        let frames = LOADED.lock().unwrap()[sound as usize - 1];
        SOUNDS.lock().unwrap().push(format!("play {pid} {frames} {volume} {looping}"));
        5
    }
    fn sound_stop(&self, pid: u32, id: u32) {
        SOUNDS.lock().unwrap().push(format!("stop {pid} {id}"));
    }
    fn sound_playing(&self, id: u32) -> bool {
        id == 5
    }
    fn set_setting(&self, key: &str, value: &str) -> bool {
        let ok = key == "brightness" && value.parse::<u8>().is_ok_and(|b| b <= 100);
        if ok {
            *SETTING.lock().unwrap() = value.into();
        }
        ok
    }
}

/// What `FakeSystem` was asked to play.
static SOUNDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[test]
fn sounds() {
    let fw = framework();
    let src = r#"
        class Program {
            void Main() {
                Sound s = Sound.Load("a.wav");
                Debug.Print(s.Millis);
                if (Sound.Load("none.wav") == null) { Debug.Print(1); }
                if (Sound.Load("bad.wav") == null) { Debug.Print(2); }
                Sound t = Sound.Tone(440, 250);
                Debug.Print(t.Millis);
                int id = t.Play(0.5);
                Debug.Print(id);
                if (Sound.IsPlaying(id)) { Debug.Print(3); }
                Sound.Stop(id);
                Debug.Print(s.Play(loop: true));
                Debug.Print(Sound.FromBytes(Resource.Read("a.wav")).Millis);
            }
        }
    "#;
    // 100 ms of mono 16-bit at 24 kHz
    let mut wav = Vec::new();
    let body = vec![0u8; 2400 * 2];
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + body.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for v in [16u32, 1 | 1 << 16, 24_000, 48_000, 2 | 16 << 16] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
    wav.extend_from_slice(&body);
    let mut app = build_pkg("com.app", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
    let res = |name: &str, data: &[u8]| ferrite_format::module::Resource {
        name: name.into(),
        data: data.to_vec(),
    };
    app.resources = vec![res("a.wav", &wav), res("bad.wav", b"RIFF    WAVE")];
    let run = |system: bool| {
        let mut vm = Vm::new(load(vec![fw.clone(), app.clone()]).unwrap(), Limits::default());
        vm.pid = 9;
        if system {
            vm.system = Some(&FAKE_SYSTEM);
        }
        let mut host = Rec::default();
        vm.run_main(&mut host).unwrap();
        host.out
    };
    // no sound here: nothing plays
    assert_eq!(run(false), [100, 1, 2, 250, 0, 0, 100]);
    assert_eq!(run(true), [100, 1, 2, 250, 5, 3, 5, 100]);
    assert_eq!(
        *SOUNDS.lock().unwrap(),
        ["play 9 12000 0.5 false", "stop 9 5", "play 9 4800 1 true"]
    );
}

/// `FakeSystem`'s one setting, "brightness".
static SETTING: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

#[test]
fn settings_service() {
    *SETTING.lock().unwrap() = "40".into();
    let fw = framework();
    let run = |perms: u32, system: bool, src: &str| {
        let app = build_pkg("com.app", src, std::slice::from_ref(&fw), perms, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        if system {
            vm.system = Some(&FAKE_SYSTEM);
        }
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        (host.log, r)
    };
    let read = r#"class Program { void Main() {
        Debug.Log(Settings.Get(Settings.Brightness) + " " + Settings.GetInt("brightness", 7) + " "
            + (Settings.Get("none") == null) + " " + Settings.GetBool("none", true));
        Debug.Log(Device.Info(Device.WifiChannel) + " " + Device.InfoInt(Device.WifiSignal, -1) + " "
            + (Device.Info("none") == null));
    } }"#;
    // reading needs nothing; without a system there are none
    assert_eq!(run(0, true, read), (vec!["40 40 true true".to_string(), "11 -1 true".to_string()], Ok(())));
    assert_eq!(run(0, false, read), (vec![" 7 true true".to_string(), " -1 true".to_string()], Ok(())));
    let write = r#"class Program { void Main() {
        Debug.Log("" + Settings.SetInt(Settings.Brightness, 75) + " " + Settings.Set("brightness", "x")
            + " " + Settings.Set("none", "1") + " " + Settings.GetInt(Settings.Brightness));
    } }"#;
    assert_eq!(run(permissions::SETTINGS, true, write), (vec!["true false false 75".to_string()], Ok(())));
    // changing one needs the permission
    assert_eq!(run(0, true, write).1, Err(Fault::PermissionDenied));
}

static FAKE_SYSTEM: FakeSystem = FakeSystem;

#[test]
fn wall_clock_and_dates() {
    let fw = framework();
    let run = |system: bool| {
        let src = r#"class Program { void Main() {
            DateTime t = DateTime.UtcNow;
            Debug.Log($"{Clock.Seconds()} {Clock.Fraction()} {t.Text()} {DateTime.DayName(t.DayOfWeek)}");
            Debug.Log($"{DateTime.Now.TimeText(false)} {Clock.ZoneText(Clock.Zone)} {Clock.UntilNextMinute()}");
            Debug.Log($"{DateTime.Of(2024, 2, 29, 23, 59, 59).AddSeconds(1).Text()} {new DateTime(-1).Text()}");
            Debug.Log($"{DateTime.Of(2068, 1, 19).DateText()} {DateTime.ToSeconds(2000, 1, 32, 0, 0, 0)}");
        } }"#;
        let app = build_pkg("com.app", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        if system {
            vm.system = Some(&FAKE_SYSTEM);
        }
        let mut host = Rec::default();
        vm.run_main(&mut host).unwrap();
        host.log
    };
    assert_eq!(
        run(true),
        [
            "849017109 250 2026-11-26 14:05:09 Thursday",
            "2:05 PM UTC+00:00 50750",
            "2024-03-01 00:00:00 1999-12-31 23:59:59",
            "January 19, 2068 2678400",
        ]
    );
    // without a system the clock starts at 2000
    assert_eq!(run(false)[0], "0 0 2000-01-01 00:00:00 Saturday");
}

#[test]
fn system_services() {
    let src = r#"class Program { void Main() {
        string[] apps = System.Apps();
        Debug.Print(apps.Length);
        for (int i = 0; i < apps.Length; i++) { Debug.Log(apps[i] + "=" + System.Label(apps[i])); }
        Debug.Log("[" + System.Label("none") + "]");
        Debug.Print(System.Start("com.a"));
        Debug.Print(System.Start("com.zz"));
        Debug.Print(System.Front(7) ? 1 : 0);
        Debug.Print(System.Front(8) ? 1 : 0);
        System.Home();
        System.Recents();
        System.Recents();
    } }"#;
    let fw = framework();
    let run_with = |perms: u32, system: bool| {
        let app = build_pkg("com.app", src, std::slice::from_ref(&fw), perms, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        if system {
            vm.system = Some(&FAKE_SYSTEM);
        }
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        (host.out, host.log, r)
    };
    let (out, log, r) = run_with(permissions::APPS, true);
    r.unwrap();
    assert_eq!(out, [2, 7, -1, 1, 0]);
    assert_eq!(log, ["com.a=App A", "com.b=com.b", "[]"]);
    assert_eq!(*SYSTEM_CALLS.lock().unwrap(), (1, 2));
    // without a system: no apps, nothing starts
    let (out, _, r) = run_with(permissions::APPS, false);
    r.unwrap();
    assert_eq!(out, [0, -1, -1, 0, 0]);
    // without the permission: none of it
    assert_eq!(run_with(0, true).2, Err(Fault::PermissionDenied));
}

#[test]
fn package_manager() {
    let fw = framework();
    let run = |id: &str, perms: u32, src: &str| {
        let app = build_pkg(id, src, std::slice::from_ref(&fw), perms, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        vm.system = Some(&FAKE_SYSTEM);
        vm.files = Some(&FAKE_FILES);
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        (host.log, r)
    };
    FILES.lock().unwrap().push(("com.b".into(), "x.prefs".into(), vec![0; 700]));
    // reading needs nothing
    let read = r#"class Program { void Main() {
        Debug.Log(string.Join(",", PackageManager.GetPackageIds()));
        foreach (PackageInfo p in PackageManager.GetInstalledPackages()) {
            Debug.Log($"{p.Id} {p.Label} v{p.Version} {p.IsApp} {p.Window} [{string.Join(",", p.Permissions)}] "
                + $"[{string.Join(",", p.Requires)}] {p.IsSystem} {p.IsInstalled} {p.IsUpdate} {p.CanUninstall} "
                + $"{PackageInfo.SizeText(p.Size)} {p.DataSize}/{p.DataFiles} {p.Pids.Length} {p.IsLaunchable}");
        }
        Debug.Log(string.Join(",", System.Apps()) + " " + (PackageManager.GetPackageInfo("none") == null));
        Debug.Log("" + PackageManager.GetPackageInfo("com.a").HasPermission("settings"));
    } }"#;
    let (log, r) = run("com.app", 0, read);
    r.unwrap();
    assert_eq!(
        log,
        [
            "com.a,com.lib,com.bar,com.b",
            "com.a App A v1 true app [internet,settings] [com.lib@2] true false false false 1 KB 0/0 0 true",
            "com.lib com.lib v1 false app [] [] true false false false 1 KB 0/0 0 false",
            "com.bar com.bar v1 true statusbar [] [] true false false false 1 KB 0/0 0 false",
            "com.b com.b v3 true app [] [] true true true true 2.4 MB 700/1 2 true",
            "com.a,com.b true",
            "true",
        ]
    );
    // changing needs the permission `packages`; not to itself
    let change = r#"class Program { void Main() {
        Debug.Log(PackageManager.Uninstall("com.a") + " " + (PackageManager.Uninstall("com.b") == null) + " "
            + PackageManager.Uninstall("com.app"));
        Debug.Log($"{PackageManager.ForceStop("com.b")} {PackageManager.ForceStop("com.a")} "
            + $"{PackageManager.ClearData("com.b")} {PackageManager.GetPackageInfo("com.b").DataFiles} "
            + $"{PackageManager.ClearData("none")}");
    } }"#;
    let (log, r) = run("com.app", permissions::PACKAGES, change);
    r.unwrap();
    assert_eq!(
        log,
        ["com.a is part of the system true an app can't remove itself", "2 0 true 0 false"]
    );
    assert_eq!(run("com.app", 0, change).1, Err(Fault::PermissionDenied));
}

#[test]
fn battery() {
    let fw = framework();
    let src = r#"class Program { void Main() {
        bool[] c = new bool[Battery.HistoryLength()];
        int[] h = Battery.History(c);
        Debug.Log($"{Battery.Level} {Battery.Millivolts} {Battery.Status == Battery.Discharging} {Battery.IsPlugged}");
        Debug.Log($"{h.Length} {h[0]} {c[0]} {h[3]} {c[3]} {Battery.SampleMinutes} {Battery.MinutesLeft()}");
    } }"#;
    let run = |system: bool| {
        let app = build_pkg("com.app", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        if system {
            vm.system = Some(&FAKE_SYSTEM);
        }
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        (host.log, r)
    };
    let (log, r) = run(true);
    r.unwrap();
    // 3 points in 15 minutes: 84 more in 420
    assert_eq!(log, ["84 3912 true false", "7 60 true 90 false 5 420"]);
    // without a system: unknown, no history (h[0] then throws)
    let (log, r) = run(false);
    assert!(matches!(r, Err(Fault::Thrown(_))), "{r:?}");
    assert_eq!(log, ["-1 -1 false false"]);
}

#[test]
fn clipboard_and_keys() {
    let fw = framework();
    let src = r#"class Program { void Main() {
        Debug.Log("" + (Clipboard.Text == null) + " " + Clipboard.HasText);
        Clipboard.Text = "héllo";
        Debug.Log(Clipboard.Text + " " + Clipboard.HasText);
        int k = 'c' | Input.Ctrl;
        Debug.Log($"{Input.Code(k) == 'c'} {Input.HasCtrl(k)} {Input.HasShift(k)} {Input.IsChar(k)} "
            + $"{Input.HasShift(Input.KeyLeft | Input.Shift)} {Input.IsChar('c')}");
    } }"#;
    let app = build_pkg("com.app", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
    // no system: the process's own clipboard
    let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
    let mut host = Rec::default();
    vm.run_main(&mut host).map_err(|f| f.fault).unwrap();
    assert_eq!(host.log, ["true false", "héllo true", "true true false false true true"]);
    assert_eq!(vm.clip.as_deref(), Some("héllo"));
}

/// `app_files`' store: (app, name) -> bytes.
static FILES: std::sync::Mutex<Vec<(String, String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());

struct FakeFiles;

impl ferrite_vm::Files for FakeFiles {
    fn read(&self, app: &str, name: &str) -> Option<Vec<u8>> {
        let f = FILES.lock().unwrap();
        f.iter().find(|e| e.0 == app && e.1 == name).map(|e| e.2.clone())
    }
    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool {
        let mut f = FILES.lock().unwrap();
        f.retain(|e| !(e.0 == app && e.1 == name));
        f.push((app.into(), name.into(), data.to_vec()));
        true
    }
    fn delete(&self, app: &str, name: &str) -> bool {
        let mut f = FILES.lock().unwrap();
        let n = f.len();
        f.retain(|e| !(e.0 == app && e.1 == name));
        f.len() != n
    }
    fn list(&self, app: &str) -> Vec<String> {
        let f = FILES.lock().unwrap();
        f.iter().filter(|e| e.0 == app).map(|e| e.1.clone()).collect()
    }
    fn read_at(&self, app: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let f = FILES.lock().unwrap();
        let d = &f.iter().find(|e| e.0 == app && e.1 == name)?.2;
        let start = (offset as usize).min(d.len());
        Some(d[start..(start + len).min(d.len())].to_vec())
    }
    fn write_at(&self, app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
        let mut f = FILES.lock().unwrap();
        if !f.iter().any(|e| e.0 == app && e.1 == name) {
            f.push((app.into(), name.into(), Vec::new()));
        }
        let d = &mut f.iter_mut().find(|e| e.0 == app && e.1 == name).unwrap().2;
        let end = offset as usize + data.len();
        if d.len() < end {
            d.resize(end, 0);
        }
        d[offset as usize..end].copy_from_slice(data);
        true
    }
    fn set_len(&self, app: &str, name: &str, len: u64) -> bool {
        self.write_at(app, name, 0, &[]);
        let mut f = FILES.lock().unwrap();
        f.iter_mut().find(|e| e.0 == app && e.1 == name).unwrap().2.resize(len as usize, 0);
        true
    }
}

static FAKE_FILES: FakeFiles = FakeFiles;

#[test]
fn app_files() {
    let fw = framework();
    let run = |id: &str, src: &str, files: bool| {
        let app = build_pkg(id, src, std::slice::from_ref(&fw), 0, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        if files {
            vm.files = Some(&FAKE_FILES);
        }
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        r.unwrap();
        host.log
    };
    let first = r#"class Program { void Main() {
        Debug.Log("" + (Files.Read("a.txt") == null));
        Debug.Log("" + Files.WriteText("a.txt", "héllo"));
        Debug.Log(Files.ReadText("a.txt") + " " + Files.Read("a.txt").Length);
        byte[] b = new byte[3];
        b[0] = 1; b[2] = 255;
        Files.Write("b.bin", b);
        Debug.Log(string.Join(",", Files.List()));
        try { Files.Read("../x"); } catch (ArgumentException e) { Debug.Log(e.Message); }
        try { Files.Read("A.txt"); } catch (ArgumentException e) { Debug.Log(e.Message); }
        try { Files.Write("a.new", b); } catch (ArgumentException e) { Debug.Log(e.Message); }
        Preferences p = new Preferences("settings");
        Debug.Log("" + p.Count + " " + p.GetInt("n", 7) + " " + p.GetString("s", "-"));
        p.PutInt("n", 42).PutString("s", "a=b\\c\nd").PutString("k=\\\n", "v").PutBool("on", true)
            .PutFloat("f", 1.5f).PutString("gone", "x").Remove("gone");
        Debug.Log("" + p.Save() + " " + p.Count);
        Debug.Log(Files.ReadText("settings.prefs").Replace("\n", "|"));
    } }"#;
    let log = run("com.one", first, true);
    assert_eq!(
        log,
        [
            "true",
            "true",
            "héllo 6",
            "a.txt,b.bin",
            "Not a file name: '../x'",
            "Not a file name: 'A.txt'",
            "Not a file name: 'a.new'",
            "0 7 -",
            "true 5",
            r"n=42|s=a=b\\c\nd|k\=\\\n=v|on=true|f=1.5|",
        ]
    );
    // another run of the same app: as it left them
    let second = r#"class Program { void Main() {
        Preferences p = new Preferences("settings");
        Debug.Log(string.Join(",", p.Keys));
        Debug.Log("" + p.GetInt("n") + " " + p.GetBool("on") + " " + p.GetFloat("f") + " "
            + (p.GetString("s") == "a=b\\c\nd") + " " + p.GetString("k=\\\n") + " " + p.GetInt("s", -1));
        p.Clear().Save();
        Debug.Log("" + Files.Delete("b.bin") + Files.Delete("b.bin") + " " + string.Join(",", Files.List()));
    } }"#;
    assert_eq!(
        run("com.one", second, true),
        ["n,s,k=\\\n,on,f", "42 true 1.5 true v -1", "truefalse a.txt"]
    );
    // another app doesn't see them; without a place nothing is kept
    let other = r#"class Program { void Main() {
        Debug.Log(string.Join(",", Files.List()) + "|" + Files.WriteText("x", "y") + "|" + (Files.ReadText("x") == null));
    } }"#;
    assert_eq!(run("com.two", other, true), ["|true|false"]);
    assert_eq!(run("com.three", other, false), ["|false|true"]);
}

#[test]
fn chars() {
    let out = logs(
        "class Program {
            char Next(char c) { return (char)(c + 1); }
            void Main() {
                char c = 'a';
                Debug.Log(\"\" + c + Next(c) + 'ğ');   // a char appends as text
                int code = c;                          // widens to int
                Debug.Print(code);
                c++;
                Debug.Print(c - 'a');                  // arithmetic gives ints
                Debug.Log(\"\" + (c > 'a') + (c == 'b') + ('z' - 'a' == 25));
                string s = \"şık\";
                Debug.Print(s.Length);
                Debug.Log(\"\" + s[0] + s[2]);
                string back = \"\";
                foreach (char x in s) back = x + back;
                Debug.Log(back);
                char[] cs = new char[] { 'h', 'é' };
                Debug.Log(string.FromChars(cs) + \"|\" + string.FromChars(\"ab\".ToChars()));
                Debug.Log(c.ToString() + 'Z'.ToLower() + char.ToUpper('ç') + 'ß'.ToUpper());
                Debug.Log(\"\" + '7'.IsDigit() + 'x'.IsDigit() + 'ı'.IsLetter() + ' '.IsWhiteSpace()
                    + 'A'.IsUpper() + 'a'.IsLower());
                float f = 'A';
                Debug.Log(\"\" + f + \" \" + (int)'€' + \" \" + (char)8364);
            }
        }",
    );
    assert_eq!(
        out,
        [
            "abğ",
            "truetruetrue",
            "şk",
            "kış",
            "hé|ab",
            "bzÇß",
            "truefalsetruetruetruetrue",
            "65 8364 €",
        ]
    );
    let nums =
        main("char c = 'a'; Debug.Print(c); c += 2; Debug.Print(c); Debug.Print(\"şık\".Length);");
    assert_eq!(nums, vec![97, 99, 3]);
}

#[test]
fn string_methods() {
    let out = logs(
        "class Program {
            void Main() {
                string s = \"  Merhaba, dünya  \";
                string t = s.Trim();
                Debug.Log(\"[\" + t + \"]\");
                Debug.Log(t.Substring(0, 7) + \"|\" + t.Substring(9, 5));
                Debug.Log(\"\" + t.IndexOf(\"dünya\") + \" \" + t.IndexOf(\"x\") + \" \" + \"a.b.c\".LastIndexOf(\".\"));
                Debug.Log(\"\" + t.Contains(\"aba\") + t.StartsWith(\"Mer\") + t.EndsWith(\"x\"));
                Debug.Log(t.ToUpper() + \" \" + t.ToLower());
                Debug.Log(\"a-b-c\".Replace(\"-\", \" + \"));
                string[] parts = \"x,yy,,z\".Split(',');
                Debug.Log(\"\" + parts.Length + \":\" + string.Join(\"/\", parts));
                Debug.Log(\"\" + \"a\".CompareTo(\"b\") + \"b\".CompareTo(\"a\") + \"a\".CompareTo(\"a\"));
                Debug.Log(\"7\".PadLeft(3, '0') + \"|\" + \"ab\".PadRight(4, '.') + \"|\");
                Debug.Log(\"\" + string.IsNullOrEmpty(null) + string.IsNullOrEmpty(\"\") + String.IsNullOrEmpty(\"a\"));
                int n = int.Parse(\" 42 \") + Int.Parse(\"-2\");
                float f = float.Parse(\"1.5\");
                Debug.Log(n.ToString() + \" \" + f.ToString() + \" \" + true.ToString() + \" \" + int.Max(3, 9));
                Debug.Log(\"\" + \"abc\".Substring(1, 2).ToUpper().Length);
            }
        }",
    );
    assert_eq!(
        out,
        [
            "[Merhaba, dünya]",
            "Merhaba|dünya",
            "9 -1 3",
            "truetruefalse",
            "MERHABA, DÜNYA merhaba, dünya",
            "a + b + c",
            "4:x/yy//z",
            "-110",
            "007|ab..|",
            "truetruefalse",
            "40 1.5 true 9",
            "2",
        ]
    );
}

/// Exceptions: `throw` / `try` / `catch` / `finally` across calls, the
/// VM's faults as the framework's exceptions, the first `catch` that takes
/// one, `finally` on every way out (and once: not again for what its own
/// copy throws), `throw;`, through a delegate, a captured exception, an
/// uncaught one; the compiler's and the loader's checks.
#[test]
fn exceptions() {
    let src = r#"
        class MyError : Exception {
            public int Code;
            public MyError(string m, int code) : base(m) { Code = code; }
        }
        class Program {
            void Deep(int n) { if (n == 0) { throw new MyError("deep", 42); } Deep(n - 1); }
            int Div(int a, int b) { return a / b; }
            int Fails() { throw new InvalidOperationException("no"); }
            int WithFinally() {
                int x = 1;
                try { x = 2; return x; } finally { x = 3; Debug.Log("finally after return"); }
            }
            int Nested() {
                int n = 0;
                try {
                    try { return 10; }
                    finally { n++; Debug.Log("inner"); throw new MyError("from finally", n); }
                } catch (MyError e) { Debug.Log($"caught {e.Message} {e.Code}"); return e.Code; }
                finally { Debug.Log("outer"); }
            }
            void Main() {
                try { Deep(5); } catch (MyError e) { Debug.Log($"caught {e.Message} {e.Code}"); }
                try { Div(1, 0); } catch (NullReferenceException) { Debug.Log("wrong"); } catch (ArithmeticException e) { Debug.Log($"arith: {e.Message}"); } catch { Debug.Log("wrong too"); }
                try { string s = null; Debug.Print(s.Length); } catch (Exception e) { Debug.Log($"null: {e.Message}"); }
                try { int[] a = new int[2]; a[5] = 1; } catch (IndexOutOfRangeException) { Debug.Log("index"); }
                try { int.Parse("x"); } catch (FormatException e) { Debug.Log($"format: {e.Message}"); }
                try { byte.Parse("300"); } catch (OverflowException e) { Debug.Log($"overflow: {e.Message}"); }
                try { new int[-1].Length.ToString(); } catch (OverflowException) { Debug.Log("negative"); }
                try { Fails(); } catch (Exception e) { Debug.Log(e.ToString()); }
                Debug.Print(WithFinally());
                Debug.Print(Nested());
                for (int i = 0; i < 4; i++) {
                    try {
                        if (i == 1) { continue; }
                        if (i == 3) { break; }
                        Debug.Log($"body {i}");
                    } finally { Debug.Log($"finally {i}"); }
                }
                try {
                    try { throw new InvalidOperationException(); }
                    catch (ArgumentException) { Debug.Log("wrong"); }
                    finally { Debug.Log("inner finally"); }
                } catch (Exception e) { Debug.Log($"outer: {e.Message}"); }
                try {
                    try { throw new MyError("again", 7); }
                    catch (MyError e) { Debug.Log("rethrow"); throw; }
                } catch (MyError e) { Debug.Log($"got {e.Code}"); }
                Action later = null;
                try { throw new MyError("kept", 9); } catch (MyError e) { later = () => Debug.Log($"later {e.Code}"); }
                later();
                Action bad = () => { throw new ArgumentNullException(); };
                try { bad(); } catch (ArgumentException e) { Debug.Log($"through a delegate: {e.Message}"); }
                try { throw null; } catch (NullReferenceException) { Debug.Log("throw null"); }
                try { Debug.Log("no throw"); } catch { Debug.Log("never"); } finally { Debug.Log("done"); }
                Debug.Log("end");
                throw new MyError("uncaught", 1);
            }
        }"#;
    let (h, r, vm) = run_src(src);
    assert_eq!(
        h.log,
        [
            "caught deep 42",
            "arith: Attempted to divide by zero.",
            "null: Object reference not set to an instance of an object.",
            "index",
            "format: The input string was not in a correct format.",
            "overflow: Value was either too large or too small for an unsigned byte.",
            "negative",
            "no",
            "finally after return",
            "inner",
            "caught from finally 1",
            "outer",
            "body 0",
            "finally 0",
            "finally 1",
            "body 2",
            "finally 2",
            "finally 3",
            "inner finally",
            "outer: Operation is not valid due to the current state of the object.",
            "rethrow",
            "got 7",
            "later 9",
            "through a delegate: Value cannot be null.",
            "throw null",
            "no throw",
            "done",
            "end",
        ]
    );
    assert_eq!(h.out, [2, 1]);
    let f = r.unwrap_err();
    assert!(
        vm.fault_text(f)
            .starts_with("uncaught MyError: uncaught in Program.Main at "),
        "{}",
        vm.fault_text(f)
    );
    for (src, want) in [
        ("throw 1;", "`throw` takes an `Exception`, not `int`"),
        ("try { } catch (string s) { }", "a `catch` takes an `Exception`"),
        ("throw;", "`throw;` (again) is only for a `catch`"),
        ("try { } finally { return; }", "a `finally` can't `return`"),
        ("while (true) { try { } finally { break; } }", "a `finally` can't be left"),
        ("try { }", "a `try` needs a `catch` or a `finally`"),
    ] {
        let e = error(&format!("class Program {{ void Main() {{ {src} }} }}"));
        assert!(e.contains(want), "{src}: {e}");
    }
    let e = error("class Program { int F() { try { return 1; } catch { } } void Main() { } }");
    assert!(e.contains("not all code paths return a value"), "{e}");
    // ok: a loop in a `finally`, a method that only throws
    build("class Program { int F() { throw new Exception(); } void Main() { try { } finally { for (int i = 0; i < 2; i++) { break; } } } }").unwrap();
    // the loader: a handler past the code, or into a register of ints
    let fw = framework();
    let good = build_app(
        "class Program { void Main() { try { Debug.Log(\"x\"); } catch (Exception e) { } } }",
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let main = good.methods.iter().position(|m| !m.handlers.is_empty()).unwrap();
    for bad in [
        |h: &mut ferrite_format::module::Handler, len: usize| h.end = len as u16 + 1,
        |h: &mut ferrite_format::module::Handler, _| h.target = h.start + 1,
        |h: &mut ferrite_format::module::Handler, _| h.class = 9999,
    ] {
        let mut m = good.clone();
        let len = m.methods[main].code.len();
        bad(&mut m.methods[main].handlers[0], len);
        assert!(load(vec![fw.clone(), m]).is_err());
    }
    let mut m = good.clone();
    let regs = m.methods[main].regs as usize;
    m.methods[main].ref_regs = vec![0; regs.div_ceil(8)];
    m.methods[main].ref_regs[0] = 1;
    assert!(load(vec![fw.clone(), m]).is_err());
    load(vec![fw, good]).unwrap();
}

/// `byte` and packed `byte[]`: wrapping, casts, constants, widening,
/// `foreach`, compound assignment on elements, UTF-8, the memory it
/// takes, and its faults.
#[test]
fn bytes_and_byte_arrays() {
    let out = logs(
        r#"
        class Program {
            byte field = 200;
            int Sum(byte[] bs) { int s = 0; foreach (byte b in bs) { s += b; } return s; }
            byte Half(byte b = 10) { return (byte)(b / 2); }
            void Main() {
                byte[] a = new byte[10];
                Debug.Log($"{a.Length} {a[9]}");
                for (int i = 0; i < a.Length; i++) { a[i] = (byte)(i * 30); }
                Debug.Log($"{a[0]} {a[5]} {a[9]} sum={Sum(a)}");
                byte b = 255; b++; Debug.Log($"{b}"); b--; Debug.Log($"{b}"); b += 10; Debug.Log($"{b}");
                a[3] += 250; a[4]++; Debug.Log($"{a[3]} {a[4]} {a[2]} {a[5]}");
                int x = a[9] + 1000; float f = a[9];
                Debug.Log($"{x} {f} {(byte)300} {(byte)-1} {(byte)3.9} {(char)(byte)65}");
                byte[] lit = new byte[] { 1, 2, 0xff, 128, 7 };
                Debug.Log($"{lit[2]:X2} {lit[3].ToString("x2")} {field} {Half()} {Half(51)} {byte.Parse("77")}");
                byte[] u = "şü€".ToUtf8();
                Debug.Log($"{u.Length} {u[0]:X2} {string.FromUtf8(u)} [{string.FromUtf8(new byte[] { 0xff, 65 })}]");
                byte[][] jag = new byte[2][]; jag[1] = lit;
                Debug.Log($"{jag[1][4]} {(a[1] == 30)} {(a[1] < a[2])} {-a[1]}");
            }
        }"#,
    );
    assert_eq!(
        out,
        [
            "10 0",
            "0 150 14 sum=1094",
            "0",
            "255",
            "9",
            "84 121 60 150",
            "1014 14 44 255 3 A",
            "FF 80 200 5 25 77",
            "7 C5 şü€ [\u{fffd}A]",
            "7 true true -30",
        ]
    );
    // four to a word: 4000 bytes in about 1000 words
    let (_, r, vm) = exec(
        "class Program { byte[] keep; void Main() { keep = new byte[4000]; } }",
        Limits::default(),
    );
    r.unwrap();
    let (_, r, vm_ints) = exec(
        "class Program { int[] keep; void Main() { keep = new int[4000]; } }",
        Limits::default(),
    );
    r.unwrap();
    let (b, i) = (vm.heap.stats().used_words, vm_ints.heap.stats().used_words);
    assert!(i - b > 2990 && i - b < 3010, "bytes {b}, ints {i}");
    let limits = Limits::default();
    let f = |body: &str| {
        fault(
            &format!("class Program {{ void Main() {{ {body} }} }}"),
            limits,
        )
    };
    assert_eq!(f("byte[] a = new byte[3]; a[3] = 1;"), Fault::IndexOutOfRange);
    assert_eq!(f("byte[] a = new byte[3]; Debug.Print(a[-1]);"), Fault::IndexOutOfRange);
    assert_eq!(f("byte[] a = null; Debug.Print(a[0]);"), Fault::NullReference);
    assert_eq!(f("byte[] a = new byte[-1];"), Fault::NegativeSize);
    for (src, want) in [
        ("byte b = 256;", "expected `byte`, found `int`"),
        ("int i = 1; byte b = i;", "expected `byte`, found `int`"),
        ("byte[] a = new int[1];", "expected `byte[]`"),
    ] {
        let e = error(&format!("class Program {{ void Main() {{ {src} }} }}"));
        assert!(e.contains(want), "{src}: {e}");
    }
}

/// `$"..."`: holes of every kind, widths, formats, `{{ }}`, an object's
/// `ToString()` (null: ""), left-to-right order; number formats;
/// `StringBuilder`.
#[test]
fn interpolated_strings_and_string_builders() {
    let out = logs(
        r#"
        class Point {
            public int X; public int Y;
            public Point(int x, int y) { X = x; Y = y; }
            public string ToString() { return $"({X}, {Y})"; }
        }
        class Program {
            void Main() {
                int n = 42; float f = 3.14159; bool b = true; char c = 'ğ';
                string s = "dünya"; string none = null; Point p = new Point(1, -2); Point q = null;
                Debug.Log($"merhaba {s}! n={n} f={f:F2} b={b} c={c}");
                Debug.Log($"[{n,5}] [{n,-5}] [{f,8:F3}] [{s,7}] [{none}] [{none,3}]");
                Debug.Log($"{n:D4} {255:X} {255:x4} {1234567:N0} {0.256:P1} {2.5:F0} {{lit}} \"q\"");
                Debug.Log($"{p} [{q}] {p,10} {(n > 40 ? "big" : "small")} {n}{n} {new int[] {7}[0]}");
                int i = 1;
                Debug.Log($"{i}{i++}{i}");
                Debug.Log($"" + $"plain" + n.ToString() + f.ToString("N3") + n.ToString("X2"));
                StringBuilder sb = new StringBuilder("a");
                for (int k = 0; k < 20; k++) { sb.Append($"{k},"); }
                sb.AppendChar('ç').AppendLine("!").Insert(1, "<>").Remove(0, 1);
                Debug.Log(sb.ToString());
                Debug.Log($"{sb.Length} {sb.ToString().Length}");
                Debug.Log(new StringBuilder().ToString() + "|" + sb.Clear().Append("x").Append(null).ToString() + sb.Length);
            }
        }"#,
    );
    assert_eq!(
        out,
        [
            "merhaba dünya! n=42 f=3.14 b=true c=ğ",
            "[   42] [42   ] [   3.142] [  dünya] [] [   ]",
            "0042 FF 00ff 1,234,567 25.6% 3 {lit} \"q\"",
            "(1, -2) []    (1, -2) big 4242 7",
            "112",
            "plain423.1422A",
            "<>0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,ç!\n",
            "55 55",
            "|x1",
        ]
    );
    let limits = Limits::default();
    let f = |body: &str| {
        fault(
            &format!("class Program {{ void Main() {{ {body} }} }}"),
            limits,
        )
    };
    assert_eq!(f("Debug.Log($\"{1:Q}\");"), Fault::Format);
    assert_eq!(f("Debug.Log($\"{1.5:D2}\");"), Fault::Format);
    for (src, want) in [
        ("Debug.Log($\"{}\");", "an empty `{}`"),
        ("Debug.Log($\"a } b\");", "a `}` alone"),
        ("Debug.Log($\"{1,x}\");", "a hole's width is a number"),
        ("Debug.Log($\"{1 2}\");", "the end of the hole"),
        ("Debug.Log($\"{1\");", "unterminated literal"),
        ("Program p = null; Debug.Log($\"{p}\");", "has no `string ToString()`"),
    ] {
        let e = error(&format!("class Program {{ void Main() {{ {src} }} }}"));
        assert!(e.contains(want), "{src}: {e}");
    }
}

#[test]
fn string_faults_and_errors() {
    let limits = Limits::default();
    let f = |body: &str| {
        fault(
            &format!("class Program {{ void Main() {{ {body} }} }}"),
            limits,
        )
    };
    assert_eq!(
        f("Debug.Log(\"abc\".Substring(2, 2));"),
        Fault::IndexOutOfRange
    );
    assert_eq!(
        f("Debug.Log(\"abc\".Substring(-1, 1));"),
        Fault::IndexOutOfRange
    );
    assert_eq!(f("int n = int.Parse(\"12a\");"), Fault::Format);
    assert_eq!(
        f("string s = null; Debug.Log(s.Trim());"),
        Fault::NullReference
    );
    assert_eq!(f("Debug.Print(\"şı\"[2]);"), Fault::IndexOutOfRange);
    let cases: &[(&str, &str)] = &[
        (
            "class Program { void Main() { \"a\".Foo(); } }",
            "`string` has no method `Foo`",
        ),
        (
            "class Program { void Main() { int x = 1; x.Trim(); } }",
            "`int` has no method `Trim`",
        ),
        (
            "class Program { void Main() { \"a\".Substring(1); } }",
            "`Substring` takes 2 argument(s), given 1",
        ),
        (
            "class Program { void Main() { char c = 65; } }",
            "expected `char`, found `int`",
        ),
        (
            "class Program { void Main() { string s = \"a\"; s[0] = 'b'; } }",
            "",
        ),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}\n  expected `{want}`, got: {e}");
    }
}

/// The VM's own natives check their declared signatures.
#[test]
fn intrinsic_signatures_are_checked() {
    let bad = build_lib(
        "namespace Ferrite; public class String { public static extern int Trim(string s); }",
        &[],
        "ferrite.framework",
    );
    let e = load(vec![bad]).err().unwrap();
    assert!(matches!(e, LoadError::BadMethod { .. }), "{e:?}");
}

/// Immediate forms (`addi`...`ushri`) and compare-and-branch (`jeq`...,
/// `jeqi`...): every operator with a constant right operand (16-bit and
/// wider, so both forms), a variable one and a constant left one, over
/// values around the 16-bit and 32-bit edges, against Rust's wrapping
/// arithmetic.
#[test]
fn immediates_and_compare_branches() {
    let xs = [
        i32::MIN,
        -32769,
        -32768,
        -5,
        -1,
        0,
        1,
        7,
        32767,
        32768,
        i32::MAX,
    ];
    let ks = [-32768, -32767, -3, -1, 1, 2, 31, 32, 32767, 32768, 70000];
    type Arith = (&'static str, fn(i32, i32) -> i32);
    type Cmp = (&'static str, fn(i32, i32) -> bool);
    let arith: [Arith; 11] = [
        ("+", i32::wrapping_add),
        ("-", i32::wrapping_sub),
        ("*", i32::wrapping_mul),
        ("/", i32::wrapping_div),
        ("%", i32::wrapping_rem),
        ("&", |x, k| x & k),
        ("|", |x, k| x | k),
        ("^", |x, k| x ^ k),
        ("<<", |x, k| x.wrapping_shl(k as u32)),
        (">>", |x, k| x.wrapping_shr(k as u32)),
        (">>>", |x, k| (x as u32).wrapping_shr(k as u32) as i32),
    ];
    let cmps: [Cmp; 6] = [
        ("==", |x, k| x == k),
        ("!=", |x, k| x != k),
        ("<", |x, k| x < k),
        ("<=", |x, k| x <= k),
        (">", |x, k| x > k),
        (">=", |x, k| x >= k),
    ];
    // one method per constant (a method's code is at most 64 KiB)
    let (mut methods, mut calls) = (String::new(), String::new());
    let mut want = Vec::new();
    for (i, &k) in ks.iter().enumerate() {
        let mut body = format!("int x; int v = {k}; int y; bool b;\n");
        for &x in &xs {
            body.push_str(&format!("x = {x};\n"));
            for (o, f) in &arith {
                body.push_str(&format!(
                    "Debug.Print(x {o} {k}); Debug.Print(x {o} v); y = x; y {o}= {k}; Debug.Print(y);\n"
                ));
                want.extend([f(x, k); 3]);
            }
            for (o, f) in &cmps {
                body.push_str(&format!(
                    "if (x {o} {k}) Debug.Print(1); else Debug.Print(0);
                     if (x {o} v) Debug.Print(1); else Debug.Print(0);
                     if ({k} {o} x) Debug.Print(1); else Debug.Print(0);
                     if (!(x {o} {k})) Debug.Print(1); else Debug.Print(0);
                     while (x {o} {k}) {{ Debug.Print(2); break; }}
                     b = x {o} {k}; if (b) Debug.Print(1); else Debug.Print(0);\n"
                ));
                let (a, c) = (f(x, k), f(k, x));
                want.extend([a as i32, a as i32, c as i32, !a as i32]);
                if a {
                    want.push(2);
                }
                want.push(a as i32);
            }
        }
        methods.push_str(&format!("void K{i}() {{ {body} }}\n"));
        calls.push_str(&format!("K{i}(); "));
    }
    let src = format!("class Program {{ void Main() {{ {calls} }}\n{methods} }}");
    assert_eq!(run(&src), want);
}

/// Loops with the test at the bottom: `continue` runs the step, `break`
/// leaves, endless forms, nested loops, conditions on chars and nulls.
#[test]
fn loop_shapes() {
    assert_eq!(
        main(
            "int s = 0;
             for (int i = 0; i < 10; i++) { if (i % 3 == 0) continue; if (i == 8) break; s += i; }
             Debug.Print(s);
             int n = 0; while (n < 5) { n++; if (n == 2) continue; s += 100; }
             Debug.Print(s);
             int k = 0; for (;;) { k++; if (k >= 4) break; } Debug.Print(k);
             while (true) { k--; if (k == 0) break; } Debug.Print(k);
             for (int i = 5; i < 3; i++) Debug.Print(-1);
             int t = 0; for (int i = 0; i < 4; i++) for (int j = i; j < 4; j++) t++;
             Debug.Print(t);
             char c = 'a'; int m = 0; while (c <= 'e') { if (c != 'c') m++; c++; } Debug.Print(m);
             string str = null; if (str == null) Debug.Print(7); str = \"x\";
             if (str != null) Debug.Print(8); if (str == null) Debug.Print(-1);
             foreach (char ch in \"hey\") Debug.Print(ch);
             int[] a = new int[3]; a[1] = 4; int q = 0; foreach (int e in a) { if (e == 0) continue; q += e; }
             Debug.Print(q);"
        ),
        vec![1 + 2 + 4 + 5 + 7, 1 + 2 + 4 + 5 + 7 + 400, 4, 0, 10, 4, 7, 8, 104, 101, 121, 4]
    );
}

/// A constant zero divisor still faults at run time (no immediate form).
#[test]
fn constant_zero_divisor_faults() {
    let src = "class Program { void Main() { int x = 5; Debug.Print(x / 0); } }";
    assert_eq!(fault(src, Limits::default()), Fault::DivideByZero);
    let src = "class Program { void Main() { int x = 5; x %= 0; } }";
    assert_eq!(fault(src, Limits::default()), Fault::DivideByZero);
}

/// Calls take their arguments from any register and write the result into
/// the caller's register on return: arguments are still evaluated left to
/// right, each value as it was then.
#[test]
fn call_arguments_and_results() {
    let src = "
        class P {
            public int id;
            public P(int i) { id = i; }
            public int Id(int k) { return id * 10 + k; }
        }
        class Program {
            static int Two(int a, int b) { return a * 100 + b; }
            static int Three(int a, int b, int c) { return a * 10000 + b * 100 + c; }
            static void Nothing(int a) { }
            static int Fact(int n) { return n <= 1 ? 1 : n * Fact(n - 1); }
            void Main() {
                int x = 1;
                Debug.Print(Two(x, x++));          // 1, 1 -> 101
                Debug.Print(Two(x++, x));          // 2, 3 -> 203
                Debug.Print(Two(x, x = 7));        // 3, 7 -> 307
                Debug.Print(Three(x, ++x, x));     // 7, 8, 8
                P p = new P(1);
                Debug.Print(p.Id(5));              // 15
                Debug.Print(Two(Two(1, 2), Two(3, 4)));  // 102 * 100 + 304
                x = Two(x, 1); Debug.Print(x);     // 801
                x = Two(1, x); Debug.Print(x);     // 100 + 801
                Nothing(x);
                Debug.Print(Fact(10));
                int a = 3; int b = 4;
                Debug.Print(Two(b, a));            // swapped order: 403
                Debug.Print(Three(a, a, a));       // 30303
            }
        }";
    assert_eq!(
        run(src),
        vec![
            101,
            203,
            307,
            70808,
            15,
            10200 + 304,
            801,
            901,
            3628800,
            403,
            30303
        ]
    );
}

/// Concatenation, number / char / bool text and equality work on the heap's
/// text directly: lengths in chars, indexing past a non-ASCII part, null as
/// "", extremes; and with a small heap, collections during them.
#[test]
fn string_text_in_the_heap() {
    let src = "
        class Program {
            void Main() {
                string a = \"çé\"; string b = \"x€y\";
                string ab = a + b;
                Debug.Log(ab); Debug.Print(ab.Length); Debug.Print(ab[3]); Debug.Print(ab[4]);
                string n = null;
                Debug.Log(n + n); Debug.Log(n + a); Debug.Log(a + n); Debug.Log(\"\" + \"\");
                Debug.Log(\"i\" + -2147483648 + \" \" + 2147483647 + \" \" + 0 + \" \" + -7);
                Debug.Log(\"c\" + 'ğ' + '€' + true + false);
                Debug.Print((\"ab\" + \"c\" == \"a\" + \"bc\") ? 1 : 0);
                Debug.Print((\"ab\" == \"ac\") ? 1 : 0);
                Debug.Print((n == null) ? 1 : 0);
                Debug.Print((a == n) ? 1 : 0);
                Debug.Print((ab == ab) ? 1 : 0);
                string s = \"\";
                for (int i = 0; i < 300; i++) { s = \"\" + i + \"ş\" + s; if (s.Length > 40) s = \"\"; }
                Debug.Log(s);
            }
        }";
    let logs = logs(src);
    let tail = {
        let mut s = String::new();
        for i in 0..300 {
            s = format!("{i}ş{s}");
            if s.chars().count() > 40 {
                s.clear();
            }
        }
        s
    };
    assert_eq!(
        logs,
        [
            "çéx€y",
            "",
            "çé",
            "çé",
            "",
            "i-2147483648 2147483647 0 -7",
            "cğ€truefalse",
            tail.as_str(),
        ]
    );
    let small = Limits {
        heap_initial_words: 64,
        heap_limit_words: 4096,
        ..Limits::default()
    };
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    let (host, r, vm) = run_both(vec![fw, app], small);
    r.unwrap();
    assert_eq!(host.log, logs);
    // Length, [3] = '€', [4] = 'y', then the equalities
    assert_eq!(host.out, [5, 0x20AC, 'y' as i32, 1, 0, 1, 0, 1]);
    assert!(vm.heap.stats().collections > 0);
}

/// `+` chains: numbers add until a string comes in, then one `concat` of
/// every part (strings, null, ints, chars, bools, floats); evaluation order
/// with assignments inside; chains longer than one instruction's 255 parts.
#[test]
fn concatenation_chains() {
    let long: String = (0..300).map(|i| format!(" + {i}")).collect();
    let src = format!(
        "class Program {{
            static string Id(string s) {{ return s; }}
            void Main() {{
                string n = null;
                Debug.Log(1 + 2 + \"x\");
                Debug.Log(\"x\" + 1 + 2);
                Debug.Log('a' + 1 + \"x\" + 'a' + 1);
                Debug.Log(\"f\" + 2.5 + true + n + 'é' + -3);
                Debug.Log(\"x\" + (1 + 2) + Id(\"y\") + \"z\");
                string s = \"a\";
                Debug.Log(s + (s = \"b\") + s);
                s += 7; s += 'c'; s += \"d\"; Debug.Log(s);
                Debug.Log(\"\"{long});
            }}
        }}"
    );
    let want_long: String = (0..300).map(|i| i.to_string()).collect();
    assert_eq!(
        logs(&src),
        [
            "3x",
            "x12",
            "98xa1",
            "f2.5trueé-3",
            "x3yz",
            "abb",
            "b7cd",
            want_long.as_str()
        ]
    );
    assert!(
        error("class P {} class Program { void Main() { Debug.Log(\"x\" + 1 + new P()); } }")
            .contains("can't add a `P` to a string")
    );
}

/// `new C(args)`: arguments before the instance, in order; the instance
/// goes straight to its destination unless an argument reads it; base
/// constructor arguments; `s = a + b` straight into `s`.
#[test]
fn constructor_arguments() {
    let out = run("class N { public int v; public N next;
             public N(int v, N next) { this.v = v; this.next = next; } }
         class B { public int a; public int b; public B(int a, int b) { this.a = a; this.b = b; } }
         class D : B { public D(int x) : base(x + 1, x * 2) {} }
         class Program {
             int k = 0;
             int Next() { k++; return k; }
             void Main() {
                 N x = new N(1, null);
                 x = new N(2, x);
                 x = new N(x.v + 1, x);
                 Debug.Print(x.v); Debug.Print(x.next.v); Debug.Print(x.next.next.v);
                 N y = new N(Next(), new N(Next(), null));
                 Debug.Print(y.v); Debug.Print(y.next.v);
                 int i = 5;
                 N z = new N(i, new N(i++, null));
                 Debug.Print(z.v); Debug.Print(z.next.v); Debug.Print(i);
                 D d = new D(4);
                 Debug.Print(d.a); Debug.Print(d.b);
                 string s = \"a\"; s = s + i; Debug.Print(s.Length);
             }
         }");
    assert_eq!(out, [3, 2, 1, 1, 2, 5, 5, 6, 5, 8, 2]);
}

/// `Vm::stop` ends an endless program with `Stopped`, threaded or not.
#[test]
fn stop_from_outside() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static ASKED: AtomicU32 = AtomicU32::new(0);
    fn stop() -> bool {
        ASKED.fetch_add(1, Ordering::Relaxed) >= 3
    }
    for threaded in [true, false] {
        ASKED.store(0, Ordering::Relaxed);
        let fw = framework();
        let app = build_app(
            "class Program { void Main() { int i = 0; while (true) { i++; } } }",
            std::slice::from_ref(&fw),
        )
        .unwrap();
        let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
        vm.threaded = threaded;
        vm.stop = Some(stop);
        let r = vm.run_main(&mut Rec::default());
        assert_eq!(r.unwrap_err().fault, Fault::Stopped);
        assert_eq!(ASKED.load(Ordering::Relaxed), 4);
        assert!(vm.steps >= 3 << 20);
    }
}

/// Two programs take turns (`resume` slices), as processes on one core: an
/// endless one doesn't keep the other from finishing, and each keeps its
/// own heap and output.
#[test]
fn programs_take_turns() {
    let fw = framework();
    let spin = build_app(
        "class Program { void Main() { int i = 0; while (true) { i++; if ((i & 65535) == 0) Debug.Print(i); } } }",
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let count = build_app(
        "class Program { void Main() { string s = \"\"; for (int i = 0; i < 20000; i++) { s = \"\" + i; } Debug.Log(s); } }",
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut a = Vm::new(load(vec![fw.clone(), spin]).unwrap(), Limits::default());
    let mut b = Vm::new(load(vec![fw, count]).unwrap(), Limits::default());
    let (mut ha, mut hb) = (Rec::default(), Rec::default());
    a.start().unwrap();
    b.start().unwrap();
    let mut turns = 0;
    loop {
        assert_eq!(a.resume(&mut ha, 10_000).unwrap(), Slice::Yield);
        turns += 1;
        if b.resume(&mut hb, 10_000).unwrap() == Slice::Done {
            break;
        }
    }
    assert_eq!(hb.log, ["19999"]);
    assert!(ha.log.is_empty() && hb.out.is_empty());
    // each slice of the endless one used its whole budget
    assert!(
        turns > 1 && a.steps == turns * 10_000,
        "{turns} turns, {} steps",
        a.steps
    );
    assert!(
        ha.out
            .iter()
            .enumerate()
            .all(|(k, &v)| v == (k as i32 + 1) * 65536)
    );
}

/// The looper: posted work runs after `Main`, by time then posting order;
/// a handler can post again (a timer); lambdas keep what they capture
/// through collections; the app ends when nothing is left.
#[test]
fn looper_runs_posted_work() {
    let (h, r, vm) = run_src(
        r#"
        class Program {
            int ticks;
            void Tick() {
                ticks++;
                Debug.Log("tick " + ticks);
                if (ticks < 3) { Looper.PostDelayed(100, Tick); }
            }
            void Main() {
                Looper.PostDelayed(10, () => Debug.Log("b (10 ms)"));
                Looper.Post(() => Debug.Log("a"));
                Looper.PostDelayed(5, () => Debug.Log("d (5 ms)"));
                Looper.Post(() => Debug.Log("c"));
                Looper.PostDelayed(1, Tick);
                for (int i = 0; i < 5; i++) {
                    string s = "kept " + i;
                    Looper.PostDelayed(400 + i, () => Debug.Log(s));
                }
                // garbage enough for several collections before they run
                string junk = "";
                for (int i = 0; i < 20000; i++) { junk = "x" + i; }
                Debug.Log("main done");
            }
        }
        "#,
    );
    r.unwrap();
    assert_eq!(
        h.log,
        [
            "main done",
            "a",
            "c",
            "tick 1",
            "d (5 ms)",
            "b (10 ms)",
            "tick 2",
            "tick 3",
            "kept 0",
            "kept 1",
            "kept 2",
            "kept 3",
            "kept 4"
        ]
    );
    assert!(vm.heap.stats().collections > 0);
    // virtual time: the last message's
    assert_eq!(vm.now, 404_000);
}

/// `Looper.Quit()` ends the app with work still posted; posting a null or
/// faulting in a handler ends it too.
#[test]
fn looper_quit_and_faults() {
    let (h, r, _) = run_src(
        r#"
        class Program {
            int n;
            void Again() {
                n++;
                Debug.Print(n);
                if (n == 4) { Looper.Quit(); Looper.Post(Again); Debug.Log("after quit"); }
                Looper.PostDelayed(20, Again);
            }
            void Main() { Looper.Post(Again); Looper.PostDelayed(1000, () => Debug.Log("never")); }
        }
        "#,
    );
    r.unwrap();
    assert_eq!(h.out, [1, 2, 3, 4]);
    assert_eq!(h.log, ["after quit"]);

    let (h, r, _) = run_src(
        r#"
        class Program {
            void Main() { Action a = null; Looper.Post(() => Debug.Log("ran")); Looper.Post(a); }
        }
        "#,
    );
    assert_eq!(r.unwrap_err().fault, Fault::NullReference);
    assert!(h.log.is_empty());

    let (h, r, _) = run_src(
        r#"
        class Program {
            void Main() {
                Looper.Post(() => { int[] a = new int[1]; a[2] = 1; });
                Looper.PostDelayed(5, () => Debug.Log("not after a fault"));
            }
        }
        "#,
    );
    assert_eq!(r.unwrap_err().fault, Fault::IndexOutOfRange);
    assert!(h.log.is_empty());
}

/// What `Process.Send` passed to the host's `Vm::send` (`messages_*`).
type Sent = (u32, i32, i32, Option<String>);
static SENT: std::sync::Mutex<Vec<Sent>> = std::sync::Mutex::new(Vec::new());

/// A system that only records `Process.Send` (pid 7 takes them).
struct RecordSend;

static LOADED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

impl ferrite_vm::System for RecordSend {
    fn start(&self, _: &str) -> Option<u32> {
        None
    }
    fn front(&self, _: u32) -> bool {
        false
    }
    fn home(&self) {}
    fn recents(&self) {}
    fn send(&self, pid: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        SENT.lock()
            .unwrap()
            .push((pid, what, arg, text.map(String::from)));
        pid == 7
    }
}

const ECHO: &str = r#"
    class Program {
        int got;
        void On(int what, int arg, string text) {
            got++;
            Debug.Log(what + " " + arg + " " + (text == null ? "null" : text));
            // garbage between messages: their texts must survive collections
            string junk = "";
            for (int i = 0; i < 3000; i++) { junk = "x" + i; }
            if (what == 9) { Looper.Quit(); }
        }
        void Main() {
            Looper.SetHandler(On);
            bool self = Process.Send(Process.Id(), 1, 2, "self");
            bool other = Process.Send(7, 3, 4, null);
            bool none = Process.Send(8, 5, 6, "x");
            Debug.Log("id " + Process.Id() + " " + self + " " + other + " " + none);
            Looper.PostDelayed(50, () => Debug.Log("posted"));
        }
    }
"#;

/// Messages from outside (`Vm::deliver`, `Process.Send`): run by the
/// handler in arrival order among what is due; with a handler set and
/// nothing queued the app waits (`Wait(u64::MAX)`) instead of ending.
#[test]
fn messages_from_outside() {
    // alone: the message to itself, then nothing more can come
    let (h, r, vm) = run_src(ECHO);
    r.unwrap();
    assert_eq!(h.log, ["id 1 true false false", "1 2 self", "posted"]);
    assert_eq!(vm.now, 50_000);

    let fw = framework();
    let app = build_app(ECHO, std::slice::from_ref(&fw)).unwrap();
    for threaded in [true, false] {
        SENT.lock().unwrap().clear();
        let mut vm = Vm::new(
            load(vec![fw.clone(), app.clone()]).unwrap(),
            Limits::default(),
        );
        vm.threaded = threaded;
        vm.pid = 3;
        vm.system = Some(&RecordSend);
        let mut h = Rec::default();
        vm.start().unwrap();
        // the message to itself (pid 3 now) ran, the posted one waits
        let s = loop {
            match vm.resume(&mut h, 1000).unwrap() {
                Slice::Yield => {}
                s => break s,
            }
        };
        assert_eq!(s, Slice::Wait(50_000));
        assert_eq!(
            *SENT.lock().unwrap(),
            [(7, 3, 4, None), (8, 5, 6, Some("x".to_string()))]
        );
        // delivered ones run at once, in order, before the posted one
        vm.now = 10_000;
        assert!(vm.deliver(5, -6, Some("über")));
        assert!(vm.deliver(-1, 'k' as i32, None));
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(50_000));
        vm.now = 60_000;
        // the heap is over half full: woken when idle 51 ms to collect,
        // then waiting for messages
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(111_000));
        vm.now = 111_000;
        let collections = vm.heap.stats().collections;
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(u64::MAX));
        assert_eq!(vm.heap.stats().collections, collections + 1);
        assert_eq!(vm.idle_collections, 1);
        for i in 0..20 {
            assert!(vm.deliver(100 + i, 0, Some(&format!("m{i}"))));
        }
        assert!(vm.deliver(9, 0, Some("bye")));
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
        assert!(!vm.deliver(1, 1, None), "taken after Quit");
        assert!(vm.heap.stats().collections > 0);
        let mut want = vec![
            "id 3 true true false".to_string(),
            "1 2 self".into(),
            "5 -6 über".into(),
            "-1 107 null".into(),
            "posted".into(),
        ];
        want.extend((0..20).map(|i| format!("{} 0 m{i}", 100 + i)));
        want.push("9 0 bye".into());
        assert_eq!(h.log, want, "threaded {threaded}");
    }
}

/// `Input.Time()`: while a message is handled, when it came
/// (`Vm::deliver_at`; `deliver`: now); in posted work, `Looper.Millis()`.
#[test]
fn input_time_is_the_message_s() {
    let src = r#"class Program {
        void On(int what, int arg, string text) {
            Debug.Log(what + ": " + Input.Time() + " at " + Looper.Millis());
            Looper.Post(() => Debug.Log("posted: " + Input.Time()));
            if (what == 0) { Looper.Post(() => Looper.Quit()); }
        }
        void Main() {
            Debug.Log("main: " + Input.Time());
            Looper.SetHandler(On);
        }
    }"#;
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    for threaded in [true, false] {
        let mut vm = Vm::new(load(vec![fw.clone(), app.clone()]).unwrap(), Limits::default());
        vm.threaded = threaded;
        let mut h = Rec::default();
        vm.now = 7_000;
        vm.start().unwrap();
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(u64::MAX));
        // two touches that came at 10 and 26 ms, handled at 40
        vm.now = 40_000;
        assert!(vm.deliver_at(-2, 0, None, 10_000));
        assert!(vm.deliver_at(-3, 0, None, 26_500));
        assert!(vm.deliver(0, 0, None));
        assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
        assert_eq!(
            h.log,
            [
                "main: 7",
                "-2: 10 at 40",
                "-3: 26 at 40",
                "0: 40 at 40",
                "posted: 40",
                "posted: 40",
                "posted: 40"
            ],
            "threaded {threaded}"
        );
    }
}

/// Without a handler a delivered message is dropped; a null handler ends
/// the wait; a fault in the handler ends the app.
#[test]
fn messages_dropped_and_faults() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Main() {
                Looper.SetHandler((w, a, t) => { Debug.Print(w); if (w == 2) { Looper.SetHandler(null); } if (w == 4) { Debug.Print(t.Length); } });
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(
        load(vec![fw.clone(), app.clone()]).unwrap(),
        Limits::default(),
    );
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(u64::MAX));
    vm.deliver(1, 0, None);
    vm.deliver(2, 0, None);
    vm.deliver(3, 0, None);
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [1, 2]);

    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    let mut h = Rec::default();
    vm.start().unwrap();
    vm.resume(&mut h, u64::MAX).unwrap();
    vm.deliver(4, 0, None);
    let f = vm.resume(&mut h, u64::MAX).unwrap_err().fault;
    assert_eq!(plain(&vm, f), Fault::NullReference);
    assert!(!vm.deliver(1, 0, None), "ended");
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
}

/// `Screen`: a frame recorded and handed over by `Show()`, played by the
/// host (`ferrite_gfx`); a touch message (`Input`) makes the next one.
#[test]
fn screen_frames_and_touch() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Draw(int x, int y) {
                Screen.Clear(0xff101018);
                Screen.FillRect(x - 2, y - 2, 5, 5, 0xffff0000);
                Screen.FillRect(Screen.Width() - 1, Screen.Height() - 1, 9, 9, 0xff00ff00);
                Screen.Show();
            }
            void On(int what, int arg, string text) {
                if (Input.IsTouch(what)) {
                    Debug.Print(what);
                    Debug.Print(Input.X(arg) * 10000 + Input.Y(arg) * 10 + Input.Finger(arg));
                    if (Input.IsUp(what)) { Looper.Quit(); return; }
                    Draw(Input.X(arg), Input.Y(arg));
                }
            }
            void Main() {
                Looper.SetHandler(On);
                Screen.FillRect(0, 0, 1, 1, 1);
                Draw(10, 10);
                Screen.FillRect(0, 0, 1, 1, 2);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 30);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Wait(u64::MAX));
    let play = |l: &ferrite_gfx::List| {
        let mut px = vec![0u32; 40 * 30];
        let mut s = ferrite_gfx::Surface::new(&mut px, 40, 30, 40).unwrap();
        l.play(&mut s);
        px
    };
    let f = vm.take_frame().expect("a frame");
    assert!(vm.take_frame().is_none());
    let px = play(&f);
    assert_eq!(
        (px[0], px[10 * 40 + 10], px[8 * 40 + 8], px[7 * 40 + 7]),
        (0x101018, 0xff0000, 0xff0000, 0x101018)
    );
    assert_eq!(px[29 * 40 + 39], 0x00ff00);
    // the frame after Show() isn't shown till the next Show()
    assert!(vm.deliver(-2, ferrite_touch(20, 25, 1), None));
    assert!(vm.deliver(-4, ferrite_touch(20, 25, 1), None));
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    let px = play(&vm.take_frame().unwrap());
    assert_eq!(
        (px[0], px[25 * 40 + 20], px[10 * 40 + 10]),
        (0x101018, 0xff0000, 0x101018)
    );
    assert_eq!(
        h.out,
        [-2, 20 * 10000 + 25 * 10 + 1, -4, 20 * 10000 + 25 * 10 + 1]
    );
}

#[test]
fn images_from_resources() {
    let fw = framework();
    let mut app = build_app(
        r#"
        class Program {
            void Main() {
                Image p = Image.Load("dot.png");
                Debug.Print(p.Width * 10 + p.Height);
                if (Image.Load("nothing.png") == null) { Debug.Print(1); }
                if (Image.Load("bad.png") == null) { Debug.Print(2); }
                Image j = Image.Load("pics/j.jpg");
                Debug.Print(j.Width * 100 + j.Height);
                Screen.Clear(0xffffffff);
                Screen.DrawImage(p, 0, 0);
                Screen.DrawImageScaled(j, 10, 0, 8, 4);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let res = |name: &str, data: &[u8]| ferrite_format::module::Resource {
        name: name.into(),
        data: data.to_vec(),
    };
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../image/testdata/");
    app.resources = vec![
        res("dot.png", &std::fs::read(format!("{dir}2x2.png")).unwrap()),
        res("bad.png", b"\x89PNG\r\n\x1a\nbroken"),
        res(
            "pics/j.jpg",
            &std::fs::read(format!("{dir}16x8.jpg")).unwrap(),
        ),
    ];
    // resources survive the module file
    let app = Module::read(&app.write()).unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (20, 4);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [22, 1, 2, 1608]);
    assert_eq!(vm.images_live(), 2);
    // nothing references the images now: their pixels go, the frame keeps
    // its own
    vm.collect();
    assert_eq!(vm.images_live(), 0);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 20 * 4];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 20, 4, 20).unwrap());
    // red, green / blue, transparent (white shows)
    assert_eq!(
        (px[0], px[1], px[20], px[21]),
        (0xff0000, 0x00ff00, 0x0000ff, 0xffffff)
    );
    // the JPEG halved: black left, white right
    assert!(
        px[10] & 0xff < 20 && px[17] & 0xff > 235,
        "{:x} {:x}",
        px[10],
        px[17]
    );
    assert_eq!(px[3 * 20 + 18], 0xffffff);
}

#[test]
fn images_animated() {
    let fw = framework();
    let mut app = build_app(
        r#"
        class Program {
            void Main() {
                // 4x2: red; green but the last column; blue (50, 100, 200 ms)
                Image g = Image.Load("a.gif");
                Debug.Print(g.Width * 10 + g.Height);
                Debug.Print(g.FrameCount);
                Debug.Print(g.FrameDelay(0) + g.FrameDelay(1) * 1000 + g.FrameDelay(2) * 1000000);
                Debug.Print(g.FrameDelay(3) + g.FrameDelay(-1) + g.LoopCount);
                Debug.Print(g.Duration);
                g.Frame = 1;
                g.Frame = 7;
                g.Frame = -1;
                Debug.Print(g.Frame);
                if (Image.Load("bad.gif") == null) { Debug.Print(-1); }
                Image p = Image.Load("dot.png");
                p.Frame = 1;
                Debug.Print(p.FrameCount * 10 + p.Frame);
                Debug.Print(p.Duration + p.FrameDelay(0));
                Screen.Clear(0xffffffff);
                Screen.DrawImage(g, 0, 0);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let res = |name: &str, data: &[u8]| ferrite_format::module::Resource {
        name: name.into(),
        data: data.to_vec(),
    };
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../image/testdata/");
    app.resources = vec![
        res("a.gif", &std::fs::read(format!("{dir}4x2.gif")).unwrap()),
        res("bad.gif", b"GIF89a "),
        res("dot.png", &std::fs::read(format!("{dir}2x2.png")).unwrap()),
    ];
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (4, 2);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [42, 3, 200_100_050, 0, 350, 1, -1, 10, 0]);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 4 * 2];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 4, 2, 4).unwrap());
    // frame 1: green but the last column
    assert_eq!(px, [0x00ff00, 0x00ff00, 0x00ff00, 0xff0000].repeat(2));
    vm.collect();
    assert_eq!(vm.images_live(), 0);
}

#[test]
fn images_from_pixels() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Main() {
                int[] px = new int[] { 0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffffff, 0xff000000, 0xff808080 };
                Image a = Image.FromPixels(px, 3, 2);
                Debug.Print(a.Width * 10 + a.Height);
                if (Image.FromPixels(px, 4, 2) == null) { Debug.Print(1); }
                if (Image.FromPixels(px, 0, 6) == null) { Debug.Print(2); }
                if (Image.FromPixels(px, -3, -2) == null) { Debug.Print(3); }
                Screen.Clear(0xff000000);
                Screen.DrawImage(a, 0, 0);
                Screen.Show();
                px[0] = 0xff123456;
                if (a.SetPixels(px)) { Debug.Print(4); }
                if (!a.SetPixels(new int[5])) { Debug.Print(5); }
                Screen.Clear(0xff000000);
                Screen.DrawImage(a, 0, 0);
                Screen.Show();
                Image b = Image.FromPixels(null, 1, 1);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (3, 2);
    let mut h = Rec::default();
    vm.start().unwrap();
    let r = vm.resume(&mut h, u64::MAX);
    assert!(matches!(r.unwrap_err().fault, Fault::Thrown(_)), "null pixels: a NullReferenceException");
    assert_eq!(h.out, [32, 1, 2, 3, 4, 5]);
    let play = |f: &ferrite_gfx::List| {
        let mut px = vec![0u32; 6];
        f.play(&mut ferrite_gfx::Surface::new(&mut px, 3, 2, 3).unwrap());
        px
    };
    // the newest frame: the pixels set after the first
    let f = vm.take_frame().unwrap();
    assert_eq!(play(&f), [0x123456, 0x00ff00, 0x0000ff, 0xffffff, 0x000000, 0x808080]);
}

#[test]
fn canvas_shapes() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Main() {
                Screen.Clear(0xff000000);
                Paint p = new Paint();
                p.Color = 0xffff0000;
                Screen.DrawCircle(10, 10, 6, p);
                p.Style = Paint.Stroke;
                p.StrokeWidth = 2;
                p.Color = 0xff00ff00;
                Screen.DrawRect(21, 1, 39, 19, p);
                p.Alpha = 0x80;
                p.StrokeCap = Paint.CapRound;
                Screen.DrawLine(2, 30, 18, 30, p);
                Debug.Print(p.Alpha);
                Paint g = new Paint();
                g.Shader = new LinearGradient(20, 0, 40, 0, new int[] { 0xffff0000, 0xff0000ff }, null);
                Screen.Save();
                Screen.ClipRect(20, 24, 40, 40);
                Screen.DrawRoundRect(20, 20, 40, 36, 4, 4, g);
                Screen.Restore();
                Screen.DrawArc(0, 0, 4, 4, 0, 90, true, g);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 40);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [128]);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 40 * 40];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 40, 40, 40).unwrap());
    let at = |x: usize, y: usize| px[y * 40 + x];
    // the circle's middle, outside it; the stroke's edge, inside it
    assert_eq!((at(10, 10), at(1, 10)), (0xff0000, 0));
    // the pie at the top left: red (the gradient clamped)
    assert_eq!(at(2, 2), 0xff0000);
    assert_eq!((at(21, 10), at(30, 10)), (0x00ff00, 0));
    // the half-green line
    assert_eq!(at(10, 30) >> 8 & 255, 0x80);
    // the gradient: red at its left, blue at its right, clipped above y 24
    assert_eq!(at(30, 22), 0);
    assert!(at(21, 30) >> 16 & 255 > 200 && at(38, 30) & 255 > 200);
}

#[test]
fn canvas_matrix_and_joins() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Main() {
                Screen.Clear(0xff000000);
                Paint p = new Paint();
                p.Color = 0xffff0000;
                Screen.Save();
                Screen.Translate(20, 10);
                Screen.DrawRect(0, 0, 4, 4, p);
                Screen.Scale(2, 2);
                Screen.FillRect(4, 0, 2, 2, 0xff0000ff);
                Screen.Restore();
                Screen.DrawRect(0, 0, 2, 2, p);
                Screen.Save();
                Screen.RotateAt(90, 10, 30);
                p.Color = 0xff00ff00;
                Screen.DrawRect(4, 28, 16, 32, p);
                Screen.Restore();
                Screen.ScaleAt(2, 2, 40, 40);
                p.Style = Paint.Stroke;
                p.StrokeWidth = 3;
                p.StrokeJoin = Paint.JoinBevel;
                p.Color = 0xffffffff;
                Screen.DrawRect(30, 30, 36, 36, p);
                Debug.Print(p.StrokeJoin);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 40);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [2]);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 40 * 40];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 40, 40, 40).unwrap());
    let at = |x: usize, y: usize| px[y * 40 + x];
    // moved; then scaled too (the last called acts first); restored
    assert_eq!(
        (at(20, 10), at(23, 13), at(24, 13)),
        (0xff0000, 0xff0000, 0)
    );
    assert_eq!((at(28, 10), at(31, 13), at(32, 12)), (0xff, 0xff, 0));
    assert_eq!((at(1, 1), at(3, 3)), (0xff0000, 0));
    // 12 x 4 turned a quarter about its middle: 4 x 12
    assert_eq!(
        (at(9, 25), at(10, 35), at(7, 30), at(12, 30)),
        (0x00ff00, 0x00ff00, 0, 0)
    );
    // twice the size from (40, 40): the square from 20 to 32, its stroke
    // 6 wide, its corners cut
    assert_eq!(
        (at(20, 26), at(26, 20), at(26, 26)),
        (0xffffff, 0xffffff, 0)
    );
    assert_eq!((at(17, 17), at(19, 19)), (0, 0xffffff));
}

#[test]
fn canvas_clip_path() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Main() {
                Path round = new Path();
                round.AddCircle(40, 40, 30, Path.CW);
                Canvas canvas = new Canvas();
                canvas.Save();
                canvas.ClipPath(round);
                Screen.FillRect(0, 0, 80, 80, 0xffff0000);
                canvas.Restore();
                Screen.FillRect(0, 0, 4, 4, 0xff00ff00);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (80, 80);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 80 * 80];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 80, 80, 80).unwrap());
    let at = |x: usize, y: usize| px[y * 80 + x];
    // red inside the circle only; the corner after the restore green
    assert_eq!((at(40, 40), at(40, 12), at(8, 8), at(75, 75)), (0xff0000, 0xff0000, 0, 0));
    assert_eq!(at(1, 1), 0x00ff00);
    let red: f32 = px.iter().map(|p| (p >> 16 & 255) as f32 / 255.0).sum();
    let area = core::f32::consts::PI * 900.0;
    assert!((red - area).abs() < 0.01 * area, "{red}");
}

#[test]
fn canvas_paths() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Star(Path p, float cx, float cy) {
                // a pentagram: its middle winds twice
                p.MoveTo(cx, cy - 18);
                p.LineTo(cx + 11, cy + 15);
                p.LineTo(cx - 17, cy - 6);
                p.LineTo(cx + 17, cy - 6);
                p.LineTo(cx - 11, cy + 15);
                p.Close();
            }

            void Main() {
                Paint red = new Paint();
                red.Color = 0xffff0000;
                Path a = new Path();
                Star(a, 20, 20);
                Screen.DrawPath(a, red);
                Path b = new Path();
                Star(b, 60, 20);
                b.FillType = Path.EvenOdd;
                Screen.DrawPath(b, red);
                // a ring: a circle with a hole the other way round
                Path ring = new Path();
                ring.AddCircle(20, 60, 15, Path.CW);
                ring.AddCircle(20, 60, 7, Path.CCW);
                Screen.DrawPath(ring, red);
                // convex: a triangle; a stroked curve; many verbs (growing)
                Path t = new Path();
                t.MoveTo(45, 45);
                t.LineTo(75, 45);
                t.LineTo(60, 75);
                Screen.DrawPath(t, red);
                Paint line = new Paint();
                line.Color = 0xff00ff00;
                line.Style = Paint.Stroke;
                line.StrokeWidth = 2;
                Path c = new Path();
                c.MoveTo(0, 78);
                for (int i = 0; i < 40; i++) {
                    c.QuadTo(i * 2 + 1, 74, i * 2 + 2, 78);
                }
                Screen.DrawPath(c, line);
                Debug.Print(c.VerbCount);
                Screen.Show();
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (80, 80);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [41]);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 80 * 80];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 80, 80, 80).unwrap());
    let at = |x: usize, y: usize| px[y * 80 + x];
    // the star's middle: filled when non-zero, empty when even-odd; a
    // point both fill
    assert_eq!((at(20, 21), at(60, 21)), (0xff0000, 0));
    assert_eq!((at(20, 6), at(60, 6)), (0xff0000, 0xff0000));
    // the ring: red, its hole black
    assert_eq!((at(20, 49), at(20, 60)), (0xff0000, 0));
    assert_eq!(at(60, 50), 0xff0000);
    // the green wave along the bottom
    assert!(
        px[76 * 80..80 * 80]
            .iter()
            .filter(|&&p| p == 0x00ff00)
            .count()
            > 30
    );
}

/// `Input.Touch`'s packing, as the system makes a touch's arg.
fn ferrite_touch(x: i32, y: i32, finger: i32) -> i32 {
    x | y << 12 | finger << 24
}

#[test]
fn views_record_once_and_take_touches() {
    let fw = framework();
    let app = build_app(
        r#"
        class Box : View {
            int color;
            public int Draws { get; private set; }

            public Box(int color) {
                this.color = color;
            }

            public override void OnLayout(int minWidth, int maxWidth, int minHeight, int maxHeight) {
                SetSize(10, 10);
            }

            public override void OnDraw(Canvas canvas) {
                Draws++;
                // more than its box: cut to it
                canvas.FillRect(-5, -5, 100, 100, color);
            }

            public void Recolor(int c) {
                color = c;
                Invalidate();
            }
        }

        class Program {
            Box a;
            Box b;
            View around;
            Window window;
            int clicks;
            int step;
            int tries;

            void Main() {
                a = new Box(0xffff0000);
                b = new Box(0xff00ff00);
                around = new Padding(b, all: 3);
                b.OnClick += v => {
                    clicks++;
                    b.Recolor(0xff0000ff);
                };
                window = new Window(new Padding(
                    all: 2,
                    child: new Row(crossAxis: CrossAxis.Start, children: new View[] { a, around })));
                Looper.Post(Next);
            }

            void Next() {
                if (step == 0) {
                    // after the first frame
                    step = 1;
                    Debug.Print(a.Draws);
                    Debug.Print(b.Draws);
                    Debug.Print(around.Left);
                    Debug.Print(b.Top);
                    Debug.Print(b.Width);
                    // a tap on b
                    Process.Send(Process.Id(), -2, Input.Touch(17, 7, 0), null);
                    Process.Send(Process.Id(), -4, Input.Touch(18, 8, 0), null);
                    // one on a, which takes none, lifted over b
                    Process.Send(Process.Id(), -2, Input.Touch(4, 4, 0), null);
                    Process.Send(Process.Id(), -4, Input.Touch(17, 7, 0), null);
                    Looper.Post(Next);
                } else if (step == 1) {
                    tries++;
                    if (clicks > 0 || tries > 10) { step = 2; }
                    Looper.Post(Next);
                } else if (step == 2) {
                    // once more round: the frame the tap asked for is drawn
                    step = 3;
                    Looper.Post(Next);
                } else {
                    Debug.Print(clicks);
                    Debug.Print(a.Draws);
                    Debug.Print(b.Draws > 1 ? 1 : 0);
                    Looper.Quit();
                }
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 20);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    // each drawn once; b's padding after a, b inside it; one click; a
    // never drawn again, b for its press and its new color
    assert_eq!(h.out, [1, 1, 10, 3, 10, 1, 1, 1]);
    // (and the window's root)
    assert_eq!(vm.nodes_live(), 6);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 40 * 20];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 40, 20, 40).unwrap());
    let at = |x: usize, y: usize| px[y * 40 + x];
    assert_eq!(at(2, 2), 0xff0000);
    assert_eq!(at(11, 11), 0xff0000);
    assert_eq!(at(12, 11), 0);
    assert_eq!(at(1, 2), 0);
    assert_eq!(at(15, 5), 0x0000ff);
    assert_eq!(at(24, 14), 0x0000ff);
    assert_eq!(at(14, 5), 0);
    assert_eq!(at(25, 14), 0);
    assert_eq!(at(15, 4), 0);
}

#[test]
fn layouts_give_constraints_and_take_sizes() {
    let fw = framework();
    let app = build_app(
        r#"
        class Tile : View {
            int w;
            int h;
            public Tile(int w, int h) {
                this.w = w;
                this.h = h;
            }
            public override void OnLayout(int minWidth, int maxWidth, int minHeight, int maxHeight) {
                SetSize(w, h);
            }
        }

        class Program {
            Window window;
            View first = new Tile(10, 10);
            Wrapper rest = new Expanded(new Tile(1, 1));
            View r2 = new Tile(10, 10);
            View c = new Tile(4, 4);
            View p = new Positioned(new Tile(5, 5), right: 1, bottom: 2);
            View q = new Positioned(new Tile(5, 5), left: 3, right: 4, top: 0);
            View row;
            View sized;
            View stack;
            View loose = new Tile(7, 7);
            View boxed = new Tile(1, 1);
            View box;
            int step;

            void Main() {
                row = new Row(mainAxis: MainAxis.SpaceBetween, children: new View[] { new Tile(10, 10), r2 });
                sized = new SizedBox(height: 8, child: new Center(c));
                stack = new Stack(new View[] { new Tile(30, 20), p, q });
                window = new Window(new Column(
                    crossAxis: CrossAxis.Stretch,
                    spacing: 2,
                    children: new View[] { first, rest, row, sized, stack }));
                Looper.Post(Next);
            }

            void Next() {
                if (step == 0) {
                    step = 1;
                    Debug.Print(first.Width);
                    Debug.Print(rest.Top);
                    Debug.Print(rest.Height);
                    Debug.Print(rest.Child.Width);
                    Debug.Print(row.Top);
                    Debug.Print(r2.Left);
                    Debug.Print(sized.Top);
                    Debug.Print(c.Left);
                    Debug.Print(c.Top);
                    Debug.Print(stack.Top);
                    Debug.Print(stack.Height);
                    Debug.Print(p.Left);
                    Debug.Print(p.Top);
                    Debug.Print(q.Left);
                    Debug.Print(q.Width);
                    // one less: the room goes to the Expanded one
                    first.Visible = false;
                    Looper.Post(Next);
                } else if (step == 1) {
                    step = 2;
                    Debug.Print(rest.Top);
                    Debug.Print(rest.Height);
                    // another tree: a row of what its children need, at
                    // the bottom right; a Flexible child, a Container
                    box = new Container(boxed, width: 20, padding: 3, margin: 1);
                    window = new Window(new Align(
                        x: 1,
                        y: 1,
                        child: new Row(
                            shrink: true,
                            spacing: 5,
                            crossAxis: CrossAxis.End,
                            children: new View[] { box, new Flexible(loose), new Spacer() })));
                    Looper.Post(Next);
                } else {
                    View r = box.Parent;
                    Debug.Print(r.Left);
                    Debug.Print(r.Top);
                    Debug.Print(box.Width);
                    Debug.Print(box.Height);
                    Debug.Print(boxed.Width);
                    Debug.Print(boxed.Left);
                    Debug.Print(loose.Parent.Left);
                    Debug.Print(loose.Parent.Top);
                    Looper.Quit();
                }
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (100, 60);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(
        h.out,
        [
            // the column: 10 + 10 + 8 + 20 and four gaps of 2 leave 4
            100, 12, 4, 100, 18, 90, 30, 48, 2, 40, 20, 94, 13, 3, 93,
            // without the first: 10 and a gap more
            0, 16,
            // the row: 22 + 5 + 7 (of its share, 34) + 5 + the spacer's
            // 34, at the bottom right (the box 2 + 6 + 1 high, the loose
            // one 7)
            27, 51, 22, 9, 14, 4, 27, 2
        ]
    );
}

#[test]
fn named_and_optional_arguments() {
    // a library's parameters are named too (the module carries them)
    let geo = build_lib(
        r#"
        namespace Geo;
        public class Box {
            public int W;
            public int H;
            public string Label;
            public Box(int width, int height = 5, string label = null) {
                W = width;
                H = height;
                Label = label;
            }
            public int Grow(int by = 1, int times = 2) { W += by * times; return W; }
            public static float Mix(float a, float b = 0.5, bool flip = false, char mark = 'x') {
                if (mark == 'y') { return -1; }
                return flip ? b - a : a + b;
            }
        }
        "#,
        &[],
        "com.example.geo",
    );
    let fw = framework();
    let app = build_app(
        r#"
        using Geo;
        class Wide : Box {
            public Wide(int height) : base(height: height, width: 100) { }
        }
        class Program {
            int Sub(int a, int b = 10) { return a - b; }
            void Main() {
                Box b = new Box(3);
                Debug.Print(b.W * 10 + b.H);
                Debug.Print(b.Label == null ? 1 : 0);
                Box c = new Box(label: "c", width: 2);
                Debug.Print(c.W * 10 + c.H);
                Debug.Log(c.Label);
                Debug.Print(c.Grow());
                Debug.Print(c.Grow(times: 3));
                Debug.Print(c.Grow(2, times: 1));
                Debug.Print((int)(Box.Mix(1) * 10));
                Debug.Print((int)(Box.Mix(1, flip: true) * 10));
                Debug.Print((int)Box.Mix(b: 2, a: 5));
                Debug.Print((int)Box.Mix(1, mark: 'y'));
                Debug.Print(Sub(1));
                Debug.Print(Sub(b: 1, a: 3));
                Debug.Print(new Wide(7).W + new Wide(7).H);
                Debug.Print("abc".PadLeft(pad: '.', width: 5).Length);
            }
        }
        "#,
        &[fw.clone(), geo.clone()],
    )
    .unwrap();
    let (h, r, _) = run_both(vec![fw, geo, app], Limits::default());
    r.unwrap();
    assert_eq!(h.out, [35, 1, 25, 4, 7, 9, 15, -5, 7, -1, -9, 2, 107, 5]);
    assert_eq!(h.log, ["c"]);
    for (src, msg) in [
        (
            "int F(int a, int b) { return a; } void Main() { F(1, c: 2); }",
            "`F` has no parameter `c`",
        ),
        (
            "int F(int a, int b) { return a; } void Main() { F(b: 2); }",
            "`F` needs argument `a`",
        ),
        (
            "int F(int a, int b) { return a; } void Main() { F(1, a: 2); }",
            "argument `a` is given twice",
        ),
        (
            "int F(int a, int b) { return a; } void Main() { F(a: 1, 2); }",
            "without a name after a named one",
        ),
        (
            "int F(int a = 1, int b) { return a; } void Main() { }",
            "needs a default too",
        ),
        (
            "int F(int a = \"x\") { return a; } void Main() { }",
            "isn't a constant of its type",
        ),
        (
            "int G() { return 1; } int F(int a = G()) { return a; } void Main() { }",
            "not a constant",
        ),
        ("void Main() { int x = 1; int y = (x: 2); }", "expected"),
        (
            "int F(int a, int b = 2) { return a; } void Main() { F(1, 2, 3); }",
            "takes 2 argument(s), given 3",
        ),
    ] {
        let e = error(&format!("class Program {{ {src} }}"));
        assert!(e.contains(msg), "{src}: {e}");
    }
}

/// `switch` statements and expressions: constants compared in turn, a
/// `break` the switch's, a `continue` the loop's.
#[test]
fn switches() {
    let out = run(r#"
        class K { public const int Big = 100000; public const string Hi = "hi"; }
        class Program {
            const int Two = 2;
            int Name(int n) {
                switch (n) {
                    case 1: return 10;
                    case Two: case 3: return 20;
                    case K.Big: return 30;
                    case -40000: return 40;
                    default: return 50;
                }
            }
            int Kind(string s) {
                switch (s) {
                    case null: return -1;
                    case K.Hi: return 1;
                    case "a" + "b": return 2;
                }
                return 0;
            }
            int Sign(int x) {
                switch (x) {
                    case 0: return 0;
                    default:
                        if (x > 0) { return 1; } else { return -1; }
                }
            }
            void Main() {
                Debug.Print(Name(1)); Debug.Print(Name(2)); Debug.Print(Name(3));
                Debug.Print(Name(100000)); Debug.Print(Name(-40000)); Debug.Print(Name(7));
                Debug.Print(Kind(null)); Debug.Print(Kind("hi")); Debug.Print(Kind("ab")); Debug.Print(Kind("x"));
                Debug.Print(Sign(-5)); Debug.Print(Sign(0)); Debug.Print(Sign(9));
                // `break` leaves the switch, `continue` goes on with the loop
                int sum = 0;
                for (int i = 0; i < 6; i++) {
                    switch (i % 3) {
                        case 0: continue;
                        case 1: sum += 10; break;
                        default: { sum += 1; break; }
                    }
                    sum += 100;
                }
                Debug.Print(sum);
                // the value once; a section assigning it changes nothing
                int n = 0;
                int calls = 0;
                switch (n++) {
                    case 0: n = 5; calls++; break;
                    case 5: calls += 10; break;
                }
                Debug.Print(n); Debug.Print(calls);
                // a loop left by a `break` after a switch
                int k = 0;
                while (true) {
                    switch (k) {
                        case 3: Debug.Print(k * 100); k = -1; break;
                        default: k++; break;
                    }
                    if (k < 0) { break; }
                }
                // byte, char, bool, a finally run on the way out
                byte b = 200;
                switch (b) { case 200: Debug.Print(200); break; }
                switch ('z') { case 'a': Debug.Print(0); break; case 'z': Debug.Print(26); break; }
                switch (k < 0) { case true: Debug.Print(1); break; case false: Debug.Print(0); break; }
                for (int i = 0; i < 2; i++) {
                    switch (i) {
                        case 0:
                            try { continue; } finally { Debug.Print(77); }
                        default:
                            try { break; } finally { Debug.Print(88); }
                    }
                }
                // switch expressions
                char c = 'b';
                Debug.Log(c switch { 'a' => "A", 'b' or 'c' => "BC", _ => "?" });
                bool t = true;
                Debug.Print(t switch { true => 1, false => 0 } * 5 + 1);
                string label = 3 switch { 1 => "x", _ => null };
                Debug.Print(label == null ? 1 : 0);
                Debug.Print("hi" switch { K.Hi => K.Big, _ => 0 });
                int x = 4;
                Debug.Print(x switch { 1 or 2 => 1, 3 => x = 30, _ => x * 2 });
                Func f = () => x switch { 4 => 40, _ => 0 };
                Debug.Print(f());
                Debug.Print(x switch { 4 => 1, _ => 0 } + x switch { 4 => 2, _ => 0 });
            }
        }
        delegate int Func();
    "#);
    assert_eq!(
        out,
        [
            10, 20, 20, 30, 40, 50, -1, 1, 2, 0, -1, 0, 1, 422, 5, 1, 300, 200, 26, 1, 77, 88, 6,
            1, 100000, 8, 40, 3
        ]
    );
}

/// `const`s: values the compiler puts where they are used, worked out
/// as the VM would; a library's carried by its module (and a public one
/// also a static property, for modules compiled when it was one).
#[test]
fn consts() {
    let geo = build_lib(
        r#"
        namespace Geo;
        public class Limits {
            public const int Max = 10;
            public const int Twice = Max * 2;
            public const float Half = 0.5;
            public const string Name = "geo" + ":" + Max;
            public const char Mark = 'x';
            public const byte Small = 200;
            public const bool On = Max > 5 && !false;
            private const int Hidden = 7;
            public static int UseHidden() { return Hidden; }
            public static int Grow(int by = Max + 1) { return by; }
        }
        public class Sub : Limits {
            public const int More = Twice + 1;
        }
        "#,
        &[],
        "com.example.geo",
    );
    // as the board reads it
    let geo = Module::read(&geo.write()).unwrap();
    assert_eq!(geo.classes[0].consts.len(), 8);
    let fw = framework();
    let app = build_app(
        r#"
        using Geo;
        class Shapes { public const int Sides = Limits.Max - 6; }
        class Program {
            const int Local = Later.Value * 2;
            const int Shift = -1 >>> 28;
            const int Wrap = 2147483647 + 1;
            const float F = 3;
            const int C = 'a';
            const string S = $"n={Local},{true},{Limits.Mark}";
            const int Sel = Local > 10 ? 1 : 2;
            const byte B = (byte)300;
            const int Neg = -(Limits.Max % 3) << 2;
            const float Ratio = Local / 4.0;
            int Small(byte b = Limits.Small) { return b; }
            void Main() {
                Debug.Print(Limits.Max);
                Debug.Print(Limits.Twice);
                Debug.Print((int)(Limits.Half * 10));
                Debug.Log(Limits.Name);
                Debug.Print(Limits.Mark);
                Debug.Print(Limits.Small);
                Debug.Print(Limits.On ? 1 : 0);
                Debug.Print(Limits.UseHidden());
                Debug.Print(Limits.Grow());
                Debug.Print(Sub.More);
                Debug.Print(Sub.Max);
                Debug.Print(Shapes.Sides);
                Debug.Print(Local);
                Debug.Print(Shift);
                Debug.Print(Wrap == -2147483648 ? 1 : 0);
                Debug.Print((int)F);
                Debug.Print(C);
                Debug.Log(S);
                Debug.Print(Sel);
                Debug.Print(B);
                Debug.Print(Neg);
                Debug.Print((int)(Ratio * 10));
                Debug.Print(Small());
                byte b = Later.Value;
                Debug.Print(b);
                Debug.Print(Limits.Name.Length);
                Debug.Print(Limits.Max + Later.Value);
                int Local = 99;
                Debug.Print(Local);
                Func f = () => Later.Value + Program.Local;
                Debug.Print(f());
            }
        }
        delegate int Func();
        class Later { public const int Value = 3; }
        "#,
        &[fw.clone(), geo.clone()],
    )
    .unwrap();
    // the values are in the code: no calls for them
    assert!(
        app.import_methods.iter().all(|r| !app.str(r.name).starts_with("get_")),
        "{:?}",
        app.import_methods.iter().map(|r| app.str(r.name)).collect::<Vec<_>>()
    );
    let (h, r, _) = run_both(vec![fw.clone(), geo.clone(), app], Limits::default());
    r.unwrap();
    assert_eq!(
        h.out,
        [10, 20, 5, 120, 200, 1, 7, 11, 21, 10, 4, 6, 15, 1, 3, 97, 2, 44, -4, 15, 200, 3, 6, 13, 99, 9]
    );
    assert_eq!(h.log, ["geo:10", "n=6,true,x"]);

    // an app compiled when `Max` was a static property still runs on the
    // library with the const: its getter
    let old_geo = build_lib(
        "namespace Geo; public class Limits { public static int Max => 1; }",
        &[],
        "com.example.geo",
    );
    let old_app = build_app(
        "using Geo; class Program { void Main() { Debug.Print(Limits.Max); } }",
        &[fw.clone(), old_geo],
    )
    .unwrap();
    let (h, r, _) = run_both(vec![fw.clone(), geo.clone(), old_app], Limits::default());
    r.unwrap();
    assert_eq!(h.out, [10]);
    // an app is used by no one: no getters
    let plain = build("class Program { const int K = 1; void Main() { } }").unwrap();
    assert!(plain.methods.iter().all(|m| !plain.str(m.name).starts_with("get_")));
    // a module without consts, generics or its methods' lines is still
    // written as version 10; with lines (the compiler's), 14
    let mut bare = build("class Program { void Main() { } }").unwrap();
    assert_eq!(bare.write()[4..6], 14u16.to_le_bytes());
    for m in &mut bare.methods {
        (m.source, m.lines) = (ferrite_format::module::NONE, vec![]);
    }
    assert_eq!(bare.write()[4..6], 10u16.to_le_bytes());

    let lib_err = |src: &str| {
        build_app(src, &[fw.clone(), geo.clone()]).expect_err("expected a compile error")
    };
    assert!(lib_err("using Geo; class Program { void Main() { Debug.Print(Limits.Hidden); } }")
        .contains("const `Hidden` is private"));
    assert!(lib_err("using Geo; class Program { void Main() { Limits.Max = 2; } }")
        .contains("is a const: it can't be assigned"));
    assert!(lib_err("using Geo; class Program { const int K = Limits.Grow; void Main() { } }")
        .contains("`Geo.Limits.Grow` isn't a const"));
    for (src, msg) in [
        ("const int X; void Main() { }", "needs a value"),
        ("const int X = Y; const int Y = X; void Main() { }", "depends on itself"),
        ("int G() { return 1; } const int X = G(); void Main() { }", "not a constant"),
        ("const int[] A = null; void Main() { }", "a `const` is an int"),
        ("static const int X = 1; void Main() { }", "takes no modifier"),
        ("const int X = 1; void Main() { X = 2; }", "is a const: it can't be assigned"),
        ("const int X = 1; void Main() { X++; }", "is a const: it can't be assigned"),
        ("const int X = 1 / 0; void Main() { }", "division by zero in a constant"),
        ("const byte B = 300; void Main() { }", "expected `byte`, found `int`"),
        ("const string S = \"a\" + 1.5; void Main() { }", "isn't a constant (its text"),
        ("const int X = 1; int X; void Main() { }", "already declared"),
        ("int X; const int X = 1; void Main() { }", "already declared"),
        ("const int X = 1; int X => 2; void Main() { }", "already declared (a const)"),
        ("const int X = 1; void X() { } void Main() { }", "already declared (a const)"),
        ("const int X = true ? 1 : 'a'; void Main() { }", "differ"),
        ("const int X = 1 + true; void Main() { }", "can't apply `+`"),
        ("void Main() { const int x = 1; }", "declared in a class"),
        ("const int F() { return 1; } void Main() { }", "only a field can be `const`"),
        ("const int X = \"x\"; void Main() { }", "expected `int`, found `string`"),
    ] {
        let e = error(&format!("class Program {{ {src} }}"));
        assert!(e.contains(msg), "{src}: {e}");
    }
    let e = error(
        "class A { private const int P = 1; } class Program { void Main() { Debug.Print(A.P); } }",
    );
    assert!(e.contains("const `P` is private"), "{e}");
    let e = error("class Program { const int X = 1; } class D : Program { int X; }");
    assert!(e.contains("already declared (a const)"), "{e}");
}

/// A `ScrollView`: a tap inside still clicks; a finger that moves past
/// the slop scrolls (the view under it is cancelled, no click), lifted
/// moving it flings on and slows to a stop; a touch stops a fling and
/// scrolls at once. Time is the looper's (`Looper.Millis`, virtual here).
#[test]
fn scroll_view_drags_and_flings() {
    let fw = framework();
    let app = build_app(
        r#"
        class Tile : View {
            public override void OnLayout(int minWidth, int maxWidth, int minHeight, int maxHeight) {
                SetSize(40, 10);
            }
        }

        class Program {
            Window window;
            ScrollView list;
            int clicks;
            int step;

            void Send(int what, int y) {
                Process.Send(Process.Id(), what, Input.Touch(5, y, 0), null);
            }

            void Main() {
                View[] tiles = new View[20];
                for (int i = 0; i < tiles.Length; i++) {
                    tiles[i] = new Tile();
                    tiles[i].OnClick += v => { clicks++; };
                }
                list = new ScrollView(new Column(children: tiles));
                window = new Window(list);
                Looper.PostDelayed(10, Next);
            }

            void Next() {
                step++;
                int wait = 10;
                if (step == 1) {
                    Debug.Print(list.MaxOffset);
                    // a tap
                    Send(-2, 25);
                    Send(-4, 25);
                } else if (step == 2) {
                    Debug.Print(clicks);
                    Send(-2, 45);
                } else if (step <= 22) {
                    // 2 pixels up every 10 ms: 200 pixels a second
                    Send(-3, 45 - 2 * (step - 2));
                } else if (step == 23) {
                    // past the slop after 20 pixels, the other 20 scrolled
                    Debug.Print(list.Offset);
                    Send(-4, 5);
                } else if (step == 24) {
                    Debug.Print(clicks);
                    Debug.Print(list.Flinging ? 1 : 0);
                    wait = 3000;
                } else if (step == 25) {
                    Debug.Print(list.Flinging ? 1 : 0);
                    Debug.Print(list.Offset);
                    list.Offset = 0;
                    list.Fling(1000);
                    wait = 50;
                } else if (step == 26) {
                    // caught: the touch scrolls from its first move
                    Debug.Print(list.Offset > 30 ? 1 : 0);
                    Send(-2, 30);
                } else if (step == 27) {
                    Debug.Print(list.Flinging ? 1 : 0);
                    step = 100 + list.Offset;
                    Send(-3, 27);
                    Send(-4, 27);
                } else {
                    Debug.Print(list.Offset - (step - 101));
                    Debug.Print(clicks);
                    // to the end and no further
                    list.Offset = 1000;
                    Debug.Print(list.Offset);
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(wait, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 50);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    // 200 pixels a second fall off to 20 over (200 - 20) * 0.33 = 59
    // pixels more (each step to the nearest pixel)
    assert_eq!(h.out, [150, 1, 20, 1, 1, 0, 80, 1, 0, 3, 1, 150]);
}

/// `VelocityTracker`: the slope of what the positions of the last 100 ms
/// fit, none after a rest.
#[test]
fn velocity_tracker_fits_the_last_positions() {
    let out = run(r#"
        class Program {
            void Main() {
                VelocityTracker t = new VelocityTracker();
                // steady: 3 pixels every 8 ms right, 1 up
                for (int i = 0; i < 30; i++) { t.Add(1000 + 8 * i, 3 * i, -i); }
                t.Estimate(1000 + 8 * 29);
                Debug.Print((int)(t.X + 0.5));
                Debug.Print((int)(t.Y - 0.5));
                Debug.Print((int)t.OffsetX);
                Debug.Print((int)(t.Fling(true) + 0.5));
                // too slow, and too short, to fling
                Debug.Print((int)t.Fling(false));
                // speeding up: x = t * t / 100 (t in ms), 2 t / 100 a ms
                t.Reset();
                for (int i = 0; i <= 20; i++) { t.Add(5 * i, 0.25 * i * i, 0); }
                t.Estimate(100);
                Debug.Print((int)(t.X + 0.5));
                // a lift told late (the controller's: up to ~50 ms) still
                // flings; rested since (more than 100 ms), not
                t.Estimate(150);
                Debug.Print((int)(t.X + 0.5) > 0 ? 1 : 0);
                t.Estimate(201);
                Debug.Print((int)t.X);
                // two positions aren't enough
                t.Reset();
                t.Add(0, 0, 0);
                t.Add(10, 50, 0);
                t.Estimate(10);
                Debug.Print((int)t.X);
                // faster than the most
                t.Add(20, 200, 0);
                t.Add(30, 400, 0);
                t.Estimate(30);
                Debug.Print((int)t.Fling(true));
            }
        }
    "#);
    assert_eq!(out, [375, -125, 36, 375, 0, 2000, 1, 0, 0, 8000]);
}

/// The controls: a tap toggles a `CheckBox` / `Switch` (`OnChanged`, then
/// `OnClick`) and chooses a `RadioButton` of its group; a `Slider` takes a
/// tap, drags once the finger is past the slop (claiming the touch from
/// the `ScrollView` around it) and keeps its value when the scroll takes
/// the touch first.
#[test]
fn controls_toggle_choose_and_slide() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            Window window;
            ScrollView scroll;
            CheckBox box;
            RadioGroup group;
            RadioButton a;
            RadioButton b;
            Switch sw;
            Slider slider;
            int changes;
            int clicks;
            int step;
            int sy;
            int at;
            float last;

            void Send(int what, int x, int y) {
                Process.Send(Process.Id(), what, Input.Touch(x, y, 0), null);
            }

            // scrolled to the view: where its middle is on the screen
            int Show(View v) {
                scroll.Offset = v.Top;
                return v.Top - scroll.Offset + v.Height / 2;
            }

            void Tap(View v) {
                int y = Show(v);
                Send(-2, v.Width / 2, y);
                Send(-4, v.Width / 2, y);
            }

            void Main() {
                box = new CheckBox("Box", onChanged: on => { changes++; });
                box.OnClick += v => { clicks++; };
                group = new RadioGroup(1, v => { Debug.Print(100 + v); });
                a = new RadioButton("A", group, 1);
                b = new RadioButton("B", group, 2);
                sw = new Switch(value: true);
                slider = new Slider(0, 0, 10, v => { last = v; }, steps: 10);
                scroll = new ScrollView(new Column(
                    crossAxis: CrossAxis.Start,
                    children: new View[] { box, a, b, sw, slider }));
                window = new Window(scroll);
                Looper.PostDelayed(10, Next);
            }

            void Next() {
                step++;
                if (step == 1) {
                    Debug.Print(box.Checked ? 1 : 0);
                    Debug.Print(a.Checked ? 1 : 0);
                    Debug.Print(b.Checked ? 1 : 0);
                    Debug.Print(slider.Width);
                    Debug.Print(sw.Width > a.Width - Screen.TextWidth("A", 24) ? 1 : 0);
                    Tap(box);
                } else if (step == 2) {
                    Debug.Print(box.Checked ? 1 : 0);
                    Debug.Print(changes * 10 + clicks);
                    Tap(b);
                } else if (step == 3) {
                    Debug.Print(a.Checked ? 1 : 0);
                    Debug.Print(b.Checked ? 1 : 0);
                    Debug.Print(group.Value);
                    // chosen already: nothing changes
                    Tap(b);
                } else if (step == 4) {
                    Tap(sw);
                } else if (step == 5) {
                    Debug.Print(sw.Checked ? 1 : 0);
                    group.Value = 1;
                    Debug.Print(a.Checked ? 1 : 0);
                    // the slider: 200 wide, its thumb's middle from 12 to
                    // 188; a tap half way
                    sy = Show(slider);
                    at = scroll.Offset;
                    Send(-2, 100, sy);
                    Send(-4, 100, sy);
                } else if (step == 6) {
                    Debug.Print((int)(last * 10));
                    Send(-2, 100, sy);
                    // within the slop
                    Send(-3, 110, sy);
                } else if (step == 7) {
                    Debug.Print(slider.Dragging ? 1 : 0);
                    Debug.Print((int)slider.Value);
                    Send(-3, 130, sy);
                } else if (step == 8) {
                    Debug.Print(slider.Dragging ? 1 : 0);
                    Debug.Print((int)slider.Value);
                    // up the screen too: the touch is the slider's
                    Send(-3, 190, sy - 40);
                } else if (step == 9) {
                    Debug.Print(scroll.Offset == at ? 1 : 0);
                    Debug.Print((int)slider.Value);
                    Send(-4, 12, sy);
                } else if (step == 10) {
                    Debug.Print((int)slider.Value);
                    Debug.Print(slider.Dragging ? 1 : 0);
                    slider.Value = 3.4;
                    Debug.Print((int)(slider.Value * 10));
                    // a finger that goes up first scrolls: no tap
                    Send(-2, 100, sy);
                    Send(-3, 100, sy - 10);
                    Send(-3, 100, sy - 30);
                    Send(-4, 100, sy - 30);
                } else {
                    Debug.Print((int)slider.Value);
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(10, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (200, 60);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    assert_eq!(
        h.out,
        [
            0, 1, 0, 200, 1, // as made
            1, 11, // the box ticked
            102, 0, 1, 2, // B chosen
            0, 101, 1,  // the switch off; A chosen from the program
            50, // the tap
            0, 5, 1, 7, 1, 10, // the drag
            0, 0, 30, // lifted at the left; set to a step
            3   // the scroll's touch
        ]
    );
}

/// A `GestureDetector`: a tap (waiting to be sure it isn't a double tap's
/// first), a double tap, a long press (the child's press cancelled: no
/// click), a scale with a second finger (`DispatchPointer`), no tap from
/// it; the child is clicked by the taps as ever.
#[test]
fn gesture_detector_taps_presses_and_scales() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            Window window;
            TextView box;
            GestureDetector g;
            int taps;
            int doubles;
            int longs;
            int clicks;
            int starts;
            int ends;
            float scale;
            float fx;
            int step;

            void Send(int what, int x, int y, int finger) {
                Process.Send(Process.Id(), what, Input.Touch(x, y, finger), null);
            }

            void Tap(int x, int y) {
                Send(-2, x, y, 0);
                Send(-4, x, y, 0);
            }

            void Main() {
                box = new TextView("box");
                box.OnClick += v => { clicks++; };
                g = new GestureDetector(box,
                    onTap: () => { taps++; },
                    onDoubleTap: () => { doubles++; Debug.Print(g.X); },
                    onLongPress: () => { longs++; },
                    onScale: (s, x, y) => { scale = s; fx = x; });
                g.OnScaleStart += () => { starts++; };
                g.OnScaleEnd += () => { ends++; };
                window = new Window(g);
                Looper.PostDelayed(10, Next);
            }

            void Next() {
                step++;
                int wait = 10;
                if (step == 1) {
                    Tap(50, 30);
                    wait = 400;
                } else if (step == 2) {
                    // the tap, once no second came
                    Debug.Print(taps * 100 + doubles * 10 + clicks);
                    Tap(50, 30);
                    wait = 100;
                } else if (step == 3) {
                    // 100 ms after, 20 px off: the second
                    Tap(70, 30);
                } else if (step == 4) {
                    Debug.Print(taps * 100 + doubles * 10 + clicks);
                    Send(-2, 60, 30, 0);
                    wait = 600;
                } else if (step == 5) {
                    Debug.Print(longs);
                    Debug.Print(box.Pressed ? 1 : 0);
                    Send(-4, 60, 30, 0);
                    wait = 400;
                } else if (step == 6) {
                    Debug.Print(taps * 100 + doubles * 10 + clicks);
                    // two fingers 100 px apart, then 200
                    Send(-2, 50, 30, 0);
                    Send(-2, 150, 30, 1);
                } else if (step == 7) {
                    Debug.Print(starts);
                    Send(-3, 250, 30, 1);
                } else if (step == 8) {
                    Debug.Print((int)(scale * 10));
                    Debug.Print((int)fx);
                    Send(-4, 250, 30, 1);
                } else if (step == 9) {
                    Debug.Print(ends);
                    Send(-4, 50, 30, 0);
                    wait = 400;
                } else {
                    Debug.Print(taps * 100 + doubles * 10 + clicks);
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(wait, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (300, 60);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    assert_eq!(
        h.out,
        [
            101, // a tap
            70,  // the double tap, where its second went down
            113, // ... and the child clicked by each
            1, 0, // a long press: the child's press cancelled
            113, // no tap, no click
            1, 20, 150, // a scale: twice the span, between the fingers
            1,   // ended with the second finger
            113  // no tap
        ]
    );
}

/// Focus and keys: a tap gives a `TextField` the focus and the soft
/// keyboard; keys edit it at the caret (a console's CR and DEL as Enter
/// and Backspace); Enter submits and lets the focus go; Tab moves it
/// over the focusable views (a disabled one skipped), Enter clicks a
/// button with it; a disabled button takes no tap; keys no view takes go
/// to the handler.
#[test]
fn focus_keys_and_text_fields() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            Window window;
            TextField field;
            TextField other;
            Button b;
            Button off;
            int clicks;
            int step;

            void Key(int k) {
                Process.Send(Process.Id(), -1, k, null);
            }

            void Tap(View v, int x) {
                int y = v.Top + v.Height / 2;
                Process.Send(Process.Id(), -2, Input.Touch(x, y, 0), null);
                Process.Send(Process.Id(), -4, Input.Touch(x, y, 0), null);
            }

            void Main() {
                field = new TextField(hint: "name", onChanged: t => { Debug.Log("changed " + t); },
                    onSubmit: t => { Debug.Log("submit " + t); });
                b = new Button("b", v => { clicks++; });
                b.Focusable = true;
                off = new Button("off", v => { clicks += 100; });
                off.Focusable = true;
                off.Enabled = false;
                other = new TextField("x");
                window = new Window(new Column(crossAxis: CrossAxis.Stretch,
                    children: new View[] { field, b, off, other }));
                window.Handler = (what, arg, text) => { Debug.Log("handler " + what + " " + arg); };
                Looper.PostDelayed(10, Next);
            }

            void Next() {
                step++;
                if (step == 1) {
                    Tap(field, 10);
                } else if (step == 2) {
                    Debug.Log("focused " + field.Focused + " keyboard " + window.KeyboardShown);
                    Key('h');
                    Key('i');
                    Key(Input.KeyLeft);
                    Key('X');
                    Key(127);
                    Key(Input.KeyEnd);
                    Key('!');
                } else if (step == 3) {
                    Debug.Log("text " + field.Text + " caret " + field.Caret);
                    Key(13);
                } else if (step == 4) {
                    Debug.Log("focused " + field.Focused + " keyboard " + window.KeyboardShown);
                    Key('q');
                    Key(Input.KeyTab);
                    Key(Input.KeyTab);
                    Key(Input.KeyEnter);
                } else if (step == 5) {
                    Debug.Log("b " + b.Focused + " clicks " + clicks);
                    Key(Input.KeyTab);
                } else if (step == 6) {
                    Debug.Log("other " + other.Focused);
                    Tap(off, 10);
                } else {
                    Debug.Log("clicks " + clicks + " alpha " + off.Alpha);
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(10, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (400, 600);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    assert_eq!(
        h.log,
        [
            "focused true keyboard true",
            "changed h",
            "changed hi",
            "changed hXi",
            "changed hi",
            "changed hi!",
            "text hi! caret 3",
            "submit hi!",
            "focused false keyboard false",
            "handler -1 113",
            "b true clicks 1",
            "other true",
            "clicks 1 alpha 1"
        ]
    );
}

/// A `TextView`'s lines: one where it fits; broken at '\n' and between
/// words where the parent's width is less (spaces between them as one;
/// a long word between its characters); `MaxLines` cuts it with "…"; as wide as its widest line.
#[test]
fn text_views_break_lines() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            void Show(TextView t, int width) {
                t.Layout(0, width, 0, View.Unbounded);
                string s = t.LineCount + " " + (t.Height / Screen.LineHeight(t.TextSize)) + " " + (t.Width <= width) + ":";
                for (int i = 0; i < t.LineCount; i++) { s = s + " [" + t.Line(i) + "]"; }
                Debug.Log(s);
            }

            void Main() {
                int w = Screen.TextWidth("aaa bbb", 20);
                Show(new TextView("aaa bbb ccc", 20), 1000);
                Show(new TextView("aaa bbb ccc", 20), w);
                Show(new TextView("aaa\nbbb ccc", 20), 1000);
                Show(new TextView("aaa  bbb ccc ddd", 20), w + 2);
                Show(new TextView("aaaaaaaaaa b", 20), Screen.TextWidth("aaaa", 20));
                Show(new TextView("aaa bbb ccc ddd eee", 20, maxLines: 2), w);
                TextView t = new TextView("aaa bbb", 20, maxLines: 1);
                Show(t, Screen.TextWidth("aaa b", 20));
                t.Text = "x";
                Show(t, 100);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    assert_eq!(
        h.log,
        [
            "1 1 true: [aaa bbb ccc]",
            "2 2 true: [aaa bbb] [ccc]",
            "2 2 true: [aaa] [bbb ccc]",
            "2 2 true: [aaa bbb] [ccc ddd]",
            "3 3 true: [aaaa] [aaaa] [aa b]",
            "2 2 true: [aaa bbb] [ccc dd…]",
            "1 1 true: [aaa…]",
            "1 1 true: [x]"
        ]
    );
}

/// Springs: a bouncy one passes its target and ends on it, one without
/// bounce doesn't pass it, retargeting keeps the speed. `AnimateChanges`:
/// a child added fades in, the siblings a layout moves slide there, one
/// removed is a child till it has faded out.
#[test]
fn springs_and_layout_changes() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            Window window;
            Column column;
            TextView a;
            TextView b;
            float most;
            float most2;
            int ends;
            int step;

            void Main() {
                new Spring(0, 100, v => { if (v > most) { most = v; } }, onEnd: () => { ends++; }).Start();
                new Spring(0, 100, v => { if (v > most2) { most2 = v; } }, damping: Spring.NoBouncy,
                    onEnd: () => { ends++; }).Start();
                a = new TextView("a");
                b = new TextView("b");
                column = new Column(children: new View[] { b });
                column.AnimateChanges = true;
                window = new Window(column);
                Looper.PostDelayed(50, Next);
            }

            void Next() {
                step++;
                if (step == 1) {
                    // a on top: b moves down
                    column.Insert(0, a);
                    Debug.Log("added " + a.Alpha);
                    Looper.Post(Next);
                    return;
                } else if (step == 2) {
                    Debug.Log("b slides " + (b.TranslationY < 0) + " " + (b.Top > 0));
                } else if (step == 3) {
                    Debug.Log("then " + a.Alpha + " " + b.TranslationY);
                    column.Remove(a);
                    Debug.Log("removing " + column.ChildCount);
                } else if (step == 4) {
                    Debug.Log("removed " + column.ChildCount + " " + (a.Parent == null) + " " + a.Alpha);
                    Debug.Log("springs " + ends + " " + (most > 101) + " " + (most2 <= 100));
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(400, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (100, 100);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    assert_eq!(
        h.log,
        [
            "added 0",
            "b slides true true",
            "then 1 0",
            "removing 2",
            "removed 1 true 1",
            "springs 2 true true"
        ]
    );
}

/// `View.Layer`: a group faded as one picture (red over blue shows no
/// blue through it), unlike the same group without.
#[test]
fn layers_fade_as_one() {
    let fw = framework();
    let run = |layer: bool| {
        let src = r#"
        class Program {
            Window window;
            void Main() {
                Stack group = new Stack(children: new View[] {
                    new Container(width: 20, height: 10, color: 0xff0000ff),
                    new Container(width: 10, height: 10, color: 0xffff0000)
                });
                group.Alpha = 0.5;
                group.Layer = LAYER;
                window = new Window(new Container(color: 0xffffffff, child: new Align(group, -1, -1)));
                Looper.PostDelayed(50, () => Looper.Quit());
            }
        }"#
        .replace("LAYER", if layer { "true" } else { "false" });
        let app = build_app(&src, std::slice::from_ref(&fw)).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        vm.screen = (20, 10);
        let mut h = Rec::default();
        vm.run_main(&mut h).unwrap();
        let f = vm.take_frame().unwrap();
        let mut px = vec![0u32; 20 * 10];
        f.play(&mut ferrite_gfx::Surface::new(&mut px, 20, 10, 20).unwrap());
        (px[5 * 20 + 5], px[5 * 20 + 15])
    };
    // red and blue, half over white each
    assert_eq!(run(true), (0xff7f7f, 0x7f7fff));
    let (over, blue) = run(false);
    assert_eq!(blue, 0x7f7fff);
    assert_ne!(over, 0xff7f7f, "the blue shows through");
}

/// An `ImageView`: as large as its picture, or as its `width` / `height`
/// say, its shape kept where there is less room; the picture in its box
/// by its `Fit`.
#[test]
fn image_view_sizes_and_fits() {
    let fw = framework();
    let mut app = build_app(
        r#"
        class Program {
            Window window;
            ImageView high;
            ImageView wide;
            ImageView empty;
            ImageView late;
            ImageView plain;
            int step;

            void Main() {
                Image j = Image.Load("j.jpg");
                high = new ImageView(j, height: 4);
                wide = new ImageView(j, width: 100);
                empty = new ImageView(width: 3, height: 5);
                late = new ImageView();
                window = new Window(new Column(
                    crossAxis: CrossAxis.Start,
                    children: new View[] { high, wide, empty, late }));
                Looper.Post(Next);
            }

            void Next() {
                step++;
                if (step == 1) {
                    Debug.Print(high.Width * 100 + high.Height);
                    Debug.Print(wide.Width * 100 + wide.Height);
                    Debug.Print(empty.Width * 100 + empty.Height);
                    Debug.Print(late.Width * 100 + late.Height);
                    late.Source = Image.Load("dot.png");
                    Looper.Post(Next);
                } else if (step == 2) {
                    Debug.Print(late.Width * 100 + late.Height);
                    // four across the screen: the dot stretched, the JPEG
                    // (black left, white right) covering a square, inside
                    // one, and as it is
                    Image j = Image.Load("j.jpg");
                    plain = new ImageView(j);
                    View row = new Row(
                        crossAxis: CrossAxis.Start,
                        children: new View[] {
                            new SizedBox(8, 8, new ImageView(late.Source, Fit.Fill)),
                            new SizedBox(8, 8, new ImageView(j, Fit.Cover)),
                            new SizedBox(8, 8, new ImageView(j, Fit.Contain)),
                            plain
                        });
                    row.Background = 0xffff00ff;
                    window = new Window(row);
                    Looper.Post(Next);
                } else {
                    Debug.Print(plain.Left * 10000 + plain.Width * 100 + plain.Height);
                    Looper.Quit();
                }
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let res = |name: &str, data: &[u8]| ferrite_format::module::Resource {
        name: name.into(),
        data: data.to_vec(),
    };
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../image/testdata/");
    app.resources = vec![
        res("dot.png", &std::fs::read(format!("{dir}2x2.png")).unwrap()),
        res("j.jpg", &std::fs::read(format!("{dir}16x8.jpg")).unwrap()),
    ];
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (40, 20);
    let mut h = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut h, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(h.out, [804, 4020, 305, 0, 202, 241608]);
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 40 * 20];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 40, 20, 40).unwrap());
    let at = |x: usize, y: usize| px[y * 40 + x];
    let dark = |x: usize, y: usize| at(x, y) & 0xff < 40 && at(x, y) >> 8 & 0xff < 40;
    let light = |x: usize, y: usize| at(x, y) & 0xff > 215 && at(x, y) >> 8 & 0xff > 215;
    let back = 0xff00ff;
    // the dot's four pixels, each 4 x 4 (the transparent one shows the row)
    assert_eq!(
        (at(1, 1), at(6, 1), at(1, 6), at(6, 6)),
        (0xff0000, 0x00ff00, 0x0000ff, back)
    );
    // covering: 16 x 8, its middle 8 shown
    assert!(dark(9, 0) && dark(10, 7) && light(13, 0) && light(14, 7));
    // inside: 8 x 4 in the middle of the height
    assert_eq!((at(17, 1), at(22, 6)), (back, back));
    assert!(dark(17, 2) && dark(18, 5) && light(22, 2) && light(22, 5));
    // as it is, and nothing under it
    assert!(dark(26, 1) && dark(30, 7) && light(34, 1) && light(38, 7));
    assert_eq!((at(26, 8), at(26, 19)), (back, back));
}

/// A window's frames and insets, which the host sets: `Looper.PostFrame`'s
/// frames follow the display's ticks (`Vm::vsync`, `frame_us`), wait while
/// the window isn't shown (`hold_frames`) and go on when it is again;
/// `Screen.Inset` and the message `Input.Insets`.
#[test]
fn frames_follow_the_display() {
    let fw = framework();
    let app = build_app(
        r#"
        class Program {
            int n;

            void Frame() {
                n++;
                Debug.Print(Looper.Millis());
                if (n < 4) { Looper.PostFrame(Frame); }
            }

            void On(int what, int arg, string text) {
                Debug.Print(Input.IsInsets(what) ? 1 : 0);
                Debug.Print(arg);
                Debug.Print(Screen.InsetTop() + Screen.InsetLeft() + Screen.InsetRight() + Screen.InsetBottom());
            }

            void Main() {
                Debug.Print(Screen.InsetTop());
                Looper.SetHandler(On);
                Looper.PostFrame(Frame);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    for threaded in [true, false] {
        let mut vm = Vm::new(
            load(vec![fw.clone(), app.clone()]).unwrap(),
            Limits::default(),
        );
        vm.threaded = threaded;
        // a tick every 20 ms: at 5, 25, 45, ...
        vm.vsync = 5_000;
        vm.frame_us = 20_000;
        let mut h = Rec::default();
        vm.start().unwrap();
        let mut go = |vm: &mut Vm, now: u64| {
            vm.now = now;
            vm.resume(&mut h, u64::MAX).unwrap()
        };
        // a frame from now, at the nearest tick; then tick by tick
        assert_eq!(go(&mut vm, 0), Slice::Wait(25_000));
        assert_eq!(go(&mut vm, 25_000), Slice::Wait(45_000));
        // late: run at once, the next at its tick
        assert_eq!(go(&mut vm, 52_000), Slice::Wait(65_000));
        // hidden: no frame, however long
        vm.hold_frames(true);
        assert_eq!(go(&mut vm, 90_000), Slice::Wait(u64::MAX));
        // shown again: one at once, the next at a tick
        vm.hold_frames(false);
        assert_eq!(go(&mut vm, 100_000), Slice::Wait(105_000));
        assert_eq!(go(&mut vm, 105_000), Slice::Wait(u64::MAX));
        vm.insets = [1, 32, 2, 3];
        assert!(vm.deliver(-6, 32, None));
        assert_eq!(go(&mut vm, 130_000), Slice::Wait(u64::MAX));
        assert_eq!(h.out, [0, 25, 52, 100, 105, 1, 32, 38]);
    }
}

/// Animations: an `Animator`'s values frame by frame (`Looper.PostFrame`),
/// the curves, and a view's translation, scale and alpha, which move and
/// fade what it drew once and take its touches along.
#[test]
fn animations_run_by_frames() {
    let fw = framework();
    let app = build_app(
        r#"
        class Box : View {
            public int Draws { get; private set; }

            public override void OnLayout(int minWidth, int maxWidth, int minHeight, int maxHeight) {
                SetSize(10, 10);
            }

            public override void OnDraw(Canvas canvas) {
                Draws++;
                canvas.FillRect(0, 0, 10, 10, 0xffff0000);
            }
        }

        class Program {
            Box a;
            Window window;
            Animator back;
            Animator stopped;
            int updates;
            float last;
            int clicks;
            int step;

            void Percent(float v) {
                Debug.Print((int)(v * 100 + 0.5));
            }

            void Tap(int x, int y) {
                Process.Send(Process.Id(), -2, Input.Touch(x, y, 0), null);
                Process.Send(Process.Id(), -4, Input.Touch(x, y, 0), null);
            }

            void Main() {
                a = new Box();
                a.OnClick += v => { clicks++; };
                window = new Window(new Align(a, -1, -1));
                Looper.PostDelayed(50, Next);
            }

            void Next() {
                step++;
                int wait = 200;
                if (step == 1) {
                    Percent(Curves.EaseInOut.At(0.5));
                    Percent(Curves.Ease.At(0.5));
                    Percent(Curves.Linear.At(0.25));
                    Percent(Curves.BounceOut.At(0.5));
                    Percent(Curves.BounceIn.At(0.5));
                    Percent(Curves.ElasticOut.At(1));
                    Percent(Curves.Overshoot.At(0.7) > 1 ? 1 : 0);
                    Debug.Print(Animator.MixColor(0xff000000, 0xffffffff, 0.5) & 0xffffff);
                    // 100 ms of frames, each with its value
                    new Animator(0, 100, 100, v => {
                        updates++;
                        last = v;
                    }, onEnd: () => {
                        Debug.Print(updates);
                        Debug.Print((int)last);
                    }).Start();
                } else if (step == 2) {
                    a.SlideTo(20, 10, 100);
                    back = new Animator(0, 1, 50, repeat: 1, reverse: true).Start();
                    stopped = new Animator(0, 1, 1000).Start();
                    wait = 40;
                } else if (step == 3) {
                    stopped.Cancel();
                    Debug.Print(stopped.Running ? 1 : 0);
                    Debug.Print(stopped.Value > 0 && stopped.Value < 0.1 ? 1 : 0);
                    Debug.Print(a.TranslationX > 0 && a.TranslationX < 20 ? 1 : 0);
                } else if (step == 4) {
                    Debug.Print((int)a.TranslationX);
                    Debug.Print((int)a.TranslationY);
                    // there and back
                    Percent(back.Value);
                    Debug.Print(back.Running ? 1 : 0);
                    Percent(stopped.Value > 0.1 ? 1 : 0);
                    a.Alpha = 0.5;
                    a.ScaleTo(2, 50);
                } else if (step == 5) {
                    Debug.Print(a.Draws);
                    Debug.Print((int)a.ScaleX);
                    // where it is drawn; where the layout has it
                    Tap(33, 23);
                    Tap(2, 2);
                    wait = 50;
                } else {
                    Debug.Print(clicks);
                    Looper.Quit();
                    return;
                }
                Looper.PostDelayed(wait, Next);
            }
        }
        "#,
        std::slice::from_ref(&fw),
    )
    .unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    vm.screen = (60, 40);
    let mut h = Rec::default();
    vm.run_main(&mut h).unwrap();
    // the curves, grey; the animator: its start, then a frame every 16.7
    // ms (at 0, 16, .. 83) and its end; one cancelled on its way, the
    // slide on its; slid; there and back, done, the cancelled one no
    // further; drawn once, twice as large, one tap on it
    let curves = [50, 80, 25, 77, 23, 100, 100, 0x808080];
    let rest = [8, 100, 0, 1, 1, 20, 10, 0, 0, 0, 1, 2, 1];
    assert_eq!(h.out, [&curves[..], &rest[..]].concat());
    let f = vm.take_frame().unwrap();
    let mut px = vec![0u32; 60 * 40];
    f.play(&mut ferrite_gfx::Surface::new(&mut px, 60, 40, 60).unwrap());
    let at = |x: usize, y: usize| px[y * 60 + x];
    // 10 x 10 at (20, 10), twice as large about its middle, half there
    for (x, y) in [(16, 6), (33, 23), (25, 15)] {
        assert!((at(x, y) >> 16).abs_diff(128) <= 1, "{:x}", at(x, y));
    }
    assert_eq!(
        (at(13, 15), at(36, 15), at(25, 3), at(25, 26), at(2, 2)),
        (0, 0, 0, 0, 0)
    );
}

/// Small methods are inlined at load (`ferrite_vm`'s `inline.rs`): what
/// a program does stays the same (a null receiver still throws, inside a
/// `try` too; a result into an argument's register; calls kept inside an
/// inlined body), the calls are gone, and a fault is reported at the
/// module's offset of the call it came from.
#[test]
fn small_methods_inlined() {
    let src = "
        class Base {
            public int A { get; set; }
            public Base(int a) { A = a; }
            public virtual int Get() { return A; }
            public int Twice => Get() * 2;
            public void Nothing() { }
        }
        class Node : Base {
            public Node Next;
            public static int Seven => 7;
            public static string Name => \"node\";
            public Node(int a, Node next) : base(a) { Next = next; }
            public override int Get() { return A + 100; }
            public int Sum(int b) { return A + b; }
        }
        class Program {
            void Main() {
                Node n = new Node(1, new Node(2, new Node(3, null)));
                int s = 0;
                while (n != null) { s = s * 10 + n.A; n.A = n.A + 1; n = n.Next; }
                Debug.Print(s);
                Node m = new Node(5, null);
                Debug.Print(m.Twice);
                Debug.Print(m.Sum(Node.Seven));
                Debug.Print(Node.Name.Length);
                Node z = null;
                try { Debug.Print(z.A); } catch (NullReferenceException e) { Debug.Print(-1); }
                try { z.A = 3; } catch (NullReferenceException e) { Debug.Print(-2); }
                try { z.Nothing(); } catch (NullReferenceException e) { Debug.Print(-3); }
                try { Debug.Print(z.Sum(1)); } catch (NullReferenceException e) { Debug.Print(-4); }
                m.Nothing();
                Debug.Print(z.A);
            }
        }";
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    // the module's offset of Main's last call before the end: `z.A`'s
    let main_code = |m: &Module| {
        let d = (m.methods.iter())
            .find(|d| m.str(d.name) == "Main")
            .unwrap();
        d.code.clone()
    };
    let code = main_code(&app);
    let mut calls = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        if code[pc] == op::CALL {
            calls.push(pc as u32);
        }
        pc += op::len(&code, pc).unwrap();
    }
    // ..., get_A (z.A), Debug.Print, ret.void
    let z_a = calls[calls.len() - 2];

    let (host, r, vm) = run_both(vec![fw, app], Limits::default());
    assert_eq!(host.out, [123, 210, 12, 4, -1, -2, -3, -4]);
    let f = r.unwrap_err();
    assert_eq!(f.fault, Fault::NullReference);
    assert_eq!(vm.prog().methods[f.method as usize].name, "Main");
    assert_eq!(f.pc, z_a);

    // Main's calls left: the framework's natives, the virtual one and the
    // constructors' `new`s aren't calls any more
    let mi = (0..vm.prog().methods.len())
        .rfind(|&i| vm.prog().methods[i].name == "Main")
        .unwrap();
    let m = &vm.prog().methods[mi];
    let mut left = Vec::new();
    let mut pc = 0;
    while pc < m.code.len() {
        if m.code[pc] == op::CALL {
            let callee = u16::from_le_bytes([m.code[pc + 1], m.code[pc + 2]]);
            left.push(vm.prog().methods[callee as usize].name.clone());
        }
        pc += op::len(&m.code, pc).unwrap();
    }
    assert!(left.iter().all(|n| n == "Print"), "{left:?}");
}

/// Class hierarchy analysis once the program is whole (`Vm::new`): a
/// virtual or interface call that can reach one method only becomes a
/// direct one (and is inlined); one with two targets stays virtual.
#[test]
fn single_targets_devirtualized() {
    let src = "
        interface IShape { int Area(); }
        class Square : IShape {
            public int S;
            public Square(int s) { S = s; }
            public int Area() { return S * S; }
        }
        abstract class Animal {
            public abstract int Legs();
            public virtual int Eyes() { return 2; }
        }
        class Dog : Animal { public override int Legs() { return 4; } }
        class Base { public virtual int K() { return 1; } }
        class Derived : Base { public override int K() { return 2; } }
        class Program {
            void Main() {
                IShape s = new Square(3);
                Debug.Print(s.Area());
                Animal a = new Dog();
                Debug.Print(a.Legs() + a.Eyes());
                Base b = new Derived();
                Debug.Print(b.K());
                b = new Base();
                Debug.Print(b.K());
                Animal z = null;
                try { z.Legs(); } catch (NullReferenceException e) { Debug.Print(-1); }
                IShape n = null;
                try { n.Area(); } catch (NullReferenceException e) { Debug.Print(-2); }
            }
        }";
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    let (host, r, vm) = run_both(vec![fw, app], Limits::default());
    r.unwrap();
    assert_eq!(host.out, [9, 6, 2, 1, -1, -2]);
    let mi = (0..vm.prog().methods.len())
        .rfind(|&i| vm.prog().methods[i].name == "Main")
        .unwrap();
    let code = &vm.prog().methods[mi].code;
    let mut calls = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        if matches!(code[pc], op::CALL | op::CALL_VIRT | op::CALL_IFACE) {
            let callee = u16::from_le_bytes([code[pc + 1], code[pc + 2]]);
            let name = &vm.prog().methods[callee as usize].name;
            calls.push(format!("{} {name}", op::info(code[pc]).unwrap().1));
        }
        pc += op::len(code, pc).unwrap();
    }
    let user: Vec<_> = calls.iter().filter(|c| !c.ends_with(" Print")).collect();
    assert_eq!(user, ["call.virt K", "call.virt K"], "{calls:?}");
}

/// Small bodies that branch forward are inlined too: a return before the
/// end leaves the site, a register written on one way only isn't read, a
/// fault (null, an index) is still the call's, and a loop isn't inlined.
#[test]
fn branching_bodies_inlined() {
    let src = "
        class Box {
            public int V;
            public int[] Items;
            public Box(int v) { V = v; Items = new int[3]; }
            public int Sign() { if (V < 0) { return -1; } if (V > 0) { return 1; } return 0; }
            public int Pick(bool first, int a, int b) { return first ? a : b; }
            public void Bump() { if (V > 10) { return; } V = V + 1; }
            public int Item(int i) { return Items[i]; }
            public int Loop(int n) { int s = 0; for (int i = 0; i < n; i++) { s += i; } return s; }
        }
        class Program {
            static int Max(int a, int b) { if (a > b) { return a; } return b; }
            static int Clamp(int x, int lo, int hi) {
                if (x < lo) { return lo; }
                if (x > hi) { return hi; }
                return x;
            }
            static int Max3(int a, int b, int c) { return Max(Max(a, b), c); }
            void Main() {
                int x = 0;
                for (int i = 0; i < 5; i++) { x = Max(x, i); }
                Debug.Print(x);
                Debug.Print(Clamp(-5, 0, 10) * 100 + Clamp(50, 0, 10) * 10 + Clamp(7, 0, 10));
                Debug.Print(Max3(3, 9, 5));
                Box b = new Box(-3);
                Debug.Print(b.Sign());
                b.V = 12;
                b.Bump();
                Debug.Print(b.V);
                b.V = 2;
                b.Bump();
                Debug.Print(b.V);
                Debug.Print(b.Sign());
                Debug.Print(b.Pick(true, 7, 8) * 10 + b.Pick(false, 7, 8));
                b.Items[1] = 42;
                Debug.Print(b.Item(1));
                Debug.Print(b.Loop(4));
                try { Debug.Print(b.Item(5)); } catch (IndexOutOfRangeException e) { Debug.Print(-1); }
                Box z = null;
                try { Debug.Print(z.Sign()); } catch (NullReferenceException e) { Debug.Print(-2); }
                try { z.Bump(); } catch (NullReferenceException e) { Debug.Print(-3); }
                Debug.Print(z.Item(0));
            }
        }";
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    // the module's offset of Main's last call before `Print`: `z.Item(0)`
    let d = (app.methods.iter())
        .find(|d| app.str(d.name) == "Main")
        .unwrap();
    let mut calls = Vec::new();
    let mut pc = 0;
    while pc < d.code.len() {
        if d.code[pc] == op::CALL {
            calls.push(pc as u32);
        }
        pc += op::len(&d.code, pc).unwrap();
    }
    let z_item = calls[calls.len() - 2];

    let (host, r, vm) = run_both(vec![fw, app], Limits::default());
    assert_eq!(host.out, [4, 107, 9, -1, 12, 3, 1, 78, 42, 6, -1, -2, -3]);
    let f = r.unwrap_err();
    assert_eq!(f.fault, Fault::NullReference);
    assert_eq!(vm.prog().methods[f.method as usize].name, "Main");
    assert_eq!(f.pc, z_item);

    // Main's calls left: the natives, the constructor (`newarr`) and the
    // loop
    let mi = (0..vm.prog().methods.len())
        .rfind(|&i| vm.prog().methods[i].name == "Main")
        .unwrap();
    let m = &vm.prog().methods[mi];
    let mut left = Vec::new();
    let mut pc = 0;
    while pc < m.code.len() {
        if m.code[pc] == op::CALL {
            let callee = u16::from_le_bytes([m.code[pc + 1], m.code[pc + 2]]);
            left.push(vm.prog().methods[callee as usize].name.clone());
        }
        pc += op::len(&m.code, pc).unwrap();
    }
    left.retain(|n| n != "Print");
    assert_eq!(left, [".ctor", "Loop"], "{left:?}");
}

/// A body with array stores is inlined too: what it stores lands (a
/// primitive, a reference), a fault (an index, a null array) is the call's,
/// and the growing kept apart stays a call inside the inlined body.
#[test]
fn array_stores_inlined() {
    let src = "
        class Node { public int V; public Node(int v) { V = v; } }
        class Buf {
            public int[] Items = new int[2];
            public Node[] Nodes = new Node[4];
            public int Count;
            public void Add(int v) { int n = Count; if (n == Items.Length) { More(); } Items[n] = v; Count = n + 1; }
            public void More() { int[] m = new int[Items.Length * 2]; for (int i = 0; i < Count; i++) { m[i] = Items[i]; } Items = m; }
            public void Put(int i, Node x) { Nodes[i] = x; }
        }
        class Program {
            void Main() {
                Buf b = new Buf();
                for (int i = 0; i < 9; i++) { b.Add(i * i); }
                int s = 0;
                for (int i = 0; i < b.Count; i++) { s = s + b.Items[i]; }
                Debug.Print(s);
                Debug.Print(b.Items.Length);
                b.Put(3, new Node(7));
                Debug.Print(b.Nodes[3].V);
                try { b.Put(4, null); } catch (IndexOutOfRangeException e) { Debug.Print(-1); }
                b.Nodes = null;
                b.Put(0, null);
            }
        }";
    let fw = framework();
    let app = build_app(src, std::slice::from_ref(&fw)).unwrap();
    // the module's offset of Main's last call: `b.Put(0, null)`'s
    let d = (app.methods.iter())
        .find(|d| app.str(d.name) == "Main")
        .unwrap();
    let mut calls = Vec::new();
    let mut pc = 0;
    while pc < d.code.len() {
        if d.code[pc] == op::CALL {
            calls.push(pc as u32);
        }
        pc += op::len(&d.code, pc).unwrap();
    }
    let last = *calls.last().unwrap();

    let (host, r, vm) = run_both(vec![fw, app], Limits::default());
    assert_eq!(host.out, [204, 16, 7, -1]);
    let f = r.unwrap_err();
    assert_eq!(f.fault, Fault::NullReference);
    assert_eq!(vm.prog().methods[f.method as usize].name, "Main");
    assert_eq!(f.pc, last);

    // Main's calls left: the natives, the constructors and `More` (Add's
    // growing, a loop)
    let mi = (0..vm.prog().methods.len())
        .rfind(|&i| vm.prog().methods[i].name == "Main")
        .unwrap();
    let m = &vm.prog().methods[mi];
    let mut left = Vec::new();
    let mut pc = 0;
    while pc < m.code.len() {
        if m.code[pc] == op::CALL {
            let callee = u16::from_le_bytes([m.code[pc + 1], m.code[pc + 2]]);
            left.push(vm.prog().methods[callee as usize].name.clone());
        }
        pc += op::len(&m.code, pc).unwrap();
    }
    left.retain(|n| n != "Print");
    assert!(!left.iter().any(|n| n == "Add" || n == "Put"), "{left:?}");
    assert!(left.iter().any(|n| n == "More"), "{left:?}");
}

/// A base's image is taken back only whole, of its module and by its VM;
/// anything else is made again.
#[test]
fn base_image_checked() {
    let fw = framework();
    let key = Bases::key(&fw);
    let mut prog = Program::new();
    prog.load(fw, &mut Rec::default()).unwrap();
    let image = Base::new(prog).write(key, "2026.11.27.1");
    let read = |b: &[u8], k: u64, s: &str| Base::read(b, k, s, &mut Rec::default()).is_some();
    assert!(read(&image, key, "2026.11.27.1"));
    assert!(!read(&image, key ^ 1, "2026.11.27.1"), "another module");
    assert!(!read(&image, key, "2026.11.27.2"), "another VM");
    let mut torn = image.clone();
    torn[image.len() / 2] ^= 0x40;
    assert!(!read(&torn, key, "2026.11.27.1"), "a byte changed");
    assert!(!read(&image[..image.len() - 1], key, "2026.11.27.1"), "cut short");
    assert!(!read(&[], key, "2026.11.27.1"), "empty");
}

/// A request `HttpSystem` was given: (pid, id, request).
type HttpSent = (u32, u32, ferrite_net::Request);

/// What `http_requests` sent, and the cancelled ids.
static HTTP_SENT: std::sync::Mutex<(Vec<HttpSent>, Vec<u32>)> = std::sync::Mutex::new((Vec::new(), Vec::new()));

struct HttpSystem;

impl ferrite_vm::System for HttpSystem {
    fn start(&self, _: &str) -> Option<u32> {
        None
    }
    fn front(&self, _: u32) -> bool {
        false
    }
    fn home(&self) {}
    fn recents(&self) {}
    fn http_start(&self, pid: u32, id: u32, request: ferrite_net::Request) -> bool {
        HTTP_SENT.lock().unwrap().0.push((pid, id, request));
        true
    }
    fn http_cancel(&self, _: u32, id: u32) {
        HTTP_SENT.lock().unwrap().1.push(id);
    }
}

#[test]
fn http_requests() {
    let src = r#"class Program {
        void Main() {
            HttpRequest req = new HttpRequest("post", "http://h/x").Header("X-A", "1").Text("hé", "text/plain");
            req.TimeoutMs = 500;
            Http.Send(req, r => {
                Debug.Print(r.Status);
                Debug.Log(r.Text);
                Debug.Log(r.Header("content-type"));
                Debug.Log(r.Url);
                Debug.Print(r.Ok ? 1 : 0);
                Debug.Print(r.HeaderCount);
            }, e => Debug.Log("error " + e));
            HttpCall c = Http.Get("http://h/cancelled", r => Debug.Log("no"), e => Debug.Log("no"));
            c.Cancel();
            Debug.Print(c.Done ? 1 : 0);
            Http.Get("ftp://x/", r => Debug.Log("no"), e => Debug.Log("bad " + e));
            try {
                new HttpRequest("GET", "http://h/").Header("A:b", "c");
            } catch (ArgumentException e) {
                Debug.Log(e.Message);
            }
        }
    }"#;
    let fw = framework();
    let app = build_pkg("com.app", src, std::slice::from_ref(&fw), permissions::INTERNET, &[]).unwrap();
    // with no network: the error, on the looper
    let mut vm = Vm::new(load(vec![fw.clone(), app.clone()]).unwrap(), Limits::default());
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
    assert_eq!(host.out, [1]);
    assert_eq!(
        host.log,
        [
            "bad header: A:b",
            "error There is no network here",
            "bad Not an http:// or https:// URL: ftp://x/"
        ]
    );
    // a system that sends: the app waits for the answer
    let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
    vm.system = Some(&HttpSystem);
    vm.pid = 5;
    let mut host = Rec::default();
    vm.start().unwrap();
    assert_eq!(vm.resume(&mut host, u64::MAX).unwrap(), Slice::Wait(u64::MAX));
    let (sent, cancelled) = std::mem::take(&mut *HTTP_SENT.lock().unwrap());
    assert_eq!(sent.len(), 2);
    let (pid, id, req) = &sent[0];
    assert_eq!((*pid, req.method.as_str(), req.url.as_str(), req.timeout_ms), (5, "POST", "http://h/x", 500));
    assert_eq!(
        req.headers,
        [("X-A".into(), "1".into()), ("Content-Type".into(), "text/plain".into())]
    );
    assert_eq!(req.body, "hé".as_bytes());
    assert_eq!(cancelled, [sent[1].1]);
    // the cancelled one's answer is dropped; the first's runs its callback
    assert!(!vm.http_done(sent[1].1, Err("late".into())));
    let answer = ferrite_net::Response {
        status: 201,
        url: "http://h/y".into(),
        headers: vec![("Content-Type".into(), "text/plain; charset=utf-8".into()), ("X-B".into(), "2".into())],
        body: "çok iyi".as_bytes().to_vec(),
    };
    assert!(vm.http_done(*id, Ok(answer)));
    assert_eq!(vm.resume(&mut host, u64::MAX).unwrap(), Slice::Done);
    assert_eq!(host.out, [1, 201, 1, 2]);
    assert_eq!(
        host.log[2..],
        ["çok iyi", "text/plain; charset=utf-8", "http://h/y"]
    );
    // without the permission: the request faults
    let app = build_pkg("com.app", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    assert_eq!(vm.run_main(&mut Rec::default()).map_err(|f| f.fault), Err(Fault::PermissionDenied));
}

/// `SharedMemory` (docs/plan.md, step 11): made, its bytes and words, arrays in and out,
/// given with a message to the process itself (`Process.SendShared`, `Received`), only to
/// read (never made writable again; writing it a fault no program catches, as a write to a
/// page mapped read only), kept while referenced across collections, bounds checked; the
/// host's `Shares` none here (a `HeapMemory`).
#[test]
fn shared_memory() {
    let (h, r, _) = run_src(
        r#"
        class Program {
            void On(int what, int arg, string text) {
                SharedMemory m = Process.Received();
                if (what == 1) {
                    Debug.Log("got " + text + " " + m.Size + " " + m.Writable + " " + m.GetInt(0) + " " + m.GetByte(5));
                    m.SetInt(4, 77);
                    Debug.Log("again " + (Process.Received() == null));
                    Process.SendShared(Process.Id(), 2, 0, null, m, false);
                } else if (what == 2) {
                    Debug.Log("read only " + m.Writable + " " + m.GetInt(4));
                    Process.SendShared(Process.Id(), 3, 0, null, m, true);
                } else if (what == 3) {
                    Debug.Log("still " + m.Writable);
                    try { m.GetInt(2); } catch (Exception e) { Debug.Log("unaligned"); }
                    try { m.GetByte(4096); } catch (Exception e) { Debug.Log("past its end"); }
                    Debug.Log("none " + (Process.Received() == null));
                    m.SetByte(0, 1);
                }
            }
            void Main() {
                Looper.SetHandler(On);
                SharedMemory m = SharedMemory.Create(10);
                Debug.Log("size " + m.Size + " " + (SharedMemory.Create(0) == null) + " " + (Process.Received() == null));
                m.SetInt(0, 12345678);
                m.SetByte(5, 200);
                byte[] b = new byte[8];
                m.Read(0, b, 2, 6);
                int[] xs = new int[] { 1, 2, 3 };
                m.WriteInts(8, xs, 0, 3);
                int[] ys = new int[4];
                m.ReadInts(8, ys, 1, 3);
                byte[] w = new byte[] { 9, 8, 7 };
                m.Write(100, w, 1, 2);
                Debug.Log(b[7] + " " + b[2] + " " + ys[3] + " " + m.GetByte(100) + " " + m.GetByte(101) + " " + m.GetByte(102));
                // (collections while only the message holds it)
                string junk = "";
                for (int i = 0; i < 20000; i++) { junk = "x" + i; }
                Process.SendShared(Process.Id(), 1, 0, "x", m, true);
            }
        }
        "#,
    );
    assert_eq!(r.unwrap_err().fault, Fault::PermissionDenied);
    assert_eq!(
        h.log,
        [
            "size 4096 true true",
            "200 78 3 8 7 0",
            "got x 4096 true 12345678 200",
            "again true",
            "read only false 77",
            "still false",
            "unaligned",
            "past its end",
            "none true",
        ]
    );
}

/// Binder in one process (`lib/Binder.fr`): a parcel's values back in order, a local
/// binder's transaction (OnTransact itself), an exception through it, and no services
/// without a system (`fr run`: `binder_refused`).
#[test]
fn binder_local() {
    let (h, r, _) = run_src(
        r#"
        class Twice : Binder {
            public override Parcel OnTransact(int code, Parcel data) {
                if (code == 9) { throw new Exception("nine"); }
                Parcel reply = new Parcel();
                reply.WriteInt(data.ReadInt() * 2);
                reply.WriteString(data.ReadString() + "!");
                reply.WriteBinder(data.ReadBinder());
                reply.WriteInt(Binder.CallingPid());
                return reply;
            }
        }
        class Program {
            void Main() {
                Parcel p = new Parcel();
                p.WriteInt(-123456789);
                p.WriteBool(true);
                p.WriteString("héllo");
                p.WriteString(null);
                byte[] b = new byte[200];
                b[199] = 7;
                p.WriteBytes(b);
                p.WriteBinder(null);
                Debug.Log(p.ReadInt() + " " + p.ReadBool() + " " + p.ReadString() + " " + (p.ReadString() == null)
                    + " " + p.ReadBytes()[199] + " " + (p.ReadBinder() == null) + " " + p.Size);
                try { p.ReadInt(); } catch (RemoteException e) { Debug.Log(e.Message); }

                Twice t = new Twice();
                IBinder b2 = t;
                Parcel q = new Parcel();
                q.WriteInt(21);
                q.WriteString("hi");
                q.WriteBinder(t);
                Parcel r = b2.Transact(1, q);
                Debug.Log(r.ReadInt() + " " + r.ReadString() + " " + (r.ReadBinder() == t) + " " + (r.ReadInt() == Process.Id()) + " " + t.IsAlive);
                try { b2.Transact(9, null); } catch (Exception e) { Debug.Log("thrown " + e.Message); }
                Debug.Log("services " + ServiceManager.Add("x", t) + " " + (ServiceManager.Get("x") == null));
            }
        }
        "#,
    );
    r.unwrap();
    assert_eq!(
        h.log,
        [
            "-123456789 true héllo true 7 true 230",
            "read past the parcel's end",
            "42 hi! true true true",
            "thrown nine",
            "services false true",
        ]
    );
}

/// Loops compiled to ARM (docs/aot.md): the methods are taken, and what they do, their faults
/// (thrown out of compiled code, caught in it) and their budget's ends (`run_both`'s slices of
/// 37) agree with the interpreter's.
#[cfg(all(target_arch = "arm", feature = "aot"))]
#[test]
fn loops_run_compiled() {
    let src = "
        class Box { public int v; }
        class Program {
            int Sum(int[] a, int n) {
                int s = 0;
                for (int i = 0; i < n; i++) { s += a[i] * 3 - (a[i] >> 1) + (a[i] >>> 28); }
                return s;
            }
            int Mix(int x, int n) {
                int h = x;
                for (int i = 0; i < n; i++) {
                    h = h * 31 + i; h = h ^ (h >>> 7); h = h << (i + 30); h = h >> (i - 3);
                    h += h / (i + 1); h -= h % 7; h = h * -1000; h = h / -1;
                    if (h == -2147483648) { h = h / -1 + 5; }
                    h = ~h & 0x7fff00ff | (i ^ 3);
                }
                return h;
            }
            int Divide(int n) {
                int s = 0;
                for (int i = 3; i > -n; i--) { s += 100 / i + 100 % i; }
                return s;
            }
            int Floats(int n) {
                float f = 0.5;
                float z = 0;
                float nan = z / z;
                int c = 0;
                for (int i = 0; i < n; i++) {
                    f = f * 1.5 - (float)i / 3 + -f / 4;
                    if (nan < f) c += 1;
                    if (nan == nan) c += 10;
                    if (nan != nan) c += 100;
                    if (f >= nan) c += 1000;
                    if (f > 2) c += 10000;
                    c += (int)(f * 1000);
                }
                return c + (int)(f * 1e30) + (int)nan + (int)(-f * 1e30);
            }
            int Bump(Box b, int n) {
                for (int i = 0; i < n; i++) { b.v += i; }
                return b.v;
            }
            int Fill(int[] a) {
                int k = 0;
                for (int i = 0; i <= a.Length; i++) { a[i] = i * i; k = i; }
                return k;
            }
            int Caught(int[] a) {
                int s = 0;
                for (int i = 0; i < 6; i++) {
                    try { s += a[i]; } catch (IndexOutOfRangeException) { s = -s; }
                }
                return s;
            }
            void Main() {
                int[] a = new int[50];
                for (int i = 0; i < 50; i++) { a[i] = i * 7919 - 100000; }
                Debug.Print(Sum(a, 50));
                Debug.Print(Mix(12345, 40));
                try { Debug.Print(Divide(2)); } catch (DivideByZeroException) { Debug.Print(-1); }
                Debug.Print(Divide(0));
                Debug.Print(Floats(30));
                Box b = new Box();
                Debug.Print(Bump(b, 100));
                try { Debug.Print(Bump(null, 3)); } catch (NullReferenceException) { Debug.Print(-2); }
                try { Debug.Print(Fill(new int[4])); } catch (IndexOutOfRangeException) { Debug.Print(-3); }
                Debug.Print(Caught(new int[3]));
            }
        }";
    // every loop is taken (`Main`'s too: its allocations by the helper)
    let app = build_app(src, &[framework()]).unwrap();
    let mut vm = Vm::new(load(vec![framework(), app]).unwrap(), Limits::default());
    let taken = vm.compile(&code_mem::Mem, true);
    assert!(taken >= 7, "{taken} compiled");
    let out = run(src);
    assert_eq!(out.len(), 9, "{out:?}");
    assert_eq!(out[2], -1);
    assert_eq!(&out[5..8], &[4950, -2, -3]);
}

/// Calls and returns in compiled code (docs/aot.md): direct, virtual and interface calls
/// between compiled methods, into the interpreter's (a native, a method that allocates) and
/// back, a null receiver, too deep a recursion, exceptions through compiled frames.
#[cfg(all(target_arch = "arm", feature = "aot"))]
#[test]
fn calls_run_compiled() {
    let src = "
        interface IArea { int Area(); }
        class Shape : IArea {
            public int k;
            public virtual int Area() { return k; }
            public int Twice() { return Area() * 2; }
        }
        class Square : Shape { public override int Area() { return k * k; } }
        class Program {
            int Fib(int n) { if (n < 2) { return n; } return Fib(n - 1) + Fib(n - 2); }
            int Deep(int n) { for (int i = 0; i < 2; i++) { n++; } return Deep(n) + 1; }
            int Sum(IArea[] a) { int s = 0; for (int i = 0; i < a.Length; i++) { s += a[i].Area(); } return s; }
            int Twices(Shape[] a) { int s = 0; for (int i = 0; i < a.Length; i++) { s += a[i].Twice(); } return s; }
            int[] Make(int n) { return new int[n]; }
            int Mixed(int n) { int s = 0; for (int i = 0; i < n; i++) { s += Make(i).Length + Fib(i % 5); } return s; }
            int Throws(int[] a, int n) { if (n == 0) { return a[3]; } return Throws(a, n - 1) + 1; }
            int Catches(int[] a, int n) {
                int s = 0;
                for (int i = 0; i < 2; i++) {
                    try { s += Throws(a, n); } catch (IndexOutOfRangeException) { s -= n; }
                }
                return s;
            }
            void Main() {
                Debug.Print(Fib(20));
                Shape s = new Shape(); s.k = 3;
                Square q = new Square(); q.k = 5;
                IArea[] a = new IArea[4]; a[0] = s; a[1] = q; a[2] = q; a[3] = s;
                Debug.Print(Sum(a));
                Shape[] b = new Shape[2]; b[0] = s; b[1] = q;
                Debug.Print(Twices(b));
                Debug.Print(Mixed(30));
                Debug.Print(Catches(new int[1], 10));
                a[2] = null;
                try { Debug.Print(Sum(a)); } catch (NullReferenceException) { Debug.Print(-1); }
                try { Debug.Print(Deep(0)); } catch (Exception) { Debug.Print(-2); }
            }
        }";
    let app = build_app(src, &[framework()]).unwrap();
    let mut vm = Vm::new(load(vec![framework(), app]).unwrap(), Limits::default());
    let taken = vm.compile(&code_mem::Mem, true);
    assert!(taken >= 6, "{taken} compiled");
    let (out, r, _) = exec(src, Limits::default());
    // (too deep a recursion is a fault, not an exception to catch)
    assert_eq!(r, Err(Fault::StackOverflow), "{out:?}");
    assert_eq!(out, vec![6765, 3 + 25 + 25 + 3, 6 + 50, 435 + 42, -20, -1]);
}

/// `Json.fr`: the reader's tokens, depths and escapes, `Skip`, errors with
/// their place; the writer (indented too); nodes parsed, looked up and
/// written back; `string.FromCharRange`.
#[test]
fn json_read_written_and_as_nodes() {
    let out = logs(
        r#"
        class Program {
            void Main() {
                string text = "{\"a\": 1, \"b\": [true, null, -2.5e3, \"x\\u00e7\\n\\ud83d\\ude00\"], \"c\": {}, \"big\": 12345678901}";
                JsonReader r = new JsonReader(text);
                string seen = "";
                while (r.Read()) { seen += $"{r.Depth}{JsonToken.Name(r.TokenType)}:{r.Value} "; }
                Debug.Log(seen);
                JsonNode n = JsonNode.Parse(text);
                Debug.Log(n.ToJson());
                Debug.Log(n.ToJson(true));
                Debug.Log($"{n.GetInt("a")} {n.GetArray("b").Count} {n.GetInt("big", -1)} {n.Get("b").At(3).AsString().Length} {n.Get("none") == null}");
                string[] bad = new string[] { "{\"a\":\n [1,]}", "[1] x", "", "{\"a\" 1}", "[\"\\q\"]", "[01]", "[1.]", "tru" };
                foreach (string b in bad) {
                    try { JsonNode.Parse(b); Debug.Log("no error"); } catch (JsonException e) { Debug.Log(e.Message); }
                }
                try { n.Get("big").AsInt(); } catch (OverflowException e) { Debug.Log("overflow"); }
                JsonWriter w = new JsonWriter();
                w.WriteStartObject().WritePropertyName("q\"").WriteString("tab\there").WritePropertyName("f").WriteFloat(0.5f)
                 .WritePropertyName("l").WriteStartArray().WriteInt(-2147483647 - 1).WriteBool(false).WriteNull().WriteEndArray().WriteEndObject();
                Debug.Log(w.ToString() + " " + w.IsComplete);
                try { new JsonWriter().WriteStartObject().WriteInt(1); } catch (InvalidOperationException e) { Debug.Log("no name"); }
                JsonReader r2 = new JsonReader("{\"skip\": {\"x\": [1, {\"y\": 2}]}, \"k\": 5, \"s\": [1]}");
                r2.Read();
                r2.Expect(JsonToken.StartObject);
                while (r2.Read() && r2.TokenType == JsonToken.PropertyName) {
                    string name = r2.GetString();
                    if (name == "k") { Debug.Log("k=" + r2.ReadAsInt()); } else { r2.Skip(); }
                }
                Debug.Log(JsonToken.Name(r2.TokenType) + " " + r2.Read());
                JsonObject o = new JsonObject().SetString("name", "Ada").SetInt("age", 36);
                o.Set("tags", new JsonArray().AddString("x").AddFloat(1.5f).Add(null));
                o.SetInt("age", 37);
                o.Remove("name");
                Debug.Log(o.ToString() + " " + o.Count + " " + o.NameAt(1));
                char[] cs = "abcdef".ToChars();
                Debug.Log(string.FromCharRange(cs, 1, 3) + string.FromCharRange(cs, 6, 0) + "|");
            }
        }"#,
    );
    assert_eq!(
        out,
        [
            "0StartObject: 1PropertyName:a 1Integer:1 1PropertyName:b 1StartArray: 2Boolean:true 2Null: \
             2Float:-2.5e3 2String:xç\n😀 1EndArray: 1PropertyName:c 1StartObject: 1EndObject: \
             1PropertyName:big 1Integer:12345678901 0EndObject: ",
            "{\"a\":1,\"b\":[true,null,-2.5e3,\"xç\\n😀\"],\"c\":{},\"big\":12345678901}",
            "{\n  \"a\": 1,\n  \"b\": [\n    true,\n    null,\n    -2.5e3,\n    \"xç\\n😀\"\n  ],\n  \"c\": {},\n  \"big\": 12345678901\n}",
            "1 4 -1 4 true",
            "Unexpected character ']' (line 2, column 5)",
            "Additional text after the JSON value (line 1, column 5)",
            "No JSON value in the text (line 1, column 1)",
            "Expected ':' after a property name (line 1, column 6)",
            "Unknown escape '\\q' (line 1, column 4)",
            "Not a number (line 1, column 3)",
            "Expected a digit after '.' (line 1, column 4)",
            "Unexpected character 't' (line 1, column 1)",
            "overflow",
            "{\"q\\\"\":\"tab\\there\",\"f\":0.5,\"l\":[-2147483648,false,null]} true",
            "no name",
            "k=5",
            "EndObject false",
            "{\"age\":37,\"tags\":[\"x\",1.5,null]} 2 tags",
            "bcd|",
        ]
    );
}

/// `Xml.fr`: the reader's nodes (declaration, DOCTYPE, comments, CDATA,
/// entities, namespaces, empty elements), errors with their place,
/// `ReadElementText`; the writer (indented, escapes); elements parsed and
/// written back.
#[test]
fn xml_read_written_and_as_elements() {
    let out = logs(
        r#"
        class Program {
            void Main() {
                string text = "<?xml version=\"1.0\"?>\r\n<!DOCTYPE feed [ <!ENTITY x \"y\"> ]>\n<feed xmlns=\"urn:a\" xmlns:m=\"urn:m\">\n  <!-- c -->\n  <item id='1' m:k=\"a&amp;b&#10;c\">Tea &lt;hot&gt; &#x1F600;</item>\n  <m:item id=\"2\"/>\n  <b><![CDATA[<raw>]]> tail</b>\n</feed>";
                XmlReader r = new XmlReader(text);
                while (r.Read()) {
                    string attrs = "";
                    for (int i = 0; i < r.AttributeCount; i++) { attrs += " " + r.AttributeName(i) + "=" + r.AttributeValue(i); }
                    Debug.Log($"{r.Depth} {XmlNodeType.Name(r.NodeType)} {r.Name} [{r.NamespaceURI}] '{r.Value}'{attrs}{(r.IsEmptyElement ? " empty" : "")}");
                }
                XmlElement root = XmlElement.Parse(text);
                Debug.Log(root.ToXml());
                Debug.Log(root.ToXml(true));
                Debug.Log($"{root.Elements("item").Length} {root.Element("item").GetAttribute("id")} {root.ElementText("b")} {root.Elements().Length}");
                string[] bad = new string[] { "<a><b></a>", "<a/><b/>", "<a>&foo;</a>", "text<a/>", "<a x='1' x='2'/>", "<p:a/>", "<a>", "<a>&</a>", "<a/><?xml version='1.0'?>" };
                foreach (string b in bad) {
                    try { XmlElement.Parse(b); Debug.Log("no error: " + b); } catch (XmlException e) { Debug.Log(e.Message); }
                }
                XmlWriter w = new XmlWriter(true);
                w.WriteStartDocument().WriteStartElement("a").WriteAttributeString("q", "x\"<\n").WriteComment("hi")
                 .WriteStartElement("b").WriteString("t & u").WriteStartElement("i").WriteEndElement().WriteEndElement()
                 .WriteElementString("c", "z").WriteStartElement("d").WriteCData("]]>").WriteEndElement().WriteEndElement();
                Debug.Log(w.ToString());
                try { w.WriteStartElement("again"); } catch (InvalidOperationException e) { Debug.Log("one root"); }
                XmlReader r2 = new XmlReader("<r><x>1<y>2</y>3</x><z>9</z></r>");
                r2.Read();
                r2.Read();
                Debug.Log(r2.ReadElementText() + " " + XmlNodeType.Name(r2.NodeType) + " " + r2.Name);
                r2.Read();
                r2.Skip();
                Debug.Log(XmlNodeType.Name(r2.NodeType) + " " + r2.Name + " " + r2.ReadToElement() + " " + r2.Name + " " + r2.Read());
                XmlElement e2 = new XmlElement("list").SetAttribute("n", "2");
                e2.AddElement("li").SetText("one");
                e2.AddElement("li").SetAttribute("x", "y").SetAttribute("x", null);
                Debug.Log(e2.ToString() + " " + e2.Text);
            }
        }"#,
    );
    assert_eq!(
        out,
        [
            "0 XmlDeclaration xml [] 'version=\"1.0\"'",
            "0 DocumentType feed [] '[ <!ENTITY x \"y\"> ]'",
            "0 Element feed [urn:a] '' xmlns=urn:a xmlns:m=urn:m",
            "1 Comment  [] ' c '",
            "1 Element item [urn:a] '' id=1 m:k=a&b\nc",
            "2 Text  [] 'Tea <hot> 😀'",
            "1 EndElement item [urn:a] ''",
            "1 Element m:item [urn:m] '' id=2 empty",
            "1 Element b [urn:a] ''",
            "2 CDATA  [] '<raw>'",
            "2 Text  [] ' tail'",
            "1 EndElement b [urn:a] ''",
            "0 EndElement feed [urn:a] ''",
            "<feed xmlns=\"urn:a\" xmlns:m=\"urn:m\"><item id=\"1\" m:k=\"a&amp;b&#xA;c\">Tea &lt;hot&gt; 😀</item>\
             <m:item id=\"2\"/><b><![CDATA[<raw>]]> tail</b></feed>",
            "<feed xmlns=\"urn:a\" xmlns:m=\"urn:m\">\n  <item id=\"1\" m:k=\"a&amp;b&#xA;c\">Tea &lt;hot&gt; 😀</item>\n  \
             <m:item id=\"2\"/>\n  <b><![CDATA[<raw>]]> tail</b>\n</feed>",
            "2 1 <raw> tail 3",
            "</a> where </b> was expected (line 1, column 10)",
            "A second root element (line 1, column 5)",
            "Unknown entity &foo; (line 1, column 4)",
            "Text before the root element (line 1, column 1)",
            "Attribute x twice (line 1, column 15)",
            "The prefix p isn't declared (line 1, column 7)",
            "The element <a> isn't closed (line 1, column 4)",
            "'&' without a reference: write &amp; (line 1, column 4)",
            "The XML declaration is only at the start (line 1, column 26)",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<a q=\"x&quot;&lt;&#xA;\">\n  <!--hi-->\n  <b>t &amp; u<i/></b>\n  \
             <c>z</c>\n  <d><![CDATA[]]]]><![CDATA[>]]></d>\n</a>",
            "one root",
            "123 EndElement x",
            "EndElement z true r false",
            "<list n=\"2\"><li>one</li><li/></list> one",
        ]
    );
}

/// `Looper.Millis()` moves inside `Main` by the host's live clock
/// (`Vm::time_us`); without one it is the turn's `now`.
#[test]
fn millis_moves_inside_main() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static T: AtomicU64 = AtomicU64::new(5_000_000);
    let fw = framework();
    let src = r#"class Program { void Main() {
        int a = Looper.Millis();
        int b = Looper.Millis();
        Debug.Log($"{a} {b - a} {Input.Time() - b}");
    } }"#;
    let app = build_pkg("com.millis", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
    for live in [false, true] {
        let mut vm = Vm::new(load(vec![fw.clone(), app.clone()]).unwrap(), Limits::default());
        vm.now = 2_000_000;
        if live {
            // 3 ms more at each reading
            vm.time_us = Some(|| T.fetch_add(3000, Ordering::Relaxed));
        }
        let mut host = Rec::default();
        vm.run_main(&mut host).map_err(|f| f.fault).unwrap();
        assert_eq!(host.log, [if live { "5000 3 3" } else { "2000 0 0" }]);
    }
}

/// `Files.fr`'s parts: a file read, written, appended to and cut a part at
/// a time; a database larger than a file read whole, read in parts.
#[test]
fn file_parts_and_a_large_database() {
    let fw = framework();
    let src = r#"class Program { void Main() {
        Debug.Log($"{Files.Size("p.bin")} {Files.ReadAt("p.bin", 0, 4) == null} {Files.Exists("p.bin")}");
        byte[] b = new byte[] { 1, 2, 3, 4, 5 };
        Debug.Log($"{Files.WriteAt("p.bin", 3, b, 1, 3)} {Files.Size("p.bin")} {Files.Exists("p.bin")}");
        byte[] r = Files.ReadAt("p.bin", 2, 10);
        Debug.Log($"{r.Length} {r[0]} {r[1]} {r[3]}");
        Debug.Log($"{Files.Append("p.bin", b)} {Files.Size("p.bin")} {Files.ReadAt("p.bin", 100, 4).Length} {Files.ReadAt("p.bin", 10, 4)[0]}");
        Debug.Log($"{Files.SetLength("p.bin", 2)} {Files.Size("p.bin")} {Files.Read("p.bin").Length}");
        try { Files.ReadAt("p.bin", -1, 1); } catch (ArgumentOutOfRangeException e) { Debug.Log("offset"); }
        try { Files.WriteAt("p.bin", 0, b, 3, 5); } catch (ArgumentOutOfRangeException e) { Debug.Log("count"); }
        try { Files.ReadAt("p.bin", 0, Files.PartMax + 1); } catch (ArgumentOutOfRangeException e) { Debug.Log("max"); }

        SqliteDatabase db = new SqliteDatabase("big.db");
        db.Execute("CREATE TABLE b(id INTEGER PRIMARY KEY, d BLOB)");
        db.BeginTransaction();
        for (int i = 0; i < 30; i++) { db.Execute("INSERT INTO b(d) VALUES (randomblob(100000))"); }
        db.SetTransactionSuccessful();
        db.EndTransaction();
        db.Close();
        int size = Files.Size("big.db");
        Debug.Log($"{size > 3000000} {Files.Size("big.db-journal")} {Files.Read("big.db") == null}");
        db = new SqliteDatabase("big.db");
        Debug.Log($"{db.QueryInt("SELECT count(*) FROM b")} {db.QueryInt("SELECT sum(length(d)) FROM b")}");
        db.Close();
        int total = 0;
        for (int at = 0; at < size; at += 65536) { total += Files.ReadAt("big.db", at, 65536).Length; }
        Debug.Log($"{total == size} {string.FromUtf8(Files.ReadAt("big.db", 0, 15))}");
    } }"#;
    let app = build_pkg("com.parts", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
    let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
    vm.files = Some(&FAKE_FILES);
    let mut host = Rec::default();
    let r = vm.run_main(&mut host).map_err(|f| f.fault);
    r.unwrap();
    assert_eq!(
        host.log,
        [
            "-1 true false",
            "true 6 true",
            "4 0 2 4",
            "true 11 0 5",
            "true 2 2",
            "offset",
            "count",
            "max",
            "true 0 true",
            "30 3000000",
            "true SQLite format 3",
        ]
    );
}

/// `Sqlite.fr`: a database made in an app's file, written at each commit
/// (not inside a transaction, not after a rollback), opened again by the
/// next run; statements bound and read by type; errors as
/// SqliteExceptions; a database in memory.
#[test]
fn sqlite_databases() {
    let fw = framework();
    let run = |src: &str| {
        let app = build_pkg("com.sql", src, std::slice::from_ref(&fw), 0, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        vm.files = Some(&FAKE_FILES);
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        r.unwrap();
        host.log
    };
    let file = || {
        let f = FILES.lock().unwrap();
        f.iter().find(|e| e.0 == "com.sql" && e.1 == "notes.db").map(|e| e.2.clone())
    };
    let first = r#"class Program { void Main() {
        SqliteDatabase db = new SqliteDatabase("notes.db");
        Debug.Log($"{db.Version} {db.HasTable("notes")}");
        db.Execute("CREATE TABLE notes(id INTEGER PRIMARY KEY, text TEXT NOT NULL UNIQUE, n INTEGER, f REAL, b BLOB)");
        db.Version = 3;
        db.Execute("INSERT INTO notes(text, n) VALUES (?, ?)", new string[] { "çay", "42" });
        Debug.Log($"{db.LastInsertRowId} {db.Changes} {db.HasTable("notes")}");
        SqliteStatement ins = db.Prepare("INSERT INTO notes(text, n, f, b) VALUES (:t, ?2, ?3, ?4)");
        Debug.Log($"{ins.ParameterCount} {ins.ParameterIndex(":t")} {ins.ParameterIndex(":none")}");
        byte[] b = new byte[] { 1, 2, 255 };
        db.BeginTransaction();
        try {
            for (int i = 0; i < 3; i++) {
                ins.BindString(1, $"note {i}").BindInt(2, i * 10).BindFloat(3, i + 0.5f).BindBlob(4, b);
                ins.Execute();
            }
            Debug.Log($"in {db.InTransaction}");
            db.SetTransactionSuccessful();
        } finally {
            db.EndTransaction();
        }
        db.BeginTransaction();
        db.Execute("DELETE FROM notes");
        db.EndTransaction();
        ins.Close();
        try { db.Execute("INSERT INTO notes(text) VALUES ('çay')"); } catch (SqliteException e) { Debug.Log($"{e.Code} {e.Message}"); }
        try { db.Execute("SELEC 1"); } catch (SqliteException e) { Debug.Log($"{e.Code} {e.Message}"); }
        try { db.Prepare("SELECT 1; SELECT 2"); } catch (ArgumentException e) { Debug.Log(e.Message); }
        try { ins.Read(); } catch (InvalidOperationException e) { Debug.Log(e.Message); }
        Debug.Log($"{db.QueryInt("SELECT count(*) FROM notes")} {db.QueryString("SELECT text FROM notes WHERE n = ?", new string[] { "20" })}");
        db.Execute("INSERT INTO notes(text, n) VALUES ('big', 5000000000)");
        db.Close();
        try { db.Execute("SELECT 1"); } catch (InvalidOperationException e) { Debug.Log(e.Message); }
    } }"#;
    let log = run(first);
    assert_eq!(
        log,
        [
            "0 false",
            "1 1 true",
            "4 1 0",
            "in true",
            "2067 UNIQUE constraint failed: notes.text",
            "1 near \"SELEC\": syntax error",
            "One statement only",
            "The statement is closed",
            "4 note 2",
            "The database is closed",
        ]
    );
    let image = file().unwrap();
    assert!(image.starts_with(b"SQLite format 3\0"), "{:?}", &image[..16]);

    let second = r#"class Program { void Main() {
        SqliteDatabase db = new SqliteDatabase("notes.db");
        SqliteStatement q = db.Query("SELECT id, text, n, f, b, n IS NULL AS none FROM notes ORDER BY id");
        string names = "";
        for (int i = 0; i < q.ColumnCount; i++) { names += q.ColumnName(i) + " "; }
        Debug.Log(names + q.ColumnIndex("f") + " " + db.Version);
        while (q.Read()) {
            string blob = q.IsNull(4) ? "null" : $"{q.GetBlob(4).Length}";
            string n;
            try { n = $"{q.GetInt(2)}"; } catch (OverflowException e) { n = "over " + q.GetString(2); }
            Debug.Log($"{q.GetInt(0)} {q.GetString(1)} {n} {q.GetFloat(3)} {q.ColumnType(3)} {blob} {q.GetBool(5)}");
        }
        q.Reset();
        Debug.Log($"{q.Read()} {q.GetString(1)}");
        q.Close();
        SqliteDatabase mem = new SqliteDatabase();
        mem.Execute("CREATE TABLE t(x); INSERT INTO t VALUES (1), (2)");
        Debug.Log($"{mem.QueryInt("SELECT sum(x) FROM t")} {mem.Name == null} {mem.QueryString("SELECT upper('ğ') || json_array(1, 2)")}");
        try { new SqliteDatabase("bad.db"); } catch (SqliteException e) { Debug.Log($"{e.Code} {e.Message}"); }
        db.Close();
    } }"#;
    FILES.lock().unwrap().push(("com.sql".into(), "bad.db".into(), vec![b'x'; 600]));
    let log = run(second);
    assert_eq!(
        log,
        [
            "id text n f b none 3 3",
            "1 çay 42 0 5 null false",
            "2 note 0 0 0.5 2 3 false",
            "3 note 1 10 1.5 2 3 false",
            "4 note 2 20 2.5 2 3 false",
            "5 big over 5000000000 0 5 null false",
            "true çay",
            "3 true ğ[1,2]",
            "26 file is not a database",
        ]
    );
    assert_eq!(file().unwrap().len(), image.len());
}

/// `Ferrite.Storage`: the shared storage's folders and files, the apps' own under
/// `/Ferrite/data`, each by its permission; on the host's files in memory.
#[test]
fn shared_storage() {
    use permissions::{ALL_FILES, STORAGE};
    let fw = framework();
    let run = |id: &str, perms: u32, src: &str| {
        let app = build_pkg(id, src, std::slice::from_ref(&fw), perms, &[]).unwrap();
        let mut vm = Vm::new(load(vec![fw.clone(), app]).unwrap(), Limits::default());
        vm.files = Some(&ferrite_cc::files::HOST_FILES);
        let mut host = Rec::default();
        let r = vm.run_main(&mut host).map_err(|f| f.fault);
        if let Err(Fault::Thrown(h)) = r { panic!("{} after {:?}", vm.exception_text(h), host.log); }
        r.unwrap();
        host.log
    };
    ferrite_cc::files::use_memory();
    let names = r#"
        string Names(string path) {
            StorageEntry[] all = Storage.List(path);
            if (all == null) { return "null"; }
            StringBuilder b = new StringBuilder();
            foreach (StorageEntry e in all) {
                b.Append(e.IsDirectory ? "[" + e.Name + "]" : $"{e.Name}:{e.Size}").Append(" ");
            }
            return b.ToString().Trim();
        }"#;
    let first = format!(
        r#"class Program {{ {names}
        void Main() {{
            Debug.Log(Names("/"));
            Debug.Log($"{{Storage.CreateDirectory("/Documents/Notes/Old")}} {{Storage.CreateDirectory("/Music")}}");
            Debug.Log($"{{Storage.WriteText("/Documents/Notes/a.txt", "héllo")}} {{Storage.WriteText("/Missing/a.txt", "x")}}");
            Debug.Log(Names("/") + " | " + Names("/Documents/Notes") + " | " + Names("/Documents/Notes/a.txt"));
            StorageEntry e = Storage.Info("/Documents/Notes/a.txt");
            Debug.Log($"{{e.Name}} {{e.Path}} {{e.Size}} {{e.Extension}} {{e.IsDirectory}} {{Storage.Info("/").Path}} {{Storage.Info("/Documents").IsDirectory}}");
            Debug.Log(Storage.ReadText("/Documents/Notes/a.txt") + " " + (Storage.Info("/Nothing") == null));
            byte[] b = new byte[] {{ 1, 2, 3 }};
            Debug.Log($"{{Storage.WriteAt("/Music/p.bin", 2, b)}} {{Storage.Append("/Music/p.bin", b)}} {{Storage.Size("/Music/p.bin")}} {{Storage.ReadAt("/Music/p.bin", 1, 3)[2]}}");
            Debug.Log($"{{Storage.Copy("/Documents", "/Backup")}} {{Storage.Copy("/Documents", "/Documents/x")}} {{Names("/Backup/Notes")}}");
            Debug.Log($"{{Storage.Move("/Backup/Notes/a.txt", "/Music/b.txt")}} {{Storage.Move("/Music", "/Music/Deeper")}} {{Names("/Music")}}");
            Debug.Log($"{{Storage.Delete("/Backup")}} {{Storage.Delete("/Backup", true)}} {{Storage.Exists("/Backup")}}");
            Debug.Log(Names("/Ferrite") + " | " + Names("/Ferrite/data") + " | " + Names("/Ferrite/data/com.one"));
            Debug.Log($"{{Storage.WriteText("/Ferrite/data/com.one/own.txt", "mine")}} {{Files.ReadText("own.txt")}} {{Storage.Delete("/Ferrite")}}");
            foreach (string p in new string[] {{ "x", "/a/../b", "/ferrite/x", "/Ferrite/obb" }}) {{
                try {{ Storage.Info(p); }} catch (ArgumentException x) {{ Debug.Log(x.Message); }}
            }}
            try {{ Storage.List("/Ferrite/data/com.two"); }} catch (UnauthorizedAccessException x) {{ Debug.Log(x.Message); }}
            Debug.Log($"{{Storage.Combine("/", "a")}} {{Storage.Combine("/a/", "b")}} {{Storage.Parent("/a/b")}} {{Storage.Parent("/a")}} {{Storage.Parent("/") == null}} {{Storage.NameOf("/a/b.TXT/")}} {{Storage.ExtensionOf("b.TXT")}} {{Storage.IsValidName("a/b")}}");
        }} }}"#
    );
    let log = run("com.one", STORAGE, &first);
    assert_eq!(
        log,
        [
            "[Ferrite]",
            "true true",
            "true false",
            "[Documents] [Ferrite] [Music] | [Old] a.txt:6 | null",
            "a.txt /Documents/Notes/a.txt 6 txt false / true",
            "héllo true",
            "true true 8 2",
            "true false [Old] a.txt:6",
            "true false b.txt:6 p.bin:8",
            "false true false",
            "[data] | [com.one] | ",
            "true mine false",
            "Not a path: 'x'",
            "Not a path: '/a/../b'",
            "Not a path: '/ferrite/x'",
            "Not a path: '/Ferrite/obb'",
            "'/Ferrite/data/com.two' needs the permission `all_files`",
            "/a /a/b /a / true b.TXT txt false",
        ]
    );
    // another app: the shared storage only with `storage`; every app's with `all_files`
    let second = format!(
        r#"class Program {{ {names}
        void Main() {{
            try {{ Storage.List("/Music"); }} catch (UnauthorizedAccessException x) {{ Debug.Log(x.Message); }}
            Debug.Log(Names("/") + " | " + Names("/Ferrite/data") + " | " + Names("/Ferrite/data/com.one"));
            Debug.Log(Storage.ReadText("/Ferrite/data/com.one/own.txt"));
        }} }}"#
    );
    assert_eq!(
        run("com.two", ALL_FILES, &second),
        [
            "'/Music' needs the permission `storage`",
            "[Ferrite] | [com.one] [com.two] | own.txt:4",
            "mine",
        ]
    );
}

/// Generics as the loader takes them (docs/generics.md, step 1): modules
/// written by hand, as the compiler doesn't make them yet.
mod generics {
    use super::*;
    use ferrite_format::module::{NONE, flags};
    use ferrite_format::{
        ClassDef, FieldDef, Inst, Kind, MemberRef, MethodDef, MethodInst, PARAM_METHOD, Require, TypeParam,
        TypeRef, param_flags,
    };

    const T0: TypeRef = TypeRef {
        kind: Kind::Param,
        class: 0,
        dims: 0,
    };
    const M0: TypeRef = TypeRef {
        kind: Kind::Param,
        class: PARAM_METHOD as u32,
        dims: 0,
    };

    fn prim(k: Kind) -> TypeRef {
        TypeRef::prim(k)
    }

    /// A module put together by hand.
    struct B {
        m: Module,
    }

    impl B {
        fn new(package: &str, requires: &[&str]) -> B {
            let mut b = B {
                m: Module {
                    entry: NONE,
                    label: NONE,
                    package_version: 1,
                    ..Module::default()
                },
            };
            b.m.name = b.s(package);
            for r in requires {
                let name = b.s(r);
                b.m.requires.push(Require { name, version: 1 });
            }
            b
        }
        fn s(&mut self, t: &str) -> u32 {
            if let Some(i) = self.m.strings.iter().position(|x| x == t) {
                return i as u32;
            }
            self.m.strings.push(t.into());
            self.m.strings.len() as u32 - 1
        }
        fn class(&mut self, name: &str, params: usize, fields: &[(&str, TypeRef)]) -> u32 {
            let name = self.s(name);
            let fields = fields
                .iter()
                .map(|&(n, ty)| FieldDef {
                    name: self.s(n),
                    flags: 0,
                    ty,
                })
                .collect();
            self.m.classes.push(ClassDef {
                name,
                super_class: NONE,
                flags: 0,
                interfaces: vec![],
                fields,
                consts: vec![],
                type_params: vec![TypeParam::default(); params],
            });
            self.m.classes.len() as u32 - 1
        }
        /// (local classes: own first, so imports and insts after all own ones)
        fn import(&mut self, name: &str) -> u32 {
            let s = self.s(name);
            self.m.import_classes.push(s);
            (self.m.classes.len() + self.m.import_classes.len() - 1) as u32
        }
        fn inst(&mut self, class: u32, args: &[TypeRef]) -> u32 {
            self.m.insts.push(Inst {
                class,
                args: args.to_vec(),
            });
            (self.m.classes.len() + self.m.import_classes.len() + self.m.insts.len() - 1) as u32
        }
        fn field(&mut self, class: u32, name: &str) -> u16 {
            let name = self.s(name);
            self.m.field_refs.push(MemberRef { class, name });
            self.m.field_refs.len() as u16 - 1
        }
        #[allow(clippy::too_many_arguments)]
        fn method(
            &mut self,
            class: u32,
            name: &str,
            flags: u16,
            ret: TypeRef,
            params: &[TypeRef],
            regs: u16,
            refs: &[u8],
            param_regs: &[(u8, u8)],
            code: Vec<u8>,
        ) -> u32 {
            let name = self.s(name);
            let mut ref_regs = vec![0u8; (regs as usize).div_ceil(8)];
            for &r in refs {
                ref_regs[r as usize / 8] |= 1 << (r % 8);
            }
            self.m.methods.push(MethodDef {
                class,
                name,
                flags,
                ret,
                params: params.to_vec(),
                info: vec![],
                regs,
                ref_regs,
                code,
                handlers: vec![],
                type_params: vec![],
                param_regs: param_regs.to_vec(),
                source: NONE,
                lines: vec![],
            });
            self.m.methods.len() as u32 - 1
        }
        /// (local methods: own first; add them all before these)
        fn import_method(&mut self, class: u32, name: &str) -> u16 {
            let name = self.s(name);
            self.m.import_methods.push(MemberRef { class, name });
            (self.m.methods.len() + self.m.import_methods.len() - 1) as u16
        }
        fn method_inst(&mut self, method: u16, args: &[TypeRef]) -> u16 {
            self.m.method_insts.push(MethodInst {
                method: method as u32,
                args: args.to_vec(),
            });
            (self.m.methods.len() + self.m.import_methods.len() + self.m.method_insts.len() - 1) as u16
        }
    }

    // instructions
    fn w(o: u8, rest: &[u8]) -> Vec<u8> {
        let mut v = vec![o];
        v.extend_from_slice(rest);
        v
    }
    fn le(x: u16) -> [u8; 2] {
        x.to_le_bytes()
    }
    fn rrr(o: u8, a: u8, b: u8, c: u8) -> Vec<u8> {
        w(o, &[a, b, c])
    }
    fn rrb(o: u8, a: u8, b: u8, k: u8) -> Vec<u8> {
        w(o, &[a, b, k])
    }
    fn rrf(o: u8, a: u8, b: u8, f: u16) -> Vec<u8> {
        w(o, &[a, b, le(f)[0], le(f)[1]])
    }
    fn new(a: u8, class: u32) -> Vec<u8> {
        let c = le(class as u16);
        w(op::NEW, &[a, c[0], c[1]])
    }
    fn konst(a: u8, v: u32) -> Vec<u8> {
        let mut x = vec![op::CONST, a];
        x.extend_from_slice(&v.to_le_bytes());
        x
    }
    fn sconst(a: u8, s: u32) -> Vec<u8> {
        let c = le(s as u16);
        w(op::SCONST, &[a, c[0], c[1]])
    }
    fn call(m: u16, dst: u8, args: &[u8]) -> Vec<u8> {
        let c = le(m);
        let mut x = vec![op::CALL, c[0], c[1], dst, args.len() as u8];
        x.extend_from_slice(args);
        x
    }
    fn ret(a: u8) -> Vec<u8> {
        vec![op::RET, a]
    }
    const RV: u8 = op::RET_VOID;
    const NO: u8 = op::NO_REG;

    /// test.gen: `Box<T>` (a value), `Bag<T>` (an array of them: `T[]`,
    /// `==`, hash codes), `Util.Wrap<T>` (a generic method making a
    /// `Box<T>`).
    fn library() -> Module {
        let mut b = B::new("test.gen", &[]);
        let gbox = b.class("G.Box", 1, &[("value", T0)]);
        let tarr = TypeRef { dims: 1, ..T0 };
        let gbag = b.class("G.Bag", 1, &[("items", tarr), ("count", prim(Kind::Int))]);
        let util = b.class("G.Util", 0, &[]);
        let box_t = b.inst(gbox, &[T0]);
        let bag_t = b.inst(gbag, &[T0]);
        let box_m = b.inst(gbox, &[M0]);
        let value = b.field(box_t, "value");
        let items = b.field(bag_t, "items");
        let count = b.field(bag_t, "count");
        let (rb, rg) = (TypeRef::class(box_t), TypeRef::class(bag_t));
        let int = prim(Kind::Int);
        let void = TypeRef::VOID;
        b.method(gbox, ".ctor", flags::CTOR, void, &[rb, T0], 2, &[0], &[(1, 0)], [rrf(op::PUTF, 1, 0, value), vec![RV]].concat());
        b.method(gbox, "Get", 0, T0, &[rb], 2, &[0], &[(1, 0)], [rrf(op::GETF, 1, 0, value), ret(1)].concat());
        b.method(gbox, "Set", 0, void, &[rb, T0], 2, &[0], &[(1, 0)], [rrf(op::PUTF, 1, 0, value), vec![RV]].concat());
        b.method(
            gbag,
            ".ctor",
            flags::CTOR,
            void,
            &[rg],
            3,
            &[0, 2],
            &[],
            [konst(1, 8), rrb(op::NEWARR_P, 2, 1, 0), rrf(op::PUTF, 2, 0, items), vec![RV]].concat(),
        );
        // Add(T x): items[count++] = x
        b.method(
            gbag,
            "Add",
            0,
            void,
            &[rg, T0],
            5,
            &[0, 2],
            &[(1, 0)],
            [
                rrf(op::GETF, 2, 0, items),
                rrf(op::GETF, 3, 0, count),
                rrr(op::APUT_P, 1, 2, 3),
                w(op::ADDI, &[3, 3, 1, 0]),
                rrf(op::PUTF, 3, 0, count),
                vec![RV],
            ]
            .concat(),
        );
        // At(int i): items[i]
        b.method(
            gbag,
            "At",
            0,
            T0,
            &[rg, int],
            4,
            &[0, 2],
            &[(3, 0)],
            [rrf(op::GETF, 2, 0, items), rrr(op::AGET_P, 3, 2, 1), ret(3)].concat(),
        );
        // IndexOf(T x): the first i with items[i] == x, else -1
        b.method(
            gbag,
            "IndexOf",
            0,
            int,
            &[rg, T0],
            7,
            &[0, 2],
            &[(1, 0), (5, 0)],
            [
                rrf(op::GETF, 2, 0, items),           // 0
                rrf(op::GETF, 3, 0, count),           // 5
                konst(4, 0),                          // 10
                w(op::JGE, &[4, 3, 43, 0]),           // 16: test
                rrr(op::AGET_P, 5, 2, 4),             // 21
                rrr(op::EQ_P, 6, 5, 1),               // 25
                w(op::JNZ, &[6, 41, 0]),              // 29
                w(op::ADDI, &[4, 4, 1, 0]),           // 33
                w(op::JMP, &[16, 0]),                 // 38
                ret(4),                               // 41: found
                konst(4, -1i32 as u32),               // 43: none
                ret(4),
            ]
            .concat(),
        );
        b.method(gbag, "Hash", 0, int, &[rg, T0], 3, &[0], &[(1, 0)], [rrb(op::HASH_P, 2, 1, 0), ret(2)].concat());
        // static Box<T> Wrap<T>(T v): new Box<T>(v)
        let wrap_code_at = b.m.methods.len();
        b.method(util, "Wrap", flags::STATIC, TypeRef::class(box_m), &[M0], 2, &[1], &[(0, PARAM_METHOD)], vec![]);
        b.m.methods[wrap_code_at].type_params = vec![TypeParam::default()];
        let ctor_m = b.import_method(box_m, ".ctor");
        b.m.methods[wrap_code_at].code = [new(1, box_m), call(ctor_m, NO, &[1, 0]), ret(1)].concat();
        b.m
    }

    /// The app: each of them used, its results printed.
    fn app() -> Module {
        let mut b = B::new("test.app", &["ferrite.framework", "test.gen"]);
        let prog = b.class("Program", 0, &[]);
        b.m.entry = prog;
        let debug = b.import("Ferrite.Debug");
        let gbox = b.import("G.Box");
        let gbag = b.import("G.Bag");
        let util = b.import("G.Util");
        let box_i = b.inst(gbox, &[prim(Kind::Int)]);
        let box_s = b.inst(gbox, &[prim(Kind::Str)]);
        let box_p = b.inst(gbox, &[TypeRef::class(prog)]);
        let bag_f = b.inst(gbag, &[prim(Kind::Float)]);
        let bag_b = b.inst(gbag, &[prim(Kind::Byte)]);
        let bag_s = b.inst(gbag, &[prim(Kind::Str)]);
        let bag_i = b.inst(gbag, &[prim(Kind::Int)]);
        b.method(prog, ".ctor", flags::CTOR, TypeRef::VOID, &[TypeRef::class(prog)], 1, &[0], &[], vec![RV]);
        let main_at = b.method(prog, "Main", 0, TypeRef::VOID, &[TypeRef::class(prog)], 8, &[0, 2, 5, 6], &[], vec![]);
        let print = b.import_method(debug, "Print");
        let im = |b: &mut B, c: u32, n: &str| b.import_method(c, n);
        let (bi_new, bi_get) = (im(&mut b, box_i, ".ctor"), im(&mut b, box_i, "Get"));
        let (bs_new, bs_get) = (im(&mut b, box_s, ".ctor"), im(&mut b, box_s, "Get"));
        let (bp_new, bp_get) = (im(&mut b, box_p, ".ctor"), im(&mut b, box_p, "Get"));
        let (bf_new, bf_add, bf_index, bf_hash) = (
            im(&mut b, bag_f, ".ctor"),
            im(&mut b, bag_f, "Add"),
            im(&mut b, bag_f, "IndexOf"),
            im(&mut b, bag_f, "Hash"),
        );
        let (bb_new, bb_add, bb_at, bb_index) = (
            im(&mut b, bag_b, ".ctor"),
            im(&mut b, bag_b, "Add"),
            im(&mut b, bag_b, "At"),
            im(&mut b, bag_b, "IndexOf"),
        );
        let (bs2_new, bs2_add, bs2_index, bs2_hash) = (
            im(&mut b, bag_s, ".ctor"),
            im(&mut b, bag_s, "Add"),
            im(&mut b, bag_s, "IndexOf"),
            im(&mut b, bag_s, "Hash"),
        );
        let (bi2_new, bi2_hash) = (im(&mut b, bag_i, ".ctor"), im(&mut b, bag_i, "Hash"));
        let wrap = im(&mut b, util, "Wrap");
        let wrap_i = b.method_inst(wrap, &[prim(Kind::Int)]);
        let (hi, a, xy, x, y) = (b.s("hi"), b.s("a"), b.s("xy"), b.s("x"), b.s("y"));
        let p = |r: u8| call(print, NO, &[r]);
        b.m.methods[main_at as usize].code = [
            // Box<int>: 5
            new(2, box_i),
            konst(1, 5),
            call(bi_new, NO, &[2, 1]),
            call(bi_get, 3, &[2]),
            p(3),
            // Box<string>: "hi".Length
            new(2, box_s),
            sconst(5, hi),
            call(bs_new, NO, &[2, 5]),
            call(bs_get, 6, &[2]),
            rrr(op::SLEN, 3, 6, 0)[..3].to_vec(),
            p(3),
            // Box<Program>: this back
            new(2, box_p),
            call(bp_new, NO, &[2, 0]),
            call(bp_get, 6, &[2]),
            rrr(op::EQ, 3, 6, 0),
            p(3),
            // Bag<float>: IndexOf(2.5) 1, Hash(-0.0) 0
            new(2, bag_f),
            call(bf_new, NO, &[2]),
            konst(4, 1.5f32.to_bits()),
            call(bf_add, NO, &[2, 4]),
            konst(4, 2.5f32.to_bits()),
            call(bf_add, NO, &[2, 4]),
            call(bf_index, 3, &[2, 4]),
            p(3),
            konst(4, (-0.0f32).to_bits()),
            call(bf_hash, 3, &[2, 4]),
            p(3),
            // Bag<byte>: packed, At(0) 200, IndexOf(7) 1
            new(2, bag_b),
            call(bb_new, NO, &[2]),
            konst(1, 200),
            call(bb_add, NO, &[2, 1]),
            konst(1, 7),
            call(bb_add, NO, &[2, 1]),
            konst(1, 0),
            call(bb_at, 3, &[2, 1]),
            p(3),
            konst(1, 7),
            call(bb_index, 3, &[2, 1]),
            p(3),
            // Bag<string>: == by content, its hash too
            new(2, bag_s),
            call(bs2_new, NO, &[2]),
            sconst(5, a),
            call(bs2_add, NO, &[2, 5]),
            sconst(5, xy),
            call(bs2_add, NO, &[2, 5]),
            sconst(5, x),
            sconst(6, y),
            rrr(op::SCAT, 6, 5, 6),
            call(bs2_index, 3, &[2, 6]),
            p(3),
            call(bs2_hash, 3, &[2, 6]),
            sconst(5, xy),
            call(bs2_hash, 7, &[2, 5]),
            rrr(op::EQ, 3, 3, 7),
            p(3),
            // Bag<int>: Hash(42) 42
            new(2, bag_i),
            call(bi2_new, NO, &[2]),
            konst(1, 42),
            call(bi2_hash, 3, &[2, 1]),
            p(3),
            // Util.Wrap<int>(9).Get(): 9
            konst(1, 9),
            call(wrap_i, 2, &[1]),
            call(bi_get, 3, &[2]),
            p(3),
            vec![RV],
        ]
        .concat();
        b.m
    }

    #[test]
    fn instantiations_by_shape() {
        let fw = framework();
        let (lib, app) = (library(), app());
        // (white space as one)
        let text = ferrite_cc::dis::module(&lib).split_whitespace().collect::<Vec<_>>().join(" ");
        for line in [
            "class G.Box<T0>",
            "inst #5 G.Box<M0>",
            "newarr.p r2, r1, T0",
            "aget.p r5, r2, r4",
            "static G.Box<M0> Wrap<M0>(M0)",
            "params [ r0:M0 ]",
        ] {
            assert!(text.contains(line), "{line}");
        }
        let (host, r, vm) = run_both(vec![fw.clone(), lib.clone(), app.clone()], Limits::default());
        r.unwrap();
        assert_eq!(host.out, [5, 2, 1, 1, 0, 200, 1, 1, 1, 42, 9]);
        // one class a shape; a reference's traced
        let p = vm.prog();
        let named = |n: &str| (0..p.classes.len()).filter(|&c| p.classes[c].name == n).collect::<Vec<_>>();
        for n in ["G.Box<int>", "G.Box<string>", "G.Box<ref>", "G.Bag<float>", "G.Bag<byte>", "G.Bag<string>"] {
            assert_eq!(named(n).len(), 1, "{n}");
        }
        let refs = |n: &str| p.classes[named(n)[0]].ref_slots.clone();
        assert_eq!(refs("G.Box<string>"), [1]);
        assert_eq!(refs("G.Box<ref>"), [1]);
        assert!(refs("G.Box<int>").iter().all(|&b| b == 0));
        assert_eq!(refs("G.Bag<byte>"), [1], "items: a T[]");
        // the placeholders written: a packed byte array, `seq`
        let code_of = |c: &str, m: &str| {
            let c = named(c)[0] as u32;
            p.methods[p.find_method(c, m).unwrap() as usize].code.clone()
        };
        assert!(code_of("G.Bag<byte>", ".ctor").contains(&op::NEWARR));
        assert!(code_of("G.Bag<byte>", "At").contains(&op::BGET));
        assert!(code_of("G.Bag<string>", "IndexOf").contains(&op::SEQ));
        assert!(code_of("G.Bag<float>", "IndexOf").contains(&op::FEQ));

        // the library's instantiations made in the base, the app's on it
        let mut prog = Program::new();
        prog.load(fw.clone(), &mut Rec::default()).unwrap();
        prog.load(lib.clone(), &mut Rec::default()).unwrap();
        let base = Base::new(prog);
        let mut on = Program::on(&base);
        on.load(app, &mut Rec::default()).unwrap();
        assert!(on.classes.shared() < on.classes.len());
        assert!(
            (0..on.classes.shared()).all(|c| !on.classes[c].name.starts_with("G.Box<")),
            "the library made none"
        );
    }

    /// Load `lib` and an app that is only `main`'s code over `insts` of it.
    fn load_with(lib: Module, app: impl FnOnce(&mut B)) -> Option<LoadError> {
        let mut b = B::new("test.app", &["ferrite.framework", "test.gen"]);
        let prog = b.class("Program", 0, &[]);
        b.m.entry = prog;
        app(&mut b);
        load(vec![framework(), lib, b.m]).err()
    }

    #[test]
    fn generics_used_wrongly() {
        // a generic class without its arguments
        let e = load_with(library(), |b| {
            let gbox = b.import("G.Box");
            b.method(0, "Main", 0, TypeRef::VOID, &[TypeRef::class(0)], 2, &[0, 1], &[], [new(1, gbox), vec![RV]].concat());
        });
        assert!(matches!(e, Some(LoadError::BadGeneric(_))), "{e:?}");
        // too many arguments
        let e = load_with(library(), |b| {
            let gbox = b.import("G.Box");
            b.inst(gbox, &[prim(Kind::Int), prim(Kind::Int)]);
        });
        assert!(matches!(e, Some(LoadError::BadGeneric(_))), "{e:?}");
        // a primitive where `class` is asked
        let mut lib = library();
        lib.classes[0].type_params[0].flags = param_flags::CLASS;
        let e = load_with(lib, |b| {
            let gbox = b.import("G.Box");
            let box_i = b.inst(gbox, &[prim(Kind::Int)]);
            b.method(0, "Main", 0, TypeRef::VOID, &[TypeRef::class(0)], 2, &[0, 1], &[], [new(1, box_i), vec![RV]].concat());
        });
        assert!(matches!(e, Some(LoadError::BadGeneric(ref n)) if n == "G.Box<int>"), "{e:?}");
        // a placeholder outside a generic body
        let e = load_with(library(), |b| {
            b.method(0, "Main", 0, TypeRef::VOID, &[TypeRef::class(0)], 3, &[0, 2], &[], [konst(1, 1), rrb(op::NEWARR_P, 2, 1, 0), vec![RV]].concat());
        });
        assert!(matches!(e, Some(LoadError::BadCode { .. })), "{e:?}");
        // a generic class its own superclass
        let mut lib = B::new("test.gen", &[]);
        let gloop = lib.class("G.Loop", 1, &[]);
        let loop_t = lib.inst(gloop, &[T0]);
        lib.m.classes[gloop as usize].super_class = loop_t;
        let e = load_with(lib.m, |b| {
            let l = b.import("G.Loop");
            let li = b.inst(l, &[prim(Kind::Int)]);
            b.method(0, "Main", 0, TypeRef::VOID, &[TypeRef::class(0)], 2, &[0, 1], &[], [new(1, li), vec![RV]].concat());
        });
        assert!(matches!(e, Some(LoadError::BadGeneric(_))), "{e:?}");
    }

    #[test]
    fn a_failed_load_takes_its_generics_back() {
        let mut prog = Program::new();
        prog.load(framework(), &mut Rec::default()).unwrap();
        let (nc, nm, nl) = (prog.classes.len(), prog.methods.len(), prog.literals.len());
        // Util.Bad makes a Box<int> and calls what it hasn't: the load fails
        // after Box<int> was made
        let mut lib = B::new("test.gen", &[]);
        let gbox = lib.class("G.Box", 1, &[("value", T0)]);
        let util = lib.class("G.Util", 0, &[]);
        let box_t = lib.inst(gbox, &[T0]);
        let box_i = lib.inst(gbox, &[prim(Kind::Int)]);
        let value = lib.field(box_t, "value");
        let rb = TypeRef::class(box_t);
        lib.method(gbox, "Get", 0, T0, &[rb], 2, &[0], &[(1, 0)], [rrf(op::GETF, 1, 0, value), ret(1)].concat());
        let s = lib.s("text");
        let bad_at = lib.method(util, "Bad", flags::STATIC, TypeRef::VOID, &[], 2, &[0, 1], &[], vec![]);
        let nothing = lib.import_method(box_i, "Nothing");
        lib.m.methods[bad_at as usize].code = [new(0, box_i), sconst(1, s), call(nothing, NO, &[0]), vec![RV]].concat();
        let e = prog.load(lib.m.clone(), &mut Rec::default());
        assert_eq!(e, Err(LoadError::MissingMethod("G.Box<int>.Nothing".into())));
        assert_eq!((prog.classes.len(), prog.methods.len(), prog.literals.len()), (nc, nm, nl));
        assert!(prog.generic_named("G.Box").is_none());
        // without the call it loads
        lib.m.methods[bad_at as usize].code = [new(0, box_i), vec![RV]].concat();
        prog.load(lib.m, &mut Rec::default()).unwrap();
        assert!(prog.generic_named("G.Box").is_some());
        assert!((nc..prog.classes.len()).any(|c| prog.classes[c].name == "G.Box<int>"));
    }

    // --- written in the language (step 2: generic classes) ---

    #[test]
    fn generic_classes() {
        let out = run("
            class Box<T> {
                private T value;
                public Box(T value) { this.value = value; }
                public T Get() { return value; }
                public void Set(T v) { value = v; }
                public bool Holds(T v) { return value == v; }
                public bool Lacks(T v) { return value != v; }
                public int Hash() { return value.GetHashCode(); }
                public T Zero() { return default(T); }
            }
            class Bag<T> {
                private T[] items = new T[2];
                private int count;
                public int Count { get { return count; } }
                public void Add(T x) {
                    if (count == items.Length) {
                        T[] more = new T[count * 2];
                        for (int i = 0; i < count; i++) { more[i] = items[i]; }
                        items = more;
                    }
                    items[count++] = x;
                }
                public T At(int i) { return items[i]; }
                public int IndexOf(T x) {
                    for (int i = 0; i < count; i++) {
                        if (items[i] == x) { return i; }
                    }
                    return -1;
                }
                public Box<T> First() { return new Box<T>(items[0]); }
                public int Sum(Bag<int> other) { return other.At(0) + other.Count; }
            }
            class Point { public int x; public Point(int x) { this.x = x; } }
            class Program {
                void Main() {
                    Box<int> a = new Box<int>(5);
                    Debug.Print(a.Get());
                    a.Set(7);
                    Debug.Print(a.Get() + 1);
                    Debug.Print(a.Holds(7) ? 1 : 0);
                    Debug.Print(a.Lacks(7) ? 1 : 0);
                    Box<string> s = new Box<string>(\"hi\");
                    Debug.Print(s.Get().Length);
                    string h = \"h\";
                    Debug.Print(s.Holds(h + \"i\") ? 1 : 0);
                    Box<Point> p = new Box<Point>(new Point(3));
                    Debug.Print(p.Get().x);
                    Debug.Print(p.Holds(new Point(3)) ? 1 : 0);
                    Debug.Print(p.Holds(p.Get()) ? 1 : 0);
                    Box<float> f = new Box<float>(1.5);
                    Debug.Print((int)(f.Get() * 2));
                    Debug.Print(f.Zero() == 0.0 ? 1 : 0);
                    Bag<byte> b = new Bag<byte>();
                    b.Add(1);
                    b.Add(200);
                    b.Add(3);
                    Debug.Print(b.Count);
                    Debug.Print(b.At(1));
                    Debug.Print(b.IndexOf(3));
                    Bag<string> names = new Bag<string>();
                    names.Add(\"a\");
                    names.Add(\"b\");
                    names.Add(\"c\");
                    Debug.Print(names.IndexOf(\"c\"));
                    Debug.Print(names.First().Get().Length);
                    Debug.Print(a.Hash());
                    Debug.Print(s.Zero() == null ? 1 : 0);
                    Debug.Print(p.Zero() == null ? 1 : 0);
                    Bag<int> ints = new Bag<int>();
                    ints.Add(40);
                    Debug.Print(names.Sum(ints));
                    Box<Box<int>> bb = new Box<Box<int>>(a);
                    Debug.Print(bb.Get().Get());
                    Box<int[]> arr = new Box<int[]>(new int[] { 4, 5 });
                    Debug.Print(arr.Get()[1]);
                }
            }");
        assert_eq!(out, vec![5, 8, 1, 0, 2, 1, 3, 0, 1, 3, 1, 3, 200, 2, 2, 1, 7, 1, 1, 41, 7, 5]);
    }

    #[test]
    fn generic_class_forms() {
        // auto-properties, `??` and `?:` on a `T`, `foreach` over a `T[]`,
        // a static method and a const of a generic class, hash codes
        let out = run("
            class Box<T> where T : class {
                public T Value { get; set; }
                public T Or(T other) { return Value ?? other; }
                public T Pick(bool a, T b) { return a ? Value : b; }
            }
            class Seq<T> {
                T[] items;
                public Seq(T[] items) { this.items = items; }
                public static int Twice(int n) { return n * 2; }
                public int Count() {
                    int n = 0;
                    foreach (T x in items) { n++; }
                    return Twice(n);
                }
                public T Last() { T last = default(T); foreach (var x in items) { last = x; } return last; }
                public bool Has(T y) { foreach (T x in items) { if (x == y) return true; } return false; }
                public const int K = 3;
            }
            class Program {
                void Main() {
                    Box<string> b = new Box<string>();
                    Debug.Print(b.Or(\"abc\").Length);
                    b.Value = \"z\";
                    Debug.Print(b.Or(\"abc\").Length);
                    Debug.Print(b.Pick(false, \"four\").Length);
                    Seq<int> s = new Seq<int>(new int[] { 1, 2, 3 });
                    Debug.Print(s.Count());
                    Debug.Print(s.Last());
                    Debug.Print(s.Has(2) ? 1 : 0);
                    Seq<char> c = new Seq<char>(new char[] { 'a', 'b' });
                    Debug.Print(c.Last());
                    Debug.Print(c.Has('c') ? 1 : 0);
                    Debug.Print(\"x\".GetHashCode() == \"x\".GetHashCode() ? 1 : 0);
                    Debug.Print(5.GetHashCode());
                }
            }");
        assert_eq!(out, vec![3, 1, 4, 6, 3, 1, 98, 0, 1, 5]);
    }

    #[test]
    fn generic_bases_interfaces_and_constraints() {
        let out = run("
            interface IShape { int Area(); }
            class Sq : IShape {
                int s;
                public Sq(int s) { this.s = s; }
                public int Area() { return s * s; }
            }
            interface ISource<T> { T Next(); }
            class Counter : ISource<int> {
                int n;
                public int Next() { n++; return n; }
            }
            class Words : ISource<string> {
                public string Next() { return \"word\"; }
            }
            class Pile<T> {
                protected T[] items = new T[8];
                protected int count;
                public void Push(T x) { items[count++] = x; }
                public T Pop() { count--; return items[count]; }
                public int Count => count;
                public virtual int Weight() { return count; }
            }
            class Shapes<T> : Pile<T> where T : IShape {
                public int Total() {
                    int t = 0;
                    for (int i = 0; i < count; i++) { t += items[i].Area(); }
                    return t;
                }
                public override int Weight() { return Total(); }
                public IShape Top() { return items[count - 1]; }
            }
            class Names : Pile<string> {
                public Names() { Push(\"first\"); }
                public string Peek() { return items[count - 1]; }
            }
            class Holder<T> where T : class {
                T held;
                public bool Empty() { return held == null; }
                public void Put(T x) { held = x; }
                public T Take() { T x = held; held = null; return x; }
            }
            class Program {
                int Drain(ISource<int> src, int n) {
                    int t = 0;
                    for (int i = 0; i < n; i++) { t += src.Next(); }
                    return t;
                }
                void Main() {
                    Shapes<Sq> sh = new Shapes<Sq>();
                    sh.Push(new Sq(2));
                    sh.Push(new Sq(3));
                    Debug.Print(sh.Total());
                    Pile<Sq> pile = sh;
                    Debug.Print(pile.Weight());
                    Debug.Print(sh.Top().Area());
                    Debug.Print(sh.Pop().Area());
                    Names n = new Names();
                    n.Push(\"xyz\");
                    Debug.Print(n.Peek().Length);
                    Pile<string> st = n;
                    Debug.Print(st.Pop().Length);
                    Debug.Print(st.Count);
                    Debug.Print(Drain(new Counter(), 3));
                    ISource<string> w = new Words();
                    Debug.Print(w.Next().Length);
                    Holder<Program> h = new Holder<Program>();
                    Debug.Print(h.Empty() ? 1 : 0);
                    h.Put(this);
                    Debug.Print(h.Empty() ? 1 : 0);
                    Debug.Print(h.Take() == this ? 1 : 0);
                    Debug.Print(h.Empty() ? 1 : 0);
                }
            }");
        assert_eq!(out, vec![13, 13, 9, 9, 3, 3, 1, 6, 4, 1, 0, 1, 1]);
    }

    #[test]
    fn a_generic_library() {
        let fw = framework();
        let lib = build_lib(
            "namespace Gen;
            public class Pair<A, B> {
                public A first;
                public B second;
                public Pair(A a, B b) { first = a; second = b; }
                public Pair<B, A> Swap() { return new Pair<B, A>(second, first); }
                public bool Same(Pair<A, B> o) { return first == o.first && second == o.second; }
            }
            public class Cell<T> where T : class {
                T v;
                public bool Empty() { return v == null; }
                public void Put(T x) { v = x; }
                public T Take() { T x = v; v = null; return x; }
            }
            public interface IMap<K, V> { V Get(K key); }",
            std::slice::from_ref(&fw),
            "test.gen",
        );
        let app = "using Gen;
            class Named : Cell<string> {
                public int Size() { string s = Take(); Put(s); return s.Length; }
            }
            class Squares : IMap<int, int> {
                public int Get(int key) { return key * key; }
            }
            class Program {
                void Main() {
                    Pair<int, string> p = new Pair<int, string>(4, \"abc\");
                    Pair<string, int> q = p.Swap();
                    Debug.Print(q.second);
                    Debug.Print(q.first.Length);
                    q.second = 9;
                    Debug.Print(q.second);
                    Debug.Print(p.Same(q.Swap()) ? 1 : 0);
                    Debug.Print(q.Swap().Swap().Same(q) ? 1 : 0);
                    Cell<Program> c = new Cell<Program>();
                    Debug.Print(c.Empty() ? 1 : 0);
                    c.Put(this);
                    Debug.Print(c.Take() == this ? 1 : 0);
                    Named nm = new Named();
                    nm.Put(\"xy\");
                    Debug.Print(nm.Size());
                    IMap<int, int> m = new Squares();
                    Debug.Print(m.Get(7));
                    Pair<float, Pair<int, int>> deep = new Pair<float, Pair<int, int>>(0.5, new Pair<int, int>(1, 2));
                    Debug.Print(deep.second.Swap().first);
                }
            }";
        let (out, r, vm) = exec_with(vec![fw, lib], app, Limits::default());
        r.unwrap();
        assert_eq!(out, vec![4, 3, 9, 0, 1, 1, 1, 2, 49, 2]);
        let names: Vec<&str> = vm.prog().classes.iter().map(|c| c.name.as_str()).collect();
        for n in ["Gen.Pair<int,string>", "Gen.Pair<string,int>", "Gen.Cell<string>", "Gen.Cell<ref>", "Gen.Pair<float,ref>"] {
            assert!(names.contains(&n), "{n} in {names:?}");
        }
    }

    #[test]
    fn generics_written_wrongly() {
        let decl = "class Box<T> { public T v; public Box(T v) { this.v = v; } }
            class Ref<T> where T : class { public T v; }
            interface IShape { int Area(); }
            class Shapes<T> where T : IShape { public T s; }";
        let e = |body: &str| error(&format!("{decl} class Program {{ void Main() {{ {body} }} }}"));
        let in_g = |members: &str| error(&format!("class G<T> {{ {members} }} class Program {{ void Main() {{ }} }}"));
        assert!(e("Box b = null;").contains("takes 1 type argument(s)"));
        assert!(e("Box<int, int> b = null;").contains("given 2"));
        assert!(e("Program<int> b = null;").contains("isn't generic"));
        assert!(e("Ref<int> r = null;").contains("a reference type"));
        assert!(e("Shapes<Program> s = null;").contains("a `IShape`"));
        assert!(e("Box<int> a = new Box<int>(1); Box<string> b = a;").contains("expected"));
        assert!(e("Box<int> a = new Box<string>(\"x\");").contains("expected"));
        assert!(in_g("T v; int F() { return v + v; }").contains("can't apply"));
        assert!(in_g("T v; bool F() { return v < v; }").contains("can't apply"));
        assert!(in_g("T v; string F() { return \"\" + v; }").contains("to a string"));
        assert!(in_g("T v; void F() { v = null; }").contains("expected"));
        assert!(in_g("T v; void F() { v.Run(); }").contains("no methods"));
        assert!(in_g("T v; T F(Program o) { return o as T; }").contains("reference type"));
        assert!(in_g("T v; bool F() { return v is Program; }").contains("not an object"));
        assert!(in_g("T v; int F(int x) { return v == x ? 1 : 0; }").contains("can't apply"));
        assert!(in_g("extern void F(T x);").contains("extern"));
        assert!(error("class G<T, T> { } class Program { void Main() { } }").contains("twice"));
        assert!(error("class G<T> where U : class { } class Program { void Main() { } }").contains("not a type parameter"));
    }

    // --- step 3: generic methods and delegates ---

    #[test]
    fn generic_methods_and_delegates() {
        let out = run("
            delegate R Func<A, R>(A a);
            delegate int Comparison<T>(T a, T b);
            delegate void Action<T>(T x);
            class Util {
                public static T Max<T>(T a, T b, Comparison<T> compare) { return compare(a, b) >= 0 ? a : b; }
                public static T First<T>(T[] items) { return items[0]; }
                public static int Count<T>(T[] items, T x) { int n = 0; foreach (T y in items) { if (y == x) n++; } return n; }
                public static B[] Map<A, B>(A[] items, Func<A, B> f) {
                    B[] out = new B[items.Length];
                    for (int i = 0; i < items.Length; i++) { out[i] = f(items[i]); }
                    return out;
                }
                public static T Pick<T>(T a, T b) where T : class { return a ?? b; }
            }
            class Box<T> {
                T v;
                public Box(T v) { this.v = v; }
                public T Get() { return v; }
                public Box<R> Map<R>(Func<T, R> f) { return new Box<R>(f(v)); }
                public static Box<T> Of(T v) { return new Box<T>(v); }
                public Box<T> Twice() { return Of(v); }
            }
            class Program {
                int Sq(int x) { return x * x; }
                void Main() {
                    Debug.Print(Util.Max(3, 7, (a, b) => a - b));
                    Debug.Print(Util.Max<string>(\"ab\", \"c\", (a, b) => a.Length - b.Length).Length);
                    Debug.Print(Util.First(new int[] { 9, 8 }));
                    Debug.Print(Util.Count(new string[] { \"a\", \"b\", \"a\" }, \"a\"));
                    int[] lens = Util.Map(new string[] { \"x\", \"yyy\" }, s => s.Length);
                    Debug.Print(lens[1]);
                    string[] strs = Util.Map(new int[] { 5 }, n => $\"<{n}>\");
                    Debug.Print(strs[0].Length);
                    Func<int, int> f = Sq;
                    Debug.Print(f(6));
                    Func<int, int> g = x => x + 1;
                    Debug.Print(g(f(2)));
                    Box<int> b = new Box<int>(4);
                    Box<string> bs = b.Map(x => $\"{x}{x}\");
                    Debug.Print(bs.Get().Length);
                    Debug.Print(Box<int>.Of(11).Twice().Get());
                    Debug.Print(Util.Pick<string>(null, \"zz\").Length);
                    Action<int> say = x => Debug.Print(x * 100);
                    say += x => Debug.Print(x * 1000);
                    say(3);
                    Comparison<float> cf = (p, q) => (int)(p - q);
                    Debug.Print(cf(5.5, 2.0));
                }
            }");
        assert_eq!(out, vec![7, 2, 9, 2, 3, 3, 36, 5, 2, 11, 2, 300, 3000, 3]);
    }

    #[test]
    fn generic_methods_of_a_library() {
        let fw = framework();
        let lib = build_lib(
            "namespace Gen;
            public delegate R Fn<A, R>(A a);
            public delegate bool Test<T>(T x);
            public class Seq<T> {
                T[] items;
                public Seq(T[] items) { this.items = items; }
                public int Count => items.Length;
                public T At(int i) { return items[i]; }
                public Seq<R> Map<R>(Fn<T, R> f) {
                    R[] out = new R[items.Length];
                    for (int i = 0; i < items.Length; i++) { out[i] = f(items[i]); }
                    return new Seq<R>(out);
                }
                public int CountIf(Test<T> t) {
                    int n = 0;
                    foreach (T x in items) { if (t(x)) { n++; } }
                    return n;
                }
            }
            public class Seqs {
                public static Seq<T> Of<T>(T a, T b) { T[] x = new T[2]; x[0] = a; x[1] = b; return new Seq<T>(x); }
                public static T Last<T>(Seq<T> s) where T : class { return s.Count == 0 ? null : s.At(s.Count - 1); }
                public static int Find<T>(Seq<T> s, T x) {
                    for (int i = 0; i < s.Count; i++) { if (s.At(i) == x) { return i; } }
                    return -1;
                }
            }",
            std::slice::from_ref(&fw),
            "test.gen",
        );
        let app = "using Gen;
            class Program {
                bool Even(int x) { return x % 2 == 0; }
                void Main() {
                    Seq<int> s = Seqs.Of(3, 4);
                    Debug.Print(s.At(1));
                    Seq<string> t = s.Map(x => $\"#{x}\");
                    Debug.Print(Seqs.Last(t).Length);
                    Debug.Print(Seqs.Find(t, \"#4\"));
                    Debug.Print(Seqs.Find(Seqs.Of(1.5, 2.5), 2.5));
                    Debug.Print(s.CountIf(Even));
                    Debug.Print(t.CountIf(x => x.Length == 2));
                    Seq<Seq<int>> nested = Seqs.Of(s, s.Map<int>(x => x * 10));
                    Debug.Print(nested.At(1).At(0));
                    Fn<int, bool> big = x => x > 3;
                    Debug.Print(big(4) ? 1 : 0);
                }
            }";
        let (out, r, _) = exec_with(vec![fw, lib], app, Limits::default());
        r.unwrap();
        assert_eq!(out, vec![4, 2, 1, 1, 1, 2, 30, 1]);
    }

    #[test]
    fn types_at_run_time() {
        let out = run("
            interface I { }
            interface IHas<T> : I { T Get(); }
            class Bag<T> : I {
                public T Item;
                public Bag(T x) { Item = x; }
                public bool Holds(I o) { return o is T; }
                public T Take(I o) { return (T)o; }
                public bool Same(I o) { return o is Bag<T>; }
                public static Bag<T> Make(T x) { return new Bag<T>(x); }
                public Bag<T> Again() { return Make(Item); }
                public static Bag<Bag<T>> Wrap(T x) { return new Bag<Bag<T>>(Make(x)); }
            }
            class Box<T> : Bag<T> { public Box(T x) : base(x) { } }
            class Words : Bag<string> { public Words() : base(\"w\") { } }
            class Has : IHas<int> { public int Get() { return 1; } }
            class HasS : IHas<string> { public string Get() { return \"s\"; } }
            class Pair<A, B> : IHas<B> { public B b; public B Get() { return b; } }
            class Program : I {
                bool IsOf<U>(I o) { return o is U; }
                U AsOf<U>(I o) where U : class { return o as U; }
                Bag<U> MakeOf<U>(U x) { return new Bag<U>(x); }
                int B(bool b) { return b ? 1 : 0; }
                void Main() {
                    I a = new Bag<string>(\"x\");
                    Debug.Print(B(a is Bag<string>));             // 1
                    Debug.Print(B(a is Bag<Program>));            // 0
                    Debug.Print(B(a is Bag<int>));                // 0
                    Bag<string> bs = (Bag<string>)a;
                    Debug.Print(bs.Item.Length);                  // 1
                    Debug.Print(B((a as Bag<Program>) == null));  // 1
                    Bag<Program> bp = new Bag<Program>(this);
                    Debug.Print(B(bp.Holds(this)));               // 1
                    Debug.Print(B(bp.Holds(a)));                  // 0
                    Debug.Print(B(bs.Same(a)));                   // 1
                    Debug.Print(B(bs.Same(bp)));                  // 0
                    Debug.Print(B(bs.Again() is Bag<string>));    // 1
                    Debug.Print(B(Bag<string>.Wrap(\"z\") is Bag<Bag<string>>)); // 1
                    Debug.Print(B(Bag<string>.Wrap(\"z\") is Bag<Bag<int>>));    // 0
                    I x = new Box<string>(\"q\");
                    Debug.Print(B(x is Bag<string>));             // 1 (a subclass)
                    Debug.Print(B(x is Box<string>));             // 1
                    Debug.Print(B(x is Box<Program>));            // 0
                    I w = new Words();
                    Debug.Print(B(w is Bag<string>));             // 1
                    Debug.Print(B(w is Bag<Program>));            // 0
                    Debug.Print(B(new Has() is IHas<int>));       // 1
                    Debug.Print(B(new HasS() is IHas<int>));      // 0
                    I pr = new Pair<int, string>();
                    Debug.Print(B(pr is IHas<string>));           // 1
                    Debug.Print(B(pr is IHas<int>));              // 0
                    Debug.Print(B(IsOf<Program>(this)));          // 1
                    Debug.Print(B(IsOf<Words>(this)));            // 0
                    Debug.Print(B(IsOf<Bag<string>>(a)));         // 1
                    Debug.Print(B(AsOf<Program>(this) == this));  // 1
                    Debug.Print(B(AsOf<Words>(a) == null));       // 1
                    Debug.Print(B(MakeOf<Program>(this) is Bag<Program>)); // 1
                    Debug.Print(B(MakeOf(1) is Bag<int>));        // 1
                    Debug.Print(B(MakeOf(1) is Bag<string>));     // 0
                    Debug.Print(B(bp.Take(this) == this));        // 1
                    Debug.Print(B(bp.Take(null) == null));        // 1
                }
            }");
        assert_eq!(out, vec![1, 0, 0, 1, 1, 1, 0, 1, 0, 1, 1, 0, 1, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 1, 1, 1, 1, 0, 1, 1]);
        // casts that fail
        let f = fault(
            "interface I { } class Bag<T> : I { public T Take(I o) { return (T)o; } }
             class Program : I { void Main() { new Bag<Bag<int>>().Take(this); } }",
            Limits::default(),
        );
        assert!(matches!(f, Fault::InvalidCast), "{f:?}");
        let f = fault(
            "interface I { } class Bag<T> : I { }
             class Program { void Main() { I o = new Bag<int>(); Bag<string> b = (Bag<string>)o; } }",
            Limits::default(),
        );
        assert!(matches!(f, Fault::InvalidCast), "{f:?}");
    }

    #[test]
    fn types_at_run_time_of_a_library() {
        let fw = framework();
        let lib = build_lib(
            "namespace Gen;
            public interface I { }
            public class Bag<T> : I {
                public T Item;
                public Bag(T x) { Item = x; }
                public bool Holds(I o) { return o is T; }
                public static Bag<T> Make(T x) { return new Bag<T>(x); }
                public static bool IsBag(I o) { return o is Bag<T>; }
            }
            public class Names : Bag<string> { public Names() : base(\"n\") { } }
            public class Util {
                public static bool Is<U>(I o) { return o is U; }
                public static Bag<U> Of<U>(U x) { return Bag<U>.Make(x); }
            }",
            std::slice::from_ref(&fw),
            "test.gen",
        );
        let app = "using Gen;
            class Mine : Bag<Program> { public Mine(Program p) : base(p) { } }
            class Program : I {
                int B(bool b) { return b ? 1 : 0; }
                void Main() {
                    I a = Util.Of(\"x\");
                    Debug.Print(B(a is Bag<string>));          // 1
                    Debug.Print(B(a is Bag<Program>));         // 0
                    Debug.Print(B(Util.Is<Bag<string>>(a)));   // 1
                    Debug.Print(B(Util.Is<Program>(this)));    // 1
                    I n = new Names();
                    Debug.Print(B(n is Bag<string>));          // 1
                    Debug.Print(B(Util.Is<Bag<int>>(n)));      // 0
                    I m = new Mine(this);
                    Debug.Print(B(m is Bag<Program>));         // 1
                    Debug.Print(B(Util.Is<Bag<Program>>(m)));  // 1
                    Debug.Print(B(new Bag<Program>(this).Holds(this))); // 1
                    Debug.Print(B(Util.Of(this).Holds(a)));    // 0
                }
            }";
        let (out, r, _) = exec_with(vec![fw, lib], app, Limits::default());
        r.unwrap();
        assert_eq!(out, vec![1, 0, 1, 1, 1, 0, 1, 1, 1, 0]);
    }

    #[test]
    fn generic_methods_written_wrongly() {
        let decl = "delegate R Fn<A, R>(A a);
            class U {
                public static T Id<T>(T x) { return x; }
                public static T Ref<T>(T x) where T : class { return x; }
                public static T None<T>() { return default(T); }
                public static R Apply<A, R>(A a, Fn<A, R> f) { return f(a); }
            }";
        let e = |body: &str| error(&format!("{decl} class Program {{ void Main() {{ {body} }} }}"));
        assert!(e("int x = U.None();").contains("can't be told"));
        assert!(e("int x = U.Id<int, int>(1);").contains("given 2"));
        assert!(e("int x = U.Ref(1);").contains("a reference type"));
        assert!(e("U.Ref<int>(1);").contains("a reference type"));
        assert!(e("int x = U.Id<string>(1);").contains("expected"));
        assert!(e("int x = U.Apply(1, x => { return x; });").contains("block"));
        assert!(e("int x = U.Apply(null, x => 1);").contains("can't be told"));
        assert!(e("Program p = this; int x = p.Main<int>();").contains("isn't a generic method"));
        assert!(e("Fn<int, string> f = U.Id;").contains("both `int` and `string`"));
        assert!(e("Fn<int, int> f = U.None;").contains("can't be told from the delegate"));
        assert!(error("class G { void F<Program>() { } } class Program { void Main() { } }").contains("name of a type"));
    }

    #[test]
    fn lambdas_in_generic_code() {
        // a lambda, a method group, a multicast delegate and a lambda's
        // environment made in generic code are generic classes over the
        // type parameters in scope (the class's, then the method's)
        let out = logs("
            using Ferrite.Collections;
            delegate R Fn<A, R>(A a);
            delegate void Act();
            delegate void Each<T>(T x);
            delegate T Make<T>();
            class Box<T> {
                T v;
                int hits;
                Make<T> maker = null;
                Make<T> init;
                public Box(T v) { this.v = v; init = () => this.v; maker = () => v; }
                public T Get() { return v; }
                public Fn<int, T> Getter() { return k => { hits += k; return v; }; }
                public int Hits() { return hits; }
                public Act Counter(T x) { int n = 0; return () => { n++; if (x == v) hits += 100; else hits += n; }; }
                public Fn<T, bool> Same() { return y => y == v; }
                public static Fn<T, T> Ident() { return y => y; }
                public Each<T> Setter() { return Set; }
                void Set(T x) { v = x; hits += 10; }
                public event Each<T> Changed;
                public void Fire() { Changed?.Invoke(v); }
                public int Watch(T a, T b) {
                    Changed += Set;
                    Changed += x => hits++;
                    Changed?.Invoke(a);
                    Changed -= Set;
                    Changed?.Invoke(b);
                    return hits;
                }
                public T Made() { return maker(); }
                public T Init() { return init(); }
            }
            class Tester<T> where T : class {
                public Fn<Named, bool> IsT() { return o => o is T; }
                public static Fn<Named, bool> SIsT() { return o => o is T; }
            }
            class Named { public string Name; public Named(string n) { Name = n; } }
            class Special : Named { public Special() : base(\"sp\") { } }
            class Util {
                public static B[] Map<A, B>(A[] items, Fn<A, B> f) {
                    B[] o = new B[items.Length];
                    for (int i = 0; i < items.Length; i++) o[i] = f(items[i]);
                    return o;
                }
                public static T Id<T>(T x) { return x; }
                public static Fn<int, T> Const<T>(T c) { return k => c; }
                public static T[] Twice<T>(T[] xs) {
                    Fn<T, T[]> pair = x => { T[] p = new T[2]; p[0] = x; p[1] = x; return p; };
                    T[][] ps = Map(xs, pair);
                    T[] o = new T[xs.Length * 2];
                    int k = 0;
                    foreach (T[] p in ps) { foreach (T y in p) { o[k] = y; k++; } }
                    return o;
                }
                public static int CountIf<T>(T[] xs, Fn<T, bool> f) {
                    int n = 0;
                    Act each = () => { foreach (T x in xs) { if (f(x)) n++; } };
                    each();
                    return n;
                }
                public static Fn<int, Fn<int, T>> Nest<T>(T a, T b) { return i => j => (i + j) % 2 == 0 ? a : b; }
                public static List<T> Collect<T>(T[] xs) {
                    var l = new List<T>();
                    Each<T> add = x => l.Add(x);
                    foreach (T x in xs) add(x);
                    return l;
                }
                public static string[] Names<T>(T[] xs) where T : Named { return Map(xs, x => x.Name); }
                public static Fn<T, string> NameOf<T>() where T : Named { return x => x.Name; }
            }
            class Program {
                int total;
                void Add(int x) { total += x; }
                void L(int x) { Debug.Log($\"{x}\"); }
                void B(bool x) { Debug.Log(x ? \"yes\" : \"no\"); }
                void Main() {
                    var b = new Box<int>(7);
                    Fn<int, int> g = b.Getter();
                    L(g(3)); L(g(4)); L(b.Hits());                       // 7 7 7
                    Act c = b.Counter(1); c(); c(); Act c2 = b.Counter(7); c2(); L(b.Hits()); // 110
                    B(b.Same()(7)); B(b.Same()(8));                      // yes no
                    L(Box<int>.Ident()(42));
                    var s = new Box<string>(\"x\");
                    Debug.Log(s.Getter()(1)); B(s.Same()(\"x\"));
                    var te = new Tester<Special>();
                    B(te.IsT()(new Special())); B(te.IsT()(new Named(\"q\"))); B(Tester<Special>.SIsT()(new Special()));
                    b.Setter()(9); L(b.Get());
                    b.Changed += Add; b.Changed += x => total += 1000; b.Fire(); L(total); // 1009
                    b.Changed -= Add; b.Fire(); L(total);                                 // 2009
                    L(Util.Map(new int[] { 1, 2, 3 }, x => x * 10)[2]);
                    L(Util.Const(5)(0)); Debug.Log(Util.Const(\"k\")(0));
                    int[] t = Util.Twice(new int[] { 4, 5 }); L(t.Length); L(t[3]);
                    Debug.Log(Util.Twice(new string[] { \"a\" })[1]);
                    L(Util.CountIf(new int[] { 1, 2, 3, 4 }, x => x > 1));
                    L(Util.Nest(10, 20)(1)(2)); Debug.Log(Util.Nest(\"e\", \"o\")(1)(1));
                    L(Util.Collect(new int[] { 3, 4, 5 }).Count);
                    Debug.Log(Util.Names(new Named[] { new Named(\"n1\") })[0]);
                    Debug.Log(Util.NameOf<Named>()(new Named(\"n2\")));
                    Fn<int, int> id = Util.Id; L(id(11));
                    Fn<string, string> ids = Util.Id; Debug.Log(ids(\"s\"));
                    var w = new Box<int>(1); L(w.Watch(5, 6)); L(w.Get()); L(w.Made()); L(w.Init()); // 12 5 1 5
                    var ws = new Box<string>(\"a\"); L(ws.Watch(\"p\", \"q\")); Debug.Log(ws.Get() + ws.Made() + ws.Init());
                }
            }");
        let want = [
            "7", "7", "7", "110", "yes", "no", "42", "x", "yes", "yes", "no", "yes", "9", "1009", "2009", "30",
            "5", "k", "4", "5", "a", "3", "20", "e", "3", "n1", "n2", "11", "s", "12", "5", "1", "5", "12", "pap",
        ];
        assert_eq!(out, want);
    }

    // --- generic virtual and interface methods ---

    #[test]
    fn generic_virtual_methods() {
        let out = logs("
            using Ferrite.Collections;
            delegate R Fn<A, R>(A a);
            abstract class Shape {
                public abstract T Visit<T>(IVisitor<T> v);
                public virtual string Tag<T>(T x) { return \"shape\"; }
                public virtual int Count<T>(T[] xs) { return xs.Length; }
            }
            interface IVisitor<T> { T Circle(int r); T Square(int s); }
            class Circle : Shape {
                int r;
                public Circle(int r) { this.r = r; }
                public override T Visit<T>(IVisitor<T> v) { return v.Circle(r); }
                public override string Tag<T>(T x) { return \"circle \" + base.Tag(x); }
            }
            class Square : Shape {
                int s;
                public Square(int s) { this.s = s; }
                public override T Visit<T>(IVisitor<T> v) { return v.Square(s); }
                public override int Count<T>(T[] xs) { return 100 + base.Count(xs); }
            }
            class Big : Square {
                public Big() : base(9) { }
                public override string Tag<T>(T x) { return \"big\"; }
            }
            class Area : IVisitor<int> { public int Circle(int r) { return 3 * r * r; } public int Square(int s) { return s * s; } }
            class Name : IVisitor<string> { public string Circle(int r) { return \"c\"; } public string Square(int s) { return \"s\"; } }
            interface IMapper { R Map<A, R>(A a, Fn<A, R> f); B Pick<B>(B a, B b) where B : class; }
            class Plain : IMapper {
                public R Map<A, R>(A a, Fn<A, R> f) { return f(a); }
                public B Pick<B>(B a, B b) where B : class { return a; }
            }
            class Twice : IMapper {
                public R Map<A, R>(A a, Fn<A, R> f) { f(a); return f(a); }
                public B Pick<B>(B a, B b) where B : class { return b; }
            }
            class Holder<T> {
                public virtual T Get<U>(U u, T t) { return t; }
            }
            class IntHolder : Holder<int> {
                public override int Get<U>(U u, int t) { return t + 1; }
            }
            class G<T> {
                public int Visit(Shape s, IVisitor<int> v) { return s.Visit(v); }
                public string Tag(Shape s, T x) { return s.Tag(x); }
                public R Via<R>(IMapper m, T x, Fn<T, R> f) { return m.Map(x, f); }
            }
            class Program {
                int calls;
                void Main() {
                    var shapes = new List<Shape>();
                    shapes.Add(new Circle(2)); shapes.Add(new Square(3)); shapes.Add(new Big());
                    foreach (Shape s in shapes) { Debug.Log($\"{s.Visit(new Area())}\"); Debug.Log(s.Visit(new Name())); }
                    foreach (Shape s in shapes) { Debug.Log(s.Tag(1)); Debug.Log(s.Tag(\"x\")); Debug.Log($\"{s.Count(new int[] { 1, 2 })}\"); Debug.Log($\"{s.Count(new string[] { \"a\" })}\"); }
                    var g = new G<float>();
                    Debug.Log($\"{g.Visit(new Big(), new Area())}\");
                    Debug.Log(g.Tag(new Circle(1), 1.5f));
                    IMapper a = new Plain(); IMapper b = new Twice();
                    Debug.Log($\"{a.Map(5, x => x * 2)}\"); Debug.Log(b.Map<int, string>(5, x => { calls++; return $\"{x}\"; })); Debug.Log($\"{calls}\");
                    Debug.Log(a.Pick(\"p\", \"q\")); Debug.Log(b.Pick(\"p\", \"q\"));
                    Debug.Log($\"{new G<int>().Via(b, 7, x => x + 1)}\");
                    Holder<int> h = new IntHolder(); Debug.Log($\"{h.Get(\"u\", 10)}\"); Debug.Log($\"{new Holder<int>().Get(1, 10)}\");
                    Fn<int, string> tag = new Circle(0).Tag; Debug.Log(tag(3));
                }
            }");
        let want = [
            "12", "c", "9", "s", "81", "s", "circle shape", "circle shape", "2", "1", "shape", "shape", "102",
            "101", "big", "big", "102", "101", "81", "circle shape", "10", "5", "2", "p", "q", "8", "11", "10",
            "circle shape",
        ];
        assert_eq!(out, want);
    }

    #[test]
    fn generic_virtual_methods_of_a_library() {
        // the library is the base (an image): its own call reaching one
        // method is made direct there, and redone when the app overrides
        let fw = framework();
        let lib = build_lib(
            "namespace Gv;
            public interface IFold<T> { T Leaf(int v); T Pair(T a, T b); }
            public abstract class Node {
                public abstract T Fold<T>(IFold<T> f);
                public virtual int Size<T>(T x) { return 1; }
            }
            public class Leaf : Node {
                int v;
                public Leaf(int v) { this.v = v; }
                public override T Fold<T>(IFold<T> f) { return f.Leaf(v); }
            }
            public class Pair : Node {
                Node a; Node b;
                public Pair(Node a, Node b) { this.a = a; this.b = b; }
                public override T Fold<T>(IFold<T> f) { return f.Pair(a.Fold(f), b.Fold(f)); }
            }
            public class Sum : IFold<int> { public int Leaf(int v) { return v; } public int Pair(int a, int b) { return a + b; } }
            public class Lib {
                public static int Total(Node n) { return n.Fold(new Sum()); }
                public static int SizeOf(Node n) { return n.Size(1); }
            }",
            std::slice::from_ref(&fw),
            "test.gv",
        );
        let app = "using Gv;
            class Depth : IFold<float> { public float Leaf(int v) { return 1.0f; } public float Pair(float a, float b) { return 1.0f + (a > b ? a : b); } }
            class Triple : Node {
                public override T Fold<T>(IFold<T> f) { return f.Pair(f.Leaf(1), f.Pair(f.Leaf(2), f.Leaf(3))); }
                public override int Size<T>(T x) { return 3; }
            }
            class Program {
                void Main() {
                    Node n = new Pair(new Leaf(4), new Pair(new Leaf(5), new Triple()));
                    Debug.Print(Lib.Total(n));                 // 4 + 5 + 6
                    Debug.Print((int)n.Fold(new Depth()));      // the deepest: 5
                    Debug.Print(Lib.SizeOf(new Leaf(1)));       // 1
                    Debug.Print(Lib.SizeOf(new Triple()));      // 3
                    Debug.Print(new Leaf(1).Size(\"s\"));       // 1
                }
            }";
        let (out, r, _) = exec_with(vec![fw, lib], app, Limits::default());
        r.unwrap();
        assert_eq!(out, vec![15, 5, 1, 3, 1]);
    }

    #[test]
    fn generic_virtual_methods_written_wrongly() {
        let e = |src: &str| error(&format!("{src} class Program {{ void Main() {{ }} }}"));
        assert!(e("class B { public virtual T F<T>(T x) { return x; } } class D : B { public override T F<T>(T x) where T : class { return x; } }")
            .contains("leave out `where`"));
        assert!(e("class B { public virtual T F<T>(T x) { return x; } } class D : B { public override T F<T, U>(T x) { return x; } }")
            .contains("different signature"));
        assert!(e("class B { public virtual T F<T>(T x) { return x; } } class D : B { public override int F<T>(int x) { return x; } }")
            .contains("different signature"));
        assert!(e("interface I { T F<T>(T x) where T : class; } class C : I { public T F<T>(T x) { return x; } }")
            .contains("doesn't match"));
        assert!(e("abstract class B { public abstract T F<T>(T x); } class D : B { }").contains("doesn't override abstract"));
        assert!(e("class B { extern T F<T>(T x); }").contains("not extern"));
    }

    // --- variance ---

    #[test]
    fn variance() {
        let out = logs("
            class Animal { public string Name; public Animal(string n) { Name = n; } }
            class Cat : Animal { public Cat() : base(\"cat\") { } }
            interface ISource<out T> { T Get(); }
            interface ISink<in T> { void Put(T x); }
            interface IPair<out A, in B> { A Make(B b); }
            interface IMore<out T> : ISource<T> { ISource<T> Inner(); }
            class Box<T> : IMore<T>, ISink<T> {
                T v;
                public Box(T v) { this.v = v; }
                public T Get() { return v; }
                public void Put(T x) { v = x; }
                public ISource<T> Inner() { return this; }
            }
            class Namer : IPair<string, Animal> { public string Make(Animal a) { return a.Name; } }
            delegate R Make<out R>();
            delegate void Use<in T>(T x);
            class Program {
                void B(bool b) { Debug.Log(b ? \"yes\" : \"no\"); }
                void Main() {
                    ISource<Cat> cats = new Box<Cat>(new Cat());
                    ISource<Animal> animals = cats;
                    Debug.Log(animals.Get().Name);
                    ISink<Animal> any = new Box<Animal>(null);
                    ISink<Cat> catSink = any;
                    catSink.Put(new Cat());
                    IPair<string, Cat> p = new Namer();
                    Debug.Log(p.Make(new Cat()));
                    Make<Cat> mc = () => new Cat();
                    Make<Animal> ma = mc;
                    Debug.Log(ma().Name);
                    Use<Animal> ua = a => Debug.Log(\"use \" + a.Name);
                    Use<Cat> uc = ua;
                    uc(new Cat());
                    Func<Animal, string> name = a => a.Name;
                    Func<Cat, string> catName = name;
                    Debug.Log(catName(new Cat()));
                    IMore<Cat> more = new Box<Cat>(new Cat());
                    ISource<Animal> inner = more.Inner();
                    ISource<Animal> viaBase = more;
                    Debug.Log(inner.Get().Name + viaBase.Get().Name);
                    B(cats is ISource<Animal>);                 // yes
                    B(cats is ISource<Cat>);                    // yes
                    ISource<Animal> plain = new Box<Animal>(new Animal(\"x\"));
                    B(plain is ISource<Cat>);                   // no
                    B(any is ISink<Cat>);                       // yes
                    B(any is ISource<Cat>);                     // no
                    B(ma is Make<Animal>);                      // yes
                    B(more is ISource<Animal>);                 // yes
                    B(ua is Use<Cat>);                          // yes
                    ISource<Animal> again = (ISource<Animal>)(ISource<Cat>)cats;
                    Debug.Log(again.Get().Name);
                    try {
                        ISource<Cat> wrong = (ISource<Cat>)plain;
                        Debug.Log(\"cast\");
                    } catch (InvalidCastException) {
                        Debug.Log(\"not a cat source\");
                    }
                }
            }");
        assert_eq!(
            out,
            [
                "cat", "cat", "cat", "use cat", "cat", "catcat", "yes", "yes", "no", "yes", "no", "yes", "yes", "yes",
                "cat", "not a cat source",
            ]
        );
    }

    #[test]
    fn variance_written_wrongly() {
        let e = |src: &str| error(&format!("class A {{ }} class C : A {{ }} {src} class Program {{ void Main() {{ }} }}"));
        assert!(e("class Box<out T> { }").contains("only an interface's or a delegate's"));
        assert!(e("class G { void F<out T>() { } }").contains("only an interface's or a delegate's"));
        assert!(e("interface I<out T> { void Put(T x); }").contains("`out T` can't be used in `Put`'s parameters"));
        assert!(e("interface I<in T> { T Get(); }").contains("`in T` can't be used in `Get`'s result"));
        assert!(e("delegate T D<in T>();").contains("result"));
        assert!(e("interface J<T> { } interface I<out T> { J<T> Get(); }").contains("result"));
        assert!(e("interface S<in T> { } interface I<in T> { void Put(S<T> s); }").contains("`in T`"));
        assert!(e("interface S<out T> { } interface I<out T> : S<T> { } interface K<in T> : S<T> { }").contains("base interface"));
        let body = |b: &str| e(&format!("interface I<out T> {{ T Get(); }} class G {{ void F(I<C> c, I<int> n, I<A> a) {{ {b} }} }}"));
        assert!(body("I<C> x = a;").contains("expected"));
        assert!(body("I<float> x = n;").contains("expected"));
    }

    // --- step 4: indexers, foreach over enumerators, the collections ---

    #[test]
    fn indexers_and_enumerators() {
        let out = run("
            class Grid {
                int[] cells = new int[9];
                public int this[int i] {
                    get { return cells[i]; }
                    set { cells[i] = value; }
                }
            }
            class Names {
                public int this[string k] { get { return k.Length; } }
            }
            class Countdown {
                int from;
                public Countdown(int from) { this.from = from; }
                public Down GetEnumerator() { return new Down(from); }
            }
            class Down {
                int n;
                public Down(int n) { this.n = n + 1; }
                public bool MoveNext() { n--; return n > 0; }
                public int Current => n;
            }
            class Program {
                int calls;
                Grid Make() { calls++; return new Grid(); }
                void Main() {
                    Grid g = new Grid();
                    g[4] = 7;
                    g[4] += 3;
                    g[4]++;
                    Debug.Print(g[4]);
                    Grid h = Make();
                    h[calls] = 5;
                    Debug.Print(h[1] + calls);
                    Debug.Print(new Names()[\"four\"]);
                    int s = 0;
                    foreach (int x in new Countdown(4)) {
                        if (x == 2) { continue; }
                        s = s * 10 + x;
                    }
                    Debug.Print(s);
                    foreach (var x in new Countdown(9)) {
                        if (x < 8) { break; }
                        Debug.Print(x);
                    }
                }
            }
        ");
        assert_eq!(out, vec![11, 6, 4, 431, 9, 8]);
    }

    #[test]
    fn indexers_and_enumerators_written_wrongly() {
        let e = |decls: &str, body: &str| {
            error(&format!("{decls} class Program {{ void Main() {{ {body} }} }}"))
        };
        let ro = "class R { public int this[int i] => i; }";
        assert!(e(ro, "R r = new R(); r[0] = 1;").contains("read-only"));
        assert!(e(ro, "R r = new R(); int x = r[\"a\"];").contains("expected"));
        assert!(e("class N { }", "N n = new N(); int x = n[0];").contains("can't be indexed"));
        assert!(e("class N { }", "foreach (int x in new N()) { }").contains("GetEnumerator"));
        assert!(e(
            "class E { public int Current => 1; } class N { public E GetEnumerator() { return new E(); } }",
            "foreach (int x in new N()) { }"
        )
        .contains("MoveNext"));
        assert!(error("class R { int this[int a, int b] => a; } class Program { void Main() { } }")
            .contains("one parameter"));
        assert!(error("class R { int this[int a] { get; set; } } class Program { void Main() { } }")
            .contains("bodies"));
        assert!(error("class R { int this[int a] => a; string this[string k] => k; } class Program { void Main() { } }")
            .contains("already declared"));
    }

    #[test]
    fn collections() {
        let out = run("
            using Ferrite.Collections;
            class P2 { public int X; public P2(int x) { X = x; } }
            class Program {
                void Main() {
                    List<int> l = new List<int>();
                    for (int i = 0; i < 10; i++) { l.Add((i * 7) % 10); }
                    l.Sort((a, b) => a - b);
                    int s = 0;
                    foreach (int x in l) { s = s * 10 + x; }
                    Debug.Print(s);                         // 123456789 (0 first)
                    l[0] = 42;
                    l[1] += 5;
                    Debug.Print(l[0] + l[1]);               // 48
                    Debug.Print(l.RemoveAll(x => x % 2 == 0)); // 42,6? evens: 42,6,2,4,8 -> wait
                    Debug.Print(l.Count);
                    List<string> names = new List<string>();
                    names.Add(\"bob\"); names.Add(\"al\"); names.Add(\"christine\");
                    names.Sort((a, b) => a.Length - b.Length);
                    Debug.Print(names[0].Length);           // 2
                    Debug.Print(names.IndexOf(\"christine\")); // 2
                    Debug.Print(names.Find(n => n.Length == 3).Length); // 3
                    Dictionary<string, int> d = new Dictionary<string, int>();
                    for (int i = 0; i < 100; i++) { d[$\"k{i}\"] = i * i; }
                    Debug.Print(d[\"k12\"]);                  // 144
                    Debug.Print(d.Count);                   // 100
                    for (int i = 0; i < 100; i += 2) { d.Remove($\"k{i}\"); }
                    Debug.Print(d.Count);                   // 50
                    Debug.Print(d.ContainsKey(\"k12\") ? 1 : 0); // 0
                    Debug.Print(d.GetValueOrDefault(\"k13\", -1)); // 169
                    int sum = 0;
                    foreach (var kv in d) { sum += kv.Value; }
                    Debug.Print(sum);
                    try { int z = d[\"nope\"]; } catch (KeyNotFoundException e) { Debug.Print(7); }
                    Dictionary<int, P2> byId = new Dictionary<int, P2>();
                    byId.Add(5, new P2(50));
                    Debug.Print(byId[5].X);
                    HashSet<int> hs = new HashSet<int>();
                    for (int i = 0; i < 50; i++) { hs.Add(i % 17); }
                    Debug.Print(hs.Count);                  // 17
                    hs.Remove(3);
                    Debug.Print(hs.Contains(3) ? 1 : 0);
                    Queue<string> q = new Queue<string>(2);
                    q.Enqueue(\"a\"); q.Enqueue(\"bb\"); q.Dequeue(); q.Enqueue(\"ccc\"); q.Enqueue(\"dddd\");
                    int ql = 0;
                    foreach (string x in q) { ql = ql * 10 + x.Length; }
                    Debug.Print(ql);                        // 234
                    Stack<float> st = new Stack<float>();
                    st.Push(1.5); st.Push(2.5);
                    Debug.Print((int)(st.Pop() * 10));
                    Debug.Print(st.Count);
                    Func<int, int, int> add = (a, b) => a + b;
                    Debug.Print(add(2, 3));
                    Action<string> say = t => Debug.Print(t.Length);
                    say(\"four\");
                }
            }");
        assert_eq!(
            out,
            vec![
                123456789, 48, 6, 4, 2, 2, 3, 144, 100, 50, 0, 169, 166650, 7, 50, 17, 0, 234, 25,
                1, 5, 4
            ]
        );
    }

    #[test]
    fn collections_used_wrongly() {
        let (out, r, _) = exec(
            "using Ferrite.Collections;
            class Program {
                void Main() {
                    List<int> l = new List<int>();
                    l.Add(1);
                    try { int x = l[1]; } catch (ArgumentOutOfRangeException e) { Debug.Print(1); }
                    Stack<int> s = new Stack<int>();
                    try { s.Pop(); } catch (InvalidOperationException e) { Debug.Print(2); }
                    Dictionary<int, int> d = new Dictionary<int, int>();
                    d.Add(1, 1);
                    try { d.Add(1, 2); } catch (ArgumentException e) { Debug.Print(3); }
                    Queue<int> q = new Queue<int>();
                    q.Dequeue();
                }
            }",
            Limits::default(),
        );
        assert_eq!(out, vec![1, 2, 3]);
        assert!(matches!(r, Err(Fault::Thrown(_))));
        // a generic class by its arity: `Action` beside `Action<T>`
        assert!(error("class Program { void Main() { Func<int> f = 3; } }").contains("expected"));
        assert!(error("class Program { void Main() { Func<int, int, int, int> f = null; } }").contains("Func"));
        assert_eq!(
            main("Action a = () => Debug.Print(1); Action<int> b = x => Debug.Print(x); a(); b(2);"),
            vec![1, 2]
        );
    }
}

/// Every method compiles to ARM (`aot::compile`): one that doesn't runs
/// in `step`, an instruction at a time, and is tried again at every call
/// from compiled code.
#[test]
fn every_method_compiles() {
    use ferrite_vm::aot::compile::{Options as Aot, compile as aot};
    let fw = framework();
    let app = build(
        "class A {
            int[] items = new int[4];
            int count;
            public void Add(int v) {
                if (count == items.Length) {
                    int[] more = new int[count * 2];
                    for (int i = 0; i < count; i++) { more[i] = items[i]; }
                    items = more;
                }
                items[count] = v;
                count++;
            }
        }
        class Program { void Main() { A a = new A(); for (int i = 0; i < 100; i++) { a.Add(i); } } }",
    )
    .unwrap();
    // as linked: inlined, calls made direct (what the board compiles)
    let mut prog = Program::new();
    for m in [fw, app] {
        prog.load(Module::read(&m.write()).unwrap(), &mut Rec::default()).unwrap();
    }
    let vm = Vm::new(prog, Limits::default());
    let ms = &vm.prog().methods;
    let callee = |i: usize| match ms.get(i) {
        Some(m) => (m.def.flags & ferrite_format::module::flags::STATIC != 0, m.def.regs as u32, m.def.params.len() as u32, 0),
        None => (false, 0, 0, 0),
    };
    let mut failed = vec![];
    for (i, m) in ms.iter().enumerate() {
        if m.def.code.is_empty() {
            continue;
        }
        for (count, sdiv) in [(true, true), (false, false)] {
            if aot(&m.def.code, i, Aot { count, sdiv }, &callee, 0).is_none() {
                failed.push(m.name.clone());
                break;
            }
        }
    }
    assert!(failed.is_empty(), "not compiled: {failed:?}");
}

/// Compiled code calling a method with a loop runs it compiled: `step`
/// runs next to nothing (uncounted, `steps` is only `step`'s).
#[cfg(all(target_arch = "arm", feature = "aot"))]
#[test]
fn compiled_calls_stay_compiled() {
    let src = "class A {
            int[] items = new int[4];
            int count;
            public void Add(int v) {
                if (count == items.Length) {
                    int[] more = new int[count * 2];
                    for (int i = 0; i < count; i++) { more[i] = items[i]; }
                    items = more;
                }
                items[count] = v;
                count++;
            }
            public void Clear() { count = 0; }
        }
        class Program { void Main() {
            A a = new A();
            for (int i = 0; i < 1024; i++) { a.Add(i); }
            for (int i = 0; i < 100000; i++) { if ((i & 1023) == 0) { a.Clear(); } a.Add(i); }
        } }";
    let fw = framework();
    let app = build(src).unwrap();
    let mut prog = Program::new();
    for m in [fw, app] {
        prog.load(Module::read(&m.write()).unwrap(), &mut Rec::default()).unwrap();
    }
    let mut vm = Vm::new(prog, Limits::default());
    vm.threaded = true;
    vm.compile(&code_mem::Mem, true);
    vm.uncounted();
    vm.run_main(&mut Rec::default()).unwrap();
    assert!(vm.steps < 5000, "{} instructions in step; compiled {:?}", vm.steps, vm.compiled());
}

/// Threads (docs/threads.md): four counting under a `lock`, while they allocate (their
/// frames' references kept through the collections while others run); joins; ids.
#[test]
fn threads_count_under_a_lock() {
    let log = logs(
        r#"
        class Counter { public int n; }
        class Program {
            void Main() {
                var c = new Counter();
                var l = new Lock();
                var ts = new Thread[4];
                for (int i = 0; i < 4; i++) {
                    int me = i;
                    ts[i] = new Thread(() => {
                        string kept = "thread " + me;
                        string junk = "";
                        for (int k = 0; k < 3000; k++) {
                            lock (l) { c.n++; }
                            junk = "x" + k;
                        }
                        Debug.Log(kept + " " + junk);
                    });
                    ts[i].Start();
                }
                Debug.Log($"started, ids {ts[0].Id} {ts[3].Id}, main {Thread.CurrentId()}");
                foreach (var t in ts) { t.Join(); }
                Debug.Log($"count {c.n}, alive {ts[0].IsAlive}, held {l.IsHeldByCurrentThread}");
            }
        }
        "#,
    );
    let mut ends: Vec<&String> = log[1..5].iter().collect();
    ends.sort();
    assert_eq!(log[0], "started, ids 2 5, main 1");
    assert_eq!(ends, ["thread 0 x2999", "thread 1 x2999", "thread 2 x2999", "thread 3 x2999"]);
    assert_eq!(log[5], "count 12000, alive false, held false");
}

/// Threads beside the looper: sleeps by the looper's clock, work a thread posts to the
/// looper, the app alive while a thread that isn't a daemon is; a daemon doesn't keep it.
#[test]
fn threads_sleep_beside_the_looper() {
    let log = main_logs(
        r#"
        var t = new Thread(() => {
            Thread.Sleep(30);
            Debug.Log("worker 30");
            Looper.Post(() => Debug.Log("posted by the worker on " + Thread.CurrentId()));
            Thread.Sleep(50);
            Debug.Log("worker 80");
        });
        t.Start();
        var d = new Thread(() => { Thread.Sleep(100000); Debug.Log("never"); });
        d.IsDaemon = true;
        d.Start();
        Looper.PostDelayed(10, () => Debug.Log("looper 10"));
        Looper.PostDelayed(50, () => Debug.Log("looper 50, joined " + t.Join(0)));
        Debug.Log("main");
        "#,
    );
    assert_eq!(
        log,
        ["main", "looper 10", "worker 30", "posted by the worker on 1", "looper 50, joined false", "worker 80"]
    );
}

/// `Lock.Wait` / `PulseAll`: a bounded queue between a producer thread and the main one,
/// `return` out of a `lock` (its `finally` lets go).
#[test]
fn threads_wait_and_pulse() {
    let log = logs(
        r#"
        class Bounded {
            int[] items;
            int head;
            int count;
            Lock l;
            public Bounded() { items = new int[4]; l = new Lock(); }
            public void Put(int x) {
                lock (l) {
                    while (count == 4) { l.Wait(); }
                    items[(head + count) % 4] = x;
                    count++;
                    l.PulseAll();
                }
            }
            public int Take() {
                lock (l) {
                    while (count == 0) { l.Wait(); }
                    int x = items[head];
                    head = (head + 1) % 4;
                    count--;
                    l.PulseAll();
                    return x;
                }
            }
        }
        class Program {
            void Main() {
                var q = new Bounded();
                var p = new Thread(() => { for (int i = 1; i <= 100; i++) { q.Put(i); } });
                p.Start();
                int sum = 0;
                for (int i = 0; i < 100; i++) { sum += q.Take(); }
                Debug.Log("sum " + sum);
                Debug.Log("joined " + p.Join());
            }
        }
        "#,
    );
    assert_eq!(log, ["sum 5050", "joined true"]);
}

/// What threads refuse: a lock let go by one that doesn't hold it, a thread started twice;
/// timeouts (`Join`, `Wait`, `TryEnter` while another holds it); a lock taken twice; an
/// exception a thread doesn't catch ends the app.
#[test]
fn threads_refusals_and_timeouts() {
    let log = main_logs(
        r#"
        var l = new Lock();
        try { l.Exit(); } catch (InvalidOperationException e) { Debug.Log("exit: " + e.Message); }
        try { l.Pulse(); } catch (InvalidOperationException) { Debug.Log("pulse refused"); }
        l.Enter();
        l.Enter();
        Debug.Log("held " + l.IsHeldByCurrentThread);
        l.Exit();
        Debug.Log("still held " + l.IsHeldByCurrentThread);
        Debug.Log("waited, pulsed " + l.Wait(20));
        l.Exit();
        var t = new Thread(() => { lock (l) { Thread.Sleep(100); } });
        t.Start();
        Thread.Sleep(10);
        Debug.Log("try " + l.TryEnter());
        Debug.Log("join 20: " + t.Join(20) + ", alive " + t.IsAlive);
        try { t.Start(); } catch (InvalidOperationException e) { Debug.Log("start: " + e.Message); }
        lock (l) { Debug.Log("got it after the sleeper, alive " + t.IsAlive); }
        Debug.Log("join " + t.Join());
        "#,
    );
    assert_eq!(
        log,
        [
            "exit: The lock is not held by this thread.",
            "pulse refused",
            "held true",
            "still held true",
            "waited, pulsed false",
            "try false",
            "join 20: false, alive true",
            "start: The thread has been started already.",
            "got it after the sleeper, alive false",
            "join true",
        ]
    );
    let (h, r, vm) = run_src(
        r#"
        class Program {
            void Main() {
                var t = new Thread(() => { Debug.Log("throwing"); throw new FormatException("on a thread"); });
                t.Start();
                Looper.PostDelayed(10, () => Debug.Log("never"));
            }
        }
        "#,
    );
    assert_eq!(h.log, ["throwing"]);
    // (`run_both` gives the VM's faults back plain)
    let text = vm.fault_text(r.unwrap_err());
    assert!(text.starts_with("fault: Format in Program<lambda0>.Invoke"), "{text}");
}

/// Drawing and views are the looper thread's (Android's `CalledFromWrongThreadException`):
/// another thread's draw throws, its measuring doesn't.
#[test]
fn threads_leave_drawing_to_the_looper() {
    let log = main_logs(
        r#"
        var t = new Thread(() => {
            Debug.Log("measured " + (Screen.TextWidth("abc", 16) > 0) + ", " + (Screen.Width() > 0));
            try {
                Screen.FillRect(0, 0, 10, 10, 0);
            } catch (InvalidOperationException e) {
                Debug.Log("draw: " + e.Message);
            }
            try {
                var v = new View();
                v.Invalidate();
                Debug.Log("a view made, asked to draw");
            } catch (InvalidOperationException e) {
                Debug.Log("view: " + e.Message);
            }
        });
        t.Start();
        t.Join();
        Screen.FillRect(0, 0, 10, 10, 0);
        Debug.Log("the looper drew");
        "#,
    );
    assert_eq!(
        log,
        [
            "measured true, true",
            "draw: Only the looper's thread may draw and touch views.",
            "a view made, asked to draw",
            "the looper drew",
        ]
    );
}

/// A HandlerThread's loop (by time, then posting order; `Remove`, `QuitSafely`), a Handler
/// to it and one to the looper (`RemoveCallbacks`).
#[test]
fn threads_handlers() {
    let log = logs(
        r#"
        using Ferrite.Concurrent;
        class Program {
            HandlerThread worker;
            void Say(string s) { Debug.Log(s + " on " + (Thread.CurrentId() == 1 ? "the looper" : "the worker")); }
            void Dropped() { Debug.Log("never"); }
            void Main() {
                worker = new HandlerThread("loop");
                worker.Start();
                var h = new Handler(worker);
                h.PostDelayed(30, () => Say("30"));
                h.Post(() => Say("a"));
                h.Post(() => Say("b"));
                h.PostDelayed(10, () => Say("10"));
                h.PostDelayed(20, Dropped);
                h.RemoveCallbacks(Dropped);
                var main = new Handler();
                main.PostDelayed(15, () => Say("15"));
                main.PostDelayed(16, Dropped);
                main.RemoveCallbacks(Dropped);
                main.PostDelayed(40, () => {
                    h.PostDelayed(1000, () => Debug.Log("never, quit"));
                    h.Post(() => Say("last"));
                    worker.QuitSafely();
                    Debug.Log("posted after: " + h.Post(() => Debug.Log("never")));
                });
            }
        }
        "#,
    );
    assert_eq!(
        log,
        [
            "a on the worker",
            "b on the worker",
            "10 on the worker",
            "15 on the looper",
            "30 on the worker",
            "posted after: false",
            "last on the worker",
        ]
    );
}

/// An executor of two threads: futures' results, a failure as an `ExecutionException`,
/// `ContinueWith` on the looper, a timeout, a cancelled one, `AwaitIdle`; a latch, a
/// semaphore, a bounded `BlockingQueue`.
#[test]
fn threads_executors_and_friends() {
    let log = logs(
        r#"
        using Ferrite.Concurrent;
        class Program {
            int Sum(int n) { int s = 0; for (int i = 1; i <= n; i++) { s += i; } return s; }
            void Main() {
                var ex = new Executor(2);
                var a = ex.Submit(() => Sum(1000));
                var b = ex.Submit(() => Sum(2000));
                var slow = ex.Submit<string>(() => { Thread.Sleep(50); return "slow"; });
                var never = ex.Submit(() => 1);
                Debug.Log("cancelled " + never.Cancel() + ", " + never.IsCancelled);
                var bad = ex.Submit<int>(() => { throw new FormatException("no"); });
                Debug.Log("sums " + a.Get() + " " + b.Get());
                try { slow.Get(10); } catch (TimeoutException) { Debug.Log("not yet"); }
                Debug.Log(slow.Get());
                try { bad.Get(); } catch (ExecutionException e) { Debug.Log(e.Message + " / " + e.Cause.Message); }
                try { never.Get(); } catch (InvalidOperationException e) { Debug.Log(e.Message); }
                var c = ex.Submit(() => Sum(10));
                c.ContinueWith(v => Debug.Log("continued with " + v + " on " + Thread.CurrentId()));
                Debug.Log("idle " + ex.AwaitIdle());

                var latch = new CountDownLatch(3);
                for (int i = 0; i < 3; i++) { ex.Execute(() => latch.CountDown()); }
                Debug.Log("latch " + latch.Wait(100) + " " + latch.Count);

                var sem = new Semaphore(1, 1);
                Debug.Log("sem " + sem.Wait(0) + " " + sem.Wait(5));
                ex.Execute(() => { Thread.Sleep(10); sem.Release(); });
                Debug.Log("sem after release " + sem.Wait());
                try { sem.Release(); sem.Release(); } catch (InvalidOperationException e) { Debug.Log(e.Message); }

                var q = new BlockingQueue<int>(2);
                ex.Execute(() => { for (int i = 1; i <= 5; i++) { q.Add(i); } q.Add(-1); });
                int total = 0;
                int got = q.Take();
                while (got != -1) { total += got; got = q.Take(); }
                Debug.Log("queue " + total + ", empty " + q.Poll(99));
                try { q.Take(5); } catch (TimeoutException e) { Debug.Log(e.Message); }
                ex.Shutdown();
                Debug.Log("after shutdown " + ex.Execute(() => Debug.Log("never")) + " " + ex.Submit(() => 1).IsCancelled);
            }
        }
        "#,
    );
    assert_eq!(
        log,
        [
            "cancelled true, true",
            "sums 500500 2001000",
            "not yet",
            "slow",
            "The work threw: no / no",
            "The work was cancelled.",
            "idle true",
            "latch true 0",
            "sem true false",
            "sem after release true",
            "The semaphore is full.",
            "queue 15, empty 99",
            "The operation has timed out.",
            "after shutdown false true",
            "continued with 55 on 1",
        ]
    );
}

/// SQLite's steps off the VM's thread (docs/threads.md, Phase 1.5): the thread that asked
/// waits for its job, the others for the database it has out; alone, it runs on the VM's.
#[test]
fn threads_work_off_the_vm() {
    let before = JOBS.load(std::sync::atomic::Ordering::Relaxed);
    let log = logs(
        r#"
        class Program {
            int Fill(string name) {
                var db = new SqliteDatabase(name + ".db");
                db.Execute("CREATE TABLE t(n INTEGER)");
                var ins = db.Prepare("INSERT INTO t(n) VALUES (?)");
                for (int i = 1; i <= 20; i++) {
                    ins.BindInt(1, i);
                    ins.Execute();
                }
                int sum = db.QueryInt("SELECT sum(n) FROM t");
                db.Close();
                return sum;
            }
            void Main() {
                Debug.Log("alone " + Fill("alone"));
                var a = new Thread(() => Debug.Log("a " + Fill("a")));
                var b = new Thread(() => Debug.Log("b " + Fill("b")));
                a.Start();
                b.Start();
                Debug.Log("looper " + Fill("looper"));
                a.Join();
                b.Join();
                Debug.Log("done");
            }
        }
        "#,
    );
    let mut sorted = log.clone();
    sorted.sort();
    assert_eq!(sorted, ["a 210", "alone 210", "b 210", "done", "looper 210"], "{log:?}");
    assert_eq!(log[0], "alone 210");
    assert_eq!(log[4], "done");
    assert!(JOBS.load(std::sync::atomic::Ordering::Relaxed) > before, "jobs run off the VM's");
}

/// Isolates (docs/threads.md, step 12): a class of the app run by a VM of its own, messages
/// both ways, its end told; run in turn by the parent here (no runner), so in order.
#[test]
fn isolates_exchange_messages() {
    let log = logs(
        r#"
        class Worker {
            int handled;
            void Main() {
                Looper.SetHandler((what, arg, text) => {
                    if (what == 0) {
                        Looper.Quit();
                        return;
                    }
                    handled++;
                    int sum = 0;
                    for (int i = 1; i <= arg; i++) {
                        sum += i;
                    }
                    Isolate.SendToParent(what, sum, text + " " + Isolate.Inside() + " " + handled);
                });
            }
        }
        class Program {
            Isolate w;
            void Main() {
                Debug.Log("inside " + Isolate.Inside() + ", sending");
                w = Isolate.Start("Worker", (what, arg, text) => {
                    Debug.Log("got " + what + ": " + arg + " " + text);
                    if (what == 2) {
                        w.Send(0);
                    }
                });
                w.OnExit += e => Debug.Log("exit " + (e == null ? "fine" : e) + ", alive " + w.IsAlive + " " + w.HasExited);
                Debug.Log("alive " + w.IsAlive + " " + w.HasExited);
                w.Send(1, 10, "a");
                w.Send(2, 100, "b");
            }
        }
        "#,
    );
    assert_eq!(
        log,
        [
            "inside false, sending",
            "alive true false",
            "got 1: 55 a true 1",
            "got 2: 5050 b true 2",
            "exit fine, alive false true",
        ]
    );
}

/// What an isolate can't do, its faults and exceptions told as its end, `Stop()` on one in
/// a loop, a class that can't be one, `SharedMemory` both ways.
#[test]
fn isolates_refusals_faults_and_stop() {
    let log = logs(
        r#"
        class Drawer {
            void Main() {
                try {
                    Screen.FillRect(0, 0, 10, 10, 0);
                } catch (InvalidOperationException e) {
                    Isolate.SendToParent(1, Screen.Width() > 0 ? 1 : 0, e.Message);
                }
                while (true) {
                }
            }
        }
        class Thrower {
            void Main() {
                throw new FormatException("bad");
            }
        }
        class Sharer {
            void Main() {
                Looper.SetHandler((what, arg, text) => {
                    SharedMemory m = Isolate.Received();
                    m.SetInt(4, m.GetInt(0) * 2);
                    Isolate.SendSharedToParent(what, m.GetInt(4), "doubled", m);
                });
            }
        }
        class Program {
            Isolate d;
            void Main() {
                try {
                    Isolate.Start("Nope");
                } catch (ArgumentException e) {
                    Debug.Log(e.Message);
                }
                d = Isolate.Start("Drawer", (what, arg, text) => {
                    Debug.Log("drawer: " + arg + " " + text);
                    d.Stop();
                });
                d.OnExit += e => Debug.Log("drawer ended: " + e + ", sent " + d.Send(5));
                var t = Isolate.Start("Thrower");
                t.OnExit += e => Debug.Log("thrower ended: " + e.Substring(0, 37));
                SharedMemory m = SharedMemory.Create(16);
                m.SetInt(0, 21);
                var s = Isolate.Start("Sharer", (what, arg, text) => {
                    Debug.Log("sharer: " + arg + " " + text + ", here " + m.GetInt(4) + ", came back " + (Isolate.Received() != null));
                });
                s.SendShared(1, 0, null, m);
            }
        }
        "#,
    );
    let mut log = log;
    log.sort();
    assert_eq!(
        log,
        [
            "Can't start an isolate of Nope.",
            "drawer ended: stopped, sent false",
            "drawer: 1 An isolate can't draw, touch views, use HTTP or Binder.",
            "sharer: 42 doubled, here 42, came back true",
            "thrower ended: uncaught Ferrite.FormatException: bad",
        ]
    );
}

/// A thread's fault ends the program; its report names the thread (docs/threads.md, step 10).
#[test]
fn threads_fault_names_its_thread() {
    let text = |src: &str| {
        let fw = framework();
        let app = build_app(src, std::slice::from_ref(&fw)).unwrap_or_else(|e| panic!("compile error: {e}"));
        let (host, r, vm) = run_both(vec![fw, app], Limits::default());
        (host.log, vm.fault_text(r.unwrap_err()))
    };
    let (log, report) = text(
        r#"
        class Program {
            void Main() {
                var t = new Thread(() => {
                    Debug.Log("working");
                    throw new InvalidOperationException("boom");
                }, "primes");
                t.Start();
            }
        }
        "#,
    );
    assert_eq!(log, ["working"]);
    assert!(report.starts_with("uncaught Ferrite.InvalidOperationException: boom in "), "{report}");
    assert!(report.ends_with(", on thread 2 \"primes\""), "{report}");
    let (_, report) = text(
        r#"
        class Program {
            void Main() {
                new Thread(() => { int[] a = null; a[0] = 1; }).Start();
            }
        }
        "#,
    );
    assert!(report.starts_with("fault: NullReference in "), "{report}");
    assert!(report.ends_with(", on thread 2"), "{report}");
    let (_, report) = text("class Program { void Main() { int[] a = null; a[0] = 1; } }");
    assert!(!report.contains(", on thread"), "{report}");
}

/// The main thread runs on, past a slice, after its only worker ended while it ran (the
/// worker's slice's end went with it: a counted turn didn't end at once, every one).
#[test]
fn threads_main_runs_on_after_the_last_worker() {
    let out = run(
        r#"
        class Program {
            void Main() {
                int done = 0;
                var t = new Thread(() => { done = 1; });
                t.Start();
                // (no Join till the end: the main one doesn't block, so nothing schedules
                // again; the spin bounded: compiled code that doesn't count switches only by
                // the host's word, which no one sets here)
                int spins = 0;
                while (done == 0 && spins < 1000000) {
                    spins++;
                }
                int sum = 0;
                for (int i = 0; i < 300000; i++) {
                    sum += i % 7;
                }
                t.Join();
                Debug.Print(done);
                Debug.Print(sum);
            }
        }
        "#,
    );
    assert_eq!(out, [1, 899997]);
}

/// `async` / `await`: a method suspended at an `await` (its frame copied, Dart's way) and
/// going on as a microtask; a value through `1 + await`, an exception into the task and out
/// at the `await`, `finally`, awaits in a loop, an async lambda, an awaited task completed
/// already (no suspension), `async void`.
#[test]
fn async_await() {
    let log = logs(
        r#"
        class Program {
            async Task<int> Twice(int x) {
                Debug.Log($"twice {x}: before");
                await Task.Delay(10);
                Debug.Log($"twice {x}: after");
                return x * 2;
            }
            async Task Fail() {
                await Task.Delay(1);
                throw new InvalidOperationException("boom");
            }
            async Task Run() {
                int a = 1 + await Twice(20);
                Debug.Log($"a = {a}");
                try {
                    await Fail();
                    Debug.Log("never");
                } catch (InvalidOperationException e) {
                    Debug.Log("caught " + e.Message);
                } finally {
                    await Task.Yield();
                    Debug.Log("finally");
                }
                string s = "";
                for (int i = 0; i < 3; i++) {
                    await Task.Yield();
                    s = s + i;
                }
                Debug.Log("loop " + s);
                Func<int, Task<int>> f = async n => (await Twice(n)) + 1;
                Debug.Log($"lambda {await f(5)}");
                int now = await Task.FromResult(7);
                Debug.Log($"completed already: {now}");
                Fire();
                Debug.Log("fired");
            }
            async void Fire() {
                Debug.Log("fire: before");
                await Task.Yield();
                Debug.Log("fire: after");
            }
            void Main() {
                Debug.Log("main");
                Task t = Run();
                t.ContinueWith(x => Debug.Log($"done {x.IsCompletedSuccessfully}"));
                Task failed = Fail();
                failed.ContinueWith(x => Debug.Log($"failed: {x.Error.Message}"));
                Debug.Log("main ends");
            }
        }
        "#,
    );
    assert_eq!(
        log,
        [
            "main",
            "twice 20: before",
            "main ends",
            "failed: boom",
            "twice 20: after",
            "a = 41",
            "caught boom",
            "finally",
            "loop 012",
            "twice 5: before",
            "twice 5: after",
            "lambda 11",
            "completed already: 7",
            "fire: before",
            "fired",
            "done true",
            "fire: after",
        ]
    );
}

/// Generic `async` methods and a generic class's (a `T` a word or a reference: the saved
/// frame's registers by the instantiation's map); `WhenAll`, `WhenAny`, `Task.Run` on a
/// thread; a task completed by hand from a posted message.
#[test]
fn async_await_generics_and_tasks() {
    let log = logs(
        r#"
        class Box<T> {
            T v;
            public Box(T v) { this.v = v; }
            public async Task<T> Get(int ms) {
                await Task.Delay(ms);
                return v;
            }
        }
        class Program {
            async Task<T> Echo<T>(T x) {
                await Task.Yield();
                return x;
            }
            Task<string> Later(string s, int ms) {
                var t = new Task<string>();
                Looper.PostDelayed(ms, () => t.SetResult(s));
                return t;
            }
            async Task Go() {
                Debug.Log($"{await Echo(3)} {await Echo("three")}");
                Debug.Log($"{await new Box<int>(4).Get(5)} {await new Box<string>("four").Get(1)}");
                Task<int> a = new Box<int>(1).Get(30);
                Task<int> b = new Box<int>(2).Get(10);
                Task first = await Task.WhenAny(new Task[] { a, b });
                Debug.Log($"first: {(first == b ? "b" : "a")}");
                await Task.WhenAll(new Task[] { a, b });
                Debug.Log($"all: {a.Result + b.Result}");
                int sum = await Task.Run<int>(() => {
                    int s = 0;
                    for (int i = 1; i <= 1000; i++) { s += i; }
                    return s;
                });
                Debug.Log($"run: {sum}");
                Debug.Log(await Later("by hand", 20));
                try {
                    await Task.WhenAll(new Task[] { Task.Delay(1), Task.FromException(new FormatException("bad")) });
                } catch (FormatException e) {
                    Debug.Log("all failed: " + e.Message);
                }
            }
            void Main() {
                Go().ContinueWith(t => Debug.Log($"go: {t.IsCompletedSuccessfully}"));
            }
        }
        "#,
    );
    assert_eq!(
        log,
        [
            "3 three",
            "4 four",
            "first: b",
            "all: 3",
            "run: 500500",
            "by hand",
            "all failed: bad",
            "go: true",
        ]
    );
}

/// A suspended frame's objects live only in its continuation (a copy of its registers):
/// collections while it waits keep them; the continuations themselves are let go.
#[test]
fn async_await_keeps_a_suspended_frame_through_collections() {
    let (host, r, vm) = run_src(
        r#"
        class Node { public int v; public Node next; public Node(int v, Node next) { this.v = v; this.next = next; } }
        class Program {
            async Task<int> Hold(int n) {
                Node list = null;
                for (int i = 1; i <= n; i++) { list = new Node(i, list); }
                string name = "list";
                await Task.Delay(50);
                int sum = 0;
                for (Node x = list; x != null; x = x.next) { sum += x.v; }
                Debug.Log(name + " " + sum);
                return sum;
            }
            void Churn() {
                for (int i = 0; i < 2000; i++) { int[] a = new int[100]; a[0] = i; }
            }
            async Task Go() {
                int total = 0;
                for (int round = 0; round < 20; round++) {
                    Task<int> t = Hold(100);
                    Looper.PostDelayed(10, Churn);
                    total += await t;
                }
                Debug.Log("total " + total);
            }
            void Main() { Go(); }
        }
        "#,
    );
    r.unwrap();
    assert_eq!(host.log.len(), 21);
    assert!(host.log.iter().take(20).all(|l| l == "list 5050"), "{:?}", host.log);
    assert_eq!(host.log[20], "total 101000");
    assert!(vm.heap.stats().collections > 0, "it collected while frames waited");
}

/// Microtasks (Dart's): after the running method returns, before the looper's next message,
/// in order; one posted by a microtask runs before that message too.
#[test]
fn async_await_microtasks() {
    let log = main_logs(
        r#"
        Looper.Post(() => Debug.Log("message"));
        Looper.PostMicrotask(() => {
            Debug.Log("micro 1");
            Looper.PostMicrotask(() => Debug.Log("micro 3"));
        });
        Looper.PostMicrotask(() => Debug.Log("micro 2"));
        Debug.Log("main");
        "#,
    );
    assert_eq!(log, ["main", "micro 1", "micro 2", "micro 3", "message"]);
}

/// An `async void` method's exception after its `await` has no task to go into: it ends the
/// app, as one thrown by a looper's message.
#[test]
fn async_void_throws_after_await() {
    let (host, r, vm) = run_src(
        r#"
        class Program {
            async void Go() {
                Debug.Log("before");
                await Task.Delay(5);
                throw new InvalidOperationException("late");
            }
            void Main() { Go(); Debug.Log("main"); }
        }
        "#,
    );
    assert_eq!(host.log, ["before", "main"]);
    let Err(FaultAt { fault: Fault::Thrown(h), .. }) = r else { panic!("{r:?}") };
    assert!(vm.exception_text(h).contains("late"), "{}", vm.exception_text(h));
}

#[test]
fn async_await_compile_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "class Program { void Main() { await Task.Delay(1); } }",
            "`await` is only in an `async` method or lambda",
        ),
        (
            "class Program { async int F() { return 1; } void Main() {} }",
            "an `async` method returns `void`, `Task` or `Task<T>`, not `int`",
        ),
        (
            "class Program { async Task F() { await 3; } void Main() {} }",
            "`await` takes a `Task` or a `Task<T>`, not `int`",
        ),
        (
            "class Program { async Task F() { return 1; } void Main() {} }",
            "an `async Task` method returns no value",
        ),
        (
            "class Program { async Task<int> F() { await Task.Yield(); } void Main() {} }",
            "not all code paths return a value",
        ),
        (
            "class Program { Lock l = new Lock(); async Task F() { lock (l) { await Task.Yield(); } } void Main() {} }",
            "`await` can't be in a `lock`'s body",
        ),
        (
            "abstract class A { public abstract async Task F(); } class Program { void Main() {} }",
            "an `async` method has a body",
        ),
        (
            "class Program { void Main() { Action a = () => { await Task.Yield(); }; } }",
            "`await` is only in an `async` method or lambda",
        ),
        ("class Program { async Program() { } void Main() {} }", "a constructor can't be `async`"),
        ("class Program { async int x; void Main() {} }", "`async` is a method's"),
    ];
    for (src, want) in cases {
        let e = error(src);
        assert!(e.contains(want), "{src}: {e}");
    }
}

/// The line of `src` (from 1) with `mark` on it.
fn line_of(src: &str, mark: &str) -> usize {
    src.lines().position(|l| l.contains(mark)).expect("the mark") + 1
}

/// Stack traces: `Exception.StackTrace` from where it is first thrown,
/// a line a frame (the module's lines: a statement's first, a loop's
/// condition and step their own), the VM's faults too, kept when thrown
/// again, null before; the framework's frames (its file and line, through
/// the base's image); an uncaught one's trace (`Vm::fault_trace`).
#[test]
fn stack_traces() {
    let src = r#"
        class Program {
            int Div(int a, int b) {
                int s = 0;
                for (int i = 0; i < 2; i++) { s += i; }
                return a /
                    b + s;                                  // never this one
            }                                               // (Div's line above)
            int Calls(int b) {
                int s = 0;
                for (int i = 0; i < 2; i++) { s += i; }
                return Div(1, b) + s;                       // calls
            }
            void Throws(int n) {
                for (int i = 0; n > i; i++) {               // the condition
                    if (i == 1) { throw new InvalidOperationException("one"); } // throws
                }
            }
            int Item(Ferrite.Collections.List<int> l) {
                int s = 0;
                for (int i = 0; i < 2; i++) { s += i; }
                return l[5] + s;                            // item
            }
            void Main() {
                var e = new Exception("x");
                Debug.Log(e.StackTrace == null ? "none yet" : "wrong");
                try { Calls(0); } catch (Exception x) { Debug.Log(x.StackTrace); } // main 1
                try {
                    try { Throws(3); }                      // main 2
                    catch (Exception x) { throw; }
                } catch (Exception x) { Debug.Log(x.StackTrace); }
                try {
                    try { Throws(3); }                      // main 3
                    catch (Exception x) { throw x; }
                } catch (Exception x) { Debug.Log(x.StackTrace); }
                var l = new Ferrite.Collections.List<int>();
                try { Item(l); } catch (ArgumentOutOfRangeException x) { Debug.Log(x.StackTrace); }
                Throws(2);                                  // main 4
            }
        }"#;
    let at = |m: &str| line_of(src, m);
    let (h, r, vm) = run_src(src);
    let line = |method: &str, mark: &str| format!("   at Program.{method} in test.fr:line {}", at(mark));
    assert_eq!(h.log[0], "none yet");
    assert_eq!(
        h.log[1],
        [line("Div", "return a /"), line("Calls", "// calls"), line("Main", "// main 1")].join("\n")
    );
    // `throw;` and `throw x;` keep where it was first thrown
    for (i, main) in [(2, "// main 2"), (3, "// main 3")] {
        assert_eq!(h.log[i], [line("Throws", "// throws"), line("Main", main)].join("\n"));
    }
    let item: Vec<&str> = h.log[4].lines().collect();
    assert!(
        item[0].starts_with("   at Ferrite.Collections.List<int>.get_Item in Collections.fr:line "),
        "{}",
        h.log[4]
    );
    assert_eq!(item[1..], [line("Item", "// item"), line("Main", "try { Item(l); }")]);
    let f = r.unwrap_err();
    assert_eq!(vm.fault_trace(f), [line("Throws", "// throws"), line("Main", "// main 4")].join("\n"));
    // a fault that isn't an exception: none
    let f = FaultAt { fault: Fault::StackOverflow, ..f };
    assert_eq!(vm.fault_trace(f), "");
    // a loop's condition is its own line
    let src = r#"
        class Program {
            int N(int[] a) { throw new InvalidOperationException("n"); }
            void Main() {
                int[] a = new int[2];
                int s = 0;
                for (int i = 0;
                     N(a) > i;                             // cond
                     i++) { s += i; }
            }
        }"#;
    let (_, r, vm) = run_src(src);
    let trace = vm.fault_trace(r.unwrap_err());
    let main = format!("   at Program.Main in test.fr:line {}", line_of(src, "// cond"));
    assert_eq!(trace.lines().last(), Some(main.as_str()), "{trace}");
}

/// Exception filters, C#'s `catch (T e) when (cond)`: a filter that says
/// no passes the exception on to the later `catch`es, then the `finally`
/// and out; one that throws says no; `e` in it, locals captured in it.
#[test]
fn exception_filters() {
    let log = logs(
        r#"
        class Program {
            bool Boom() { int z = 0; return 1 / z == 0; }
            void Try(int i) {
                if (i == 0) { throw new ArgumentException("zero"); }
                if (i == 1) { throw new ArgumentException("one"); }
                throw new InvalidOperationException($"other {i}");
            }
            void Main() {
                for (int i = 0; i < 4; i++) {
                    try {
                        Try(i);
                    } catch (ArgumentException e) when (e.Message == "one") {
                        Debug.Log("one");
                    } catch (ArgumentException e) when (Boom()) {
                        Debug.Log("never");
                    } catch (Exception e) when (i == 2) {
                        Debug.Log($"two: {e.Message}");
                    } catch when (i == 0) {
                        Debug.Log("zero, untyped");
                    } catch {
                        Debug.Log("the rest");
                    } finally {
                        Debug.Log($"finally {i}");
                    }
                }
                int seen = 0;
                Action count = () => seen++;
                try {
                    try { throw new InvalidOperationException("out"); }
                    catch (Exception e) when (Note(count)) { Debug.Log("never"); }
                    finally { Debug.Log("inner finally"); }
                } catch (InvalidOperationException e) when (seen == 1) {
                    Debug.Log($"outer: {e.Message}, seen {seen}");
                }
            }
            bool Note(Action a) { a(); return false; }
        }"#,
    );
    assert_eq!(
        log,
        [
            "zero, untyped",
            "finally 0",
            "one",
            "finally 1",
            "two: other 2",
            "finally 2",
            "the rest",
            "finally 3",
            "inner finally",
            "outer: out, seen 1",
        ]
    );
    for (src, want) in [
        ("try { } catch (Exception e) when (1) { }", "expected `bool`"),
        ("try { } catch when () { }", "an expression"),
    ] {
        let e = error(&format!("class Program {{ void Main() {{ {src} }} }}"));
        assert!(e.contains(want), "{src}: {e}");
    }
    // `when` is a name elsewhere
    assert_eq!(main_logs("int when = 3; Debug.Log($\"{when}\");"), ["3"]);
}

/// `using`: C#'s, on an `IDisposable` (`using (var x = e)`, `using (e)`,
/// `using var x = e;` to the block's end, disposed in reverse): `Dispose`
/// however the body is left (its end, `return`, `break`, an exception),
/// not when null; the framework's `SqliteDatabase` / `SqliteStatement`.
#[test]
fn using_statement() {
    let log = logs(
        r#"
        class Res : IDisposable {
            string name;
            public Res(string n) { name = n; Debug.Log($"open {n}"); }
            public void Dispose() { Debug.Log($"dispose {name}"); }
        }
        class Program {
            string Ret() {
                using (var r = new Res("ret")) { return "returned"; }
            }
            void Main() {
                using (var a = new Res("a")) { Debug.Log("in a"); }
                using (new Res("b")) Debug.Log("in b");
                Debug.Log(Ret());
                Res none = null;
                using (none) { Debug.Log("null"); }
                {
                    using var c = new Res("c");
                    using Res d = new Res("d");
                    Debug.Log("in c, d");
                }
                for (int i = 0; i < 3; i++) {
                    using var l = new Res($"loop {i}");
                    if (i == 1) { break; }
                }
                try {
                    using (var e = new Res("e")) { throw new InvalidOperationException("x"); }
                } catch (Exception e) { Debug.Log($"caught {e.Message}"); }
                using (var db = new SqliteDatabase()) {
                    db.Execute("CREATE TABLE t (x)");
                    using (var st = db.Prepare("SELECT 1")) { st.Read(); Debug.Log($"sql {st.GetInt(0)}"); }
                }
            }
        }"#,
    );
    assert_eq!(
        log,
        [
            "open a",
            "in a",
            "dispose a",
            "open b",
            "in b",
            "dispose b",
            "open ret",
            "dispose ret",
            "returned",
            "null",
            "open c",
            "open d",
            "in c, d",
            "dispose d",
            "dispose c",
            "open loop 0",
            "dispose loop 0",
            "open loop 1",
            "dispose loop 1",
            "open e",
            "dispose e",
            "caught x",
            "sql 1",
        ]
    );
    for (src, want) in [
        ("using (var s = \"x\") { }", "`using` takes an `IDisposable`, not `string`"),
        ("using (3) { }", "`using` takes an `IDisposable`, not `int`"),
        ("if (true) using var x = new Ferrite.Lock();", "goes in a block"),
        ("{ using var x; }", "needs a value"),
        ("using (Ferrite.Lock l) { }", "needs a value"),
    ] {
        let e = error(&format!("class Program {{ void Main() {{ {src} }} }}"));
        assert!(e.contains(want), "{src}: {e}");
    }
    // a method that returns inside its `using`
    build("class R : IDisposable { public void Dispose() { } } class Program { int F() { using (var r = new R()) { return 1; } } void Main() { } }").unwrap();
}

/// What `compile_all` says of `src` (an app on the framework): the errors'
/// and the warnings' `line:col: message`.
fn diagnostics(src: &str) -> (Vec<String>, Vec<String>) {
    let opts = Options::new("test.app", 1, true);
    let c = compile_all(&[Source { name: "test.fr", text: src }], &[framework()], &opts);
    let text = |d: &[ferrite_cc::Diag]| d.iter().map(|d| d.to_string()).collect::<Vec<_>>();
    assert_eq!(c.module.is_some(), c.errors.is_empty());
    (text(&c.errors), text(&c.warnings))
}

/// Several errors a run: after a syntax error the parser goes on at the
/// next statement or member (only syntax errors then); after an error in
/// a statement the compiler goes on at the next, a local it declares
/// declared anyway (`var`: what names it isn't told again); every method.
#[test]
fn several_errors() {
    let (errors, _) = diagnostics(
        "class Program {
            void Main() {
                int x = ;
                Debug.Log(\"a\")
                Debug.Log(\"b\");
                if (true) { int y = 1 + ; }
            }
            void B( { }
            int C() { return 1 + ; }
            int D() { return 1; }
        }",
    );
    assert_eq!(
        errors,
        [
            "3:25: expected an expression, found `;`",
            "5:17: expected `;`, found `Debug`",
            "6:41: expected an expression, found `;`",
            "8:21: expected a type, found `{`",
            "9:34: expected an expression, found `;`",
        ]
    );
    let (errors, warnings) = diagnostics(
        "class Program {
            void Main() {
                var bad = Nope();
                Debug.Log(bad.Length);
                int n = \"x\";
                Debug.Log($\"{n + 1}\");
                string s = 5;
                for (int i = 0; i < 2; i++) { Debug.Log(i + true); }
            }
            int Other() { return \"x\"; }
            int Fine() { return 1; }
        }",
    );
    assert_eq!(
        errors,
        [
            "3:31: unknown method `Nope`",
            "5:25: expected `int`, found `string`",
            "7:28: expected `string`, found `int`",
            "8:59: can't apply `+` to `int` and `bool`",
            "10:34: expected `int`, found `string`",
        ]
    );
    // (none told for a statement that failed)
    assert!(warnings.is_empty(), "{warnings:?}");
    // in a `finally` (compiled twice): once
    let (errors, _) = diagnostics(
        "class Program { void Main() { try { Debug.Log(\"x\"); } finally { int x = \"y\"; } } }",
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    // as many as `MAX_ERRORS`
    let many: String = (0..150).map(|_| "int x = ; ").collect();
    let (errors, _) = diagnostics(&format!("class Program {{ void Main() {{ {many} }} }}"));
    assert_eq!(errors.len(), ferrite_cc::MAX_ERRORS);
    // `compile` gives the first
    let e = build("class Program { void Main() { int a = true; int b = \"x\"; } }").unwrap_err();
    assert!(e.contains("expected `int`, found `bool`"), "{e}");
}

/// Warnings: a local never used (or only assigned), unreachable code, a
/// `catch` an earlier one shadows, an assignment to itself, an `async`
/// method without `await`; none for `_`-named locals, captured ones, a
/// local only written into through an index or a field.
#[test]
fn warnings() {
    let (errors, warnings) = diagnostics(
        "class Program {
            int f;
            async Task Run() { Debug.Log(\"x\"); }
            async Task Waits() { await Task.Delay(1); }
            int Div(int a) {
                try { return 10 / a; }
                catch (Exception e) { return 0; }
                catch (DivideByZeroException) { return 1; }
            }
            void Main() {
                int unused = 3;
                int never;
                int _quiet = 4;
                int[] a = new int[2];
                a[0] = 1;
                int captured = 2;
                Action show = () => Debug.Log($\"{captured}\");
                show();
                int written = 1;
                written = 2;
                f = f;
                this.f = this.f;
                try { Div(0); } catch (ArgumentException) { } catch when (f == 1) { } catch { }
                return;
                Debug.Log(\"never\");
                Debug.Log(\"not told twice\");
            }
        }",
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        warnings,
        [
            "3:13: an `async` method without `await`: it runs to its end at once",
            "7:17: `e` is declared but never used",
            "8:17: this `catch` is never reached: one before it takes its exceptions",
            "11:17: `unused` is assigned but its value is never used",
            "12:17: `never` is declared but never used",
            "19:17: `written` is assigned but its value is never used",
            "21:19: an assignment of a thing to itself",
            "22:24: an assignment of a thing to itself",
            "25:26: unreachable code",
        ]
    );
}

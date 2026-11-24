//! Language tests: compile a program, run it on the VM, check what it
//! printed (`Debug.Print`), the fault it raised, or the compile error.

use ferrite_cc::{Options, Source, compile};
use ferrite_format::Module;
use ferrite_vm::{Fault, Heap, Host, Limits, LoadError, Natives, Program, Vm};

/// The framework the tests compile against (a separate library module).
const LIB: &str = "namespace Ferrite;
    public class Debug { public static extern void Print(int value); }";

#[derive(Default)]
struct Rec {
    out: Vec<i32>,
}

impl Natives for Rec {
    fn resolve(&mut self, class: &str, method: &str) -> Option<u32> {
        (class == "Ferrite.Debug" && method == "Print").then_some(1)
    }
}

impl Host for Rec {
    fn call(&mut self, _id: u32, args: &[u32], _heap: &mut Heap) -> Result<u32, Fault> {
        self.out.push(args[0] as i32);
        Ok(0)
    }
}

/// Compile a library from `src` (on top of `libs`).
fn build_lib(src: &str, libs: &[Module], package: &str) -> Module {
    let opts = Options {
        package,
        version: 1,
        require_entry: false,
    };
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
    let opts = Options {
        package: "test.app",
        version: 1,
        require_entry: true,
    };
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
    build_lib(LIB, &[], "ferrite.framework")
}

fn build(src: &str) -> Result<Module, String> {
    build_app(src, &[framework()])
}

/// Run a several-file app against the framework.
fn run_files(srcs: &[&str]) -> Vec<i32> {
    let fw = framework();
    let app = build_files(srcs, std::slice::from_ref(&fw))
        .unwrap_or_else(|e| panic!("compile error: {e}"));
    let mut vm = Vm::new(load(vec![fw, app]).unwrap(), Limits::default());
    let mut host = Rec::default();
    vm.run_main(&mut host).unwrap();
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

fn exec_with(libs: Vec<Module>, src: &str, limits: Limits) -> (Vec<i32>, Result<(), Fault>, Vm) {
    let app = build_app(src, &libs).unwrap_or_else(|e| panic!("compile error: {e}"));
    let mut modules = libs;
    modules.push(app);
    let prog = load(modules).unwrap();
    let mut vm = Vm::new(prog, limits);
    let mut host = Rec::default();
    let r = vm.run_main(&mut host).map_err(|f| f.fault);
    (host.out, r, vm)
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
        class Button : Widget {
            public int pressed = 1;
            public int Both() { return x * 10 + pressed; }
        }
        class Program {
            void Main() {
                Button b = new Button();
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
        vm.prog.packages,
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
    assert_eq!(
        load(vec![fw, app]).err().unwrap(),
        LoadError::MissingClass("Lib.Box".into())
    );
}

#[test]
fn failed_load_leaves_the_program_unchanged() {
    struct NoNatives;
    impl Natives for NoNatives {
        fn resolve(&mut self, _: &str, _: &str) -> Option<u32> {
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
    // the same app again: duplicate classes, rolled back
    assert_eq!(
        prog.load(app, &mut Rec::default()).err(),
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

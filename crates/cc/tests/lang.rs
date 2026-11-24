//! Language tests: compile a program, run it on the VM, check what it
//! printed (`Debug.Print`), the fault it raised, or the compile error.

use ferrite_cc::{Source, compile};
use ferrite_format::Module;
use ferrite_vm::{Fault, Heap, Host, Limits, Natives, Program, Vm};

const LIB: &str = "class Debug { public static extern void Print(int value); }";

#[derive(Default)]
struct Rec {
    out: Vec<i32>,
}

impl Natives for Rec {
    fn resolve(&mut self, class: &str, method: &str) -> Option<u32> {
        (class == "Debug" && method == "Print").then_some(1)
    }
}

impl Host for Rec {
    fn call(&mut self, _id: u32, args: &[u32], _heap: &mut Heap) -> Result<u32, Fault> {
        self.out.push(args[0] as i32);
        Ok(0)
    }
}

fn build(src: &str) -> Result<Module, String> {
    let sources = [Source { name: "test.fr", text: src }, Source { name: "lib.fr", text: LIB }];
    compile(&sources, true).map_err(|d| d.msg)
}

fn exec(src: &str, limits: Limits) -> (Vec<i32>, Result<(), Fault>, Vm) {
    let module = build(src).unwrap_or_else(|e| panic!("compile error: {e}"));
    // through the file format, as the board will load it
    let module = Module::read(&module.write()).unwrap();
    let mut host = Rec::default();
    let prog = Program::load(module, &mut host).unwrap();
    let mut vm = Vm::new(prog, limits);
    let r = vm.run_main(&mut host).map_err(|f| f.fault);
    (host.out, r, vm)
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
        main("int m = -2147483648; Debug.Print(m); Debug.Print(m - 1); Debug.Print(2147483647 + 1);
              Debug.Print(0xFFFFFFFF); Debug.Print(m / -1);"),
        vec![i32::MIN, i32::MAX, i32::MIN, -1, i32::MIN]
    );
}

#[test]
fn comparisons_and_logic() {
    assert_eq!(
        main("bool t = 3 < 4; bool f = 4 <= 3;
              if (t && !f) Debug.Print(1);
              if (f || t) Debug.Print(2);
              if (!(t && f)) Debug.Print(3);
              if (3 == 3 && 3 != 4 && 5 > 4 && 5 >= 5) Debug.Print(4);
              bool b = t == f; if (!b) Debug.Print(5);"),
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
        main("int s = 0;
              for (int i = 0; i < 10; i++) { if (i == 7) break; if (i % 2 == 0) continue; s += i; }
              Debug.Print(s);
              int n = 0; while (true) { n++; if (n >= 5) break; } Debug.Print(n);
              int c = 0;
              for (int i = 0; i < 3; i++) for (int j = 0; j < 4; j++) { if (j == 2) break; c++; }
              Debug.Print(c);
              int k = 10; for (;;) { k--; if (k == 3) break; } Debug.Print(k);"),
        vec![9, 5, 6, 3]
    );
}

#[test]
fn ternary_and_compound_assign() {
    assert_eq!(
        main("int a = 5; int b = a > 3 ? 10 : 20; Debug.Print(b);
              a += 2; a *= 3; a -= 1; a /= 4; a <<= 2; a |= 1; Debug.Print(a);
              int x = 1; int y = x++ + ++x; Debug.Print(x); Debug.Print(y);
              int z = 5; z--; --z; Debug.Print(z);
              int w = 1; int v = w + (w = 10); Debug.Print(v);"),
        vec![10, 21, 3, 4, 3, 11]
    );
}

#[test]
fn var_inference_and_scopes() {
    assert_eq!(
        main("var a = 3; var t = a == 3; if (t) { var a2 = a * 2; Debug.Print(a2); }
              { int q = 1; Debug.Print(q); } { int q = 2; Debug.Print(q); }"),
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
    let limits = Limits { heap_initial_words: 256, heap_limit_words: 4096, ..Limits::default() };
    let (out, r, vm) = exec(src, limits);
    r.unwrap();
    assert_eq!(out, vec![200, 1990000]);
    let st = vm.heap.stats();
    assert!(st.collections > 10, "{st:?}");
    assert!(st.arena_words <= 4096);
}

#[test]
fn faults() {
    let null_field = "class P { public int x; } class Program { void Main() { P p = null; p.x = 1; } }";
    assert_eq!(fault(null_field, Limits::default()), Fault::NullReference);
    let null_call = "class P { public void F() {} } class Program { void Main() { P p = null; p.F(); } }";
    assert_eq!(fault(null_call, Limits::default()), Fault::NullReference);
    let div = "class Program { void Main() { int z = 0; Debug.Print(1 / z); } }";
    assert_eq!(fault(div, Limits::default()), Fault::DivideByZero);
    let deep = "class Program { void Main() { Deep(0); } static int Deep(int n) { return Deep(n + 1); } }";
    assert_eq!(fault(deep, Limits::default()), Fault::StackOverflow);
    let oom = "class N { public N next; } class Program { N head;
        void Main() { while (true) { N n = new N(); n.next = head; head = n; } } }";
    let small = Limits { heap_initial_words: 64, heap_limit_words: 1024, ..Limits::default() };
    assert_eq!(fault(oom, small), Fault::OutOfMemory);
}

#[test]
fn compile_errors() {
    let cases: &[(&str, &str)] = &[
        ("class A {}", "no `class Program`"),
        ("class Program { void Main(int x) {} }", "`void Main()`"),
        ("class Program { static void Main() {} }", "`void Main()`"),
        ("class Program { static int n; void Main() {} }", "static fields are not allowed"),
        ("class Program { void Main() { int x = true; } }", "expected `int`, found `bool`"),
        ("class Program { void Main() { Foo(); } }", "unknown method `Foo`"),
        ("class Program { void Main() { y = 1; } }", "unknown name `y`"),
        ("class Program { void Main() {} int F() { } }", "not all code paths return a value"),
        ("class Program { void Main() { break; } }", "outside a loop"),
        ("class Program { void Main() { var v = null; } }", "can't infer"),
        ("class Program { void Main() { int a = 1; int a = 2; } }", "already declared"),
        ("class Program { void Main() { if (1) {} } }", "expected `bool`, found `int`"),
        ("class P { private int x; } class Program { void Main() { P p = new P(); p.x = 1; } }", "private"),
        ("class Program { void Main() { 1 + 2; } }", "can be statements"),
        ("class A : B {} class B : A {} class Program { void Main() {} }", "inherits from itself"),
        ("class Program { void Main() { Missing m = null; } }", "unknown type `Missing`"),
        ("class Program { int x; static void S() { x = 1; } void Main() {} }", "static method"),
        ("class Program { void Main() { int x = 1 @ 2; } }", "unexpected character"),
    ];
    for (src, want) in cases {
        let got = error(src);
        assert!(got.contains(want), "{src}\n  got: {got}\n  want: {want}");
    }
}

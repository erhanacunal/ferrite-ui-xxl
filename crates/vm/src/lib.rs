//! The ferrite VM: loads a module, runs `Program.Main()`.
//!
//! Register-based interpreter over `ferrite_format::op`. A frame is a window
//! of the register file; a call copies its arguments into the callee's first
//! registers. References are heap handles; the collector finds them through
//! each method's reference-register bitmap (precise GC).
#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod heap;
pub mod link;

use alloc::vec::Vec;
use ferrite_format::module::{NONE, flags};
use ferrite_format::op;

pub use heap::Heap;
pub use link::{LoadError, Natives, Program};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    NullReference,
    DivideByZero,
    StackOverflow,
    OutOfMemory,
    /// a field slot outside the object, or a handle that isn't an object
    BadAccess,
    /// `(T)x` on an object that isn't a `T`
    InvalidCast,
    NoEntry,
    /// raised by a native method (its own code)
    Native(u32),
}

/// Where a fault happened (innermost frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultAt {
    pub fault: Fault,
    pub method: u32,
    pub pc: u32,
}

/// The host side of native methods.
pub trait Host: Natives {
    /// Run native `id` (from `Natives::resolve`) with `args`.
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub heap_initial_words: usize,
    pub heap_limit_words: usize,
    pub max_frames: usize,
    pub max_regs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            heap_initial_words: 16 * 1024,
            heap_limit_words: 16 * 1024 * 1024 / 4,
            max_frames: 512,
            max_regs: 64 * 1024,
        }
    }
}

#[derive(Clone, Copy)]
struct Frame {
    method: u32,
    pc: u32,
    base: u32,
}

pub struct Vm {
    pub prog: Program,
    pub heap: Heap,
    regs: Vec<u32>,
    frames: Vec<Frame>,
    /// handles kept alive outside any frame (the Program instance)
    pinned: Vec<u32>,
    ret: u32,
    limits: Limits,
    /// instructions executed
    pub steps: u64,
}

impl Vm {
    pub fn new(prog: Program, limits: Limits) -> Vm {
        Vm {
            prog,
            heap: Heap::new(limits.heap_initial_words, limits.heap_limit_words),
            regs: Vec::new(),
            frames: Vec::new(),
            pinned: Vec::new(),
            ret: 0,
            limits,
            steps: 0,
        }
    }

    /// Create the entry class's instance (its constructor runs) and call its
    /// `void Main()`.
    pub fn run_main<H: Host>(&mut self, host: &mut H) -> Result<(), FaultAt> {
        let at0 = |fault| FaultAt {
            fault,
            method: NONE,
            pc: 0,
        };
        let entry = self.prog.entry;
        if entry == NONE {
            return Err(at0(Fault::NoEntry));
        }
        let ctor = self
            .prog
            .find_method(entry, ".ctor")
            .ok_or(at0(Fault::NoEntry))?;
        let main = self
            .prog
            .find_method(entry, "Main")
            .ok_or(at0(Fault::NoEntry))?;
        let ok = |mi: u32| {
            let m = &self.prog.methods[mi as usize];
            !m.is(flags::STATIC) && m.params.len() == 1 && m.class == entry
        };
        if !ok(ctor) || !ok(main) {
            return Err(at0(Fault::NoEntry));
        }
        let obj = self.new_object(entry).map_err(at0)?;
        self.pinned.push(obj);
        self.invoke(host, ctor, &[obj])?;
        self.invoke(host, main, &[obj])?;
        Ok(())
    }

    /// Call method `mi` with `args` (its parameter count) and run it to
    /// completion.
    pub fn invoke<H: Host>(&mut self, host: &mut H, mi: u32, args: &[u32]) -> Result<u32, FaultAt> {
        let depth = self.frames.len();
        let base = self.frames.last().map_or(0, |f| {
            f.base as usize + self.prog.methods[f.method as usize].regs as usize
        });
        let m = &self.prog.methods[mi as usize];
        let result = if args.len() != m.params.len() {
            Err(Fault::BadAccess)
        } else if m.is(flags::NATIVE) {
            host.call(self.prog.natives[mi as usize], args, &mut self.heap)
        } else {
            self.reserve(base, mi)
                .map(|()| {
                    self.regs[base..base + args.len()].copy_from_slice(args);
                    self.enter(mi, base, args.len());
                })
                .and_then(|()| self.run(host, depth))
                .map(|()| self.ret)
        };
        result.map_err(|fault| {
            let f = self.frames.last().copied();
            self.frames.truncate(depth);
            FaultAt {
                fault,
                method: f.map_or(mi, |f| f.method),
                pc: f.map_or(0, |f| f.pc),
            }
        })
    }

    /// Make room for method `mi`'s frame at `base`.
    fn reserve(&mut self, base: usize, mi: u32) -> Result<(), Fault> {
        let n = self.prog.methods[mi as usize].regs as usize;
        if self.frames.len() >= self.limits.max_frames || base + n > self.limits.max_regs {
            return Err(Fault::StackOverflow);
        }
        if self.regs.len() < base + n {
            self.regs.resize(base + n, 0);
        }
        Ok(())
    }

    /// Push method `mi`'s frame at `base`; its first `argc` registers hold the
    /// arguments, the rest are zeroed (references null).
    fn enter(&mut self, mi: u32, base: usize, argc: usize) {
        let n = self.prog.methods[mi as usize].regs as usize;
        self.regs[base + argc..base + n].fill(0);
        self.frames.push(Frame {
            method: mi,
            pc: 0,
            base: base as u32,
        });
    }

    /// Allocate an instance of `class`, collecting / growing as needed.
    fn new_object(&mut self, class: u32) -> Result<u32, Fault> {
        let slots = self.prog.classes[class as usize].slots as usize;
        if !self.heap.fits(slots) {
            self.collect();
            if !self.heap.fits(slots) && !self.heap.grow_for(slots) {
                return Err(Fault::OutOfMemory);
            }
        }
        self.heap.alloc(class, slots).ok_or(Fault::OutOfMemory)
    }

    /// Collect now: roots are the pinned handles and every frame's
    /// reference registers.
    pub fn collect(&mut self) {
        let Vm {
            prog,
            heap,
            regs,
            frames,
            pinned,
            ..
        } = self;
        let methods = &prog.methods;
        let regs: &Vec<u32> = regs;
        let frame_refs = frames.iter().flat_map(|f| {
            let m = &methods[f.method as usize];
            let base = f.base as usize;
            (0..m.regs as usize)
                .filter(|&r| m.is_ref_reg(r))
                .map(move |r| regs[base + r])
        });
        heap.collect(pinned.iter().copied().chain(frame_refs), &*prog);
    }

    /// Run until the frame stack is back to `depth`.
    fn run<H: Host>(&mut self, host: &mut H, depth: usize) -> Result<(), Fault> {
        loop {
            let f = *self.frames.last().unwrap();
            let base = f.base as usize;
            let pc = f.pc as usize;
            let method = &self.prog.methods[f.method as usize];
            let frame_regs = method.regs as usize;
            let code = &method.code;
            let o = code[pc];
            let a = || code[pc + 1] as usize + base;
            let b = || code[pc + 2] as usize + base;
            let c = || code[pc + 3] as usize + base;
            let u16_at = |i: usize| u16::from_le_bytes([code[pc + i], code[pc + i + 1]]) as usize;
            self.steps += 1;
            let mut next = pc + op::info(o).map_or(1, |(fmt, _)| fmt.size());
            macro_rules! bin {
                ($f:expr) => {{
                    let (x, y) = (self.regs[b()] as i32, self.regs[c()] as i32);
                    self.regs[a()] = $f(x, y) as u32;
                }};
            }
            match o {
                op::NOP => {}
                op::MOV => self.regs[a()] = self.regs[b()],
                op::CONST => {
                    let v = u32::from_le_bytes([
                        code[pc + 2],
                        code[pc + 3],
                        code[pc + 4],
                        code[pc + 5],
                    ]);
                    self.regs[a()] = v;
                }
                op::RESULT => self.regs[a()] = self.ret,
                op::RET | op::RET_VOID => {
                    self.ret = if o == op::RET { self.regs[a()] } else { 0 };
                    self.frames.pop();
                    if self.frames.len() == depth {
                        return Ok(());
                    }
                    continue;
                }
                op::JMP => next = u16_at(1),
                op::JZ | op::JNZ => {
                    if (self.regs[a()] == 0) == (o == op::JZ) {
                        next = u16_at(2);
                    }
                }
                op::ADD => bin!(i32::wrapping_add),
                op::SUB => bin!(i32::wrapping_sub),
                op::MUL => bin!(i32::wrapping_mul),
                op::DIV | op::REM => {
                    let (x, y) = (self.regs[b()] as i32, self.regs[c()] as i32);
                    if y == 0 {
                        return Err(Fault::DivideByZero);
                    }
                    let r = if o == op::DIV {
                        x.wrapping_div(y)
                    } else {
                        x.wrapping_rem(y)
                    };
                    self.regs[a()] = r as u32;
                }
                op::AND => bin!(|x, y| x & y),
                op::OR => bin!(|x, y| x | y),
                op::XOR => bin!(|x, y| x ^ y),
                op::SHL => bin!(|x: i32, y: i32| x.wrapping_shl(y as u32)),
                op::SHR => bin!(|x: i32, y: i32| x.wrapping_shr(y as u32)),
                op::USHR => bin!(|x: i32, y: i32| (x as u32).wrapping_shr(y as u32)),
                op::NEG => self.regs[a()] = (self.regs[b()] as i32).wrapping_neg() as u32,
                op::NOT => self.regs[a()] = (self.regs[b()] == 0) as u32,
                op::INV => self.regs[a()] = !self.regs[b()],
                op::EQ => bin!(|x, y| x == y),
                op::NE => bin!(|x, y| x != y),
                op::LT => bin!(|x, y| x < y),
                op::LE => bin!(|x, y| x <= y),
                op::GT => bin!(|x, y| x > y),
                op::GE => bin!(|x, y| x >= y),
                op::NEW => {
                    let (d, class) = (a(), u16_at(2) as u32);
                    let h = self.new_object(class)?;
                    self.regs[d] = h;
                }
                op::GETF => {
                    let (d, obj, slot) = (a(), self.regs[b()], u16_at(3));
                    if obj == 0 {
                        return Err(Fault::NullReference);
                    }
                    self.regs[d] = self.heap.get(obj, slot).ok_or(Fault::BadAccess)?;
                }
                op::PUTF => {
                    let (obj, v) = (self.regs[b()], self.regs[a()]);
                    if obj == 0 {
                        return Err(Fault::NullReference);
                    }
                    if !self.heap.set(obj, u16_at(3), v) {
                        return Err(Fault::BadAccess);
                    }
                }
                op::IS | op::AS | op::CAST => {
                    let (d, obj, class) = (a(), self.regs[b()], u16_at(3) as u32);
                    let yes = obj != 0 && {
                        let c = self.heap.class_of(obj).ok_or(Fault::BadAccess)?;
                        self.prog.is_instance(c, class)
                    };
                    self.regs[d] = match o {
                        op::IS => yes as u32,
                        op::AS => {
                            if yes {
                                obj
                            } else {
                                0
                            }
                        }
                        _ if yes || obj == 0 => obj,
                        _ => return Err(Fault::InvalidCast),
                    };
                }
                op::CALL | op::CALL_VIRT | op::CALL_IFACE => {
                    let method = u16_at(1) as u32;
                    let (first, argc) = (code[pc + 3] as usize + base, code[pc + 4] as usize);
                    let m = &self.prog.methods[method as usize];
                    let recv = self.regs[first];
                    if !m.is(flags::STATIC) && recv == 0 {
                        return Err(Fault::NullReference);
                    }
                    // the receiver's implementation of a virtual / interface method
                    let callee = match o {
                        op::CALL => method,
                        _ => {
                            let class = self.heap.class_of(recv).ok_or(Fault::BadAccess)?;
                            let cls = &self.prog.classes[class as usize];
                            let target = if o == op::CALL_VIRT {
                                cls.vtable
                                    .get(self.prog.vslots[method as usize] as usize)
                                    .copied()
                            } else {
                                cls.itable
                                    .binary_search_by_key(&method, |&(m, _)| m)
                                    .ok()
                                    .map(|i| cls.itable[i].1)
                            };
                            // without a verifier a receiver may be of an unrelated
                            // class: keep the frame shape what was checked
                            target
                                .filter(|&t| self.prog.methods[t as usize].params.len() == argc)
                                .ok_or(Fault::BadAccess)?
                        }
                    };
                    let cm = &self.prog.methods[callee as usize];
                    self.frames.last_mut().unwrap().pc = next as u32;
                    if cm.is(flags::NATIVE) {
                        let id = self.prog.natives[callee as usize];
                        self.ret =
                            host.call(id, &self.regs[first..first + argc], &mut self.heap)?;
                    } else {
                        let callee_base = base + frame_regs;
                        self.reserve(callee_base, callee)?;
                        self.regs.copy_within(first..first + argc, callee_base);
                        self.enter(callee, callee_base, argc);
                    }
                    continue;
                }
                _ => unreachable!("opcode checked at load"),
            }
            self.frames.last_mut().unwrap().pc = next as u32;
        }
    }
}

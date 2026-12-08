//! Binder in the VM (docs/plan.md, step 11; `ferrite_abi::binder` the system's side):
//! `Ferrite.Binder` objects this process serves (its nodes, by a local id), `BinderProxy`
//! objects for the handles it was given, and the transactions.
//!
//! A two-way `Transact` blocks as Binder's does, without blocking the host: the intrinsic
//! sends the transaction and faults [`Fault::Blocked`]; the call instruction stays where it
//! is ([`Vm::step`]) and `resume` comes back `Wait` until the reply is delivered, when the
//! instruction runs again and takes it. While it waits, transactions that come in (another
//! process calling back, even the one it waits for) run on top of the waiting frames, as on
//! Binder's thread waiting in its transaction: two processes calling each other don't
//! deadlock. Nothing else of the looper's runs meanwhile.
//!
//! A proxy is the VM's to make (one per handle, kept while the program has it; when the
//! collector frees it the handle is let go, `Call::Release`, as many times as it came). A
//! node lives while another process has a handle to it (or it is a service): the system
//! says when none has (`Event::Free`).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use ferrite_abi::binder::{self as abi, Call, Event, Outcome};
use ferrite_abi::msg::Answer;

use crate::{Fault, Message, NO_RET, Vm, Work, builtin};

const BINDER: &str = "Ferrite.Binder";
const PROXY: &str = "Ferrite.BinderProxy";

/// `Transact`'s outcome, as the framework reads it.
pub(crate) const SENT: u32 = 0;
pub(crate) const THROWN: u32 = 1;
pub(crate) const DEAD: u32 = 2;
/// a two-way transaction where the VM can't wait (a native's call into the VM)
pub(crate) const CANT_WAIT: u32 = 3;
/// refused by the system (`abi::INVALID`, `TOO_BIG`, ...)
pub(crate) const REFUSED: u32 = 4;

/// A transaction come in, queued on the looper.
pub(crate) struct Incoming {
    txn: u32,
    from: u32,
    local: u32,
    code: i32,
    data: Vec<u8>,
    refs: Vec<u32>,
    oneway: bool,
}

/// A transaction being served: its frames start at `floor`.
struct Serving {
    floor: usize,
    txn: u32,
    from: u32,
    oneway: bool,
    /// what `Binder.Serve` said to answer
    reply: Option<(Vec<u8>, Vec<u32>)>,
}

struct Proxy {
    /// its `BinderProxy` (0: none yet)
    obj: u32,
    /// how many times the handle came
    seen: u32,
    dead: bool,
}

#[derive(Default)]
pub(crate) struct State {
    /// local id → `Binder` object (0: free); roots
    nodes: Vec<u32>,
    /// handle → its proxy (not roots)
    proxies: BTreeMap<u32, Proxy>,
    /// `LinkToDeath`: (handle, the `Action` posted when its process ends); roots
    deaths: Vec<(u32, u32)>,
    /// the two-way transactions it waits for: (the frames' depth at the call, txn), the
    /// innermost last
    blocked: Vec<(usize, u32)>,
    /// replies come for them
    replies: BTreeMap<u32, Outcome>,
    /// the last reply `Transact` took (`TakeReply*`)
    taken: Option<Outcome>,
    serving: Vec<Serving>,
}

impl State {
    /// Whether the looper waits for what may come: its nodes another process holds, a death
    /// link (Android's process that binds or is bound).
    pub(crate) fn keeps_alive(&self) -> bool {
        self.nodes.iter().any(|&n| n != 0) || !self.deaths.is_empty()
    }

    /// What the collector must keep.
    pub(crate) fn roots(&self) -> impl Iterator<Item = u32> + '_ {
        self.nodes.iter().copied().filter(|&o| o != 0).chain(self.deaths.iter().map(|d| d.1))
    }

    /// After a collection: proxies freed let go (`release(handle, times)`).
    pub(crate) fn swept(&mut self, live: impl Fn(u32) -> bool, mut release: impl FnMut(u32, u32)) {
        self.proxies.retain(|&h, p| {
            let keep = p.obj != 0 && live(p.obj);
            if !keep {
                release(h, p.seen);
            }
            keep
        });
    }
}

impl Vm {
    fn binder_call(&self, call: Call) -> Option<Answer> {
        self.system.map(|s| s.binder(self.pid, call))
    }

    /// Something of Binder's for this process (`msg::Event::Binder`).
    pub fn binder_event(&mut self, e: Event) {
        let b = &mut self.binder;
        match e {
            Event::Transaction { txn, from, local, code, data, refs, oneway } => {
                if self.quit {
                    if !oneway {
                        self.binder_call(Call::Reply(txn, Outcome::Dead));
                    }
                    return;
                }
                self.posted += 1;
                self.messages.push(Message {
                    due: self.now,
                    seq: self.posted,
                    frame: false,
                    work: Work::Transaction(alloc::boxed::Box::new(Incoming { txn, from, local, code, data, refs, oneway })),
                });
            }
            Event::Reply(txn, outcome) => {
                if b.blocked.iter().any(|&(_, t)| t == txn) {
                    b.replies.insert(txn, outcome);
                }
            }
            Event::Died(h) => {
                if let Some(p) = b.proxies.get_mut(&h) {
                    p.dead = true;
                }
                let (now, rest): (Vec<_>, Vec<_>) = b.deaths.drain(..).partition(|d| d.0 == h);
                b.deaths = rest;
                for (_, action) in now {
                    let _ = self.post(action, 0);
                }
            }
            Event::Free(id) => {
                if let Some(o) = b.nodes.get_mut(id as usize) {
                    let obj = core::mem::take(o);
                    if let Some(slot) = self.prog.class(BINDER).and_then(|c| self.prog.find_field(c, "node")) {
                        self.heap.set(obj, slot as usize, 0);
                    }
                }
            }
        }
    }

    /// Waiting for a reply that hasn't come, at the frame that waits.
    pub(crate) fn binder_waiting(&self) -> bool {
        self.binder_waiting_at(self.frames.len())
    }

    /// The same for the main thread with `frames` frames (`threads.rs`: while another runs).
    pub(crate) fn binder_waiting_at(&self, frames: usize) -> bool {
        let b = &self.binder;
        b.blocked.last().is_some_and(|&(d, t)| d == frames && !b.replies.contains_key(&t))
    }

    /// Whether a transaction has come in, to be served.
    pub(crate) fn has_incoming(&self) -> bool {
        self.messages.iter().any(|m| matches!(m.work, Work::Transaction(_)))
    }

    /// The transaction to serve while it waits (the first come), if any.
    pub(crate) fn take_incoming(&mut self) -> Option<alloc::boxed::Box<Incoming>> {
        let i = (self.messages.iter().enumerate())
            .filter(|(_, m)| matches!(m.work, Work::Transaction(_)))
            .min_by_key(|(_, m)| m.seq)?
            .0;
        match self.messages.remove(i).work {
            Work::Transaction(t) => Some(t),
            Work::Action(_) | Work::External { .. } | Work::Isolate(..) => None,
        }
    }

    /// Where the frames of the transaction served now start (0: none is).
    pub(crate) fn serving_floor(&self) -> usize {
        self.binder.serving.last().map_or(0, |s| s.floor)
    }

    /// Whether a transaction is served with its frames from `floor`.
    pub(crate) fn serves_at(&self, floor: usize) -> bool {
        self.binder.serving.last().is_some_and(|s| s.floor == floor)
    }

    /// Transaction `t` entered: `Binder.Serve` on its node, its frames from the top. False:
    /// no such node (its caller told).
    pub(crate) fn enter_transaction(&mut self, t: Incoming) -> Result<bool, Fault> {
        let obj = self.binder.nodes.get(t.local as usize).copied().unwrap_or(0);
        let serve = self.prog.class(BINDER).and_then(|c| self.prog.find_method(c, "Serve"));
        let (Some(serve), true) = (serve, obj != 0) else {
            if !t.oneway {
                self.binder_call(Call::Reply(t.txn, Outcome::Thrown(String::from("no such binder"))));
            }
            return Ok(false);
        };
        let mark = self.locals.len();
        let made = (|| {
            let data = self.new_bytes(&t.data)?;
            self.locals.push(data);
            let refs = self.refs_array(&t.refs)?;
            Ok::<_, Fault>((data, refs))
        })();
        self.locals.truncate(mark);
        let (data, refs) = made?;
        let floor = self.frames.len();
        let base = self.frames.last().map_or(0, |f| f.end as usize);
        self.reserve(base, serve)?;
        self.regs[base..base + 4].copy_from_slice(&[obj, t.code as u32, data, refs]);
        self.enter(serve, base, 4, NO_RET);
        self.binder.serving.push(Serving { floor, txn: t.txn, from: t.from, oneway: t.oneway, reply: None });
        Ok(true)
    }

    /// The transaction served now has ended (Err: what it threw): its reply sent.
    pub(crate) fn served(&mut self, thrown: Option<String>) {
        let Some(s) = self.binder.serving.pop() else {
            return;
        };
        if s.oneway {
            return;
        }
        let outcome = match (thrown, s.reply) {
            (Some(t), _) => Outcome::Thrown(t),
            (None, Some((data, refs))) => Outcome::Done(data, refs),
            (None, None) => Outcome::Done(Vec::new(), Vec::new()),
        };
        self.binder_call(Call::Reply(s.txn, outcome));
    }

    /// An `IBinder[]` of `refs` (proxies made as needed; each handle counted as come).
    fn refs_array(&mut self, refs: &[u32]) -> Result<u32, Fault> {
        let a = self.alloc(builtin::ARRAY_REF, refs.len())?;
        self.locals.push(a);
        for (i, &r) in refs.iter().enumerate() {
            let o = self.ref_object(r)?;
            self.heap.set(a, i, o);
        }
        Ok(a)
    }

    /// The object for ref `r`: its own `Binder`, or the handle's `BinderProxy` (counted).
    fn ref_object(&mut self, r: u32) -> Result<u32, Fault> {
        if r & 1 == 0 {
            return Ok(self.binder.nodes.get((r >> 1) as usize).copied().unwrap_or(0));
        }
        let h = r >> 1;
        if let Some(p) = self.binder.proxies.get_mut(&h)
            && p.obj != 0
            && self.heap.is_live(p.obj)
        {
            p.seen += 1;
            return Ok(p.obj);
        }
        let class = self.prog.class(PROXY).ok_or(Fault::BadAccess)?;
        let slot = self.prog.find_field(class, "handle").ok_or(Fault::BadAccess)?;
        let obj = self.new_object(class)?;
        self.heap.set(obj, slot as usize, h);
        let p = self.binder.proxies.entry(h).or_insert(Proxy { obj: 0, seen: 0, dead: false });
        p.obj = obj;
        p.seen += 1;
        Ok(obj)
    }

    /// The ref for object `o`: a `Binder` (a node: given a local id if it has none) or a
    /// `BinderProxy` (its handle).
    fn object_ref(&mut self, o: u32) -> Result<u32, Fault> {
        if o == 0 {
            return Err(Fault::NullReference);
        }
        let class = self.heap.class_of(o).ok_or(Fault::BadAccess)?;
        let binder = self.prog.class(BINDER).ok_or(Fault::BadAccess)?;
        if self.prog.is_instance(class, binder) {
            let slot = self.prog.find_field(binder, "node").ok_or(Fault::BadAccess)? as usize;
            let id = match self.heap.get(o, slot).unwrap_or(0) {
                0 => {
                    let nodes = &mut self.binder.nodes;
                    let id = nodes.iter().position(|&n| n == 0).unwrap_or(nodes.len());
                    if id == nodes.len() {
                        nodes.push(0);
                    }
                    nodes[id] = o;
                    self.heap.set(o, slot, id as u32 + 1);
                    id as u32
                }
                n => n - 1,
            };
            return Ok(abi::local(id));
        }
        let proxy = self.prog.class(PROXY).ok_or(Fault::BadAccess)?;
        if self.prog.is_instance(class, proxy) {
            let slot = self.prog.find_field(proxy, "handle").ok_or(Fault::BadAccess)? as usize;
            return Ok(abi::handle(self.heap.get(o, slot).unwrap_or(0)));
        }
        Err(Fault::InvalidCast)
    }

    /// The refs of `IBinder[]` `a`'s first `n`.
    fn array_refs(&mut self, a: u32, n: u32) -> Result<Vec<u32>, Fault> {
        if n == 0 {
            return Ok(Vec::new());
        }
        if a == 0 {
            return Err(Fault::NullReference);
        }
        if self.heap.class_of(a) != Some(builtin::ARRAY_REF) {
            return Err(Fault::BadAccess);
        }
        let len = self.heap.slots_of(a).ok_or(Fault::BadAccess)?;
        if n as usize > len {
            return Err(Fault::IndexOutOfRange);
        }
        (0..n as usize).map(|i| self.heap.get(a, i).ok_or(Fault::BadAccess).and_then(|o| self.object_ref(o))).collect()
    }

    /// `ServiceManager.AddOf(name, binder)`.
    pub(crate) fn service_add(&mut self, name: &str, binder: u32) -> Result<u32, Fault> {
        let r = self.object_ref(binder)?;
        if r & 1 == 1 {
            return Ok(0);
        }
        Ok(matches!(self.binder_call(Call::AddService(name.into(), r >> 1)), Some(Answer::Bool(true))) as u32)
    }

    /// `ServiceManager.GetOf(name)`: its object, 0: none.
    pub(crate) fn service_get(&mut self, name: &str) -> Result<u32, Fault> {
        match self.binder_call(Call::GetService(name.into())) {
            Some(Answer::OptU32(Some(r))) => self.ref_object(r),
            _ => Ok(0),
        }
    }

    /// `BinderProxy.TransactOf(proxy, code, data, size, refs, n, oneway)`: [`SENT`] (a two-way
    /// one's reply taken), ...; or [`Fault::Blocked`] till its reply comes.
    pub(crate) fn transact(&mut self, args: &[u32]) -> Result<u32, Fault> {
        if let Some(&(d, txn)) = self.binder.blocked.last()
            && d == self.frames.len()
        {
            let Some(outcome) = self.binder.replies.remove(&txn) else {
                return Err(Fault::Blocked);
            };
            self.binder.blocked.pop();
            let status = match &outcome {
                Outcome::Done(..) => SENT,
                Outcome::Thrown(_) => THROWN,
                Outcome::Dead => DEAD,
            };
            self.binder.taken = Some(outcome);
            return Ok(status);
        }
        let (proxy, code, data, size, refs, n, oneway) =
            (args[0], args[1] as i32, args[2], args[3], args[4], args[5], args[6] != 0);
        let target = self.object_ref(proxy)?;
        let mut bytes = self.bytes_of(data)?;
        if size as usize > bytes.len() {
            return Err(Fault::IndexOutOfRange);
        }
        bytes.truncate(size as usize);
        let refs = self.array_refs(refs, n)?;
        // (a thread but the main one can't wait in one: its frames would be under others')
        if !oneway && (!self.can_block || self.threads.cur != 0) {
            return Ok(CANT_WAIT);
        }
        if self.binder.proxies.get(&(target >> 1)).is_some_and(|p| p.dead) {
            return Ok(DEAD);
        }
        let call = Call::Transact { target, code, data: bytes, refs, oneway };
        let txn = match self.binder_call(call) {
            Some(Answer::I64(t)) if t >= 0 => t as u32,
            Some(Answer::I64(t)) if t == i64::from(abi::DEAD) => return Ok(DEAD),
            _ => return Ok(REFUSED),
        };
        if oneway {
            return Ok(SENT);
        }
        self.binder.blocked.push((self.frames.len(), txn));
        Err(Fault::Blocked)
    }

    /// The reply `Transact` took: its bytes (`TakeReplyBytes`).
    pub(crate) fn reply_bytes(&mut self) -> Result<u32, Fault> {
        match &self.binder.taken {
            Some(Outcome::Done(data, _)) => {
                let data = data.clone();
                self.new_bytes(&data)
            }
            _ => self.new_bytes(&[]),
        }
    }

    /// Its refs as objects (`TakeReplyRefs`).
    pub(crate) fn reply_refs(&mut self) -> Result<u32, Fault> {
        let refs = match &self.binder.taken {
            Some(Outcome::Done(_, refs)) => refs.clone(),
            _ => Vec::new(),
        };
        let mark = self.locals.len();
        let a = self.refs_array(&refs);
        self.locals.truncate(mark);
        a
    }

    /// What the service threw (`TakeReplyError`; null: nothing).
    pub(crate) fn reply_error(&mut self) -> Result<u32, Fault> {
        match &self.binder.taken {
            Some(Outcome::Thrown(t)) => {
                let t = t.clone();
                self.new_string(t.as_bytes())
            }
            _ => Ok(0),
        }
    }

    /// `Binder.ReplyOf(data, size, refs, n)`: the transaction served now answers this.
    pub(crate) fn reply_with(&mut self, args: &[u32]) -> Result<u32, Fault> {
        let mut bytes = self.bytes_of(args[0])?;
        if args[1] as usize > bytes.len() {
            return Err(Fault::IndexOutOfRange);
        }
        bytes.truncate(args[1] as usize);
        let refs = self.array_refs(args[2], args[3])?;
        if let Some(s) = self.binder.serving.last_mut() {
            s.reply = Some((bytes, refs));
        }
        Ok(0)
    }

    /// `Binder.CallingPid()`: the process whose transaction is served, else its own.
    pub(crate) fn calling_pid(&self) -> u32 {
        self.binder.serving.last().map_or(self.pid, |s| s.from)
    }

    /// `BinderProxy.AliveOf`.
    pub(crate) fn proxy_alive(&mut self, proxy: u32) -> Result<u32, Fault> {
        let h = self.object_ref(proxy)? >> 1;
        Ok(!self.binder.proxies.get(&h).is_some_and(|p| p.dead) as u32)
    }

    /// `BinderProxy.LinkOf(proxy, action)`: `action` posted when its process ends (false:
    /// it has).
    pub(crate) fn proxy_link(&mut self, proxy: u32, action: u32) -> Result<u32, Fault> {
        let h = self.object_ref(proxy)? >> 1;
        if action == 0 {
            return Err(Fault::NullReference);
        }
        if self.binder.proxies.get(&h).is_some_and(|p| p.dead) {
            return Ok(0);
        }
        self.binder.deaths.push((h, action));
        Ok(1)
    }

    /// `BinderProxy.UnlinkOf(proxy, action)`.
    pub(crate) fn proxy_unlink(&mut self, proxy: u32, action: u32) -> Result<u32, Fault> {
        let h = self.object_ref(proxy)? >> 1;
        let before = self.binder.deaths.len();
        self.binder.deaths.retain(|&d| d != (h, action));
        Ok((self.binder.deaths.len() != before) as u32)
    }
}

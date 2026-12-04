//! Binder (Android's IPC; docs/plan.md, step 11): objects one process serves and others call
//! through handles, synchronously. A process's `Ferrite.Binder` objects are its *nodes* (by a
//! local id the VM gives them); another process reaches one only by a *handle* it was given
//! (a service by name, [`Call::GetService`], or a ref in a transaction or a reply): a
//! capability, never a number it could make up. The [`Registry`] keeps the nodes, every
//! process's handles, the services and the transactions on their way; the kernel and the sim
//! keep one each and deliver what it says ([`Out`]) to the processes' mail
//! ([`crate::msg::Event::Binder`]).
//!
//! A ref in a parcel, as a process writes and reads it: [`local`] (one of its own nodes) or
//! [`handle`]. A node that comes back to its own process comes as `local`, so a process
//! sees its own `Binder` objects again, not proxies of them.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::msg::{Reader, Writer};

/// A transaction's bytes at most (Android's binder buffer).
pub const DATA_MAX: usize = 1 << 20;
/// Refs in a transaction or a reply at most.
pub const REFS_MAX: usize = 256;
/// Handles a process may hold.
pub const HANDLES_MAX: usize = 4096;

/// Not a handle of the caller's, a reply to no transaction of its own, ...
pub const INVALID: i32 = -22;
/// The node's process has ended (Android's `DeadObjectException`).
pub const DEAD: i32 = -32;
/// More bytes or refs than [`DATA_MAX`], [`REFS_MAX`].
pub const TOO_BIG: i32 = -7;
/// [`HANDLES_MAX`] reached.
pub const TOO_MANY: i32 = -24;

/// The ref for a process's own node `id`.
pub const fn local(id: u32) -> u32 {
    id << 1
}

/// The ref for handle `h`.
pub const fn handle(h: u32) -> u32 {
    h << 1 | 1
}

/// What a process asks (`msg::Call::Binder`).
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// its node `id` published as service `name` (Android's `ServiceManager.addService`; the
    /// name its package's: `sys::permit`) → `Answer::Bool`
    AddService(String, u32),
    /// service `name` → `Answer::OptU32`: a ref (its own node: `local`)
    GetService(String),
    /// a transaction to handle `target`: `code`, the parcel's bytes and refs; two-way (the
    /// caller waits for [`Event::Reply`]) or one-way → `Answer::I64`: the transaction's id
    /// (two-way), 0 (one-way), < 0 an error
    Transact { target: u32, code: i32, data: Vec<u8>, refs: Vec<u32>, oneway: bool },
    /// the outcome of transaction `txn`, one this process was given → `Answer::Unit`
    Reply(u32, Outcome),
    /// handle `h` let go: as many times as it was received (`Event`s, `GetService`)
    /// → `Answer::Unit`
    Release(u32, u32),
}

/// How a two-way transaction ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// the reply's bytes and refs
    Done(Vec<u8>, Vec<u32>),
    /// the service threw: the exception's text
    Thrown(String),
    /// its process ended before it answered
    Dead,
}

/// What comes to a process (`msg::Event::Binder`).
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// for its node `local`, from process `from`; its refs this process's
    Transaction { txn: u32, from: u32, local: u32, code: i32, data: Vec<u8>, refs: Vec<u32>, oneway: bool },
    /// its transaction `txn`'s outcome (refs this process's)
    Reply(u32, Outcome),
    /// handle `h`'s node's process has ended (Android's `DeathRecipient`)
    Died(u32),
    /// no other process has its node `local` any more: the VM may let it go
    Free(u32),
}

/// What to deliver: (pid, event), in order.
pub type Out = Vec<(u32, Event)>;

/// A node: (its process, its local id).
type Node = (u32, u32);

struct Held {
    node: Node,
    /// how many times it was given to the process (a release says how many it saw)
    count: u32,
}

/// The nodes, the handles, the services and the two-way transactions on their way.
pub struct Registry {
    /// live nodes: how many handles (and services) are to each
    nodes: BTreeMap<Node, u32>,
    /// every process's handles, by number
    handles: BTreeMap<u32, Vec<Option<Held>>>,
    services: BTreeMap<String, Node>,
    /// txn → (caller, callee)
    txns: BTreeMap<u32, (u32, u32)>,
    next: u32,
}

impl Default for Registry {
    fn default() -> Registry {
        Registry::new()
    }
}

impl Registry {
    pub const fn new() -> Registry {
        Registry { nodes: BTreeMap::new(), handles: BTreeMap::new(), services: BTreeMap::new(), txns: BTreeMap::new(), next: 0 }
    }

    /// The node ref `r` of process `pid`'s names.
    fn node_of(&self, pid: u32, r: u32) -> Result<Node, i32> {
        if r & 1 == 0 {
            return Ok((pid, r >> 1));
        }
        let held = self.handles.get(&pid).and_then(|v| v.get((r >> 1) as usize)).and_then(Option::as_ref);
        let node = held.ok_or(INVALID)?.node;
        match self.nodes.contains_key(&node) {
            true => Ok(node),
            false => Err(DEAD),
        }
    }

    /// Process `pid`'s ref for `node` (a handle made, or counted once more).
    fn give(&mut self, pid: u32, node: Node) -> Result<u32, i32> {
        if node.0 == pid {
            return Ok(local(node.1));
        }
        let hs = self.handles.entry(pid).or_default();
        if let Some(i) = hs.iter().position(|h| h.as_ref().is_some_and(|h| h.node == node)) {
            hs[i].as_mut().expect("found").count += 1;
            return Ok(handle(i as u32));
        }
        let i = match hs.iter().position(Option::is_none) {
            Some(i) => i,
            None if hs.len() < HANDLES_MAX => {
                hs.push(None);
                hs.len() - 1
            }
            None => return Err(TOO_MANY),
        };
        hs[i] = Some(Held { node, count: 1 });
        *self.nodes.entry(node).or_insert(0) += 1;
        Ok(handle(i as u32))
    }

    /// `from`'s refs as `to`'s.
    fn translate(&mut self, from: u32, to: u32, refs: &[u32]) -> Result<Vec<u32>, i32> {
        if refs.len() > REFS_MAX {
            return Err(TOO_BIG);
        }
        let nodes = refs.iter().map(|&r| self.node_of(from, r)).collect::<Result<Vec<_>, _>>()?;
        nodes.into_iter().map(|n| self.give(to, n)).collect()
    }

    /// Process `pid`'s node `id` published as `name`: false if a live process has the name.
    pub fn add_service(&mut self, pid: u32, name: &str, id: u32) -> bool {
        if self.services.contains_key(name) {
            return false;
        }
        *self.nodes.entry((pid, id)).or_insert(0) += 1;
        self.services.insert(String::from(name), (pid, id));
        true
    }

    /// Service `name` as process `pid`'s ref.
    pub fn get_service(&mut self, pid: u32, name: &str) -> Option<u32> {
        let node = *self.services.get(name)?;
        self.give(pid, node).ok()
    }

    /// Process `from`'s transaction to its handle `target`: its id (0: one-way) and what to
    /// deliver.
    pub fn transact(
        &mut self,
        from: u32,
        target: u32,
        code: i32,
        data: Vec<u8>,
        refs: &[u32],
        oneway: bool,
    ) -> Result<(u32, Out), i32> {
        if target & 1 == 0 {
            return Err(INVALID);
        }
        if data.len() > DATA_MAX {
            return Err(TOO_BIG);
        }
        let node = self.node_of(from, target)?;
        let refs = self.translate(from, node.0, refs)?;
        let txn = match oneway {
            true => 0,
            false => {
                self.next = self.next.wrapping_add(1).max(1);
                self.txns.insert(self.next, (from, node.0));
                self.next
            }
        };
        let e = Event::Transaction { txn, from, local: node.1, code, data, refs, oneway };
        Ok((txn, alloc::vec![(node.0, e)]))
    }

    /// Process `from`'s outcome of transaction `txn` (one it was given, else nothing).
    pub fn reply(&mut self, from: u32, txn: u32, outcome: Outcome) -> Out {
        let caller = match self.txns.get(&txn) {
            Some(&(caller, to)) if to == from => caller,
            _ => return Vec::new(),
        };
        self.txns.remove(&txn);
        let outcome = match outcome {
            Outcome::Done(data, _) if data.len() > DATA_MAX => Outcome::Thrown(String::from("reply too big")),
            Outcome::Done(data, refs) => match self.translate(from, caller, &refs) {
                Ok(refs) => Outcome::Done(data, refs),
                Err(_) => Outcome::Thrown(String::from("a ref in the reply isn't the service's")),
            },
            o => o,
        };
        alloc::vec![(caller, Event::Reply(txn, outcome))]
    }

    /// A node with one handle (or service) fewer.
    fn unref(&mut self, node: Node) -> Out {
        let Some(n) = self.nodes.get_mut(&node) else {
            return Vec::new();
        };
        *n -= 1;
        if *n > 0 {
            return Vec::new();
        }
        self.nodes.remove(&node);
        alloc::vec![(node.0, Event::Free(node.1))]
    }

    /// Process `pid` let handle `h` go, having received it `count` times.
    pub fn release(&mut self, pid: u32, h: u32, count: u32) -> Out {
        let Some(slot) = self.handles.get_mut(&pid).and_then(|v| v.get_mut(h as usize)) else {
            return Vec::new();
        };
        let Some(held) = slot.as_mut() else {
            return Vec::new();
        };
        held.count = held.count.saturating_sub(count);
        if held.count > 0 {
            return Vec::new();
        }
        let node = held.node;
        *slot = None;
        self.unref(node)
    }

    /// Transaction `txn` couldn't be delivered (its process is gone): its caller told.
    pub fn undeliverable(&mut self, txn: u32) -> Out {
        match self.txns.remove(&txn) {
            Some((caller, _)) => alloc::vec![(caller, Event::Reply(txn, Outcome::Dead))],
            None => Vec::new(),
        }
    }

    /// Process `pid` has ended: those waiting for it answered `Dead`, its services and
    /// handles gone, those holding its nodes told.
    pub fn ended(&mut self, pid: u32) -> Out {
        let mut out = Out::new();
        let txns: Vec<(u32, (u32, u32))> = self.txns.iter().map(|(&t, &v)| (t, v)).collect();
        for (txn, (caller, to)) in txns {
            if to == pid {
                out.push((caller, Event::Reply(txn, Outcome::Dead)));
            }
            if to == pid || caller == pid {
                self.txns.remove(&txn);
            }
        }
        self.services.retain(|_, n| n.0 != pid);
        for held in self.handles.remove(&pid).unwrap_or_default().into_iter().flatten() {
            out.extend(self.unref(held.node));
        }
        self.nodes.retain(|n, _| n.0 != pid);
        for (&holder, hs) in &self.handles {
            for (i, h) in hs.iter().enumerate() {
                if h.as_ref().is_some_and(|h| h.node.0 == pid) {
                    out.push((holder, Event::Died(i as u32)));
                }
            }
        }
        out.retain(|(p, _)| *p != pid);
        out
    }

    /// Process `pid`'s handles (live and dead), services named for its nodes: for tests.
    pub fn held(&self, pid: u32) -> usize {
        self.handles.get(&pid).map_or(0, |v| v.iter().flatten().count())
    }
}

fn outcome(w: &mut Writer, o: &Outcome) {
    match o {
        Outcome::Done(data, refs) => {
            w.u8(0);
            w.bytes(data);
            w.seq(refs, |w, &r| w.u32(r));
        }
        Outcome::Thrown(t) => (w.u8(1), w.str(t)).1,
        Outcome::Dead => w.u8(2),
    }
}

fn read_outcome(r: &mut Reader<'_>) -> Option<Outcome> {
    Some(match r.u8()? {
        0 => Outcome::Done(r.bytes()?, r.seq(4, Reader::u32)?),
        1 => Outcome::Thrown(r.str()?),
        2 => Outcome::Dead,
        _ => return None,
    })
}

impl Call {
    pub fn write(&self, w: &mut Writer) {
        match self {
            Call::AddService(name, id) => (w.u8(0), w.str(name), w.u32(*id)).2,
            Call::GetService(name) => (w.u8(1), w.str(name)).1,
            Call::Transact { target, code, data, refs, oneway } => {
                w.u8(2);
                w.u32(*target);
                w.u32(*code as u32);
                w.bytes(data);
                w.seq(refs, |w, &r| w.u32(r));
                w.bool(*oneway);
            }
            Call::Reply(txn, o) => (w.u8(3), w.u32(*txn), outcome(w, o)).2,
            Call::Release(h, n) => (w.u8(4), w.u32(*h), w.u32(*n)).2,
        }
    }

    pub fn read(r: &mut Reader<'_>) -> Option<Call> {
        Some(match r.u8()? {
            0 => Call::AddService(r.str()?, r.u32()?),
            1 => Call::GetService(r.str()?),
            2 => Call::Transact {
                target: r.u32()?,
                code: r.u32()? as i32,
                data: r.bytes()?,
                refs: r.seq(4, Reader::u32)?,
                oneway: r.bool()?,
            },
            3 => Call::Reply(r.u32()?, read_outcome(r)?),
            4 => Call::Release(r.u32()?, r.u32()?),
            _ => return None,
        })
    }
}

impl Event {
    pub fn write(&self, w: &mut Writer) {
        match self {
            Event::Transaction { txn, from, local, code, data, refs, oneway } => {
                w.u8(0);
                w.u32(*txn);
                w.u32(*from);
                w.u32(*local);
                w.u32(*code as u32);
                w.bytes(data);
                w.seq(refs, |w, &r| w.u32(r));
                w.bool(*oneway);
            }
            Event::Reply(txn, o) => (w.u8(1), w.u32(*txn), outcome(w, o)).2,
            Event::Died(h) => (w.u8(2), w.u32(*h)).1,
            Event::Free(id) => (w.u8(3), w.u32(*id)).1,
        }
    }

    pub fn read(r: &mut Reader<'_>) -> Option<Event> {
        Some(match r.u8()? {
            0 => Event::Transaction {
                txn: r.u32()?,
                from: r.u32()?,
                local: r.u32()?,
                code: r.u32()? as i32,
                data: r.bytes()?,
                refs: r.seq(4, Reader::u32)?,
                oneway: r.bool()?,
            },
            1 => Event::Reply(r.u32()?, read_outcome(r)?),
            2 => Event::Died(r.u32()?),
            3 => Event::Free(r.u32()?),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const A: u32 = 10;
    const B: u32 = 11;
    const C: u32 = 12;

    #[test]
    fn services_refs_and_replies() {
        let mut r = Registry::default();
        assert!(r.add_service(A, "a.counter", 0));
        assert!(!r.add_service(B, "a.counter", 0), "taken");
        let h = r.get_service(B, "a.counter").unwrap();
        assert_eq!(h, handle(0));
        assert_eq!(r.get_service(A, "a.counter"), Some(local(0)), "its own: local");
        // B gives A a node of its own (a callback) and a ref to A's own node
        let (txn, out) = r.transact(B, h, 7, vec![1, 2], &[local(3), h], false).unwrap();
        assert_ne!(txn, 0);
        let Event::Transaction { from, local: l, refs, .. } = &out[0].1 else { panic!() };
        assert_eq!((out[0].0, *from, *l), (A, B, 0));
        assert_eq!(refs, &vec![handle(0), local(0)], "B's node a handle of A's; A's own: local");
        // only A may answer it, once
        assert!(r.reply(C, txn, Outcome::Dead).is_empty());
        let out = r.reply(A, txn, Outcome::Done(vec![9], vec![refs[0]]));
        assert_eq!(out, vec![(B, Event::Reply(txn, Outcome::Done(vec![9], vec![local(3)])))]);
        assert!(r.reply(A, txn, Outcome::Dead).is_empty());
        // a handle it hasn't: refused
        assert_eq!(r.transact(C, handle(0), 0, vec![], &[], true).unwrap_err(), INVALID);
        assert_eq!(r.transact(B, h, 0, vec![], &[handle(5)], true).unwrap_err(), INVALID);
    }

    #[test]
    fn released_nodes_are_freed() {
        let mut r = Registry::default();
        let s = r.add_service(A, "a.s", 0);
        assert!(s);
        let h = r.get_service(B, "a.s").unwrap();
        let (_, out) = r.transact(B, h, 0, vec![], &[local(1)], true).unwrap();
        let Event::Transaction { refs, .. } = &out[0].1 else { panic!() };
        let cb = refs[0] >> 1;
        // given twice, released once as seen once: kept
        r.transact(B, h, 0, vec![], &[local(1)], true).unwrap();
        assert!(r.release(A, cb, 1).is_empty());
        assert_eq!(r.release(A, cb, 1), vec![(B, Event::Free(1))]);
        assert_eq!(r.held(A), 0);
    }

    #[test]
    fn an_ended_process() {
        let mut r = Registry::default();
        r.add_service(A, "a.s", 0);
        let h = r.get_service(B, "a.s").unwrap();
        let (txn, _) = r.transact(B, h, 0, vec![], &[], false).unwrap();
        let (txn2, out) = r.transact(B, h, 0, vec![], &[local(4)], false).unwrap();
        let Event::Transaction { refs, .. } = &out[0].1 else { panic!() };
        let out = r.ended(A);
        assert!(out.contains(&(B, Event::Reply(txn, Outcome::Dead))));
        assert!(out.contains(&(B, Event::Reply(txn2, Outcome::Dead))));
        assert!(out.contains(&(B, Event::Died(h >> 1))));
        assert!(out.contains(&(B, Event::Free(4))), "A's handle to B's node let go: {out:?}");
        let _ = refs;
        assert_eq!(r.transact(B, h, 0, vec![], &[], true).unwrap_err(), DEAD);
        assert_eq!(r.get_service(C, "a.s"), None);
        assert!(r.add_service(C, "a.s", 0), "the name free again");
        assert_eq!(r.undeliverable(99), vec![]);
    }

    #[test]
    fn codec() {
        let calls = [
            Call::AddService("x".into(), 3),
            Call::GetService("y".into()),
            Call::Transact { target: 5, code: -2, data: vec![1, 2, 3], refs: vec![4, 7], oneway: true },
            Call::Reply(9, Outcome::Done(vec![1], vec![2])),
            Call::Reply(9, Outcome::Thrown("no".into())),
            Call::Release(3, 2),
        ];
        for c in calls {
            let mut w = Writer::default();
            c.write(&mut w);
            let mut rd = Reader(&w.0);
            assert_eq!(Call::read(&mut rd), Some(c));
            assert!(rd.done());
        }
        let events = [
            Event::Transaction { txn: 1, from: 2, local: 3, code: 4, data: vec![5], refs: vec![6], oneway: false },
            Event::Reply(1, Outcome::Dead),
            Event::Died(4),
            Event::Free(5),
        ];
        for e in events {
            let mut w = Writer::default();
            e.write(&mut w);
            let mut rd = Reader(&w.0);
            assert_eq!(Event::read(&mut rd), Some(e));
            assert!(rd.done());
        }
    }
}

//! A base as bytes (ART's boot image): the framework linked, checked, its
//! class hierarchy analysis and inlining done, written once (when it is
//! installed, or the first time a firmware meets it) and read back at boot
//! instead of being made again.
//!
//! The image is the VM's own output, kept on the host's storage: it is
//! trusted as the firmware is (its code isn't checked again, `link.rs`'s
//! checks ran when it was made). What it guards against is a torn or stale
//! file: a checksum over it all, the key of the module it was made of, and
//! the host's stamp (the firmware's version: the VM that made it). Natives
//! are resolved again by name, so no host's ids are kept.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, flags};
use ferrite_format::module::Handler;
use ferrite_format::{Kind, MethodDef, TypeRef};

use crate::link::{Base, Class, Method, Native, Natives, Package, Program};

const MAGIC: [u8; 8] = *b"FRBASE\0\0";
/// The layout below; a change to it, or to what the VM makes of a base
/// (inlining, analysis) that a stamp wouldn't show, takes a new one.
const VERSION: u32 = 1;

struct W(Vec<u8>);

struct R<'a> {
    b: &'a [u8],
    at: usize,
}

impl R<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
}

/// What goes into an image and comes out the same.
trait Enc: Sized {
    fn put(&self, w: &mut W);
    fn get(r: &mut R) -> Option<Self>;

    fn put_all(xs: &[Self], w: &mut W) {
        for x in xs {
            x.put(w);
        }
    }

    fn get_all(r: &mut R, n: usize) -> Option<Vec<Self>> {
        // (no more than the bytes left could hold: a bad count fails, it
        // doesn't allocate)
        let mut v = Vec::with_capacity(n.min(r.b.len() - r.at));
        for _ in 0..n {
            v.push(Self::get(r)?);
        }
        Some(v)
    }
}

macro_rules! int {
    ($($t:ty),*) => {$(
        impl Enc for $t {
            fn put(&self, w: &mut W) {
                w.0.extend_from_slice(&self.to_le_bytes());
            }
            fn get(r: &mut R) -> Option<Self> {
                Some(<$t>::from_le_bytes(r.take(size_of::<$t>())?.try_into().ok()?))
            }
        }
    )*};
}
int!(u16, u32, u64);

impl Enc for u8 {
    fn put(&self, w: &mut W) {
        w.0.push(*self);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some(r.take(1)?[0])
    }
    fn put_all(xs: &[u8], w: &mut W) {
        w.0.extend_from_slice(xs);
    }
    fn get_all(r: &mut R, n: usize) -> Option<Vec<u8>> {
        r.take(n).map(<[u8]>::to_vec)
    }
}

impl Enc for bool {
    fn put(&self, w: &mut W) {
        (*self as u8).put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        match u8::get(r)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

impl<T: Enc> Enc for Vec<T> {
    fn put(&self, w: &mut W) {
        (self.len() as u32).put(w);
        T::put_all(self, w);
    }
    fn get(r: &mut R) -> Option<Self> {
        let n = u32::get(r)? as usize;
        T::get_all(r, n)
    }
}

impl Enc for String {
    fn put(&self, w: &mut W) {
        self.as_bytes().to_vec().put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        String::from_utf8(Vec::get(r)?).ok()
    }
}

impl Enc for Arc<[u8]> {
    fn put(&self, w: &mut W) {
        self.to_vec().put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some(Arc::from(Vec::<u8>::get(r)?))
    }
}

impl<T: Enc> Enc for Option<T> {
    fn put(&self, w: &mut W) {
        self.is_some().put(w);
        if let Some(x) = self {
            x.put(w);
        }
    }
    fn get(r: &mut R) -> Option<Self> {
        Some(if bool::get(r)? { Some(T::get(r)?) } else { None })
    }
}

impl<A: Enc, B: Enc> Enc for (A, B) {
    fn put(&self, w: &mut W) {
        self.0.put(w);
        self.1.put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some((A::get(r)?, B::get(r)?))
    }
}

impl<A: Enc, B: Enc, C: Enc> Enc for (A, B, C) {
    fn put(&self, w: &mut W) {
        self.0.put(w);
        self.1.put(w);
        self.2.put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some((A::get(r)?, B::get(r)?, C::get(r)?))
    }
}

impl<K: Enc + Ord + Clone, V: Enc + Clone> Enc for BTreeMap<K, V> {
    fn put(&self, w: &mut W) {
        let v: Vec<(K, V)> = self.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        v.put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some(Vec::<(K, V)>::get(r)?.into_iter().collect())
    }
}

impl Enc for TypeRef {
    fn put(&self, w: &mut W) {
        (self.kind as u8).put(w);
        self.class.put(w);
        self.dims.put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        Some(TypeRef {
            kind: Kind::from_u8(u8::get(r)?)?,
            class: u32::get(r)?,
            dims: u8::get(r)?,
        })
    }
}

impl Enc for Handler {
    fn put(&self, w: &mut W) {
        (self.start, self.end, self.target).put(w);
        (self.class, self.reg).put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        let (start, end, target) = Enc::get(r)?;
        let (class, reg) = Enc::get(r)?;
        Some(Handler {
            start,
            end,
            target,
            class,
            reg,
        })
    }
}

impl Enc for Method {
    fn put(&self, w: &mut W) {
        let d = &self.def;
        // (`info`: dropped by the loader)
        (d.class, d.name, d.flags).put(w);
        (d.ret, d.params.clone(), d.regs).put(w);
        (d.ref_regs.clone(), d.code.clone(), d.handlers.clone()).put(w);
        (self.name.clone(), self.vslot, self.origins.clone()).put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        let (class, name, flags) = Enc::get(r)?;
        let (ret, params, regs) = Enc::get(r)?;
        let (ref_regs, code, handlers) = Enc::get(r)?;
        let (mname, vslot, origins) = Enc::get(r)?;
        Some(Method {
            def: MethodDef {
                class,
                name,
                flags,
                ret,
                params,
                info: Vec::new(),
                regs,
                ref_regs,
                code,
                handlers,
            },
            name: mname,
            // resolved again (`read`)
            native: Native::default(),
            vslot,
            origins,
        })
    }
}

impl Enc for Class {
    fn put(&self, w: &mut W) {
        (self.name.clone(), self.super_class, self.slots).put(w);
        (self.ref_slots.clone(), self.fields.clone(), self.methods.clone()).put(w);
        (self.flags, self.package, self.interfaces.clone()).put(w);
        (self.vtable.clone(), self.itable.clone()).put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        let (name, super_class, slots) = Enc::get(r)?;
        let (ref_slots, fields, methods) = Enc::get(r)?;
        let (flags, package, interfaces) = Enc::get(r)?;
        let (vtable, itable) = Enc::get(r)?;
        Some(Class {
            name,
            super_class,
            slots,
            ref_slots,
            fields,
            methods,
            flags,
            package,
            interfaces,
            vtable,
            itable,
        })
    }
}

impl Enc for Package {
    fn put(&self, w: &mut W) {
        (self.id.clone(), self.version, self.label.clone()).put(w);
        (self.permissions, self.resources.clone()).put(w);
    }
    fn get(r: &mut R) -> Option<Self> {
        let (id, version, label) = Enc::get(r)?;
        let (permissions, resources) = Enc::get(r)?;
        Some(Package {
            id,
            version,
            label,
            permissions,
            resources,
        })
    }
}

/// FNV-1a, 64 bits.
pub(crate) fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl Base {
    /// The base as an image (`read` takes it back): made of the module
    /// whose key is `key` (`Bases::key`), by the VM `stamp` names.
    pub fn write(&self, key: u64, stamp: &str) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.0.extend_from_slice(&MAGIC);
        (VERSION, key, String::from(stamp)).put(&mut w);
        self.methods.to_vec().put(&mut w);
        self.classes.to_vec().put(&mut w);
        self.literals.to_vec().put(&mut w);
        (self.names.clone(), self.packages.clone()).put(&mut w);
        (self.sites.clone(), self.uses.clone(), self.inlined.clone()).put(&mut w);
        self.pristine.put(&mut w);
        let sum = fnv(&w.0);
        sum.put(&mut w);
        w.0
    }

    /// The base an image holds, if it is whole and was made of module
    /// `key` by the VM `stamp` names (else None: make it again). Its
    /// natives are resolved by `natives`.
    pub fn read(image: &[u8], key: u64, stamp: &str, natives: &mut impl Natives) -> Option<Arc<Base>> {
        let (body, sum) = image.split_at_checked(image.len().checked_sub(8)?)?;
        if fnv(body).to_le_bytes() != *sum {
            return None;
        }
        let mut r = R { b: body, at: 0 };
        if r.take(8)? != MAGIC || <(u32, u64, String)>::get(&mut r)? != (VERSION, key, String::from(stamp)) {
            return None;
        }
        let methods = Vec::<Method>::get(&mut r)?;
        let classes = Vec::<Class>::get(&mut r)?;
        let literals = Vec::<Vec<u8>>::get(&mut r)?;
        let (names, packages) = Enc::get(&mut r)?;
        let (sites, uses, inlined) = Enc::get(&mut r)?;
        let mut pristine: BTreeMap<u32, Method> = Enc::get(&mut r)?;
        if r.at != body.len() || methods.len() > NONE as usize {
            return None;
        }
        // the natives: by the classes' and methods' names, as `check_method`
        let mut p = Program::new();
        for c in classes {
            p.classes.push(c);
        }
        for m in methods {
            p.methods.push(m);
        }
        for i in 0..p.methods.len() {
            let m = &p.methods[i];
            if m.is(flags::NATIVE) {
                p.classes.get(m.class as usize)?;
                let n = p.resolve_native(i as u32, natives).ok()?;
                p.methods.own_mut()[i].native = n;
            }
        }
        for (&i, m) in pristine.iter_mut() {
            m.native = p.methods.get(i as usize)?.native;
        }
        Some(Arc::new(Base {
            methods: p.methods.into_base(),
            classes: p.classes.into_base(),
            literals: Arc::from(literals),
            names,
            packages,
            sites,
            uses,
            inlined,
            pristine,
        }))
    }
}

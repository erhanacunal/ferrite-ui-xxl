//! A frame as words, from a process to the display (docs/plan.md, "Processes isolated by the
//! MMU", step 4): what an [`Encoder`] makes of a frame ([`List`] with its nodes) and a
//! [`Decoder`] makes of those words again, on the other side of the boundary. Nothing in it
//! points into the process: a list's words and its images' ids are copied.
//!
//! Each side remembers what the other has, so a frame carries only what changed: a node whose
//! list is the one sent before (the same `Arc` in the process) says so (`KEEP`) and the decoder
//! gives it the list it made then (the same `Arc` on its side: the players' caches, the layers'
//! pictures, are kept by it); an image is sent once, with its pixels, and then named by its id
//! until the process no longer draws it (its id dropped).
//!
//! The words are the process's: the decoder trusts none of them. Every count is checked against
//! the words there are, an image's pixels against its size, and a list that draws a SURFACE (the
//! compositor's: another window's pixels) is refused.
//!
//! | part | words |
//! |---|---|
//! | header | [`MAGIC`] |
//! | images dropped | n, n ids |
//! | images added | n, each: id, width, height, its pixels (width x height) |
//! | the frame's list | LIST |
//! | its nodes | n, each: id, x, y, width, height, flags (1: clip, 2: layer), the matrix (6 f32), alpha, then 0 (its list as sent before) or 1 and a LIST |
//!
//! LIST: n, n words of ops ([`List::words`]), k, k image ids (IMAGE's index into them).

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use crate::{Image, List, Matrix, Node, Op};

/// A frame's first word: "FRM1".
pub const MAGIC: u32 = u32::from_le_bytes(*b"FRM1");

/// The most pixels of images a decoder keeps for a process (64 MiB of ARGB).
pub const PIXELS_MAX: usize = 16 << 20;

/// The most times a frame's nodes may be played (a node in two places counts twice; one that
/// draws itself, as deep as nodes go): the player's work is bounded by it.
pub const NODE_PLAYS: usize = 16 * 1024;

/// The most pixels of boxes of the nodes that are layers: past it, in their ids' order, a node
/// is drawn as any other.
pub const LAYER_PIXELS: usize = 8 << 20;

/// Why a frame's words were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// not a frame's words, or they end too soon, or go on after it
    Malformed,
    /// an image's id it doesn't have, or one added twice
    Image,
    /// `KEEP` for a node it has no list of
    Node,
    /// its nodes would be played more than [`NODE_PLAYS`] times
    TooDeep,
    /// a list draws a SURFACE
    Surface,
    /// its images would be more than [`PIXELS_MAX`]
    TooMuch,
}

/// The process's side: what the decoder has of it.
#[derive(Default)]
pub struct Encoder {
    /// the images sent, by where they are (the `Weak` keeps that place theirs): their id
    images: BTreeMap<usize, (u32, Weak<Image>)>,
    last_image: u32,
    /// the last frame's nodes: their lists as sent
    nodes: BTreeMap<u32, Weak<List>>,
}

impl Encoder {
    /// `frame`'s words.
    pub fn encode(&mut self, frame: &List) -> Vec<u32> {
        let mut out = alloc::vec![MAGIC];
        // what no list draws any more (the process has let it go)
        let dead: Vec<usize> = (self.images.iter())
            .filter(|(_, (_, w))| w.strong_count() == 0)
            .map(|(&k, _)| k)
            .collect();
        out.push(dead.len() as u32);
        for k in dead {
            out.push(self.images.remove(&k).unwrap().0);
        }
        let mut adds = Vec::new();
        let mut added = 0u32;
        let mut body = Vec::new();
        self.list(frame, &mut body, &mut adds, &mut added);
        body.push(frame.nodes().len() as u32);
        let mut sent = BTreeMap::new();
        for (&id, n) in frame.nodes() {
            let m = n.matrix.0;
            body.extend_from_slice(&[
                id,
                n.x as u32,
                n.y as u32,
                n.width as u32,
                n.height as u32,
                n.clip as u32 | (n.layer as u32) << 1,
            ]);
            body.extend(m.iter().map(|v| v.to_bits()));
            body.push(u32::from(n.alpha));
            if self
                .nodes
                .get(&id)
                .is_some_and(|w| w.as_ptr() == Arc::as_ptr(&n.list))
            {
                body.push(0);
            } else {
                body.push(1);
                self.list(&n.list, &mut body, &mut adds, &mut added);
            }
            sent.insert(id, Arc::downgrade(&n.list));
        }
        self.nodes = sent;
        out.push(added);
        out.extend_from_slice(&adds);
        out.extend_from_slice(&body);
        out
    }

    fn list(&mut self, l: &List, body: &mut Vec<u32>, adds: &mut Vec<u32>, added: &mut u32) {
        body.push(l.words().len() as u32);
        body.extend_from_slice(l.words());
        body.push(l.images().len() as u32);
        for img in l.images() {
            let key = Arc::as_ptr(img) as usize;
            let id = match self.images.get(&key) {
                Some(&(id, _)) => id,
                None => {
                    self.last_image += 1;
                    let id = self.last_image;
                    self.images.insert(key, (id, Arc::downgrade(img)));
                    adds.extend_from_slice(&[id, img.width(), img.height()]);
                    adds.extend_from_slice(img.pixels());
                    *added += 1;
                    id
                }
            };
            body.push(id);
        }
    }
}

/// The display's side, one a process: the lists and images it has of it.
#[derive(Default)]
pub struct Decoder {
    images: BTreeMap<u32, Arc<Image>>,
    pixels: usize,
    /// the last frame's nodes' lists
    nodes: BTreeMap<u32, Arc<List>>,
}

struct Words<'a>(&'a [u32]);

impl Words<'_> {
    fn next(&mut self) -> Result<u32, Error> {
        let (&w, rest) = self.0.split_first().ok_or(Error::Malformed)?;
        self.0 = rest;
        Ok(w)
    }
    fn take(&mut self, n: usize) -> Result<&[u32], Error> {
        if n > self.0.len() {
            return Err(Error::Malformed);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn count(&mut self) -> Result<usize, Error> {
        let n = self.next()? as usize;
        if n > self.0.len() {
            return Err(Error::Malformed);
        }
        Ok(n)
    }
}

impl Decoder {
    /// The frame `words` are (its nodes' lists, its images: those it has kept where the words
    /// say so). An error leaves it as the words had it so far: the process is to be stopped.
    pub fn decode(&mut self, words: &[u32]) -> Result<List, Error> {
        let mut w = Words(words);
        if w.next()? != MAGIC {
            return Err(Error::Malformed);
        }
        for _ in 0..w.count()? {
            let id = w.next()?;
            let img = self.images.remove(&id).ok_or(Error::Image)?;
            self.pixels -= img.pixels().len();
        }
        for _ in 0..w.count()? {
            let (id, width, height) = (w.next()?, w.next()?, w.next()?);
            let n = (width as usize)
                .checked_mul(height as usize)
                .ok_or(Error::Malformed)?;
            if n > w.0.len() {
                return Err(Error::Malformed);
            }
            if n == 0 || self.images.contains_key(&id) {
                return Err(Error::Image);
            }
            if self.pixels + n > PIXELS_MAX {
                return Err(Error::TooMuch);
            }
            let px = w.take(n)?.to_vec();
            self.pixels += n;
            self.images
                .insert(id, Arc::new(Image::new(width, height, px)));
        }
        let mut frame = self.list(&mut w)?;
        let mut nodes = BTreeMap::new();
        let mut lists = BTreeMap::new();
        // (14 words a node at least)
        let n = w.next()? as usize;
        if n > w.0.len() / 14 {
            return Err(Error::Malformed);
        }
        for _ in 0..n {
            let id = w.next()?;
            let [x, y, width, height, flags] =
                [w.next()?, w.next()?, w.next()?, w.next()?, w.next()?];
            let mut m = [0f32; 6];
            for v in &mut m {
                *v = f32::from_bits(w.next()?);
            }
            let alpha = w.next()?.min(255) as u8;
            let list = match w.next()? {
                0 => self.nodes.get(&id).cloned().ok_or(Error::Node)?,
                1 => Arc::new(self.list(&mut w)?),
                _ => return Err(Error::Malformed),
            };
            let node = Node {
                list: list.clone(),
                x: x as i32,
                y: y as i32,
                width: width as i32,
                height: height as i32,
                clip: flags & 1 != 0,
                // (a matrix that isn't finite: none, as a CONCAT that isn't is dropped)
                matrix: if m.iter().all(|v| v.is_finite()) {
                    Matrix(m)
                } else {
                    Matrix::IDENTITY
                },
                alpha,
                layer: flags & 2 != 0,
            };
            if nodes.insert(id, node).is_some() {
                return Err(Error::Malformed);
            }
            lists.insert(id, list);
        }
        if !w.0.is_empty() {
            return Err(Error::Malformed);
        }
        let mut memo = BTreeMap::new();
        if plays(&frame, &nodes, 0, &mut memo) > NODE_PLAYS {
            return Err(Error::TooDeep);
        }
        let mut area = 0usize;
        for n in nodes.values_mut().filter(|n| n.layer) {
            area = area.saturating_add(n.width.max(0) as usize * n.height.max(0) as usize);
            n.layer = area <= LAYER_PIXELS;
        }
        self.nodes = lists;
        frame.set_nodes(nodes);
        Ok(frame)
    }

    fn list(&self, w: &mut Words<'_>) -> Result<List, Error> {
        let n = w.count()?;
        let words = w.take(n)?.to_vec();
        let k = w.count()?;
        let mut images = Vec::with_capacity(k);
        for _ in 0..k {
            images.push(self.images.get(&w.next()?).ok_or(Error::Image)?.clone());
        }
        let list = List::of(words, images);
        if list.ops().any(|o| matches!(o, Op::Surface { .. })) {
            return Err(Error::Surface);
        }
        Ok(list)
    }

    /// The images it keeps, their pixels in all.
    pub fn pixels(&self) -> usize {
        self.pixels
    }
}

/// How many times the nodes `list` draws are played (at `depth`, as the player goes: none past
/// [`crate::NODE_DEPTH`]), more than [`NODE_PLAYS`] as soon as it is that; `memo` by (node,
/// depth).
fn plays(
    list: &List,
    nodes: &BTreeMap<u32, Node>,
    depth: usize,
    memo: &mut BTreeMap<(u32, usize), usize>,
) -> usize {
    if depth >= crate::NODE_DEPTH {
        return 0;
    }
    let mut n = 0usize;
    for op in list.ops() {
        if let Op::Node(id) = op
            && let Some(node) = nodes.get(&id)
        {
            let under = match memo.get(&(id, depth)) {
                Some(&u) => u,
                None => {
                    let u = plays(&node.list, nodes, depth + 1, memo);
                    memo.insert((id, depth), u);
                    u
                }
            };
            n = n.saturating_add(1 + under);
            if n > NODE_PLAYS {
                break;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Paint, Scratch, Surface};

    fn play(l: &List) -> Vec<u32> {
        let mut px = alloc::vec![0u32; 64 * 48];
        let mut s = Surface::new(&mut px, 64, 48, 64).unwrap();
        l.play_with(&mut s, &mut Scratch::default());
        px
    }

    fn image(c: u32) -> Arc<Image> {
        Arc::new(Image::new(2, 2, alloc::vec![c; 4]))
    }

    fn frame(a: &Arc<List>, b: &Arc<List>, bx: i32) -> List {
        let mut f = List::new();
        f.clear(0xff00_0000);
        f.node(1);
        let mut nodes = BTreeMap::new();
        nodes.insert(1, Node::new(a.clone(), 0, 0, 64, 48, true));
        let mut n2 = Node::new(b.clone(), bx, 4, 20, 20, false);
        n2.alpha = 200;
        n2.layer = true;
        n2.matrix = Matrix::scale(1.5, 1.0);
        nodes.insert(2, n2);
        f.set_nodes(nodes);
        f
    }

    #[test]
    fn frames_go_across_with_only_what_changed() {
        let img = image(0xff11_8844);
        let mut a = List::new();
        a.fill_rect(1, 1, 30, 20, 0xff20_4080);
        a.image(&img, 2, 2, 10, 10);
        a.node(2);
        let a = Arc::new(a);
        let mut b = List::new();
        b.set_paint(&Paint::from_words(0x80ff_0000, 0, 0.0).unwrap());
        b.oval(0.0, 0.0, 20.0, 20.0);
        b.image(&img, 0, 0, 4, 4);
        let b = Arc::new(b);
        let (mut enc, mut dec) = (Encoder::default(), Decoder::default());

        let f1 = frame(&a, &b, 10);
        let w1 = enc.encode(&f1);
        let d1 = dec.decode(&w1).unwrap();
        assert_eq!(play(&d1), play(&f1));
        assert_eq!(dec.pixels(), 4);
        // the image once, though two lists draw it
        assert_eq!(w1[2], 1);

        // b moved: no list sent again, the decoder's the same Arcs
        let f2 = frame(&a, &b, 14);
        let w2 = enc.encode(&f2);
        assert!(w2.len() < w1.len() - a.words().len() - b.words().len());
        let d2 = dec.decode(&w2).unwrap();
        assert_eq!(play(&d2), play(&f2));
        assert!(Arc::ptr_eq(&d1.nodes()[&1].list, &d2.nodes()[&1].list));
        assert!(Arc::ptr_eq(&d1.nodes()[&2].list, &d2.nodes()[&2].list));

        // a new list for node 1 without the image; b's still draws it
        let mut a2 = List::new();
        a2.fill_rect(0, 0, 5, 5, 0xffff_ffff);
        a2.node(2);
        let a2 = Arc::new(a2);
        let f3 = frame(&a2, &b, 14);
        let d3 = dec.decode(&enc.encode(&f3)).unwrap();
        assert_eq!(play(&d3), play(&f3));
        assert!(!Arc::ptr_eq(&d2.nodes()[&1].list, &d3.nodes()[&1].list));
        assert_eq!(dec.pixels(), 4);

        // nothing draws it any more: dropped on the other side too
        drop((f1, f2, f3, a, b, d1, d2, d3));
        let mut c = List::new();
        c.fill_rect(0, 0, 1, 1, 0xff00_ff00);
        let c = Arc::new(c);
        drop(img);
        let f4 = frame(&a2, &c, 0);
        let d4 = dec.decode(&enc.encode(&f4)).unwrap();
        assert_eq!(play(&d4), play(&f4));
        assert_eq!(dec.pixels(), 0);
    }

    #[test]
    fn hostile_words_refused() {
        let mut dec = Decoder::default();
        assert_eq!(dec.decode(&[]).err(), Some(Error::Malformed));
        assert_eq!(dec.decode(&[0]).err(), Some(Error::Malformed));
        // drops an image it hasn't
        assert_eq!(dec.decode(&[MAGIC, 1, 9]).err(), Some(Error::Image));
        // an image larger than its words
        assert_eq!(
            dec.decode(&[MAGIC, 0, 1, 1, 0xFFFF, 0xFFFF, 7]).err(),
            Some(Error::Malformed)
        );
        // counts larger than the words
        assert_eq!(
            dec.decode(&[MAGIC, 0, 0, u32::MAX]).err(),
            Some(Error::Malformed)
        );
        assert_eq!(
            dec.decode(&[MAGIC, 0, 0, 0, 0, u32::MAX]).err(),
            Some(Error::Malformed)
        );
        // an image id it hasn't, in a list
        assert_eq!(
            dec.decode(&[MAGIC, 0, 0, 0, 1, 5, 0]).err(),
            Some(Error::Image)
        );
        // KEEP for a node it never had
        let mut node = alloc::vec![MAGIC, 0, 0, 0, 0, 1, 3, 0, 0, 1, 1, 0];
        node.extend([1f32, 0.0, 0.0, 1.0, 0.0, 0.0].map(f32::to_bits));
        node.extend([255, 0]);
        assert_eq!(dec.decode(&node).err(), Some(Error::Node));
        // a SURFACE
        let mut l = List::new();
        l.surface(1, 0, 0, 10, 10);
        let mut f = List::new();
        f.clear(0);
        let mut nodes = BTreeMap::new();
        nodes.insert(1, Node::new(Arc::new(l), 0, 0, 10, 10, false));
        f.set_nodes(nodes);
        let w = Encoder::default().encode(&f);
        assert_eq!(Decoder::default().decode(&w).err(), Some(Error::Surface));
        // a node that draws itself twice: 2^64 plays
        let mut l = List::new();
        l.node(1);
        l.node(1);
        let mut f = List::new();
        f.node(1);
        let mut nodes = BTreeMap::new();
        nodes.insert(1, Node::new(Arc::new(l), 0, 0, 10, 10, false));
        f.set_nodes(nodes);
        let w = Encoder::default().encode(&f);
        assert_eq!(Decoder::default().decode(&w).err(), Some(Error::TooDeep));
        // layers past their area: drawn as nodes
        let mut f = List::new();
        let mut nodes = BTreeMap::new();
        for id in 1..=4 {
            f.node(id);
            let mut n = Node::new(Arc::new(List::new()), 0, 0, 2048, 1024, false);
            n.layer = true;
            nodes.insert(id, n);
        }
        f.set_nodes(nodes);
        let d = Decoder::default()
            .decode(&Encoder::default().encode(&f))
            .unwrap();
        let layers: Vec<bool> = d.nodes().values().map(|n| n.layer).collect();
        assert_eq!(layers, [true, true, true, true]);
        let mut nodes = f.nodes().clone();
        let mut n = Node::new(Arc::new(List::new()), 0, 0, 1, 1, false);
        n.layer = true;
        nodes.insert(5, n);
        f.set_nodes(nodes);
        let d = Decoder::default()
            .decode(&Encoder::default().encode(&f))
            .unwrap();
        assert!(!d.nodes()[&5].layer);
        // a word too many
        let mut w = Encoder::default().encode(&List::new());
        assert!(Decoder::default().decode(&w).is_ok());
        w.push(0);
        assert_eq!(Decoder::default().decode(&w).err(), Some(Error::Malformed));
        // every cut of a real frame refused, never a panic
        let img = image(0xff00_0000);
        let mut a = List::new();
        a.image(&img, 0, 0, 2, 2);
        a.node(2);
        let w = Encoder::default().encode(&frame(&Arc::new(a), &Arc::new(List::new()), 0));
        for n in 0..w.len() {
            assert!(Decoder::default().decode(&w[..n]).is_err());
        }
    }
}

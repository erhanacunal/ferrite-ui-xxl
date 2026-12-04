//! A list is a process's words (docs/plan.md, "Processes isolated by the MMU": "a list is hostile
//! input now"): random ones, sane and extreme, played by every path a player takes (the software
//! player, a GPU's layers and CLIP_PATHs to play, their pictures) must neither panic, nor run
//! long, nor allocate without bound. Deterministic: the same seeds every run; `FUZZ_ROUNDS`
//! for more.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrite_gfx::wire::{Decoder, Encoder};
use ferrite_gfx::{Draw, Image, List, Matrix, Node, Of, Scratch, Surface, op, verb};

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, of: u64) -> bool {
        self.below(of) == 0
    }
    /// A coordinate: mostly on a small screen, sometimes anything at all.
    fn f(&mut self) -> f32 {
        match self.below(12) {
            0 => [
                f32::MAX,
                -f32::MAX,
                1e30,
                -1e30,
                1e9,
                -1e9,
                1e-30,
                0.0,
                f32::NAN,
                f32::INFINITY,
                65536.0,
            ][self.below(11) as usize],
            1 => f32::from_bits(self.next() as u32),
            _ => self.below(200) as f32 - 50.0 + self.below(100) as f32 / 100.0,
        }
    }
    fn i(&mut self) -> i32 {
        match self.below(10) {
            0 => [i32::MAX, i32::MIN, i32::MAX / 2, -1, 0, 1 << 20, 46341][self.below(7) as usize],
            1 => self.next() as i32,
            _ => self.below(160) as i32 - 30,
        }
    }
    fn color(&mut self) -> u32 {
        match self.below(4) {
            0 => 0xff00_0000 | self.next() as u32,
            1 => 0,
            _ => self.next() as u32,
        }
    }
    fn n(&mut self) -> u32 {
        match self.below(10) {
            0 => [u32::MAX, u32::MAX / 2, 1 << 30, 0xFFFF_FFF0][self.below(4) as usize],
            _ => self.below(12) as u32,
        }
    }
}

fn fw(v: f32) -> u32 {
    v.to_bits()
}

/// The verbs and points of a path, sometimes broken.
fn path(r: &mut Rng, out: &mut Vec<u32>) {
    let mut w = Vec::new();
    for _ in 0..r.below(24) {
        let v = r.below(6) as u32;
        w.push(v);
        for _ in 0..verb::floats(v).unwrap_or(r.below(3) as usize) {
            w.push(fw(r.f()));
        }
    }
    out.push(r.below(2) as u32);
    out.push(if r.chance(20) { r.n() } else { w.len() as u32 });
    out.extend(w);
}

/// A list's words: ops with operands, now and then a word at random.
fn words(r: &mut Rng, images: usize, nodes: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for _ in 0..r.below(40) {
        if r.chance(30) {
            out.push(r.next() as u32);
            continue;
        }
        // (no SURFACE: the decoder refuses a process's)
        let o = 1 + r.below(18) as u32;
        out.push(o);
        match o {
            op::CLEAR => out.push(r.color()),
            op::FILL_RECT => out.extend([
                r.i() as u32,
                r.i() as u32,
                r.i() as u32,
                r.i() as u32,
                r.color(),
            ]),
            op::TEXT => {
                let px = if r.chance(4) {
                    r.i()
                } else {
                    4 + r.below(60) as i32
                };
                let text: String = (0..r.below(20))
                    .map(|_| char::from_u32(0x20 + r.below(0x3000) as u32).unwrap_or('x'))
                    .collect();
                let b = text.as_bytes();
                out.extend([r.i() as u32, r.i() as u32, px as u32, r.color()]);
                out.push(if r.chance(20) { r.n() } else { b.len() as u32 });
                for c in b.chunks(4) {
                    let mut x = [0u8; 4];
                    x[..c.len()].copy_from_slice(c);
                    out.push(u32::from_le_bytes(x));
                }
            }
            op::IMAGE => out.extend([
                r.below(images as u64 + 2) as u32,
                r.i() as u32,
                r.i() as u32,
                r.i() as u32,
                r.i() as u32,
            ]),
            op::SAVE | op::RESTORE => {}
            op::CLIP_RECT | op::RECT | op::OVAL | op::LINE => {
                out.extend([fw(r.f()), fw(r.f()), fw(r.f()), fw(r.f())])
            }
            op::CONCAT => {
                for _ in 0..6 {
                    let v = if r.chance(3) {
                        r.f()
                    } else {
                        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0][r.below(6) as usize]
                            + r.below(3) as f32 * 0.5
                    };
                    out.push(fw(v));
                }
            }
            op::PAINT => out.extend([
                r.color(),
                r.below(64) as u32,
                fw(if r.chance(3) {
                    r.f()
                } else {
                    r.below(8) as f32
                }),
            ]),
            op::SHADER => {
                let n = if r.chance(10) {
                    r.n()
                } else {
                    r.below(6) as u32
                };
                out.push(n);
                if n > 0 {
                    out.extend([fw(r.f()), fw(r.f()), fw(r.f()), fw(r.f())]);
                    for _ in 0..n.min(8) {
                        out.extend([r.color(), fw(r.below(100) as f32 / 99.0)]);
                    }
                }
            }
            op::ROUND_RECT => out.extend([
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
            ]),
            op::ARC => out.extend([
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                fw(r.f()),
                r.below(2) as u32,
            ]),
            op::PATH | op::CLIP_PATH => path(r, &mut out),
            op::CONCAT..=op::NODE if o == op::NODE => out.push(if r.chance(10) {
                r.n()
            } else {
                1 + r.below(u64::from(nodes) + 1) as u32
            }),
            _ => {}
        }
    }
    out
}

fn frame(r: &mut Rng) -> List {
    let images: Vec<Arc<Image>> = (0..r.below(3))
        .map(|_| {
            let (w, h) = (1 + r.below(9) as u32, 1 + r.below(9) as u32);
            Arc::new(Image::new(w, h, (0..w * h).map(|_| r.color()).collect()))
        })
        .collect();
    let n = r.below(6) as u32;
    let mut nodes = BTreeMap::new();
    for id in 1..=n {
        // (a node's list may name any node: itself, its parent)
        let list = Arc::new(List::of(words(r, images.len(), n), images.clone()));
        let side = |r: &mut Rng| {
            if r.chance(6) {
                r.i()
            } else {
                r.below(120) as i32
            }
        };
        let mut node = Node::new(list, r.i(), r.i(), side(r), side(r), r.chance(2));
        node.alpha = r.below(256) as u8;
        node.layer = r.chance(2);
        if r.chance(3) {
            node.matrix = Matrix([r.f(), r.f(), r.f(), r.f(), r.f(), r.f()]);
        }
        nodes.insert(id, node);
    }
    let mut root = words(r, images.len(), n);
    for id in 1..=n {
        if r.chance(2) {
            root.extend([op::NODE, id]);
        }
    }
    let mut f = List::of(root, images);
    f.set_nodes(nodes);
    f
}

/// Every way a player plays `f`.
fn play_all(f: &List) {
    let (w, h) = (96, 64);
    let mut px = vec![0u32; w * h];
    let mut s = Surface::new(&mut px, w, h, w).unwrap();
    let mut sc = Scratch::default();
    f.play_with(&mut s, &mut sc);
    // again: what it kept from the first
    f.play_with(&mut s, &mut sc);
    // a GPU's way: the layers and clips it plays itself, each into a picture of its own
    let mut gpu = Scratch::default();
    let mut draws = 0usize;
    let mut count = |_: Draw<'_>| draws += 1;
    for l in f.layers_to_play(
        Of::Frame {
            width: w,
            height: h,
        },
        &mut gpu,
    ) {
        let mut own = Scratch::default();
        for c in f.clips_to_play(Of::Layer(&l), &mut own) {
            f.render_clip(&c, &mut Scratch::default(), &mut count);
        }
        f.render_layer(&l, &mut own, &mut count);
        f.set_layer(
            &l,
            &mut gpu,
            Arc::new(Image::elsewhere(
                l.width.max(1) as u32,
                l.height.max(1) as u32,
            )),
        );
    }
    for c in f.clips_to_play(
        Of::Frame {
            width: w,
            height: h,
        },
        &mut gpu,
    ) {
        f.render_clip(&c, &mut Scratch::default(), &mut count);
        f.set_clip(
            &c,
            &mut gpu,
            Arc::new(Image::elsewhere(
                (c.rect.x1 - c.rect.x0).max(1) as u32,
                (c.rect.y1 - c.rect.y0).max(1) as u32,
            )),
        );
    }
    f.render(w, h, &mut gpu, &mut count);
}

#[test]
fn random_lists_play_safely() {
    let rounds: u64 = std::env::var("FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    // (the font loaded first: not a frame's time)
    let mut warm = List::new();
    warm.text(0, 20, 20, 0xff00_0000, "warm");
    play_all(&warm);
    let mut slowest = (Duration::ZERO, 0);
    let only: Option<u64> = std::env::var("FUZZ_SEED").ok().and_then(|v| v.parse().ok());
    for seed in 1..=rounds {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let made = frame(&mut r);
        // as the board takes it: through the words
        let Ok(f) = Decoder::default().decode(&Encoder::default().encode(&made)) else {
            continue;
        };
        if std::env::var_os("FUZZ_TRACE").is_some() {
            eprintln!("seed {seed}");
            if only.is_some() {
                eprintln!("frame {:?}", f.ops().collect::<Vec<_>>());
                for (id, n) in f.nodes() {
                    eprintln!(
                        "node {id}: {},{} {}x{} clip {} layer {} alpha {} {:?}",
                        n.x, n.y, n.width, n.height, n.clip, n.layer, n.alpha, n.matrix
                    );
                    eprintln!("  {:?}", n.list.ops().collect::<Vec<_>>());
                }
            }
        }
        let t = Instant::now();
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| play_all(&f)));
        let took = t.elapsed();
        assert!(ok.is_ok(), "seed {seed} panicked");
        if took > slowest.0 {
            slowest = (took, seed);
        }
    }
    println!("slowest: seed {} in {:?}", slowest.1, slowest.0);
    // (debug build: a frame of this size plays in well under that)
    assert!(
        slowest.0 < Duration::from_secs(5),
        "seed {} took {:?}",
        slowest.1,
        slowest.0
    );
}

#[test]
fn broken_frames_are_refused_or_play_safely() {
    let rounds: u64 = std::env::var("FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    for seed in 1..=rounds {
        let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let mut words = Encoder::default().encode(&frame(&mut r));
        for _ in 0..1 + r.below(4) {
            let i = r.below(words.len() as u64) as usize;
            words[i] = match r.below(3) {
                0 => words[i] ^ 1 << r.below(32),
                1 => r.n(),
                _ => r.next() as u32,
            };
        }
        let cut = if r.chance(4) {
            r.below(words.len() as u64) as usize
        } else {
            words.len()
        };
        let ok = std::panic::catch_unwind(|| {
            if let Ok(f) = Decoder::default().decode(&words[..cut]) {
                play_all(&f);
            }
        });
        assert!(ok.is_ok(), "seed {seed} panicked");
    }
}

#[test]
#[ignore]
fn bisect_seed() {
    let seed: u64 = std::env::var("FUZZ_SEED").unwrap().parse().unwrap();
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let f = Decoder::default()
        .decode(&Encoder::default().encode(&frame(&mut r)))
        .unwrap();
    let mut warm = List::new();
    warm.text(0, 20, 20, 0xff00_0000, "warm");
    play_all(&warm);
    // growing prefixes of the root's ops, or of node FUZZ_NODE's (with the rest)
    let node: Option<u32> = std::env::var("FUZZ_NODE").ok().and_then(|v| v.parse().ok());
    let of = node.map_or(f.clone(), |id| (*f.nodes()[&id].list).clone());
    let ops: Vec<_> = of.ops().collect();
    let mut at = 0;
    let words = of.words().to_vec();
    for o in &ops {
        // find the op's words: re-encode by walking with a list cut
        let mut n = at + 1;
        while n <= words.len() {
            let l = List::of(words[at..n].to_vec(), of.images().to_vec());
            if l.ops().count() == 1 {
                break;
            }
            n += 1;
        }
        let one = match node {
            None => {
                let mut one = List::of(words[..n].to_vec(), f.images().to_vec());
                one.set_nodes(f.nodes().clone());
                one
            }
            Some(id) => {
                let mut nodes = f.nodes().clone();
                nodes.get_mut(&id).unwrap().list =
                    Arc::new(List::of(words[..n].to_vec(), of.images().to_vec()));
                let mut one = f.clone();
                one.set_nodes(nodes);
                one
            }
        };
        let t = Instant::now();
        let (mut px, mut sc) = (vec![0u32; 96 * 64], Scratch::default());
        one.play_with(&mut Surface::new(&mut px, 96, 64, 96).unwrap(), &mut sc);
        eprintln!(
            "{:?} work {} {:?}",
            t.elapsed(),
            sc.work(),
            format!("{o:?}").chars().take(120).collect::<String>()
        );
        at = n;
    }
}

//! What the GPU composes ([`Split::composed`](crate::Split)) as a gfx list
//! (docs/plan.md, "Composition"): the background, then each layer as a
//! node of one SURFACE op, its window's picture by its pid, under the
//! layer's place, scale and alpha. A player draws it with the windows'
//! pictures (the board's GPU player, `set_pictures`; gfx's software
//! player, `List::play_over`), so the board and the host compose alike.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use ferrite_gfx::{List, Matrix, Node};

use crate::Layer;

/// `layers` (from the bottom) over `background` (opaque RGB) on a
/// `width` x `height` screen. It starts at the topmost layer that covers
/// the screen, opaque: nothing under it shows.
pub fn compose(layers: &[Layer], background: u32, width: i32, height: i32) -> List {
    let covers = |l: &Layer| {
        let (w, h) = l.shown_size();
        l.alpha == 255 && l.x <= 0 && l.y <= 0 && l.x + w >= width && l.y + h >= height
    };
    let from = layers.iter().rposition(covers);
    let mut list = List::default();
    if from.is_none() {
        list.clear(background | 0xff00_0000);
    }
    let mut nodes = BTreeMap::new();
    for (k, l) in layers[from.unwrap_or(0)..].iter().enumerate() {
        let mut own = List::default();
        own.surface(l.pid, 0, 0, l.width, l.height);
        // (only its first rows: the status bar's strip, its panel's part)
        let cut = l.rows < l.height;
        let mut node = Node::new(Arc::new(own), 0, 0, l.width, l.rows, cut);
        node.matrix = Matrix([l.scale, 0.0, l.x as f32, 0.0, l.scale, l.y as f32]);
        node.alpha = l.alpha;
        let id = k as u32 + 1;
        nodes.insert(id, node);
        list.node(id);
    }
    list.set_nodes(nodes);
    list
}

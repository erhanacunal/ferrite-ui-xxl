use super::*;

const W: i32 = 1280;
const H: i32 = 800;
const BAR: i32 = 32;
const APP: u16 = window::APP;
const STATUS: u16 = window::STATUS_BAR;

fn wm() -> Manager {
    Manager::new(W, H, BAR)
}

/// (pid, x, alpha) of each layer, from the bottom.
fn places(s: &Scene) -> Vec<(u32, i32, u8)> {
    s.layers.iter().map(|l| (l.pid, l.x, l.alpha)).collect()
}

/// A scene with nothing running.
fn settle(m: &mut Manager, now: u64) -> Scene {
    m.scene(now);
    // its last frame, where it ends
    m.scene(now + DURATION_US);
    let s = m.scene(now + DURATION_US);
    assert!(!s.animating && m.transition().is_none());
    s
}

#[test]
fn curve() {
    assert_eq!(fast_out_slow_in(0.0), 0.0);
    assert_eq!(fast_out_slow_in(1.0), 1.0);
    let half = fast_out_slow_in(0.5);
    // fast out: well past half way at half the time
    assert!((0.75..0.85).contains(&half), "{half}");
    let mut last = 0.0;
    for i in 0..=100 {
        let v = fast_out_slow_in(i as f32 / 100.0);
        assert!(v >= last - 0.002, "{i}: {v} < {last}");
        last = v;
    }
}

#[test]
fn first_app_slides_in_over_the_background() {
    let mut m = wm();
    m.sync(&[(1, APP)]);
    assert_eq!(m.focus(), Some(1));
    let s = m.scene(1000);
    assert!(s.animating);
    assert_eq!(places(&s), [(1, W, 255)]);
    let s = m.scene(1000 + DURATION_US / 2);
    let x = s.layers[0].x;
    assert!(0 < x && x < W / 2, "{x}");
    let s = m.scene(1000 + DURATION_US);
    assert!(!s.animating);
    assert_eq!(places(&s), [(1, 0, 255)]);
    assert!(m.transition().is_none());
}

#[test]
fn a_new_app_covers_the_one_in_front() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    assert_eq!(places(&m.scene(0)), [(1, 0, 255), (2, 0, 255)]);
    m.open = Anim::Slide;
    m.sync(&[(1, APP), (2, STATUS), (3, APP)]);
    assert_eq!(m.focus(), Some(3));
    let s = m.scene(10);
    // the old one under, the new one off to the right, the bar over both
    assert_eq!(places(&s), [(1, 0, 255), (3, W, 255), (2, 0, 255)]);
    assert!(s.layers.iter().all(|l| l.input));
    let s = settle(&mut m, 20);
    assert_eq!(places(&s), [(3, 0, 255), (2, 0, 255)]);
}

#[test]
fn the_app_in_front_ends_and_slides_away() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(1, APP)]);
    assert_eq!(m.focus(), Some(1));
    let s = m.scene(0);
    assert_eq!(places(&s), [(1, 0, 255), (2, 0, 255)]);
    // the one going takes no touches
    assert!(!s.layers[1].input);
    let x = m.scene(DURATION_US / 2).layers[1].x;
    assert!(W / 2 < x && x < W, "{x}");
    assert_eq!(places(&m.scene(DURATION_US)), [(1, 0, 255), (2, W, 255)]);
    assert_eq!(places(&m.scene(DURATION_US + 1)), [(1, 0, 255)]);
}

#[test]
fn an_app_behind_ends_unseen() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(2, APP)]);
    assert!(m.transition().is_none());
    assert_eq!(places(&m.scene(0)), [(2, 0, 255)]);
}

#[test]
fn raise_fades_in() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP), (3, APP)]);
    assert!(!m.raise(9, Anim::Fade));
    assert!(m.raise(3, Anim::Fade));
    assert!(m.transition().is_none(), "already in front");
    assert!(m.raise(1, Anim::Fade));
    assert_eq!(m.apps(), [2, 3, 1]);
    assert_eq!(m.focus(), Some(1));
    assert_eq!(places(&m.scene(0)), [(3, 0, 255), (1, 0, 0)]);
    let a = m.scene(DURATION_US / 2).layers[1].alpha;
    assert!(128 < a && a < 255, "{a}");
    assert_eq!(places(&m.scene(DURATION_US)), [(3, 0, 255), (1, 0, 255)]);
    assert_eq!(places(&m.scene(DURATION_US)), [(1, 0, 255)]);
    // at once
    assert!(m.raise(2, Anim::None));
    assert_eq!(places(&m.scene(0)), [(2, 0, 255)]);
}

#[test]
fn a_transition_interrupted_starts_from_the_new_state() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    m.scene(DURATION_US / 3);
    // another app before the slide ends: it comes over the one in front
    m.raise(2, Anim::Fade);
    let s = m.scene(DURATION_US / 2);
    assert_eq!(places(&s), [(1, 0, 255), (2, 0, 0)]);
}

#[test]
fn the_app_under_a_transition_ends() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP), (3, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    // 3 was under it: 2 is now
    m.sync(&[(1, APP), (2, APP)]);
    assert_eq!(m.transition().unwrap().under, Some(2));
    assert_eq!(places(&m.scene(1)), [(2, 0, 255), (1, W, 255)]);
}

#[test]
fn the_coming_app_ends_during_its_transition() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP)]);
    m.open = Anim::Slide;
    m.sync(&[(1, APP), (2, APP)]);
    m.scene(0);
    m.sync(&[(1, APP)]);
    let t = m.transition().unwrap();
    assert!(!t.enter && t.pid == 2 && t.under == Some(1));
}

#[test]
fn planes() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    let at = |pid, x, alpha| Some(Plane { pid, x, y: 0, alpha });
    // at rest: the app on window 0, the bar on 1
    assert_eq!(
        m.scene(0).planes(W, H),
        [at(1, 0, 255), at(2, 0, 255), None, None, None]
    );
    m.sync(&[(1, APP), (2, STATUS), (3, APP)]);
    m.raise(3, Anim::Slide);
    m.raise(1, Anim::Slide);
    m.scene(0);
    // half way: the one under on window 0, the moving one on 1, the bar on 2
    let x = m.scene(DURATION_US / 2).layers[1].x;
    assert_eq!(
        m.scene(DURATION_US / 2).planes(W, H),
        [at(3, 0, 255), at(1, x, 255), at(2, 0, 255), None, None]
    );
    // off the screen: no window
    let mut m = wm();
    m.sync(&[(1, APP)]);
    assert_eq!(m.scene(0).planes(W, H), [None; PLANES]);
    // the first app fading in over the background: not window 0
    let mut m = wm();
    m.open = Anim::Fade;
    m.sync(&[(1, APP)]);
    m.scene(0);
    assert_eq!(
        m.scene(DURATION_US / 2).planes(W, H)[..2],
        [None, at(1, 0, m.scene(DURATION_US / 2).layers[0].alpha)]
    );
}

#[test]
fn too_many_layers_keep_the_top_ones() {
    let layer = |pid, alpha| Layer {
        pid,
        kind: APP,
        x: 0,
        y: 0,
        width: W,
        height: H,
        alpha,
        input: true,
    };
    let s = Scene {
        layers: (1..=7).map(|p| layer(p, 128)).collect(),
        animating: false,
    };
    let pids: Vec<_> = s.planes(W, H).iter().map(|p| p.map(|p| p.pid)).collect();
    assert_eq!(pids, [None, Some(4), Some(5), Some(6), Some(7)]);
}

#[test]
fn insets_and_sizes() {
    let mut m = wm();
    assert_eq!(m.inset_top(), 0);
    m.sync(&[(5, STATUS)]);
    assert_eq!(m.inset_top(), BAR);
    assert_eq!(m.size(STATUS), (W, BAR));
    assert_eq!(m.size(APP), (W, H));
    // the bar is no app: no focus
    assert_eq!(m.focus(), None);
    m.sync(&[]);
    assert_eq!(m.inset_top(), 0);
}

#[test]
fn touches_by_window() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    m.scene(0);
    // over the bar's lines: the bar's
    assert_eq!(m.touch(-2, 100, 10, 0), Some((2, 100, 10)));
    // moved down into the app: still the bar's, until it lifts
    assert_eq!(m.touch(-3, 100, 400, 0), Some((2, 100, 400)));
    assert_eq!(m.touch(-4, 100, 400, 0), Some((2, 100, 400)));
    assert_eq!(m.touch(-3, 100, 400, 0), None);
    // under the bar: the app's; another finger the bar's meanwhile
    assert_eq!(m.touch(-2, 50, 300, 0), Some((1, 50, 300)));
    assert_eq!(m.touch(-2, 60, 5, 1), Some((2, 60, 5)));
    assert_eq!(m.touch(-4, 50, 20, 0), Some((1, 50, 20)));
}

#[test]
fn touches_follow_a_moving_window() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    let x = m.scene(DURATION_US / 2).layers[1].x;
    // left of the one sliding in: the one under; on it: its own point
    assert_eq!(m.touch(-2, x - 1, 100, 0), Some((2, x - 1, 100)));
    assert_eq!(m.touch(-2, x + 5, 100, 1), Some((1, 5, 100)));
    m.scene(DURATION_US);
    assert_eq!(m.touch(-3, x + 5, 100, 1), Some((1, x + 5, 100)));
    // the one under left the screen: its place as it was
    m.scene(DURATION_US + 1);
    assert_eq!(m.touch(-4, 7, 100, 0), Some((2, 7, 100)));
}

#[test]
fn a_going_app_takes_no_touches() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(1, APP)]);
    m.scene(0);
    assert_eq!(m.touch(-2, 10, 10, 0), Some((1, 10, 10)));
}

#[test]
fn anim_names() {
    assert_eq!(Anim::by_name("fade"), Some(Anim::Fade));
    assert_eq!(Anim::by_name("slide"), Some(Anim::Slide));
    assert_eq!(Anim::by_name("none"), Some(Anim::None));
    assert_eq!(Anim::by_name("spin"), None);
}

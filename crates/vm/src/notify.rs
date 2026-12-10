//! The notifications a system keeps (`Ferrite.Notifications`, Android's NotificationManagerService):
//! the board's (`bsp/common/process.rs`) and the sim's. Newest first; one per (app, id), a post
//! with the same replacing it (and putting it first again).

use alloc::string::String;
use alloc::vec::Vec;

use ferrite_abi::msg::{NOTIFICATION_TEXT_MAX, NOTIFICATION_TITLE_MAX, Notification};

/// The most an app has at once (Android's 50 per package): past it a post is refused.
pub const PER_APP: usize = 24;
/// The most kept in all: past it the oldest goes.
pub const MOST: usize = 64;

/// `text` cut to at most `max` bytes where a character starts.
pub fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    String::from(&text[..end])
}

#[derive(Default)]
pub struct Notifications {
    list: Vec<Notification>,
}

impl Notifications {
    pub const fn new() -> Notifications {
        Notifications { list: Vec::new() }
    }

    /// `n` shown (its title and text cut to their most): whether it was (an app with
    /// [`PER_APP`] already gets no new one).
    pub fn post(&mut self, mut n: Notification) -> bool {
        n.title = cut(&n.title, NOTIFICATION_TITLE_MAX);
        n.text = cut(&n.text, NOTIFICATION_TEXT_MAX);
        let same = self.list.iter().position(|o| o.app == n.app && o.id == n.id);
        match same {
            Some(i) => {
                self.list.remove(i);
            }
            None if self.list.iter().filter(|o| o.app == n.app).count() >= PER_APP => return false,
            None => {}
        }
        self.list.insert(0, n);
        self.list.truncate(MOST);
        true
    }

    /// App `app`'s notification `id` (None: all of its) gone: whether there was any.
    pub fn cancel(&mut self, app: &str, id: Option<i32>) -> bool {
        let before = self.list.len();
        self.list.retain(|o| !(o.app == app && id.is_none_or(|i| o.id == i)));
        self.list.len() != before
    }

    /// App `app`'s notification `id`, taken away.
    pub fn take(&mut self, app: &str, id: i32) -> Option<Notification> {
        let i = self.list.iter().position(|o| o.app == app && o.id == id)?;
        Some(self.list.remove(i))
    }

    /// All of them, newest first.
    pub fn list(&self) -> Vec<Notification> {
        self.list.clone()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn n(app: &str, id: i32, title: &str) -> Notification {
        Notification {
            app: app.into(),
            id,
            title: title.into(),
            ..Notification::default()
        }
    }

    #[test]
    fn posts_replace_cancel_and_take() {
        let mut ns = Notifications::new();
        assert!(ns.post(n("a", 1, "one")));
        assert!(ns.post(n("b", 1, "b's")));
        assert!(ns.post(n("a", 2, "two")));
        let titles = |ns: &Notifications| ns.list().iter().map(|n| n.title.clone()).collect::<Vec<_>>();
        assert_eq!(titles(&ns), ["two", "b's", "one"]);
        // the same id again: replaced, first
        assert!(ns.post(n("a", 1, "one again")));
        assert_eq!(titles(&ns), ["one again", "two", "b's"]);
        assert_eq!(ns.take("a", 2).map(|n| n.title), Some("two".into()));
        assert_eq!(ns.take("a", 2), None);
        assert!(!ns.cancel("c", None));
        assert!(ns.cancel("a", None));
        assert_eq!(titles(&ns), ["b's"]);
        assert!(ns.cancel("b", Some(1)));
        assert!(ns.is_empty());
    }

    #[test]
    fn limits() {
        let mut ns = Notifications::new();
        for i in 0..PER_APP as i32 {
            assert!(ns.post(n("a", i, "")));
        }
        assert!(!ns.post(n("a", -1, "")), "past an app's most");
        assert!(ns.post(n("a", 0, "")), "a replacement is fine");
        for k in 0..MOST {
            ns.post(n(&format!("app{}", k % 10), k as i32, ""));
        }
        assert_eq!(ns.len(), MOST);
        // cut where a character starts
        let long = "ğ".repeat(NOTIFICATION_TITLE_MAX);
        assert!(ns.post(n("z", 0, &long)));
        let t = &ns.list()[0].title;
        assert!(t.len() <= NOTIFICATION_TITLE_MAX && t.len() >= NOTIFICATION_TITLE_MAX - 1);
    }
}

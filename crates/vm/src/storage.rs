//! `Ferrite.Storage`'s paths (Android's shared storage, `/sdcard`): what a path names and who
//! may reach it. The tree an app sees:
//!
//! - `/`: the shared volume (the board's USERDATA `xxl/shared/`), with the permission
//!   `storage`; beside its own folders, `Android`:
//! - `/Android/data/`: one folder an app, `<id>`, each the app's own files (`Ferrite.Files`,
//!   the board's `xxl/data/<id>/`, Android's `Android/data/<package>`): an app's own without a
//!   permission, every app's with `all_files` (a file manager; Android's
//!   MANAGE_EXTERNAL_STORAGE).
//!
//! `/`, `/Android` and `/Android/data` are no volume's: [`place`] tells them apart, the VM
//! lists them itself. The rest is a volume ([`Place::In`]: `""` the shared one, else an app's
//! id) and a path in it (`a/b`; `""` the volume itself), which is what a host's `Files` gets
//! (`entries`, `read_in`, ...), every part checked ([`part_ok`]) by the VM and again by
//! `sys::permit`.

use alloc::string::String;
use alloc::vec::Vec;

use ferrite_format::permissions::{ALL_FILES, STORAGE};

/// The top folder of the shared volume that holds the apps' (Android's).
pub const ANDROID: &str = "Android";
/// Its folder of the apps' own files.
pub const DATA: &str = "data";
/// The longest path `Ferrite.Storage` takes, in bytes.
pub const PATH_MAX: usize = 1024;
/// The longest part of a path (a name), in bytes: ext4's.
pub const NAME_MAX: usize = 255;

/// What a path names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// `/`: the shared volume's top, `Android` in it
    Root,
    /// `/Android`: `data` in it
    Android,
    /// `/Android/data`: the apps' folders
    Apps,
    /// a volume (`""`: the shared one; else an app's id) and a path in it (`""`: its top)
    In(String, String),
}

/// Whether `name` may be a part of a path: 1 to [`NAME_MAX`] bytes, not `.` or `..`, no `/`,
/// `\` or control character.
pub fn part_ok(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Whether `rel` is a path in a volume: `""`, or parts that [`part_ok`] joined by `/`.
pub fn rel_ok(rel: &str) -> bool {
    rel.len() <= PATH_MAX && (rel.is_empty() || rel.split('/').all(part_ok))
}

/// Whether `id` may name an app's volume: a package id (lower-case segments of `a-z 0-9 _`
/// joined by dots, each starting with a letter).
pub fn volume_ok(id: &str) -> bool {
    id.is_empty()
        || id.len() <= 128
            && id.split('.').all(|s| {
                s.starts_with(|c: char| c.is_ascii_lowercase())
                    && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            })
}

/// What `path` names: `/` and parts that [`part_ok`] (empty parts, a `/` at the end, are
/// nothing), at most [`PATH_MAX`] bytes; under `/Android` only `data` and the apps' ids. None:
/// no such path (a name that differs from `Android` only by case at the top included, so no
/// file system that ignores case meets it).
pub fn place(path: &str) -> Option<Place> {
    if path.len() > PATH_MAX || !path.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if !parts.iter().all(|p| part_ok(p)) {
        return None;
    }
    let join = |p: &[&str]| p.join("/");
    Some(match parts.as_slice() {
        [] => Place::Root,
        [a, rest @ ..] if a.eq_ignore_ascii_case(ANDROID) => match rest {
            _ if *a != ANDROID => return None,
            [] => Place::Android,
            [d] if *d == DATA => Place::Apps,
            [d, id, more @ ..] if *d == DATA && volume_ok(id) && !id.is_empty() => {
                Place::In(String::from(*id), join(more))
            }
            _ => return None,
        },
        all => Place::In(String::new(), join(all)),
    })
}

/// Whether app `app` with `permissions` may reach volume `volume` (`""`: the shared one): the
/// shared one with `storage`, its own always, another app's with `all_files`.
pub fn may(volume: &str, app: &str, permissions: u32) -> bool {
    let has = |p: u32| permissions & p == p;
    if volume.is_empty() { has(STORAGE) } else { volume == app || has(ALL_FILES) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(v: &str, r: &str) -> Option<Place> {
        Some(Place::In(String::from(v), String::from(r)))
    }

    #[test]
    fn paths() {
        assert_eq!(place("/"), Some(Place::Root));
        assert_eq!(place("//"), Some(Place::Root));
        assert_eq!(place("/Download"), at("", "Download"));
        assert_eq!(place("/Download/a b.txt/"), at("", "Download/a b.txt"));
        assert_eq!(place("/Android"), Some(Place::Android));
        assert_eq!(place("/Android/data/"), Some(Place::Apps));
        assert_eq!(place("/Android/data/com.a"), at("com.a", ""));
        assert_eq!(place("/Android/data/com.a/x/y.db"), at("com.a", "x/y.db"));
        assert_eq!(place("/Müzik/şarkı.wav"), at("", "Müzik/şarkı.wav"));
        for bad in [
            "",
            "Download",
            "/a/../b",
            "/./a",
            "/a\\b",
            "/a\nb",
            "/android",
            "/ANDROID/data",
            "/Android/obb",
            "/Android/data/Com.A",
            "/Android/data/../x",
        ] {
            assert_eq!(place(bad), None, "{bad:?}");
        }
        let long = alloc::format!("/{}", "a".repeat(256));
        assert_eq!(place(&long), None);
        let deep = "/a".repeat(PATH_MAX / 2 + 1);
        assert_eq!(place(&deep), None);
        assert!(rel_ok("") && rel_ok("a/b") && !rel_ok("a//b") && !rel_ok("/a") && !rel_ok(".."));
        assert!(volume_ok("") && volume_ok("com.a_1") && !volume_ok("com..a") && !volume_ok("@shared"));
    }

    #[test]
    fn who_may() {
        assert!(!may("", "com.a", 0) && may("", "com.a", STORAGE));
        assert!(may("com.a", "com.a", 0));
        assert!(!may("com.b", "com.a", STORAGE) && may("com.b", "com.a", ALL_FILES));
    }
}

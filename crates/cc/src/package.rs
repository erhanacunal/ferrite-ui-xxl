//! Packages on disk: a directory with `package.toml` and `.fr` files,
//! compiled against the libraries it requires (`fr`, the firmware's
//! build script), its files under `res/` (images and the like: the
//! module's resources, by their path there), and its native libraries
//! (`lib/*.so`, and its `native/` Rust crate built: the module's
//! libraries, docs/plan.md "Native libraries").

use std::path::{Path, PathBuf};

use ferrite_format::Module;

use crate::manifest::{self, Manifest};
use crate::{Options, Source, compile};

/// The framework's package id.
pub const FRAMEWORK: &str = "ferrite.framework";

/// Ids of the packages a module requires.
pub fn requires_ids(m: &Module) -> Vec<String> {
    m.requires
        .iter()
        .map(|r| m.str(r.name).to_string())
        .collect()
}

/// Where required libraries come from.
pub struct Libraries<'a> {
    pub framework: Module,
    /// where `<id>.frx` files are looked for
    pub dirs: &'a [PathBuf],
}

impl Libraries<'_> {
    /// Library `id`: the framework, or `<id>.frx` in a `-L` directory.
    pub fn find(&self, id: &str) -> Result<Module, String> {
        if id == FRAMEWORK {
            return Ok(self.framework.clone());
        }
        for d in self.dirs {
            let p = d.join(format!("{id}.frx"));
            if p.is_file() {
                let b = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                let m = Module::read(&b).map_err(|e| format!("{}: {e:?}", p.display()))?;
                if m.str(m.name) != id {
                    return Err(format!("{}: holds `{}`", p.display(), m.str(m.name)));
                }
                return Ok(m);
            }
        }
        Err(format!(
            "library `{id}` not found (`-L DIR` with `{id}.frx`)"
        ))
    }

    /// `ids` and everything they require, dependencies first.
    pub fn closure(&self, ids: &[String]) -> Result<Vec<Module>, String> {
        fn visit(
            libs: &Libraries,
            id: &str,
            path: &mut Vec<String>,
            out: &mut Vec<Module>,
        ) -> Result<(), String> {
            if out.iter().any(|m| m.str(m.name) == id) {
                return Ok(());
            }
            if path.iter().any(|p| p == id) {
                return Err(format!(
                    "libraries require each other: {} -> {id}",
                    path.join(" -> ")
                ));
            }
            let m = libs.find(id)?;
            path.push(id.to_string());
            for r in requires_ids(&m) {
                visit(libs, &r, path, out)?;
            }
            path.pop();
            out.push(m);
            Ok(())
        }
        let mut out = vec![];
        for id in ids {
            visit(self, id, &mut vec![], &mut out)?;
        }
        Ok(out)
    }
}

/// Compile the package in `dir` (its `package.toml` and `.fr` files)
/// against its required libraries: the framework always (`libs`; `None`
/// builds the framework itself), the others as the manifest says.
pub fn build_package(dir: &Path, libs: Option<&Libraries>) -> Result<(Module, Manifest), String> {
    let mpath = dir.join("package.toml");
    let text = std::fs::read_to_string(&mpath).map_err(|e| format!("{}: {e}", mpath.display()))?;
    let man = manifest::parse(0, &text).map_err(|d| d.render(&[&mpath.display().to_string()]))?;
    let mut files = vec![];
    collect_sources(dir, &mut files)?;
    files.sort();
    if files.is_empty() {
        return Err(format!("{}: no `.fr` files", dir.display()));
    }
    let deps = match libs {
        None => vec![],
        Some(libs) => {
            let mut ids: Vec<String> = man.requires.iter().map(|(n, _)| n.clone()).collect();
            if !ids.iter().any(|i| i == FRAMEWORK) {
                ids.insert(0, FRAMEWORK.to_string());
            }
            libs.closure(&ids)?
        }
    };
    let opts = Options {
        label: man.label.as_deref(),
        permissions: man.permissions,
        window: man.window,
        requires: &man.requires,
        ..Options::new(&man.id, man.version, !man.library)
    };
    let mut m = compile_files(&files, &deps, &opts)?;
    let res = dir.join("res");
    if res.is_dir() {
        collect_resources(&res, "", &mut m.resources)?;
        m.resources.sort_by(|a, b| a.name.cmp(&b.name));
    }
    m.libraries = native_libraries(dir)?;
    Ok((m, man))
}

/// Refuses modules with native libraries on a host that can't run them (ARM code, in user
/// mode: the board's runtime alone).
pub fn no_natives(mods: &[Module]) -> Result<(), String> {
    match mods.iter().find(|m| !m.libraries.is_empty()) {
        None => Ok(()),
        Some(m) => {
            let names: Vec<&str> = m.libraries.iter().map(|l| l.name.as_str()).collect();
            Err(format!(
                "{}: its native libraries ({}) run on the board only (`fr run --host`)",
                m.str(m.name),
                names.join(", ")
            ))
        }
    }
}

/// The target a package's `native/` crate is built for (`user/ndk`'s spec): where cargo puts
/// what it builds.
pub const NDK_TARGET: &str = "armv7a-ferrite-ndk";

/// The package's native libraries: what its `native/` crate builds (a Rust `cdylib`, its
/// `.cargo/config.toml` naming the NDK's target), then its `lib/*.so`, by file name.
fn native_libraries(dir: &Path) -> Result<Vec<ferrite_format::module::Resource>, String> {
    let mut files = vec![];
    let native = dir.join("native");
    if native.join("Cargo.toml").is_file() {
        files.extend(build_native(&native)?);
    }
    let lib = dir.join("lib");
    if lib.is_dir() {
        for e in std::fs::read_dir(&lib).map_err(|e| format!("{}: {e}", lib.display()))? {
            let p = e.map_err(|e| e.to_string())?.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "so") {
                files.push(p);
            }
        }
    }
    let mut out: Vec<ferrite_format::module::Resource> = vec![];
    for p in files {
        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if out.iter().any(|r| r.name == name) {
            return Err(format!("{}: two native libraries named {name}", dir.display()));
        }
        let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if ferrite_abi::dylib::parse(&data).is_err() {
            return Err(format!("{}: not an ARM shared object", p.display()));
        }
        out.push(ferrite_format::module::Resource { name, data });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// `cargo build --release` in a package's `native/` crate: the shared objects it made.
fn build_native(native: &Path) -> Result<Vec<PathBuf>, String> {
    let mut cargo = std::process::Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo
        .current_dir(native)
        .args(["build", "--release", "--message-format=json-render-diagnostics"])
        .stderr(std::process::Stdio::inherit());
    // (none of a cargo's that runs this: its target, flags, build-std)
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("CARGO_") && k != "CARGO_HOME" || k == "RUSTFLAGS" || k.starts_with("RUSTC") {
            cargo.env_remove(&k);
        }
    }
    let out = cargo.output().map_err(|e| format!("{}: cargo: {e}", native.display()))?;
    if !out.status.success() {
        return Err(format!("{}: its native crate didn't build ({})", native.display(), out.status));
    }
    // the artifacts' file names (`"filenames":[...]` of each `compiler-artifact` message)
    let mut found = vec![];
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.contains("\"reason\":\"compiler-artifact\"") {
            continue;
        }
        let Some(list) = line.split("\"filenames\":[").nth(1).and_then(|r| r.split(']').next()) else {
            continue;
        };
        for name in list.split(',') {
            let name = name.trim().trim_matches('"').replace("\\\\", "\\");
            if name.ends_with(".so") && name.contains(NDK_TARGET) {
                found.push(PathBuf::from(name));
            }
        }
    }
    if found.is_empty() {
        return Err(format!(
            "{}: built no shared object (a `cdylib` for {NDK_TARGET}?)",
            native.display()
        ));
    }
    Ok(found)
}

/// Every file under `dir`, named by its path from `res/` (`/`-separated).
fn collect_resources(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<ferrite_format::module::Resource>,
) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let p = e.map_err(|e| e.to_string())?.path();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let name = format!("{prefix}{name}");
        if p.is_dir() {
            collect_resources(&p, &format!("{name}/"), out)?;
        } else {
            let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            out.push(ferrite_format::module::Resource { name, data });
        }
    }
    Ok(())
}

pub fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let p = e.map_err(|e| e.to_string())?.path();
        if p.is_dir() {
            collect_sources(&p, out)?;
        } else if p.extension().is_some_and(|e| e == "fr") {
            out.push(p);
        }
    }
    Ok(())
}

pub fn compile_files(files: &[PathBuf], libs: &[Module], opts: &Options) -> Result<Module, String> {
    let texts: Vec<String> = files
        .iter()
        .map(|f| std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display())))
        .collect::<Result<_, _>>()?;
    let names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    let sources: Vec<Source> = names
        .iter()
        .zip(&texts)
        .map(|(name, text)| Source { name, text })
        .collect();
    compile(&sources, libs, opts).map_err(|d| {
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        d.render(&names)
    })
}

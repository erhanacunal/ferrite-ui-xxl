//! Packages on disk: a directory with `package.toml` and `.fr` files,
//! compiled against the libraries it requires (`fr`, the firmware's
//! build script), its files under `res/` (images and the like: the
//! module's resources, by their path there), and its native libraries
//! (`lib/*.so`, its `native/` Rust crate and its `c/<name>/` C built: the
//! module's libraries, docs/plan.md "Native libraries").

use std::path::{Path, PathBuf};

use ferrite_format::Module;

use crate::manifest::{self, Manifest};
use crate::{Options, Source, compile_all};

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
        reasons: &man.reasons,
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
/// `.cargo/config.toml` naming the NDK's target), its `c/<name>/` C (`lib<name>.so`), then its
/// `lib/*.so`, by file name.
fn native_libraries(dir: &Path) -> Result<Vec<ferrite_format::module::Resource>, String> {
    let mut files = vec![];
    let native = dir.join("native");
    if native.join("Cargo.toml").is_file() {
        files.extend(build_native(&native)?);
    }
    if dir.join("c").is_dir() {
        files.extend(build_c(dir)?);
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

/// How C is compiled for a native library: the NDK's target (the Cortex-A9, hard float, ARM
/// code, position independent), without a C library (`user/ndk/include/ferrite.h` declares
/// the runtime's few).
const C_FLAGS: &[&str] = &[
    "-mcpu=cortex-a9",
    "-mfpu=neon",
    "-mfloat-abi=hard",
    "-marm",
    "-fPIC",
    "-O2",
    "-ffreestanding",
    "-fno-common",
    "-std=c11",
    "-Wall",
];

/// The C compiler: `FERRITE_CC`, else `arm-none-eabi-gcc` on PATH.
fn c_compiler() -> std::ffi::OsString {
    std::env::var_os("FERRITE_CC").unwrap_or_else(|| "arm-none-eabi-gcc".into())
}

/// Runs `cmd`: Err with what it said if it fails.
fn run(mut cmd: std::process::Command, what: &str) -> Result<Vec<u8>, String> {
    let out = cmd.output().map_err(|e| format!("{what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} ({}):
{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out.stdout)
}

/// rust-lld of the Rust toolchain (`rustc --print sysroot`, its host's `bin/`).
fn rust_lld() -> Result<PathBuf, String> {
    let mut rustc = std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc.args(["--print", "sysroot"]);
    let sysroot = PathBuf::from(String::from_utf8_lossy(&run(rustc, "rustc --print sysroot")?).trim());
    let lib = sysroot.join("lib").join("rustlib");
    let entries = std::fs::read_dir(&lib).map_err(|e| format!("{}: {e}", lib.display()))?;
    for e in entries.flatten() {
        for name in ["rust-lld", "rust-lld.exe"] {
            let p = e.path().join("bin").join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    Err(format!("no rust-lld under {}", lib.display()))
}

/// A package's `c/<name>/` directories, each one's `.c` files compiled (`C_FLAGS`, the NDK's
/// header and the directory included) and linked into `lib<name>.so` with the compiler's
/// libgcc (division and the like), in the package's `target/c/`. What a library uses and
/// doesn't define is found when it loads (the app's libraries before it, the runtime's).
fn build_c(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let c = dir.join("c");
    let out = dir.join("target").join("c");
    let include = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../user/ndk/include");
    let mut libs: Vec<PathBuf> = std::fs::read_dir(&c)
        .map_err(|e| format!("{}: {e}", c.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    libs.sort();
    if libs.is_empty() {
        return Ok(vec![]);
    }
    let gcc = c_compiler();
    let mut libgcc = std::process::Command::new(&gcc);
    libgcc.args(&C_FLAGS[..4]).arg("-print-libgcc-file-name");
    let libgcc = String::from_utf8_lossy(&run(libgcc, "the C compiler (arm-none-eabi-gcc on PATH, or FERRITE_CC)")?)
        .trim()
        .to_string();
    let lld = rust_lld()?;
    let mut found = vec![];
    for lib in libs {
        let name = lib.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut sources: Vec<PathBuf> = std::fs::read_dir(&lib)
            .map_err(|e| format!("{}: {e}", lib.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "c"))
            .collect();
        sources.sort();
        if sources.is_empty() {
            return Err(format!("{}: no `.c` files", lib.display()));
        }
        let objs_dir = out.join(&name);
        std::fs::create_dir_all(&objs_dir).map_err(|e| format!("{}: {e}", objs_dir.display()))?;
        let mut objs = vec![];
        for src in &sources {
            let obj = objs_dir.join(src.file_stem().unwrap_or_default()).with_extension("o");
            let mut cc = std::process::Command::new(&gcc);
            cc.args(C_FLAGS).arg("-I").arg(&include).arg("-I").arg(&lib).arg("-c").arg(src).arg("-o").arg(&obj);
            let said = run(cc, &format!("{}", src.display()))?;
            std::io::Write::write_all(&mut std::io::stderr(), &said).ok();
            objs.push(obj);
        }
        let so = out.join(format!("lib{name}.so"));
        let mut ld = std::process::Command::new(&lld);
        ld.args(["-flavor", "gnu", "-shared", "-z", "max-page-size=4096", "-z", "noexecstack", "--hash-style=both"])
            .arg("-soname")
            .arg(format!("lib{name}.so"))
            .arg("-o")
            .arg(&so)
            .args(&objs)
            .arg(&libgcc);
        run(ld, &format!("{}: linking lib{name}.so", lib.display()))?;
        found.push(so);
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
    let c = compile_all(&sources, libs, opts);
    let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    // the warnings told (on stderr); the errors, each on a line, the error
    for w in &c.warnings {
        eprintln!("{}", w.render_warning(&names));
    }
    match c.module {
        Some(m) => Ok(m),
        None => {
            let mut text: Vec<String> = c.errors.iter().map(|d| d.render(&names)).collect();
            if c.errors.len() > 1 {
                text.push(format!("{} errors", c.errors.len()));
            }
            Err(text.join("\n"))
        }
    }
}

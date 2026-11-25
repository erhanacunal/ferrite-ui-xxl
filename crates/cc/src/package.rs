//! Packages on disk: a directory with `package.toml` and `.fr` files,
//! compiled against the libraries it requires (`fr`, the firmware's
//! build script), and its files under `res/` (images and the like: the
//! module's resources, by their path there).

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
    Ok((m, man))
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

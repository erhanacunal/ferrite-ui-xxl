//! `fr`: the compiler's command line.
//!
//! ```text
//! fr lib   [-o framework.frx]                       compile the framework (lib/)
//! fr build <package> [-o out.frx] [-L DIR]...       compile an app or a library
//! fr run   <package> | <app.frx> [-L DIR]...        build if needed, load, run Main()
//! fr dis   <package> | <module.frx> [-L DIR]...     disassemble (`fr dis --framework`)
//! ```
//!
//! A package is a directory (or its `package.toml`): the manifest and every
//! `.fr` below it (docs/language.md "Packages"). Loose `.fr` files also work:
//! an app `app.<first file's stem>` version 1 (`--package ID` renames it).
//! Required libraries other than the framework are compiled modules found as
//! `<id>.frx` in the `-L` directories. `--lib DIR` sets the framework's
//! package directory (default: `lib/`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ferrite_cc::manifest::{self, Manifest};
use ferrite_cc::{Options, Source, compile, dis};
use ferrite_format::{Module, module::NONE};
use ferrite_vm::{Fault, Heap, Host, Limits, Native, Natives, Program, Vm};

const FRAMEWORK: &str = "ferrite.framework";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

struct Args {
    cmd: String,
    inputs: Vec<PathBuf>,
    out: Option<PathBuf>,
    lib: PathBuf,
    lib_dirs: Vec<PathBuf>,
    package: Option<String>,
    framework: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let Some(cmd) = args.first() else {
        return Err(
            "usage: fr lib|build|run|dis <package dir | files.fr | module.frx> \
                    [-o out.frx] [-L DIR]... [--package ID] [--lib DIR]"
                .into(),
        );
    };
    let mut a = Args {
        cmd: cmd.clone(),
        inputs: vec![],
        out: None,
        lib: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib"),
        lib_dirs: vec![],
        package: None,
        framework: false,
    };
    let mut it = args[1..].iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-o" => a.out = Some(it.next().ok_or("-o needs a file")?.into()),
            "-L" => a
                .lib_dirs
                .push(it.next().ok_or("-L needs a directory")?.into()),
            "--lib" => a.lib = it.next().ok_or("--lib needs a directory")?.into(),
            "--package" => a.package = Some(it.next().ok_or("--package needs an id")?.clone()),
            "--framework" => a.framework = true,
            _ => a.inputs.push(PathBuf::from(x)),
        }
    }
    Ok(a)
}

fn run(args: &[String]) -> Result<(), String> {
    let a = parse(args)?;
    let (framework, man) = build_package(&a.lib, None)?;
    if man.id != FRAMEWORK {
        return Err(format!(
            "{}: the framework's id is `{FRAMEWORK}`",
            a.lib.display()
        ));
    }
    let libs = Libraries {
        framework,
        dirs: &a.lib_dirs,
    };
    match a.cmd.as_str() {
        "lib" => {
            let out = a.out.unwrap_or_else(|| PathBuf::from("framework.frx"));
            write(&out, &libs.framework)
        }
        "build" => {
            let (m, out) = module(&a, &libs)?;
            let out = a.out.clone().or(out).ok_or("give `-o out.frx`")?;
            write(&out, &m)
        }
        "dis" => {
            let m = if a.framework {
                libs.framework.clone()
            } else {
                module(&a, &libs)?.0
            };
            print!("{}", dis::module(&m));
            Ok(())
        }
        "run" => {
            let app = module(&a, &libs)?.0;
            if app.entry == NONE {
                return Err(format!(
                    "`{}` is a library: nothing to run",
                    app.str(app.name)
                ));
            }
            let mut host = Console;
            let mut prog = Program::new();
            for m in libs.closure(&requires_ids(&app))? {
                let id = m.str(m.name).to_string();
                prog.load(m, &mut host)
                    .map_err(|e| format!("load {id}: {e:?}"))?;
            }
            prog.load(app, &mut host)
                .map_err(|e| format!("load: {e:?}"))?;
            let mut vm = Vm::new(prog, Limits::default());
            let r = vm.run_main(&mut host);
            let st = vm.heap.stats();
            eprintln!(
                "[{} steps, {} objects live, {} collections]",
                vm.steps, st.live_objects, st.collections
            );
            r.map_err(|f| {
                let p = &vm.prog;
                let at = p
                    .methods
                    .get(f.method as usize)
                    .map_or("?".to_string(), |d| {
                        format!(
                            "{}.{}",
                            p.classes[d.class as usize].name, p.method_names[f.method as usize]
                        )
                    });
                format!("fault: {:?} in {at} at {}", f.fault, f.pc)
            })
        }
        c => Err(format!("unknown command `{c}`")),
    }
}

/// Ids of the packages a module requires.
fn requires_ids(m: &Module) -> Vec<String> {
    m.requires
        .iter()
        .map(|r| m.str(r.name).to_string())
        .collect()
}

/// Where required libraries come from.
struct Libraries<'a> {
    framework: Module,
    dirs: &'a [PathBuf],
}

impl Libraries<'_> {
    /// Library `id`: the framework, or `<id>.frx` in a `-L` directory.
    fn find(&self, id: &str) -> Result<Module, String> {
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
    fn closure(&self, ids: &[String]) -> Result<Vec<Module>, String> {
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

fn write(out: &Path, m: &Module) -> Result<(), String> {
    std::fs::write(out, m.write()).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{}: {} v{}, {} classes, {} methods",
        out.display(),
        m.str(m.name),
        m.package_version,
        m.classes.len(),
        m.methods.len()
    );
    Ok(())
}

/// The module the inputs name (a compiled `.frx`, a package, loose files)
/// and its default output path.
fn module(a: &Args, libs: &Libraries) -> Result<(Module, Option<PathBuf>), String> {
    let Some(first) = a.inputs.first() else {
        return Err("no input files".into());
    };
    if a.inputs.len() == 1 && first.extension().is_some_and(|e| e == "frx") {
        let b = std::fs::read(first).map_err(|e| format!("{}: {e}", first.display()))?;
        let m = Module::read(&b).map_err(|e| format!("{}: {e:?}", first.display()))?;
        return Ok((m, None));
    }
    if a.inputs.len() == 1 && (first.is_dir() || first.ends_with("package.toml")) {
        let dir = if first.is_dir() {
            first.clone()
        } else {
            first.parent().map_or(PathBuf::from("."), Path::to_path_buf)
        };
        let (m, man) = build_package(&dir, Some(libs))?;
        return Ok((m, Some(dir.join(format!("{}.frx", man.id)))));
    }
    // loose files: an app against the framework
    let stem = first
        .file_stem()
        .map_or("app".into(), |s| s.to_string_lossy().to_lowercase());
    let package = a.package.clone().unwrap_or_else(|| format!("app.{stem}"));
    let opts = Options::new(&package, 1, a.cmd != "dis");
    let m = compile_files(&a.inputs, std::slice::from_ref(&libs.framework), &opts)?;
    Ok((m, Some(first.with_extension("frx"))))
}

/// Compile the package in `dir` (its `package.toml` and `.fr` files)
/// against its required libraries: the framework always (`libs`; `None`
/// builds the framework itself), the others as the manifest says.
fn build_package(dir: &Path, libs: Option<&Libraries>) -> Result<(Module, Manifest), String> {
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
        requires: &man.requires,
        ..Options::new(&man.id, man.version, !man.library)
    };
    let m = compile_files(&files, &deps, &opts)?;
    Ok((m, man))
}

fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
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

fn compile_files(files: &[PathBuf], libs: &[Module], opts: &Options) -> Result<Module, String> {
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

/// Natives of the host runner: `Ferrite.Debug.Print(int)`, `Log(string)`,
/// open to every app.
struct Console;

const PRINT: u32 = 1;
const LOG: u32 = 2;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => {
                println!("{}", args[0] as i32);
                Ok(0)
            }
            LOG => {
                let text = if args[0] == 0 {
                    Some(String::new())
                } else {
                    ferrite_vm::read_str(heap, args[0])
                };
                println!("{}", text.ok_or(Fault::BadAccess)?);
                Ok(0)
            }
            _ => Err(Fault::Native(id)),
        }
    }
}

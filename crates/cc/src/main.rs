//! `fr`: the compiler's command line.
//!
//! ```text
//! fr lib   [-o framework.frx]                         compile the framework (lib/*.fr)
//! fr build <files.fr>... [-o app.frx] [--package ID]  compile an app against the framework
//! fr run   <files.fr>... | <app.frx>                  build if needed, load framework + app, run Main()
//! fr dis   <files.fr>... | <module.frx>               disassemble (`fr dis --framework` for lib/)
//! ```
//!
//! `--lib DIR` sets the framework's source directory (default: `lib/`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ferrite_cc::{Options, Source, compile, dis};
use ferrite_format::Module;
use ferrite_vm::{Fault, Heap, Host, Limits, Natives, Program, Vm};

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
    package: Option<String>,
    framework: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let Some(cmd) = args.first() else {
        return Err(
            "usage: fr lib|build|run|dis <files>... [-o out.frx] [--package ID] [--lib DIR]".into(),
        );
    };
    let mut a = Args {
        cmd: cmd.clone(),
        inputs: vec![],
        out: None,
        lib: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib"),
        package: None,
        framework: false,
    };
    let mut it = args[1..].iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-o" => a.out = Some(it.next().ok_or("-o needs a file")?.into()),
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
    let framework = build_framework(&a.lib)?;
    match a.cmd.as_str() {
        "lib" => {
            let out = a.out.unwrap_or_else(|| PathBuf::from("framework.frx"));
            write(&out, &framework)
        }
        "build" => {
            let app = app_module(&a, &framework)?;
            let out = a
                .out
                .clone()
                .unwrap_or_else(|| a.inputs[0].with_extension("frx"));
            write(&out, &app)
        }
        "dis" => {
            let m = if a.framework {
                framework
            } else {
                app_module(&a, &framework)?
            };
            print!("{}", dis::module(&m));
            Ok(())
        }
        "run" => {
            let app = app_module(&a, &framework)?;
            let mut host = Console;
            let mut prog = Program::new();
            prog.load(framework, &mut host)
                .map_err(|e| format!("load {FRAMEWORK}: {e:?}"))?;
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

fn write(out: &Path, m: &Module) -> Result<(), String> {
    std::fs::write(out, m.write()).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{}: {}, {} classes, {} methods",
        out.display(),
        m.str(m.name),
        m.classes.len(),
        m.methods.len()
    );
    Ok(())
}

/// The app: a compiled `.frx`, or sources compiled against the framework.
fn app_module(a: &Args, framework: &Module) -> Result<Module, String> {
    if a.inputs.is_empty() {
        return Err("no input files".into());
    }
    if a.inputs.len() == 1 && a.inputs[0].extension().is_some_and(|e| e == "frx") {
        let b =
            std::fs::read(&a.inputs[0]).map_err(|e| format!("{}: {e}", a.inputs[0].display()))?;
        return Module::read(&b).map_err(|e| format!("{}: {e:?}", a.inputs[0].display()));
    }
    let stem = a.inputs[0]
        .file_stem()
        .map_or("app".into(), |s| s.to_string_lossy().to_lowercase());
    let package = a.package.clone().unwrap_or_else(|| format!("app.{stem}"));
    let opts = Options {
        package: &package,
        version: 1,
        require_entry: a.cmd != "dis",
    };
    compile_files(&a.inputs, std::slice::from_ref(framework), &opts)
}

/// The framework: every `.fr` in `lib`, as a library module.
fn build_framework(lib: &Path) -> Result<Module, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(lib)
        .map_err(|e| format!("{}: {e}", lib.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "fr"))
        .collect();
    files.sort();
    let opts = Options {
        package: FRAMEWORK,
        version: 1,
        require_entry: false,
    };
    compile_files(&files, &[], &opts)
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

/// Natives of the host runner: `Ferrite.Debug.Print(int)`.
struct Console;

const PRINT: u32 = 1;
const LOG: u32 = 2;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<u32> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(PRINT),
            ("Ferrite.Debug", "Log") => Some(LOG),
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

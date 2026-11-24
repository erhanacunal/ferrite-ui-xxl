//! `fr`: the compiler's command line.
//!
//! ```text
//! fr build <files.fr>... [-o out.frx] [--lib DIR]   compile (with lib/*.fr)
//! fr run   <files.fr | module.frx>... [--lib DIR]   compile if needed, run Program.Main()
//! fr dis   <files.fr | module.frx>... [--lib DIR]   disassemble
//! ```

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ferrite_cc::{Source, compile, dis};
use ferrite_format::Module;
use ferrite_vm::{Fault, Heap, Host, Limits, Natives, Program, Vm};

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

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first() else {
        return Err("usage: fr build|run|dis <files>... [-o out.frx] [--lib DIR]".into());
    };
    let mut inputs = vec![];
    let mut out: Option<PathBuf> = None;
    let mut lib = default_lib();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" => out = Some(it.next().ok_or("-o needs a file")?.into()),
            "--lib" => lib = it.next().ok_or("--lib needs a directory")?.into(),
            _ => inputs.push(PathBuf::from(a)),
        }
    }
    if inputs.is_empty() {
        return Err("no input files".into());
    }
    let module = load(&inputs, &lib, cmd != "dis")?;
    match cmd.as_str() {
        "build" => {
            let out = out.unwrap_or_else(|| inputs[0].with_extension("frx"));
            std::fs::write(&out, module.write()).map_err(|e| format!("{}: {e}", out.display()))?;
            println!("{}: {} classes, {} methods", out.display(), module.classes.len(), module.methods.len());
            Ok(())
        }
        "dis" => {
            print!("{}", dis::module(&module));
            Ok(())
        }
        "run" => {
            let mut host = Console;
            let prog = Program::load(module, &mut host).map_err(|e| format!("load: {e:?}"))?;
            let mut vm = Vm::new(prog, Limits::default());
            let r = vm.run_main(&mut host);
            let st = vm.heap.stats();
            eprintln!("[{} steps, {} objects live, {} collections]", vm.steps, st.live_objects, st.collections);
            r.map_err(|f| {
                let m = &vm.prog.module;
                let at = m.methods.get(f.method as usize).map_or("?".to_string(), |d| {
                    format!("{}.{}", m.str(m.classes[d.class as usize].name), m.str(d.name))
                });
                format!("fault: {:?} in {at} at {}", f.fault, f.pc)
            })
        }
        _ => Err(format!("unknown command `{cmd}`")),
    }
}

/// `lib/` next to the workspace root (the binary runs from target/…).
fn default_lib() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib")
}

fn load(inputs: &[PathBuf], lib: &Path, require_entry: bool) -> Result<Module, String> {
    if inputs.len() == 1 && inputs[0].extension().is_some_and(|e| e == "frx") {
        let b = std::fs::read(&inputs[0]).map_err(|e| format!("{}: {e}", inputs[0].display()))?;
        return Module::read(&b).map_err(|e| format!("{}: {e:?}", inputs[0].display()));
    }
    let mut files: Vec<PathBuf> = inputs.to_vec();
    if let Ok(rd) = std::fs::read_dir(lib) {
        let mut l: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "fr"))
            .collect();
        l.sort();
        files.extend(l);
    }
    let texts: Vec<String> = files
        .iter()
        .map(|f| std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display())))
        .collect::<Result<_, _>>()?;
    let names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    let sources: Vec<Source> =
        names.iter().zip(&texts).map(|(name, text)| Source { name, text }).collect();
    compile(&sources, require_entry).map_err(|d| {
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        d.render(&names)
    })
}

/// Natives of the host runner: `Debug.Print(int)`.
struct Console;

const PRINT: u32 = 1;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<u32> {
        match (class, method) {
            ("Debug", "Print") => Some(PRINT),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], _heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => {
                println!("{}", args[0] as i32);
                Ok(0)
            }
            _ => Err(Fault::Native(id)),
        }
    }
}

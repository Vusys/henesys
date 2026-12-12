use std::env;
use std::ffi::OsString;
use std::path::Path;

use lexopt::prelude::*;

mod config;
mod feedback;
mod history;
mod queue;
mod rules;
mod run;
mod shim;
mod state;
mod status;

const USAGE: &str = "\
usage: henesys <command>

commands:
  run [-w N] [-l TEXT] [-p] [--max-wait SECS] [--] <cmd> [args...]
  status [--json]
  history [--since 2h|DATE] [--label PREFIX] [--words N] [--json]
  shim install <dir> [tool...]
";

// 125 is henesys's own error code; see the frozen exit codes in #1.
fn main() {
    // A shim is a symlink named after the tool; everything but `henesys` itself is one.
    let mut argv = env::args_os();
    let argv0 = argv.next().unwrap_or_default();
    let name = Path::new(&argv0).file_name().unwrap_or_default();
    if name != "henesys" {
        let args: Vec<OsString> = argv.collect();
        std::process::exit(shim::run(name, args));
    }
    let mut parser = lexopt::Parser::from_env();
    let code = match parser.next() {
        Ok(Some(Long("version"))) => {
            println!("henesys {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Some(Long("help") | Short('h'))) => {
            print!("{USAGE}");
            0
        }
        Ok(Some(Value(v))) if v == "run" => match run::parse(&mut parser) {
            Ok(opts) => run::run(opts),
            Err(e) => {
                eprintln!("henesys: {e}");
                eprint!("{}", run::USAGE);
                125
            }
        },
        Ok(None) => {
            eprint!("{USAGE}");
            125
        }
        Ok(Some(Value(v))) if v == "status" => status::run(&mut parser),
        Ok(Some(Value(v))) if v == "history" => history::run(&mut parser),
        Ok(Some(Value(v))) if v == "shim" => shim::install_cmd(&mut parser),
        Ok(Some(arg)) => {
            let name = match arg {
                Value(v) => v.to_string_lossy().into_owned(),
                Long(l) => format!("--{l}"),
                Short(c) => format!("-{c}"),
            };
            eprintln!("henesys: unknown command '{name}'");
            eprint!("{USAGE}");
            125
        }
        Err(e) => {
            eprintln!("henesys: {e}");
            125
        }
    };
    std::process::exit(code);
}

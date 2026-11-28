use std::{env, path::PathBuf, process::ExitCode};

use gachasimulate_configs::{build_repository, check_dist};

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut iter = args.into_iter();
    let Some(command) = iter.next() else {
        return Err("usage: gachasimulate-configs <build|check-dist> [--root <dir>]".to_string());
    };
    let mut root = env::current_dir()
        .map_err(|error| format!("failed to determine working directory: {error}"))?;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--root requires a directory path".to_string())?;
                root = PathBuf::from(value);
            }
            other => {
                return Err(format!("unexpected argument: {other}"));
            }
        }
    }
    match command.as_str() {
        "build" => {
            build_repository(&root)?;
            Ok(())
        }
        "check-dist" => check_dist(&root),
        other => Err(format!(
            "unknown command `{other}`; expected `build` or `check-dist`"
        )),
    }
}

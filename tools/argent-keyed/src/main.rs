//! Writes contracts/argent/keyed, or compares it with --check. See docs/argent/argent.md, "The keyed layout".

use std::{env, fs, path::Path, process::ExitCode};

use argent_keyed::{APPS, Result, render};

fn run(check: bool) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let scratch = env::temp_dir().join(format!("argent-keyed-{}", std::process::id()));
    let built: Result<Vec<_>> = APPS.iter().map(|app| Ok((app, app.build(&root, &scratch)?))).collect();
    let _ = fs::remove_dir_all(&scratch);
    for (app, art) in built? {
        let (rel, text) = (app.path(), render(&art)?);
        let path = root.join(&rel);
        if !check {
            fs::create_dir_all(path.parent().unwrap()).and_then(|()| fs::write(&path, text)).map_err(|e| format!("{rel}: {e}"))?;
            println!("wrote   {rel} {}", art.id);
        } else if fs::read_to_string(&path).is_ok_and(|have| have.replace('\r', "") == text) {
            println!("ok      {rel} {}", art.id);
        } else {
            return Err(format!("{rel} is stale: run scripts/build-argent.sh"));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => run(false),
        ["--check"] => run(true),
        _ => Err("usage: argent-keyed [--check]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("argent-keyed: {why}");
            ExitCode::FAILURE
        }
    }
}

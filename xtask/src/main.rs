//! The project's own scripts, in the spirit of Frappe's `bench`:
//!
//! ```text
//! cargo xtask dev               build, run the server, and rebuild + restart it
//!                               whenever the code or .env changes (bench start)
//! cargo xtask build [--release] build the frontend (if there is one), then the server
//! cargo xtask migrate [--check | --force]
//!                               sync the database with the models (bench migrate)
//! cargo xtask update            pull, then do only what the pulled changes need:
//!                               build the server if Rust changed, build the
//!                               frontend if it changed, then migrate (bench update)
//! ```
//!
//! Frontend: if `frontend/package.json` exists, it is built with
//! `npm ci` + `npm run build` into `frontend/dist`, and a fingerprint of the
//! built files is written to `frontend/dist/version.txt`. The server reports it
//! as `assets_version` on /health, so a UI can tell that its files changed.

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode},
    thread,
    time::{Duration, SystemTime},
};

type Result<T = ()> = std::result::Result<T, String>;

const SERVER: &str = "marketplace-middleware";
const FRONTEND: &str = "frontend";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(err) = env::set_current_dir(root()) {
        eprintln!("xtask: cannot enter the project directory: {err}");
        return ExitCode::FAILURE;
    }

    let result = match args.as_slice() {
        ["dev"] => dev(),
        ["build"] => build(Profile::Debug),
        ["build", "--release"] => build(Profile::Release),
        ["migrate", rest @ ..] => migrate(rest),
        ["update"] => update(),
        [] | ["help"] | ["--help"] => {
            println!("{}", HELP.trim());
            Ok(())
        }
        _ => Err(format!("unknown command\n\n{}", HELP.trim())),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask: {err}");
            ExitCode::FAILURE
        }
    }
}

const HELP: &str = "
usage: cargo xtask <command>

  dev                          run the server; rebuild and restart it on every change
  build [--release]            build the frontend (if any) and the server
  migrate [--check | --force]  sync the database with the models
  update                       git pull, then build / migrate only what changed
";

/// The workspace root: the parent of this crate's directory.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the project")
        .to_path_buf()
}

#[derive(Clone, Copy)]
enum Profile {
    Debug,
    Release,
}

impl Profile {
    fn binary(self) -> PathBuf {
        let dir = match self {
            Self::Debug => "debug",
            Self::Release => "release",
        };
        Path::new("target").join(dir).join(SERVER)
    }
}

// ---------------------------------------------------------------------------
// build
// ---------------------------------------------------------------------------

fn build(profile: Profile) -> Result {
    if has_frontend() {
        build_frontend()?;
    }
    build_server(profile)
}

fn build_server(profile: Profile) -> Result {
    step("building the server");
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["build", "--package", SERVER]);
    if let Profile::Release = profile {
        cargo.arg("--release");
    }
    run(&mut cargo)
}

fn has_frontend() -> bool {
    Path::new(FRONTEND).join("package.json").is_file()
}

fn build_frontend() -> Result {
    step("building the frontend");
    let frontend = Path::new(FRONTEND);
    // Install packages only when they are missing or the lock file is newer.
    let installed = frontend.join("node_modules").join(".package-lock.json");
    let lock = frontend.join("package-lock.json");
    if !installed.exists() || modified(&lock) > modified(&installed) {
        run(Command::new("npm").arg("ci").current_dir(frontend))?;
    }
    run(Command::new("npm")
        .args(["run", "build"])
        .current_dir(frontend))?;

    let dist = frontend.join("dist");
    let version = fingerprint(&dist)?;
    fs::write(dist.join("version.txt"), format!("{version}\n"))
        .map_err(|err| format!("cannot write the assets version: {err}"))?;
    println!("    assets version {version}");
    Ok(())
}

/// A fingerprint of every file under `dir` (paths and contents), so it
/// changes whenever any built file changes. FNV-1a, 64 bits.
fn fingerprint(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    files.retain(|path| path.file_name().is_some_and(|name| name != "version.txt"));
    files.sort();

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for path in files {
        feed(path.to_string_lossy().as_bytes());
        let mut contents = Vec::new();
        fs::File::open(&path)
            .and_then(|mut file| file.read_to_end(&mut contents))
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        feed(&contents);
    }
    Ok(format!("{hash:016x}"))
}

// ---------------------------------------------------------------------------
// migrate
// ---------------------------------------------------------------------------

fn migrate(args: &[&str]) -> Result {
    step("migrating the database");
    run(Command::new(env!("CARGO"))
        .args(["run", "--quiet", "--package", SERVER, "--", "migrate"])
        .args(args))
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

fn update() -> Result {
    // Pulling over uncommitted work would mix the two up.
    let dirty =
        output(Command::new("git").args(["status", "--porcelain", "--untracked-files=no"]))?;
    if !dirty.trim().is_empty() {
        return Err(format!(
            "there are uncommitted changes; commit or stash them first:\n{dirty}"
        ));
    }

    let before = output(Command::new("git").args(["rev-parse", "HEAD"]))?;
    step("pulling");
    run(Command::new("git").args(["pull", "--ff-only"]))?;
    let after = output(Command::new("git").args(["rev-parse", "HEAD"]))?;
    let (before, after) = (before.trim(), after.trim());
    if before == after {
        println!("    already up to date");
    }

    let changed = output(Command::new("git").args(["diff", "--name-only", before, after]))?;
    let changed: Vec<&str> = changed.lines().collect();
    let touched = |prefixes: &[&str]| {
        changed
            .iter()
            .any(|path| prefixes.iter().any(|prefix| path.starts_with(prefix)))
    };

    let frontend = has_frontend()
        && (touched(&["frontend/"]) || !Path::new(FRONTEND).join("dist/version.txt").exists());
    let server = touched(&["src/", "Cargo.toml", "Cargo.lock", "build.rs", ".cargo/"]);
    if frontend {
        build_frontend()?;
    }
    // Always: cargo only recompiles what is out of date, and migrating with
    // a stale binary would sync the database to old models.
    build_server(Profile::Release)?;
    // Cheap when nothing changed: only models whose version differs are synced.
    step("migrating the database");
    run(Command::new(Profile::Release.binary()).arg("migrate"))?;

    if server {
        println!("\nThe server was rebuilt: restart it to load the new version.");
    } else if frontend {
        println!("\nOnly the frontend changed: no restart needed.");
    } else {
        println!("\nNothing to rebuild.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// dev: run, watch, rebuild, restart
// ---------------------------------------------------------------------------

/// What makes the server need a rebuild and restart. `.env` is read at
/// startup, so a change there needs a restart too.
const SERVER_INPUTS: &[&str] = &["src", "Cargo.toml", "Cargo.lock", "build.rs", ".env"];

fn dev() -> Result {
    if has_frontend() {
        build_frontend()?;
    }
    build_server(Profile::Debug)?;
    let mut server = Some(start_server()?);
    let mut seen = snapshot(SERVER_INPUTS);
    let mut seen_frontend = frontend_snapshot();
    println!("\nwatching for changes (Ctrl+C to stop)");

    loop {
        thread::sleep(Duration::from_millis(700));

        // A server that stopped on its own (for example a startup error)
        // stays stopped until the next change.
        if let Some(child) = &mut server
            && let Ok(Some(status)) = child.try_wait()
        {
            println!("\nthe server stopped ({status}); waiting for a change");
            server = None;
        }

        let now_frontend = frontend_snapshot();
        if now_frontend != seen_frontend {
            seen_frontend = now_frontend;
            if let Err(err) = build_frontend() {
                eprintln!("xtask: {err}");
            }
        }

        let now = snapshot(SERVER_INPUTS);
        if now == seen {
            continue;
        }
        // Wait for an editor to finish writing several files.
        thread::sleep(Duration::from_millis(300));
        seen = snapshot(SERVER_INPUTS);
        println!("\nchange detected");
        match build_server(Profile::Debug) {
            Ok(()) => {
                if let Some(child) = server.take() {
                    stop(child);
                }
                server = start_server().map_err(|err| eprintln!("xtask: {err}")).ok();
            }
            // Keep the old server running until the code builds again.
            Err(err) => eprintln!("xtask: {err}; the running server was kept"),
        }
    }
}

fn frontend_snapshot() -> BTreeMap<PathBuf, SystemTime> {
    if has_frontend() {
        let src = format!("{FRONTEND}/src");
        snapshot(&[src.as_str(), "frontend/package.json", "frontend/index.html"])
    } else {
        BTreeMap::new()
    }
}

fn start_server() -> Result<Child> {
    step("starting the server");
    Command::new(Profile::Debug.binary())
        .spawn()
        .map_err(|err| format!("cannot start the server: {err}"))
}

/// Ask the server to stop (SIGTERM), then force it after a few seconds.
fn stop(mut child: Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    for _ in 0..50 {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn step(what: &str) {
    println!("==> {what}");
}

fn run(command: &mut Command) -> Result {
    let status = command
        .status()
        .map_err(|err| format!("cannot run {command:?}: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} failed ({status})"))
    }
}

fn output(command: &mut Command) -> Result<String> {
    let out = command
        .output()
        .map_err(|err| format!("cannot run {command:?}: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "{command:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// The modification time of every file under the given paths.
fn snapshot(paths: &[&str]) -> BTreeMap<PathBuf, SystemTime> {
    let mut files = Vec::new();
    for path in paths {
        collect_files(Path::new(path), &mut files);
    }
    files
        .into_iter()
        .filter_map(|file| modified(&file).map(|time| (file, time)))
        .collect()
}

fn collect_files(path: &Path, files: &mut Vec<PathBuf>) {
    match fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                let skip = path
                    .file_name()
                    .is_some_and(|name| name == "node_modules" || name == "target");
                if !skip {
                    collect_files(&path, files);
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => files.push(path.to_path_buf()),
        // A plain file reports NotADirectory on most systems; others say Other.
        Err(_) if path.is_file() => files.push(path.to_path_buf()),
        Err(_) => {}
    }
}

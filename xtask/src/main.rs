//! The project's own scripts, in the spirit of Frappe's `bench`. Run as
//! `./ecom-hub <command>` or `cargo xtask <command>`.
//!
//! ```text
//! setup             first run: check the toolchain, create .env (with a new
//!                   credential key) from .env.example, start Postgres
//!                   (docker compose) if it is not reachable, migrate
//! dev               set up if needed, then run the server and rebuild +
//!                   restart it whenever the code, migrations or .env change
//! build [--release] build the frontend (if there is one), then the server
//! migrate [--check] apply new migrations (and reseal stored secrets)
//! update            git pull, then build and migrate only if something changed
//! rebuild           clean the server's build, clippy, test, build, migrate
//! clean             delete build output (target/, frontend/dist)
//! deploy            production: preflight, release build (--locked), migrate,
//!                   swap the binary atomically (keeping one .prev), restart
//!                   the systemd service, wait for /ready, roll back on failure
//! systemd           print the systemd unit for the deploy directory
//! ```
//!
//! Deploy settings (environment variables, all optional):
//!   ECOM_HUB_DIR      install directory (default /opt/ecom-hub). Its .env is
//!                     the production configuration; bin/ holds the binary.
//!   ECOM_HUB_SERVICE  systemd unit name (default ecom-hub)
//!   ECOM_HUB_RESTART  command that restarts the service (default
//!                     "sudo systemctl restart <service>")
//!
//! Frontend: if `frontend/package.json` exists, it is built with
//! `npm ci` + `npm run build` into `frontend/dist`, and a fingerprint of the
//! built files is written to `frontend/dist/version.txt`. The server reports it
//! as `assets_version` on /health, so a UI can tell that its files changed.

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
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
        ["setup"] => setup(),
        ["dev"] => dev(),
        ["build"] => build(Profile::Debug),
        ["build", "--release"] => build(Profile::Release),
        ["migrate"] => migrate(&[]),
        ["migrate", "--check"] => migrate(&["--check"]),
        ["update"] => update(),
        ["rebuild"] => rebuild(),
        ["clean"] => clean(),
        ["deploy"] => deploy(),
        ["systemd"] => {
            print!("{}", systemd_unit(&Deploy::from_env()));
            Ok(())
        }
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
usage: ./ecom-hub <command>      (or: cargo xtask <command>)

  setup              first run: toolchain check, .env, Postgres, migrations
  dev                run the server; rebuild and restart it on every change
  build [--release]  build the frontend (if any) and the server
  migrate [--check]  apply new migrations
  update             git pull, then build / migrate only what changed
  rebuild            clean build, clippy, tests, build, migrate
  clean              delete build output
  deploy             production build, migrate, atomic swap, restart, verify
  systemd            print the systemd unit (ECOM_HUB_DIR, default /opt/ecom-hub)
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
    /// Where cargo puts the binary, honouring CARGO_TARGET_DIR and
    /// `build.target-dir` (as `cargo metadata` reports it).
    fn binary(self) -> PathBuf {
        let dir = match self {
            Self::Debug => "debug",
            Self::Release => "release",
        };
        target_dir().join(dir).join(SERVER)
    }
}

fn target_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let metadata = output(Command::new(env!("CARGO")).args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
        ]))
        .ok();
        // The one field needed, without a JSON parser: "target_directory":"...".
        metadata
            .as_deref()
            .and_then(|text| text.split("\"target_directory\":\"").nth(1))
            .and_then(|rest| rest.split('"').next())
            .map(|dir| PathBuf::from(dir.replace("\\\\", "\\")))
            .unwrap_or_else(|| {
                env::var_os("CARGO_TARGET_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("target"))
            })
    })
    .clone()
}

// ---------------------------------------------------------------------------
// Stopping on Ctrl+C / SIGTERM / SIGHUP
// ---------------------------------------------------------------------------

/// Set when xtask is asked to stop; the dev loop then stops the server it
/// started, so no server is left running on the port.
fn stop_requested() -> Arc<AtomicBool> {
    static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    FLAG.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let set = flag.clone();
        if let Err(err) = ctrlc::set_handler(move || set.store(true, Ordering::SeqCst)) {
            eprintln!("xtask: cannot catch Ctrl+C ({err}); stop the server by hand");
        }
        flag
    })
    .clone()
}

// ---------------------------------------------------------------------------
// setup: the first run on a new machine
// ---------------------------------------------------------------------------

fn setup() -> Result {
    step("checking the toolchain");
    let rustc = output(Command::new("rustc").arg("--version"))
        .map_err(|_| "rustc is not installed; install Rust from https://rustup.rs".to_string())?;
    println!("    {}", rustc.trim());

    ensure_env_file()?;
    ensure_database(&read_env(Path::new(".env")))?;
    build_server(Profile::Debug)?;
    step("migrating the database");
    run(Command::new(Profile::Debug.binary()).arg("migrate"))?;
    println!("\nready: run ./ecom-hub dev");
    Ok(())
}

/// Create .env from .env.example if it does not exist, with a new random
/// credential key and (for the docker-compose Postgres) a new database
/// password. An existing .env is never touched.
fn ensure_env_file() -> Result {
    let env_file = Path::new(".env");
    if env_file.exists() {
        return Ok(());
    }
    step("creating .env from .env.example");
    let example = fs::read_to_string(".env.example")
        .map_err(|err| format!("cannot read .env.example: {err}"))?;
    let key = random_hex(32)?;
    let password = random_hex(16)?;
    let mut text = String::new();
    for line in example.lines() {
        let line = if line.starts_with("CREDENTIAL_KEY=") {
            format!("CREDENTIAL_KEY={key}")
        } else if line.starts_with("POSTGRES_PASSWORD=") {
            format!("POSTGRES_PASSWORD={password}")
        } else if line.starts_with("DATABASE_URL=") {
            format!("DATABASE_URL=postgres://oms_user:{password}@127.0.0.1:5432/oms")
        } else {
            line.to_string()
        };
        text.push_str(&line);
        text.push('\n');
    }
    write_private(env_file, &text)?;
    println!("    a new CREDENTIAL_KEY was written to .env: keep a backup of it");
    Ok(())
}

/// Postgres reachable at DATABASE_URL, or started with docker compose.
fn ensure_database(env: &BTreeMap<String, String>) -> Result {
    let url = env
        .get("DATABASE_URL")
        .cloned()
        .or_else(|| env::var("DATABASE_URL").ok())
        .ok_or("DATABASE_URL is not set in .env")?;
    let (host, port) = database_address(&url);
    step(&format!("checking Postgres at {host}:{port}"));
    if reachable(&host, port, Duration::from_secs(2)) {
        println!("    reachable");
        return Ok(());
    }
    if !Path::new("docker-compose.yml").exists() {
        return Err(format!("Postgres is not reachable at {host}:{port}"));
    }
    step("starting Postgres with docker compose");
    run(Command::new("docker").args(["compose", "up", "-d", "postgres"])).map_err(|err| {
        format!("Postgres is not reachable at {host}:{port}, and docker compose failed: {err}")
    })?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        if reachable(&host, port, Duration::from_secs(1)) {
            // The port opens a moment before Postgres accepts logins.
            thread::sleep(Duration::from_secs(2));
            println!("    started");
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "Postgres did not come up at {host}:{port} within a minute"
    ))
}

/// Host and port of a postgres:// URL. A Unix socket (`?host=/path`) or no
/// host means this machine.
fn database_address(url: &str) -> (String, u16) {
    let rest = url.split("://").nth(1).unwrap_or_default();
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let query_port = url
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("port="))
        .and_then(|port| port.parse().ok());
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().unwrap_or(5432)),
        None => (host_port, query_port.unwrap_or(5432)),
    };
    let host = if host.is_empty() || host == "localhost" {
        "127.0.0.1"
    } else {
        host
    };
    (host.to_string(), port)
}

fn reachable(host: &str, port: u16, timeout: Duration) -> bool {
    (host, port)
        .to_socket_addrs()
        .ok()
        .into_iter()
        .flatten()
        .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

// ---------------------------------------------------------------------------
// build / clean / rebuild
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
        cargo.args(["--release", "--locked"]);
    }
    run(&mut cargo)
}

fn clean() -> Result {
    step("deleting build output");
    run(Command::new(env!("CARGO")).arg("clean"))?;
    let dist = Path::new(FRONTEND).join("dist");
    if dist.exists() {
        fs::remove_dir_all(&dist)
            .map_err(|err| format!("cannot delete {}: {err}", dist.display()))?;
    }
    Ok(())
}

fn rebuild() -> Result {
    step("cleaning the server's build");
    run(Command::new(env!("CARGO")).args(["clean", "--package", SERVER]))?;
    step("clippy");
    run(Command::new(env!("CARGO")).args([
        "clippy",
        "--package",
        SERVER,
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]))?;
    step("tests");
    run(Command::new(env!("CARGO")).args(["test", "--package", SERVER]))?;
    build(Profile::Debug)?;
    step("migrating the database");
    run(Command::new(Profile::Debug.binary()).arg("migrate"))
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
    build_server(Profile::Debug)?;
    step("migrating the database");
    run(Command::new(Profile::Debug.binary())
        .arg("migrate")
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

    let changed = output(Command::new("git").args(["diff", "--name-only", before, after]))?;
    let changed: Vec<&str> = changed.lines().collect();
    let touched = |prefixes: &[&str]| {
        changed
            .iter()
            .any(|path| prefixes.iter().any(|prefix| path.starts_with(prefix)))
    };

    let frontend = has_frontend()
        && (touched(&["frontend/"]) || !Path::new(FRONTEND).join("dist/version.txt").exists());
    // Only when something the server is built from changed (or it was never
    // built): no rebuild and no migrate when nothing did.
    let server = touched(&[
        "src/",
        "migrations/",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        ".cargo/",
    ]) || !Profile::Release.binary().exists();

    if !frontend && !server {
        println!("\nNothing changed that needs building.");
        return Ok(());
    }
    if frontend {
        build_frontend()?;
    }
    if server {
        build_server(Profile::Release)?;
        step("migrating the database");
        run(Command::new(Profile::Release.binary()).arg("migrate"))?;
        println!("\nThe server was rebuilt: restart it (or run ./ecom-hub deploy) to load it.");
    } else {
        println!("\nOnly the frontend changed: no restart needed.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// dev: run, watch, rebuild, restart
// ---------------------------------------------------------------------------

/// What makes the server need a rebuild and restart. `.env` is read at
/// startup, so a change there needs a restart too.
const SERVER_INPUTS: &[&str] = &[
    "src",
    "migrations",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    ".env",
];

fn dev() -> Result {
    let stop_flag = stop_requested();
    if Path::new(".env").exists() {
        ensure_database(&read_env(Path::new(".env")))?;
    } else {
        setup()?;
    }
    if has_frontend() {
        build_frontend()?;
    }
    build_server(Profile::Debug)?;
    step("migrating the database");
    run(Command::new(Profile::Debug.binary()).arg("migrate"))?;
    free_port()?;

    let mut server = Some(start_server()?);
    let mut seen = snapshot(SERVER_INPUTS);
    let mut seen_frontend = frontend_snapshot();
    println!("\nwatching for changes (Ctrl+C to stop)");

    loop {
        thread::sleep(Duration::from_millis(500));
        if stop_flag.load(Ordering::SeqCst) {
            println!("\nstopping");
            if let Some(child) = server.take() {
                stop(child);
            }
            return Ok(());
        }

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
                if let Err(err) = run(Command::new(Profile::Debug.binary()).arg("migrate")) {
                    eprintln!("xtask: {err}");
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

/// If a server left over from an earlier `dev` (this project's debug
/// binary) still holds the port in .env, stop it. Anything else on the port
/// is reported, never killed.
fn free_port() -> Result {
    let env = read_env(Path::new(".env"));
    let host = env
        .get("APP_HOST")
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port: u16 = env
        .get("APP_PORT")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    if TcpListener::bind((host.as_str(), port)).is_ok() {
        return Ok(());
    }
    let ours = Profile::Debug.binary().canonicalize().ok();
    let mut stopped = false;
    for pid in own_server_processes(ours.as_deref()) {
        println!("    stopping a server left running on port {port} (pid {pid})");
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        stopped = true;
    }
    if stopped {
        for _ in 0..100 {
            if TcpListener::bind((host.as_str(), port)).is_ok() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    Err(format!(
        "port {port} is in use by another program; stop it or change APP_PORT in .env"
    ))
}

/// Processes running this project's server binary (Linux /proc).
fn own_server_processes(binary: Option<&Path>) -> Vec<u32> {
    let Some(binary) = binary else {
        return Vec::new();
    };
    let me = std::process::id();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != me)
        .filter(|pid| fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe == binary))
        .collect()
}

fn start_server() -> Result<Child> {
    step("starting the server");
    Command::new(Profile::Debug.binary())
        .spawn()
        .map_err(|err| format!("cannot start the server: {err}"))
}

/// Ask the server to stop (SIGTERM, a graceful drain), then force it after
/// ten seconds.
fn stop(mut child: Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    for _ in 0..100 {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// deploy
// ---------------------------------------------------------------------------

struct Deploy {
    dir: PathBuf,
    service: String,
    restart: String,
}

impl Deploy {
    fn from_env() -> Self {
        let dir = env::var("ECOM_HUB_DIR").unwrap_or_else(|_| "/opt/ecom-hub".to_string());
        let service = env::var("ECOM_HUB_SERVICE").unwrap_or_else(|_| "ecom-hub".to_string());
        let restart = env::var("ECOM_HUB_RESTART")
            .unwrap_or_else(|_| format!("sudo systemctl restart {service}"));
        Self {
            dir: PathBuf::from(dir),
            service,
            restart,
        }
    }

    fn bin(&self, suffix: &str) -> PathBuf {
        self.dir
            .join("bin")
            .join(format!("{}{suffix}", self.service))
    }
}

fn deploy() -> Result {
    let deploy = Deploy::from_env();
    let env_file = deploy.dir.join(".env");
    if !env_file.is_file() {
        return Err(format!(
            "{} does not exist: put the production settings there (see .env.example)",
            env_file.display()
        ));
    }
    let env = read_env(&env_file);
    if env.get("APP_ENV").map(String::as_str) != Some("production") {
        return Err(format!(
            "{} must set APP_ENV=production",
            env_file.display()
        ));
    }

    // 1. A locked release build.
    step("building the release");
    build(Profile::Release)?;
    let built = Profile::Release.binary();

    // 2. Preflight with the new binary and the production settings: nothing
    //    meant for development is on, and the database is reachable. Pending
    //    migrations are only listed here; they are applied next.
    step("preflight");
    run(Command::new(&built).arg("check").current_dir(&deploy.dir))
        .map_err(|err| format!("the production checks failed: {err}"))?;

    // 3. Migrate before the new binary serves. Migrations only add, so the
    //    running version keeps working meanwhile.
    step("migrating the database");
    run(Command::new(&built).arg("migrate").current_dir(&deploy.dir))?;

    // 4. Swap atomically: copy in as .new, keep the running one as .prev,
    //    then rename .new over the live name (a rename is atomic).
    step("installing the binary");
    let bin_dir = deploy.dir.join("bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|err| format!("cannot create {}: {err}", bin_dir.display()))?;
    let (live, new, prev) = (deploy.bin(""), deploy.bin(".new"), deploy.bin(".prev"));
    fs::copy(&built, &new).map_err(|err| format!("cannot copy the binary: {err}"))?;
    let had_previous = live.exists();
    if had_previous {
        fs::copy(&live, &prev).map_err(|err| format!("cannot keep the previous binary: {err}"))?;
    }
    fs::rename(&new, &live).map_err(|err| format!("cannot swap the binary: {err}"))?;

    // 5. Restart and wait for /ready; put the previous binary back if the new
    //    one does not come up.
    step(&format!("restarting {}", deploy.service));
    let host = env
        .get("APP_HOST")
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port: u16 = env
        .get("APP_PORT")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let came_up = restart(&deploy).and_then(|()| wait_ready(&host, port, Duration::from_secs(10)));
    match came_up {
        Ok(answer) => {
            println!("    ready: {answer}");
            Ok(())
        }
        Err(err) if had_previous => {
            eprintln!("xtask: the new version did not come up ({err}); rolling back");
            fs::rename(&prev, &live).map_err(|e| format!("the rollback failed: {e}"))?;
            restart(&deploy)?;
            let answer = wait_ready(&host, port, Duration::from_secs(10))
                .map_err(|e| format!("the previous version did not come up either: {e}"))?;
            eprintln!("    rolled back: {answer}");
            Err("the deploy failed and was rolled back".to_string())
        }
        Err(err) => Err(format!("the new version did not come up: {err}")),
    }
}

fn restart(deploy: &Deploy) -> Result {
    let mut words = deploy.restart.split_whitespace();
    let program = words.next().ok_or("ECOM_HUB_RESTART is empty")?;
    run(Command::new(program).args(words))
}

/// Poll /ready until it answers 200; its body (with the version) on success.
fn wait_ready(host: &str, port: u16, within: Duration) -> Result<String> {
    let started = Instant::now();
    let mut last = String::from("no answer");
    // A moment for the old process to stop and the new one to bind.
    thread::sleep(Duration::from_millis(500));
    while started.elapsed() < within {
        match http_get(host, port, "/ready") {
            Ok((200, body)) => return Ok(body),
            Ok((status, body)) => last = format!("HTTP {status}: {body}"),
            Err(err) => last = err,
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err(last)
}

/// A minimal HTTP/1.0 GET, enough for /ready on this machine.
fn http_get(host: &str, port: u16, path: &str) -> Result<(u16, String)> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|err| err.to_string())?
        .next()
        .ok_or("no address")?;
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|err| err.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n").map_err(|err| err.to_string())?;
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .map_err(|err| err.to_string())?;
    let status = answer
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("not an HTTP answer")?;
    let body = answer
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok((status, body))
}

/// The systemd unit, for the deploy directory and service name.
fn systemd_unit(deploy: &Deploy) -> String {
    include_str!("../../deploy/ecom-hub.service")
        .replace("bin/ecom-hub", &format!("bin/{}", deploy.service))
        .replace("/opt/ecom-hub", &deploy.dir.display().to_string())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// KEY=VALUE lines of an env file (comments and blanks skipped, quotes removed).
fn read_env(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            (key.trim().to_string(), value.to_string())
        })
        .collect()
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut buffer))
        .map_err(|err| format!("cannot read random bytes: {err}"))?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// Create a file only its owner can read (it holds secrets).
fn write_private(path: &Path, text: &str) -> Result {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_addresses_are_read_from_urls() {
        assert_eq!(
            database_address("postgres://u:p@db.local:6543/oms"),
            ("db.local".to_string(), 6543)
        );
        assert_eq!(
            database_address("postgres://u@localhost/oms?sslmode=disable"),
            ("127.0.0.1".to_string(), 5432)
        );
        assert_eq!(
            database_address("postgres://u@localhost/oms?host=/tmp/pg&port=55432"),
            ("127.0.0.1".to_string(), 55432)
        );
    }

    #[test]
    fn env_files_are_read_without_comments_or_quotes() {
        let dir = env::temp_dir().join(format!("xtask-env-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".env");
        fs::write(&file, "# note\nAPP_NAME=\"Marketplace\"\nAPP_PORT=3000\n\n").unwrap();
        let env = read_env(&file);
        assert_eq!(env["APP_NAME"], "Marketplace");
        assert_eq!(env["APP_PORT"], "3000");
        assert_eq!(env.len(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_unit_follows_the_deploy_directory() {
        let deploy = Deploy {
            dir: PathBuf::from("/srv/hub"),
            service: "hub".to_string(),
            restart: String::new(),
        };
        let unit = systemd_unit(&deploy);
        assert!(unit.contains("ExecStart=/srv/hub/bin/hub\n"));
        assert!(unit.contains("WorkingDirectory=/srv/hub\n"));
    }
}

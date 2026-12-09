//! Stamps the build with the git commit, reported as `version` on /health.

use std::process::Command;

fn main() {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    let version = format!(
        "{}+{commit}{}",
        env!("CARGO_PKG_VERSION"),
        if dirty { ".dirty" } else { "" }
    );
    println!("cargo:rustc-env=APP_VERSION={version}");
    // Restamp when the code, the commit or the staged files change. Cargo
    // scans a directory given here recursively; `migrations` is listed so
    // that `sqlx::migrate!` embeds a new or changed migration.
    for path in [
        "src",
        "migrations",
        "Cargo.toml",
        "Cargo.lock",
        ".git/HEAD",
        ".git/index",
        ".git/packed-refs",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    if let Some(branch) = git(&["symbolic-ref", "--quiet", "HEAD"]) {
        println!("cargo:rerun-if-changed=.git/{branch}");
    }
}

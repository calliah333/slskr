//! Tracked files: no runtime data, credentials, reference checkouts or build output.

use std::process::Command;

use repo_checks::{check, root};

#[test]
fn no_runtime_or_build_files_are_tracked() {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root())
        .args(["ls-files", "-z"])
        .output()
    else {
        eprintln!("git is not available; skipping");
        return;
    };
    if !output.status.success() {
        eprintln!("not a git checkout; skipping");
        return;
    }
    const DIRS: [&str; 5] = ["ref/", "target/", "dist/", "data/", "result"];
    const NAMES: [&str; 4] = ["slskr.toml", "settings.json", ".env", "slskr.lock"];
    const SUFFIXES: [&str; 6] = [".db", ".db-wal", ".db-shm", ".sqlite", ".log", ".pem"];
    let violations = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let name = p.rsplit('/').next().unwrap_or(p);
            DIRS.iter().any(|d| p.starts_with(d))
                || NAMES.contains(&name)
                || SUFFIXES.iter().any(|s| name.ends_with(s))
        })
        .map(str::to_owned)
        .collect();
    check(
        "Do not commit runtime data (databases, settings, logs), credentials, ref/ or build output.",
        violations,
    );
}

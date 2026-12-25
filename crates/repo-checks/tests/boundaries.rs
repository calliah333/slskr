//! Crate boundaries: wire types live in `soulseek`, API types in `slskr-types` (no I/O, so
//! the web UI can share them), and the daemon converts between the two.

use repo_checks::{check, files, read, rel, root};

/// The names in a manifest's dependency tables (`[dependencies]`, `[dev-dependencies]`,
/// `[target.….dependencies]`, …), with the table they are in.
fn dependencies(manifest: &str) -> Vec<(String, String)> {
    let mut table = String::new();
    let mut out = Vec::new();
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            table = line.trim_matches(['[', ']']).to_owned();
        } else if table.ends_with("dependencies")
            && !line.starts_with('#')
            && let Some((name, _)) = line.split_once('=')
        {
            let name = name.trim().split('.').next().unwrap_or("");
            out.push((table.clone(), name.to_owned()));
        }
    }
    out
}

fn manifest(krate: &str) -> String {
    read(&root().join("crates").join(krate).join("Cargo.toml"))
}

#[test]
fn api_types_stay_free_of_io() {
    // Serialization only: every dependency here also ends up in the wasm UI.
    const ALLOWED: [&str; 3] = ["serde", "serde_json", "jiff"];
    let mut violations: Vec<String> = dependencies(&manifest("slskr-types"))
        .into_iter()
        .filter(|(table, name)| table == "dependencies" && !ALLOWED.contains(&name.as_str()))
        .map(|(_, name)| format!("crates/slskr-types/Cargo.toml: {name}"))
        .collect();
    for path in files("crates/slskr-types/src", ".rs") {
        for (n, line) in read(&path).lines().enumerate() {
            for io in [
                "std::fs",
                "std::net::Tcp",
                "std::process",
                "std::env",
                "tokio",
            ] {
                if line.contains(io) {
                    violations.push(format!("{}:{}: {io}", rel(&path), n + 1));
                }
            }
        }
    }
    check(
        "slskr-types holds API and event types only (serde, serde_json, jiff); do I/O in the daemon.",
        violations,
    );
}

#[test]
fn crates_depend_in_one_direction() {
    // (crate, dependencies it must not have)
    let rules = [
        ("soulseek", &["slskr", "slskr-bin", "slskr-types"][..]),
        (
            "slskr-web",
            &["soulseek", "slskr", "tokio", "rusqlite", "axum"][..],
        ),
    ];
    let mut violations = Vec::new();
    for (krate, forbidden) in rules {
        for (table, name) in dependencies(&manifest(krate)) {
            if forbidden.contains(&name.as_str()) {
                violations.push(format!("crates/{krate}/Cargo.toml [{table}]: {name}"));
            }
        }
    }
    check(
        "soulseek is a standalone protocol library and slskr-web talks to the daemon over HTTP only; \
         convert between soulseek and slskr-types in crates/slskr.",
        violations,
    );
}

#[test]
fn dates_use_jiff() {
    let mut violations = Vec::new();
    for krate in [
        "soulseek",
        "slskr-types",
        "slskr",
        "slskr-bin",
        "slskr-web",
        "repo-checks",
    ] {
        for (table, name) in dependencies(&manifest(krate)) {
            if ["chrono", "time"].contains(&name.as_str()) {
                violations.push(format!("crates/{krate}/Cargo.toml [{table}]: {name}"));
            }
        }
    }
    check("Use jiff for dates and times.", violations);
}

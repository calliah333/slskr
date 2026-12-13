//! Markdown in the repository points at things that exist: relative links resolve to a
//! file (and heading), and backticked repository paths name real files.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use repo_checks::{check, read, rel, root};

/// Tracked Markdown files: the root ones and `docs/`.
fn markdown() -> Vec<std::path::PathBuf> {
    let mut out: Vec<_> = ["", "docs"]
        .iter()
        .flat_map(|dir| std::fs::read_dir(root().join(dir)).unwrap().flatten())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    out.sort();
    out
}

/// GitHub's heading anchor.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn anchors(text: &str) -> HashSet<String> {
    let mut in_code = false;
    let mut out = HashSet::new();
    for line in text.lines() {
        if line.starts_with("```") {
            in_code = !in_code;
        } else if !in_code && line.starts_with('#') {
            let base = slug(line.trim_start_matches('#'));
            let mut heading = base.clone();
            let mut suffix = 0;
            while !out.insert(heading) {
                suffix += 1;
                heading = format!("{base}-{suffix}");
            }
        }
    }
    out
}

/// `[text](target)` targets.
fn links(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        for (i, _) in line.match_indices("](") {
            let rest = &line[i + 2..];
            if let Some(end) = rest.find(')') {
                out.push((n + 1, rest[..end].to_owned()));
            }
        }
    }
    out
}

#[test]
fn duplicate_headings_have_numbered_anchors() {
    let ids = anchors("# Title\n## Title\n```\n# Title\n```\n## Title");
    assert_eq!(ids.len(), 3);
    assert!(ids.contains("title") && ids.contains("title-1") && ids.contains("title-2"));
}

#[test]
fn relative_links_resolve() {
    let mut headings = HashMap::new();
    let mut violations = Vec::new();
    for path in markdown() {
        let text = read(&path);
        for (line, target) in links(&text) {
            if target.contains("://") || target.starts_with("mailto:") {
                continue;
            }
            let (file, anchor) = target.split_once('#').unwrap_or((&target, ""));
            let file_path = if file.is_empty() {
                path.clone()
            } else {
                path.parent().unwrap().join(file)
            };
            if !file_path.exists() {
                violations.push(format!("{}:{line}: {target} (no such file)", rel(&path)));
                continue;
            }
            if !anchor.is_empty()
                && file_path.extension().is_some_and(|e| e == "md")
                && !headings
                    .entry(file_path)
                    .or_insert_with_key(|path| anchors(&read(path)))
                    .contains(anchor)
            {
                violations.push(format!("{}:{line}: {target} (no such heading)", rel(&path)));
            }
        }
    }
    check(
        "Fix links to files or headings that do not exist.",
        violations,
    );
}

/// Backticked paths that start at the repository root (`crates/…`, `docs/…`, …) exist.
#[test]
fn backticked_paths_exist() {
    const ROOTS: [&str; 4] = ["crates/", "docs/", "scripts/", ".github/"];
    let mut violations = Vec::new();
    for path in markdown() {
        for (n, line) in read(&path).lines().enumerate() {
            for (i, token) in line.split('`').enumerate() {
                if i % 2 == 0
                    || !ROOTS.iter().any(|r| token.starts_with(r))
                    || token.contains(['*', '<', '{', ' '])
                {
                    continue;
                }
                let target = token.split([':', '#']).next().unwrap();
                if !Path::new(&root().join(target)).exists() {
                    violations.push(format!("{}:{}: {token}", rel(&path), n + 1));
                }
            }
        }
    }
    check(
        "Fix or remove paths to files that do not exist.",
        violations,
    );
}

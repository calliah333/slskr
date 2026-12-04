//! JSON conventions of the API types (`crates/slskr-types`, see `docs/API.md`): enum values
//! are `snake_case` strings, durations are integer milliseconds in `*_ms` fields.

use repo_checks::{check, files, read, rel};

const TYPES: &str = "crates/slskr-types/src";
/// `slskr.toml` keys: durations are human-readable strings and a few enums are
/// single words (`readonly`, `roundrobin`), as the configuration reference documents.
const CONFIG: &str = "config.rs";

/// Serialized enums name their values `snake_case` (`lowercase` in the configuration).
#[test]
fn enums_serialize_snake_case() {
    let mut violations = Vec::new();
    for path in files(TYPES, ".rs") {
        let text = read(&path);
        let lines: Vec<&str> = text.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            if !line.trim_start().starts_with("pub enum ") {
                continue;
            }
            let attrs: Vec<&str> = lines[..n]
                .iter()
                .rev()
                .map(|l| l.trim())
                .take_while(|l| l.starts_with("#[") || l.starts_with("///"))
                .collect();
            let serde = attrs.iter().any(|a| {
                a.starts_with("#[derive") && (a.contains("Serialize") || a.contains("Deserialize"))
            });
            if !serde {
                continue;
            }
            let ok = attrs.iter().any(|a| {
                a.contains("rename_all = \"snake_case\"")
                    || path.ends_with(CONFIG) && a.contains("rename_all = \"lowercase\"")
            });
            if !ok {
                violations.push(format!("{}:{}: {}", rel(&path), n + 1, line.trim()));
            }
        }
    }
    check(
        "Add #[serde(rename_all = \"snake_case\")] to serialized enums.",
        violations,
    );
}

/// Durations go over the wire as integers in `*_ms` fields, not `std::time::Duration`
/// (`{"secs", "nanos"}`) or floats of seconds.
#[test]
fn durations_are_integer_milliseconds() {
    let mut violations = Vec::new();
    for path in files(TYPES, ".rs") {
        if path.ends_with(CONFIG) || path.ends_with("lib.rs") {
            continue;
        }
        for (n, line) in read(&path).lines().enumerate() {
            let line = line.trim();
            let Some(field) = line.strip_prefix("pub ") else {
                continue;
            };
            let Some((name, ty)) = field.split_once(':') else {
                continue;
            };
            let (name, ty) = (name.trim(), ty.trim().trim_end_matches(','));
            if name.contains(' ') || name.contains('(') {
                continue; // not a field
            }
            let integer = [
                "u32",
                "u64",
                "i64",
                "Option<u32>",
                "Option<u64>",
                "Option<i64>",
            ];
            let bad = ty.contains("Duration")
                || ty.contains("SystemTime")
                || name.ends_with("_ms") && !integer.contains(&ty)
                || ["_secs", "_seconds", "_millis"]
                    .iter()
                    .any(|s| name.ends_with(s));
            if bad {
                violations.push(format!("{}:{}: {name}: {ty}", rel(&path), n + 1));
            }
        }
    }
    check(
        "Send durations as integer milliseconds in a field named *_ms.",
        violations,
    );
}

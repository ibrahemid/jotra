//! What this crate is allowed to reach (ADR-005).
//!
//! `jotra rewrite` has the running app make the request, so the command links
//! neither the AI connection nor anything that could make one of its own, and
//! no part of the desktop shell. Read from the tree as cargo resolved it, so a
//! transitive edge fails the test the same way a direct one does.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::process::Command;

/// Crates no part of this crate's tree may carry. Each matches the name itself
/// and anything hyphenated under it, so `hyper-util` fails on `hyper`.
const FORBIDDEN: &[&str] = &["jotra-ai", "reqwest", "hyper", "ureq", "tauri", "wry"];

fn is_forbidden(name: &str) -> bool {
    FORBIDDEN
        .iter()
        .any(|banned| name == *banned || name.starts_with(&format!("{banned}-")))
}

/// Every crate reachable from `jotra-cli` over normal dependency edges, on any
/// target. A failure to read the metadata is fatal, so the test cannot pass by
/// not running.
fn reachable_crates() -> BTreeSet<String> {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--manifest-path",
        ])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()
        .expect("cargo metadata ran");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata is json");

    let name_of: HashMap<&str, &str> = metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|package| {
            (
                package["id"].as_str().expect("a package id"),
                package["name"].as_str().expect("a package name"),
            )
        })
        .collect();
    let by_id: HashMap<&str, &serde_json::Value> = metadata["resolve"]["nodes"]
        .as_array()
        .expect("a resolve graph")
        .iter()
        .map(|node| (node["id"].as_str().expect("a package id"), node))
        .collect();
    let root = name_of
        .iter()
        .find(|(_, name)| **name == "jotra-cli")
        .map(|(id, _)| *id)
        .expect("jotra-cli is in the metadata");

    let mut reached = BTreeSet::new();
    let mut queue = vec![root];
    let mut seen = HashSet::new();
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = by_id.get(id) else { continue };
        for edge in node["deps"].as_array().expect("dependency edges") {
            let normal = edge["dep_kinds"]
                .as_array()
                .expect("dependency kinds")
                .iter()
                .any(|kind| kind["kind"].is_null());
            if !normal {
                continue;
            }
            let next = edge["pkg"].as_str().expect("a package id");
            if let Some(name) = name_of.get(next) {
                reached.insert((*name).to_string());
            }
            queue.push(next);
        }
    }
    reached
}

#[test]
fn the_command_links_no_ai_connection_http_client_or_desktop_shell() {
    let reachable = reachable_crates();
    let found: Vec<&String> = reachable.iter().filter(|name| is_forbidden(name)).collect();
    assert!(found.is_empty(), "jotra-cli reaches {found:?}");
    // A walk that started from the wrong node would pass the assertion above
    // for the wrong reason.
    for needed in ["jotra-mcp", "jotra-storage"] {
        assert!(
            reachable.contains(needed),
            "the walk did not reach {needed}"
        );
    }
}

#[test]
fn the_matcher_catches_a_crate_and_the_crates_under_it() {
    for name in [
        "jotra-ai",
        "reqwest",
        "hyper-util",
        "ureq",
        "tauri-utils",
        "wry",
    ] {
        assert!(is_forbidden(name), "{name}");
    }
    for name in ["jotra-core", "jotra-mcp", "tokio", "hyperlink", "wryneck"] {
        assert!(!is_forbidden(name), "{name}");
    }
}

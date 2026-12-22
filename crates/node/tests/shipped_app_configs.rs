// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every `app-config.toml` shipped in the repository must pass the
//! strict API parser: the examples are deployed through the HTTP route and the CLI, which reject
//! unknown keys and a `tenant_id`.

use plexspaces_node::wasm_apps_loader::load_app_spec_file;
use std::path::{Path, PathBuf};

const SPEC_FILE_NAMES: [&str; 1] = ["app-config.toml"];

/// Directories that hold shipped application files, relative to the workspace root.
const ROOTS: [&str; 3] = ["examples", "load-test", "crates/wasm-runtime/tests"];

fn collect_spec_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        // `symlink_metadata` does not follow links, so a symlink cycle cannot recurse forever.
        let is_real_dir = std::fs::symlink_metadata(&path)
            .unwrap_or_else(|e| panic!("cannot stat {}: {e}", path.display()))
            .is_dir();
        if is_real_dir {
            if name != "target" && name != "node_modules" && !name.starts_with('.') {
                collect_spec_files(&path, found);
            }
        } else if SPEC_FILE_NAMES.contains(&name) {
            found.push(path);
        }
    }
}

#[test]
fn every_shipped_application_file_passes_the_strict_api_parser() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for root in ROOTS {
        collect_spec_files(&workspace.join(root), &mut files);
    }
    assert!(
        files.len() > 100,
        "the walk must find the shipped files, found {}",
        files.len()
    );

    let failures: Vec<String> = files
        .iter()
        .filter_map(|path| {
            load_app_spec_file(path, "shipped-app")
                .err()
                .map(|e| format!("{}: {e}", path.display()))
        })
        .collect();

    assert!(
        failures.is_empty(),
        "{} file(s) fail:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

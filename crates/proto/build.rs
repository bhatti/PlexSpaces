// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

// `make proto-buf` generates and post-processes the code; a build must never write sources
// (read-only and vendored checkouts), so this only verifies that step ran.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("src/generated");
    let generated_files = find_rust_files(&out_dir)?;
    if generated_files.is_empty() {
        return Err(format!(
            "no generated protobuf code in {}: run `make proto`",
            out_dir.display()
        )
        .into());
    }

    for file_path in generated_files {
        let content = fs::read_to_string(&file_path)?;
        if let Some(problem) = unprocessed(&content) {
            return Err(format!("{}: {problem}: run `make proto`", file_path.display()).into());
        }
    }

    // Only the package tree: other files in generated/ (descriptor.bin) must not rebuild every crate.
    println!(
        "cargo:rerun-if-changed={}",
        out_dir.join("plexspaces").display()
    );
    Ok(())
}

/// What `scripts/postprocess-proto.sh` would still change in `content`, if anything.
fn unprocessed(content: &str) -> Option<&'static str> {
    if content.contains("::prost_types::Empty") {
        return Some("contains ::prost_types::Empty");
    }
    let mut previous_is_gate = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[derive(") && trimmed.contains("Copy") {
            return Some("derives Copy");
        }
        if trimmed.starts_with("include!(\"plexspaces.") && !previous_is_gate {
            return Some("tonic include is not behind the grpc feature gate");
        }
        previous_is_gate = trimmed == "#[cfg(feature = \"grpc\")]";
    }
    None
}

/// Recursively find all .rs files in a directory.
fn find_rust_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                files.extend(find_rust_files(&path)?);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    Ok(files)
}

// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The exported descriptor set (`FILE_DESCRIPTOR_SET`) must describe the protos the checked-in
//! Rust types were generated from.
//!
//! ## Purpose
//! The namespace guard test of the node crate walks the descriptor to find the scope fields of
//! every gRPC request. If `descriptor.bin` were older than the generated Rust (someone ran
//! `buf generate` without the `proto-buf` target, or edited a proto and regenerated only one of
//! the two), the guard would pass on a schema the services no longer have. This test compares
//! the two: every message of the descriptor is a generated struct and every service method is a
//! generated trait method.
//!
//! ## Decision
//! The comparison reads the generated files as text and normalizes names (lower case, no
//! underscores), because prost and tonic re-case acronyms. Rejected alternatives: generating the
//! descriptor in `build.rs` (it would need `buf` on every build machine) and a checksum of the
//! protos (it would also fail for changes that do not touch the generated code).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use plexspaces_proto::prost_types::{DescriptorProto, FileDescriptorSet};
use prost::Message;

fn generated_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/generated")
}

fn descriptor_set() -> FileDescriptorSet {
    FileDescriptorSet::decode(plexspaces_proto::FILE_DESCRIPTOR_SET)
        .expect("the descriptor set decodes")
}

/// The file named `file_name` anywhere under `dir` (generated code is nested per package path).
fn find_generated(dir: &Path, file_name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_generated(&path, file_name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|name| name == file_name) {
            return Some(path);
        }
    }
    None
}

/// The generated text of `package` with `extension` (`rs` or `tonic.rs`), lower-cased with its
/// underscores removed; `None` when the file does not exist.
fn generated_text(package: &str, extension: &str) -> Option<String> {
    let path = find_generated(&generated_dir(), &format!("{package}.{extension}"))?;
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.to_lowercase().replace('_', ""))
}

fn normalized(name: &str) -> String {
    name.to_lowercase().replace('_', "")
}

/// Whether `text` declares `keyword name` with `name` ending at a word boundary.
fn declares(text: &str, keyword: &str, name: &str) -> bool {
    let needle = format!("{keyword} {name}");
    text.match_indices(&needle).any(|(at, _)| {
        text[at + needle.len()..]
            .chars()
            .next()
            .map_or(true, |next| !next.is_ascii_alphanumeric())
    })
}

/// The names of the generated messages of `message` and its nested messages; map entries are not
/// generated as types.
fn message_names(message: &DescriptorProto, out: &mut Vec<String>) {
    if message.options.as_ref().is_some_and(|o| o.map_entry()) {
        return;
    }
    out.push(message.name().to_string());
    for nested in &message.nested_type {
        message_names(nested, out);
    }
}

fn plexspaces_files() -> Vec<plexspaces_proto::prost_types::FileDescriptorProto> {
    descriptor_set()
        .file
        .into_iter()
        .filter(|file| file.package().starts_with("plexspaces."))
        .collect()
}

#[test]
fn the_descriptor_set_describes_the_plexspaces_packages() {
    let packages: BTreeSet<String> = plexspaces_files()
        .iter()
        .map(|f| f.package().to_string())
        .collect();
    for package in [
        "plexspaces.actor.v1",
        "plexspaces.storage.v1",
        "plexspaces.security.v1",
    ] {
        assert!(
            packages.contains(package),
            "{package} is missing from descriptor.bin"
        );
    }
}

#[test]
fn every_message_of_the_descriptor_is_a_generated_type() {
    let mut stale = Vec::new();
    for file in plexspaces_files() {
        let package = file.package();
        let text = generated_text(package, "rs")
            .unwrap_or_else(|| panic!("no generated Rust for package {package}"));
        let mut names = Vec::new();
        file.message_type
            .iter()
            .for_each(|m| message_names(m, &mut names));
        for name in names {
            let name = normalized(&name);
            if !declares(&text, "pub struct", &name) {
                stale.push(format!("{package}: message {name}"));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "descriptor.bin is newer or older than the generated Rust (run `make proto-buf`):\n{}",
        stale.join("\n")
    );
}

#[test]
fn every_service_method_of_the_descriptor_is_a_generated_trait_method() {
    let mut stale = Vec::new();
    for file in plexspaces_files() {
        let package = file.package();
        if file.service.is_empty() {
            continue;
        }
        let text = generated_text(package, "tonic.rs")
            .unwrap_or_else(|| panic!("no generated gRPC code for package {package}"));
        for service in &file.service {
            for method in &service.method {
                let name = normalized(method.name());
                if !declares(&text, "async fn", &name) {
                    stale.push(format!("{package}.{}/{}", service.name(), method.name()));
                }
            }
        }
    }
    assert!(
        stale.is_empty(),
        "descriptor.bin is newer or older than the generated gRPC code (run `make proto-buf`):\n{}",
        stale.join("\n")
    );
}

#[test]
fn the_staleness_check_notices_a_missing_declaration() {
    assert!(declares("pub struct foo {", "pub struct", "foo"));
    assert!(!declares("pub struct foobar {", "pub struct", "foo"));
    assert!(!declares("pub struct bar {", "pub struct", "foo"));
}

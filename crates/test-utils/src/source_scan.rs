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

//! Source-tree helpers shared by the guard tests (`namespace_gate`, `policy_gate`, the route
//! tables): where `crates/` is, which Rust files a directory holds, and how a file is read,
//! parsed and told apart from its test-only code. One definition, so the guards walk the tree
//! alike.

use std::path::{Path, PathBuf};

/// The text of `relative` (a path under `crates/`).
pub fn read_source(relative: &str) -> String {
    std::fs::read_to_string(crates_dir().join(relative))
        .unwrap_or_else(|e| panic!("{relative} is readable: {e}"))
}

/// `relative` (a path under `crates/`) parsed as a Rust file.
pub fn parse_source(relative: &str) -> syn::File {
    syn::parse_file(&read_source(relative)).unwrap_or_else(|e| panic!("{relative} parses: {e}"))
}

/// The Rust file at `path` (as returned by [`rust_files_under`]), parsed.
pub fn parse_file_at(path: &Path) -> syn::File {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{} is readable: {e}", path.display()));
    syn::parse_file(&text).unwrap_or_else(|e| panic!("{} parses: {e}", path.display()))
}

/// Whether an attribute list marks test-only code: `#[test]`, `#[cfg(test)]` and the
/// `all`/`any` forms that name `test` (not `not(test)`).
pub fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test")
        {
            return true;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return false;
        };
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let tokens = list.tokens.to_string();
        !tokens.contains("not")
            && tokens
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|w| w == "test")
    })
}

/// Inside `impl<'ast> syn::visit::Visit<'ast> for ..`: skips test-only modules, functions and
/// impls, so a scan sees production code only.
#[macro_export]
macro_rules! skip_test_only_items {
    () => {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if !$crate::source_scan::is_test_only(&module.attrs) {
                syn::visit::visit_item_mod(self, module);
            }
        }

        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if !$crate::source_scan::is_test_only(&function.attrs) {
                syn::visit::visit_item_fn(self, function);
            }
        }

        fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
            if !$crate::source_scan::is_test_only(&item.attrs) {
                syn::visit::visit_item_impl(self, item);
            }
        }
    };
}

/// The `crates/` directory of the workspace (the parent of this crate's manifest directory).
pub fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the test-utils crate lives in the crates directory")
        .to_path_buf()
}

/// Every `.rs` file under `dir`, recursively.
pub fn rust_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_rust_files(dir, &mut out);
    out
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source directory is readable") {
        let path = entry.expect("directory entry is readable").path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helpers_find_this_file_under_the_crates_directory() {
        let files = rust_files_under(&crates_dir().join("test-utils/src"));
        assert!(files.iter().any(|f| f.ends_with("source_scan.rs")));
        assert!(files
            .iter()
            .all(|f| f.extension().is_some_and(|e| e == "rs")));
    }

    #[test]
    fn test_only_code_is_told_apart_from_production_code() {
        let file = syn::parse_str::<syn::File>(
            "#[cfg(test)] mod a {} #[test] fn b() {} #[cfg(not(test))] fn c() {} \
             #[cfg(all(unix, test))] fn d() {} #[inline] fn e() {}",
        )
        .unwrap();
        let attrs = |index: usize| match &file.items[index] {
            syn::Item::Mod(item) => item.attrs.clone(),
            syn::Item::Fn(item) => item.attrs.clone(),
            _ => panic!("the fixture holds only modules and functions"),
        };
        let flags: Vec<bool> = (0..5).map(|i| is_test_only(&attrs(i))).collect();
        assert_eq!(flags, [true, true, false, true, false]);
    }

    #[test]
    fn a_source_file_is_read_and_parsed_by_its_path_under_crates() {
        let file = parse_source("test-utils/src/source_scan.rs");
        assert!(read_source("test-utils/src/source_scan.rs").contains("fn crates_dir"));
        assert!(file
            .items
            .iter()
            .any(|item| matches!(item, syn::Item::Fn(_))));
    }
}

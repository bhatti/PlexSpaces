// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Guard test: the identity header names are spelled once, as the constants of
//! `plexspaces_common::scope_names`, never as string literals in non-test code.
//!
//! Decision: a `syn` scan of every crate's `src` (macro bodies included), because a header
//! spelled twice drifts and a misspelled one silently reads nothing (docs/security.md,
//! "Namespace authorization").

use std::path::Path;

use syn::visit::Visit;

use plexspaces_test_utils::source_scan::{
    crates_dir, is_test_only, parse_file_at, rust_files_under,
};

/// The header names the auth layers stamp and the services read.
const IDENTITY_HEADER_NAMES: [&str; 7] = [
    "x-tenant-id",
    "x-namespace",
    "x-user-id",
    "x-admin",
    "x-allowed-namespaces",
    "x-user-roles",
    "x-user-groups",
];

/// The file that defines the constants, the generated protos, this guard's own fixture and the
/// test-only files (`tests.rs`, `tests/`, `*_tests.rs`, `namespace_test_callers.rs`: modules
/// declared `#[cfg(test)] mod tests;` cannot be told apart from inside the file) may spell the
/// names.
fn may_spell_names(relative: &str) -> bool {
    let file = relative.rsplit('/').next().unwrap_or(relative);
    relative == "common/src/scope_names.rs"
        || relative == "node/src/header_literals.rs"
        || relative.starts_with("proto/src/generated/")
        || relative.contains("/tests/")
        || file == "tests.rs"
        || file == "namespace_test_callers.rs"
        || file.ends_with("_tests.rs")
}

/// The identity header names spelled as literals in non-test code, macro bodies included.
#[derive(Default)]
struct HeaderLiterals {
    found: Vec<String>,
}

impl HeaderLiterals {
    fn note_if_header(&mut self, text: &str) {
        let lowered = text.to_ascii_lowercase();
        if IDENTITY_HEADER_NAMES.contains(&lowered.as_str()) {
            self.found.push(lowered);
        }
    }
}

impl<'ast> Visit<'ast> for HeaderLiterals {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_test_only(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !is_test_only(&item.attrs) {
            syn::visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !is_test_only(&item.attrs) {
            syn::visit::visit_item_impl(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !is_test_only(&item.attrs) {
            syn::visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        self.note_if_header(&lit.value());
    }

    fn visit_lit_byte_str(&mut self, lit: &'ast syn::LitByteStr) {
        self.note_if_header(&String::from_utf8_lossy(&lit.value()));
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let body = mac.tokens.to_string().to_ascii_lowercase();
        for name in IDENTITY_HEADER_NAMES {
            if body.contains(&format!("\"{name}\"")) {
                self.found.push(name.to_string());
            }
        }
        syn::visit::visit_macro(self, mac);
    }
}

/// Every `src` directory of the workspace crates.
fn source_files() -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for krate in std::fs::read_dir(crates_dir()).expect("crates directory is readable") {
        let src = krate.expect("crate entry is readable").path().join("src");
        if src.is_dir() {
            files.extend(rust_files_under(&src));
        }
    }
    files
}

fn literals_in(path: &Path) -> Vec<String> {
    let mut scan = HeaderLiterals::default();
    scan.visit_file(&parse_file_at(path));
    scan.found
}

#[test]
fn production_code_spells_no_identity_header_name() {
    let crates = crates_dir();
    let mut offenders = Vec::new();
    for path in source_files() {
        let relative = path.strip_prefix(&crates).expect("under crates");
        let relative = relative.to_string_lossy().replace('\\', "/");
        if may_spell_names(&relative) {
            continue;
        }
        let found = literals_in(&path);
        if !found.is_empty() {
            offenders.push(format!("{relative}: {found:?}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "use the constants of plexspaces_common::scope_names instead of header literals: {offenders:#?}"
    );
}

#[test]
fn the_scan_sees_literals_in_code_and_macros_but_not_in_test_code() {
    let file = syn::parse_str::<syn::File>(
        r#"
        fn code() { let _ = headers.get("x-tenant-id"); }
        fn in_macro() { format!("{}", "X-Admin"); assert_eq!(a, "x-user-roles"); }
        fn other() { let _ = "x-request-id"; }
        #[cfg(test)] mod tests { fn t() { let _ = "x-namespace"; } }
        struct S;
        impl S { #[test] fn t() { let _ = "x-user-id"; } fn m() { let _ = "x-user-groups"; } }
        "#,
    )
    .unwrap();
    let mut scan = HeaderLiterals::default();
    scan.visit_file(&file);
    assert_eq!(
        scan.found,
        ["x-tenant-id", "x-admin", "x-user-roles", "x-user-groups"]
    );
}

#[test]
fn the_scan_sees_a_header_spelled_as_a_byte_string() {
    let file = syn::parse_str::<syn::File>(
        r#"
        fn code() { let _ = HeaderName::from_static(b"X-Tenant-Id"); let _ = b"x-request-id"; }
        "#,
    )
    .unwrap();
    let mut scan = HeaderLiterals::default();
    scan.visit_file(&file);
    assert_eq!(scan.found, ["x-tenant-id"]);
}

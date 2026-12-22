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

//! Finds the axum route registrations in the production code of a source file, so a route
//! table (`plexspaces_common::RouteDecl`) can be compared with the code that registers it.
//!
//! ## Decisions (docs/security.md, "Route tables")
//! - The scan reads syntax, not text: a comment or a string that mentions `.route(` is not a
//!   registration, and a registration inside a macro body is found.
//! - What the scan cannot read fails closed: a path that is neither a literal nor a named
//!   constant is [`RoutePath::Dynamic`], and a macro that registers a route but does not parse
//!   as expressions is listed in [`RouteScan::unreadable_macros`]. A guard test then refuses
//!   the file instead of passing it.
//! - Test-only code (`#[cfg(test)]`, `#[test]`) is skipped: the tables describe production
//!   routes.

use std::collections::BTreeSet;
use std::path::Path;

use syn::punctuated::Punctuated;
use syn::visit::Visit;

use crate::source_scan::{is_test_only, parse_file_at};

/// The method calls that register routes; `Router::route(r, path, h)` is the same call.
const REGISTRATION_CALLS: [&str; 7] = [
    ".route(",
    ".nest(",
    ".nest_service(",
    ".merge(",
    ".route_service(",
    ".fallback(",
    ".fallback_service(",
];

/// The path of a registered route, as far as the source states it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutePath {
    /// A string literal.
    Literal(String),
    /// A named constant (`NAME`, `module::NAME`, `module::NAME.path`); the name.
    Const(String),
    /// A variable or any other expression, which the scan cannot resolve; a description.
    Dynamic(String),
}

impl RoutePath {
    /// The literal path, when the source states one.
    pub fn literal(&self) -> Option<&str> {
        match self {
            RoutePath::Literal(path) => Some(path),
            RoutePath::Const(_) | RoutePath::Dynamic(_) => None,
        }
    }
}

/// Which `Router` method registered something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationKind {
    /// `route(path, method_router)`.
    Route,
    /// `nest(path, router)`.
    Nest,
    /// `nest_service(path, service)`.
    NestService,
    /// `merge(router)`.
    Merge,
    /// `route_service(path, service)`.
    RouteService,
    /// `fallback(handler)`.
    Fallback,
    /// `fallback_service(service)`.
    FallbackService,
}

impl RegistrationKind {
    /// The kind of the `Router` method `name` called with `args` arguments, if it is one.
    fn of_call(name: &str, args: usize) -> Option<Self> {
        match (name, args) {
            ("route", 2) => Some(Self::Route),
            ("nest", 2) => Some(Self::Nest),
            ("nest_service", 2) => Some(Self::NestService),
            ("merge", 1) => Some(Self::Merge),
            ("route_service", 2) => Some(Self::RouteService),
            ("fallback", 1) => Some(Self::Fallback),
            ("fallback_service", 1) => Some(Self::FallbackService),
            _ => None,
        }
    }

    /// Whether the call names a path as its first argument.
    fn has_path(self) -> bool {
        matches!(
            self,
            Self::Route | Self::Nest | Self::NestService | Self::RouteService
        )
    }
}

/// One handler of a registration: the HTTP method it answers and the function that answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandlerUse {
    /// `GET`, `POST`, ... or `ANY`; `None` when the method router is built by a function the
    /// scan does not follow.
    pub method: Option<String>,
    /// The last segment of the handler's path, `<closure>` or `<expression>`.
    pub handler: String,
}

/// One registration found in a production source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    /// The registering call.
    pub kind: RegistrationKind,
    /// The path, for the calls that take one.
    pub path: Option<RoutePath>,
    /// The handlers, with the methods of a `get(h).post(h2)` chain.
    pub handlers: Vec<HandlerUse>,
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct RouteScan {
    /// Every registration in production code, in source order.
    pub registrations: Vec<Registration>,
    /// Macro bodies that mention a registering call but do not parse as expressions.
    pub unreadable_macros: Vec<String>,
}

impl RouteScan {
    /// The scan of one parsed file.
    pub fn of_file(file: &syn::File) -> Self {
        let mut collector = Collector::default();
        collector.visit_file(file);
        collector.scan
    }

    /// The scan of the Rust file at `path`.
    pub fn of_path(path: &Path) -> Self {
        Self::of_file(&parse_file_at(path))
    }

    /// The `.route(` registrations.
    pub fn routes(&self) -> impl Iterator<Item = &Registration> {
        self.registrations
            .iter()
            .filter(|r| r.kind == RegistrationKind::Route)
    }

    /// The registrations of any kind that are not in `allowed`; a completeness check passes the
    /// documented kinds its file may register and fails on the rest.
    pub fn outside<'a>(
        &'a self,
        allowed: &'a [RegistrationKind],
    ) -> impl Iterator<Item = &'a Registration> {
        self.registrations
            .iter()
            .filter(|r| !allowed.contains(&r.kind))
    }

    /// The registrations whose path the scan could not read (a variable or another expression).
    pub fn dynamic_paths(&self) -> impl Iterator<Item = &Registration> {
        self.registrations
            .iter()
            .filter(|r| matches!(r.path, Some(RoutePath::Dynamic(_))))
    }

    /// Adds the findings of `other`.
    pub fn extend(&mut self, other: RouteScan) {
        self.registrations.extend(other.registrations);
        self.unreadable_macros.extend(other.unreadable_macros);
    }
}

#[derive(Default)]
struct Collector {
    scan: RouteScan,
}

impl Collector {
    fn record(&mut self, kind: RegistrationKind, args: &[&syn::Expr]) {
        let (path, handler_args) = if kind.has_path() {
            (Some(route_path(args[0])), &args[1..])
        } else {
            (None, args)
        };
        let mut handlers = Vec::new();
        if kind != RegistrationKind::Merge {
            for arg in handler_args {
                collect_handlers(arg, &mut handlers);
            }
        }
        self.scan.registrations.push(Registration {
            kind,
            path,
            handlers,
        });
    }
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if !is_test_only(&module.attrs) {
            syn::visit::visit_item_mod(self, module);
        }
    }

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if !is_test_only(&function.attrs) {
            syn::visit::visit_item_fn(self, function);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !is_test_only(&item.attrs) {
            syn::visit::visit_item_impl(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
        if !is_test_only(&function.attrs) {
            syn::visit::visit_impl_item_fn(self, function);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        // The receiver first, so a chain is recorded in source order.
        syn::visit::visit_expr_method_call(self, call);
        if let Some(kind) = RegistrationKind::of_call(&call.method.to_string(), call.args.len()) {
            let args: Vec<&syn::Expr> = call.args.iter().collect();
            self.record(kind, &args);
        }
    }

    // `Router::route(router, path, handler)`: the router is the first argument.
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        syn::visit::visit_expr_call(self, call);
        if let syn::Expr::Path(func) = &*call.func {
            let segments: Vec<_> = func.path.segments.iter().collect();
            if let [.., owner, name] = segments.as_slice() {
                let kind = RegistrationKind::of_call(
                    &name.ident.to_string(),
                    call.args.len().saturating_sub(1),
                );
                if let (true, Some(kind)) = (owner.ident == "Router", kind) {
                    let args: Vec<&syn::Expr> = call.args.iter().skip(1).collect();
                    self.record(kind, &args);
                }
            }
        }
    }

    // A macro body is read as comma-separated expressions; one that cannot be read that way and
    // mentions a registering call is recorded, so a guard test refuses it.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        match mac.parse_body_with(Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated) {
            Ok(exprs) => exprs.iter().for_each(|expr| self.visit_expr(expr)),
            Err(_) => {
                let body = mac.tokens.to_string().replace(' ', "");
                if REGISTRATION_CALLS.iter().any(|call| body.contains(call)) {
                    self.scan.unreadable_macros.push(mac.tokens.to_string());
                }
            }
        }
        syn::visit::visit_macro(self, mac);
    }
}

fn is_const_name(ident: &str) -> bool {
    ident.chars().any(|c| c.is_ascii_uppercase())
        && ident
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// The last segment of `expr` when it is a path.
fn last_segment(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        _ => None,
    }
}

fn route_path(expr: &syn::Expr) -> RoutePath {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(text),
            ..
        }) => RoutePath::Literal(text.value()),
        syn::Expr::Paren(inner) => route_path(&inner.expr),
        syn::Expr::Path(_) => match last_segment(expr) {
            Some(name) if is_const_name(&name) => RoutePath::Const(name),
            Some(name) => RoutePath::Dynamic(format!("variable {name}")),
            None => RoutePath::Dynamic("path".to_string()),
        },
        // `module::NAME.path`: a constant that carries its path in a field.
        syn::Expr::Field(field) => match last_segment(&field.base) {
            Some(name) if is_const_name(&name) => RoutePath::Const(name),
            _ => RoutePath::Dynamic("field".to_string()),
        },
        _ => RoutePath::Dynamic("expression".to_string()),
    }
}

/// The HTTP method an axum routing function (`get`, `post`, ...) answers.
fn verb(name: &str) -> Option<&'static str> {
    Some(match name {
        "get" => "GET",
        "post" => "POST",
        "put" => "PUT",
        "delete" => "DELETE",
        "patch" => "PATCH",
        "head" => "HEAD",
        "options" => "OPTIONS",
        "trace" => "TRACE",
        "any" => "ANY",
        _ => return None,
    })
}

fn handler_name(expr: &syn::Expr) -> String {
    match expr {
        syn::Expr::Path(_) => last_segment(expr).unwrap_or_default(),
        syn::Expr::Closure(_) => "<closure>".to_string(),
        _ => "<expression>".to_string(),
    }
}

/// The handlers of a method router expression: `get(h)`, `get(h).post(h2)`, and a call the scan
/// does not follow (`build().delete(h)`, whose base has no known method).
fn collect_handlers(expr: &syn::Expr, out: &mut Vec<HandlerUse>) {
    match expr {
        syn::Expr::MethodCall(call) => {
            collect_handlers(&call.receiver, out);
            if let (Some(method), [handler]) = (
                verb(&call.method.to_string()),
                call.args.iter().collect::<Vec<_>>().as_slice(),
            ) {
                out.push(HandlerUse {
                    method: Some(method.to_string()),
                    handler: handler_name(handler),
                });
            }
        }
        syn::Expr::Call(call) => {
            let name = last_segment(&call.func).unwrap_or_default();
            match (verb(&name), call.args.first()) {
                (Some(method), Some(handler)) => out.push(HandlerUse {
                    method: Some(method.to_string()),
                    handler: handler_name(handler),
                }),
                _ => out.push(HandlerUse {
                    method: None,
                    handler: name,
                }),
            }
        }
        other => out.push(HandlerUse {
            method: None,
            handler: handler_name(other),
        }),
    }
}

/// Which of `needles` the function `name` of `file` uses as an identifier in its signature or
/// body (a type, a function, a path segment, a name inside a macro); `None` when the file has
/// no production function of that name.
///
/// Limit: a helper the function calls is not followed, so a name used only inside the helper
/// is not reported.
pub fn names_used_by_fn(
    file: &syn::File,
    name: &str,
    needles: &[&str],
) -> Option<BTreeSet<String>> {
    struct Find<'a, 'ast> {
        name: &'a str,
        found: Option<&'ast syn::ItemFn>,
    }
    impl<'ast> Visit<'ast> for Find<'_, 'ast> {
        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if function.sig.ident == self.name
                && !is_test_only(&function.attrs)
                && self.found.is_none()
            {
                self.found = Some(function);
            } else {
                syn::visit::visit_item_fn(self, function);
            }
        }
    }

    struct Names<'a> {
        needles: &'a [&'a str],
        used: BTreeSet<String>,
    }
    impl<'ast> Visit<'ast> for Names<'_> {
        fn visit_ident(&mut self, ident: &'ast syn::Ident) {
            let text = ident.to_string();
            if self.needles.contains(&text.as_str()) {
                self.used.insert(text);
            }
        }

        // A name inside a macro body counts; a string that merely mentions it counts too, so
        // the check fails closed.
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let body = mac.tokens.to_string();
            for word in body.split(|c: char| !c.is_alphanumeric() && c != '_') {
                if self.needles.contains(&word) {
                    self.used.insert(word.to_string());
                }
            }
            syn::visit::visit_macro(self, mac);
        }
    }

    let mut find = Find { name, found: None };
    find.visit_file(file);
    let function = find.found?;
    let mut names = Names {
        needles,
        used: BTreeSet::new(),
    };
    names.visit_item_fn(function);
    Some(names.used)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(source: &str) -> RouteScan {
        RouteScan::of_file(&syn::parse_str::<syn::File>(source).expect("the fixture parses"))
    }

    fn handler(method: &str, name: &str) -> HandlerUse {
        HandlerUse {
            method: Some(method.to_string()),
            handler: name.to_string(),
        }
    }

    #[test]
    fn a_literal_route_lists_the_methods_of_its_chain() {
        let found = scan(
            r#"fn f() { r.route("/a", get(show).post(create)).route("/b", axum::routing::delete(rm)); }"#,
        );

        let routes: Vec<_> = found.routes().collect();

        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].path, Some(RoutePath::Literal("/a".to_string())));
        assert_eq!(
            routes[0].handlers,
            [handler("GET", "show"), handler("POST", "create")]
        );
        assert_eq!(routes[1].path, Some(RoutePath::Literal("/b".to_string())));
        assert_eq!(routes[1].handlers, [handler("DELETE", "rm")]);
    }

    #[test]
    fn a_named_constant_path_is_resolved_to_its_name() {
        let found = scan(
            "fn f() { r.route(policy_gate::DEPLOY.path, post(h)).route(super::WS_UPGRADE_PATH, get(w)); }",
        );

        let paths: Vec<_> = found.routes().map(|r| r.path.clone().unwrap()).collect();

        assert_eq!(
            paths,
            [
                RoutePath::Const("DEPLOY".to_string()),
                RoutePath::Const("WS_UPGRADE_PATH".to_string())
            ]
        );
    }

    #[test]
    fn a_variable_or_computed_path_is_flagged_dynamic() {
        let found =
            scan(r#"fn f(p: &str) { r.route(p, get(h)).route(&format!("/{p}"), get(h)); }"#);

        assert_eq!(found.dynamic_paths().count(), 2);
    }

    #[test]
    fn nest_merge_service_and_fallback_calls_are_registrations() {
        let found = scan(
            r#"fn f() { r.nest("/n", inner).merge(other).route_service("/s", svc)
                .fallback(missing).fallback_service(files); }"#,
        );

        let kinds: Vec<_> = found.registrations.iter().map(|r| r.kind).collect();

        assert_eq!(
            kinds,
            [
                RegistrationKind::Nest,
                RegistrationKind::Merge,
                RegistrationKind::RouteService,
                RegistrationKind::Fallback,
                RegistrationKind::FallbackService
            ]
        );
    }

    #[test]
    fn nest_service_is_a_registration_with_a_path_also_inside_a_macro() {
        let found =
            scan(r#"fn f() { r.nest_service("/files", svc); mount!(r.nest_service("/m", s)); }"#);

        assert_eq!(found.registrations.len(), 2);
        assert!(found
            .registrations
            .iter()
            .all(|r| r.kind == RegistrationKind::NestService));
        assert_eq!(
            found.registrations[0].path,
            Some(RoutePath::Literal("/files".to_string()))
        );
        let unreadable = scan(r#"fn f() { weird!(=> r.nest_service("/x", s)); }"#);
        assert_eq!(unreadable.unreadable_macros.len(), 1);
    }

    #[test]
    fn every_registration_kind_is_flagged_unless_it_is_allowed() {
        let found = scan(
            r#"fn f() { r.route("/a", get(h)).nest("/n", i).nest_service("/ns", s).merge(o)
                .route_service("/s", v).fallback(m).fallback_service(x); }"#,
        );

        assert_eq!(found.outside(&[]).count(), 7);
        let allowed = [RegistrationKind::Merge, RegistrationKind::FallbackService];
        let flagged: Vec<_> = found.outside(&allowed).map(|r| r.kind).collect();
        assert_eq!(
            flagged,
            [
                RegistrationKind::Route,
                RegistrationKind::Nest,
                RegistrationKind::NestService,
                RegistrationKind::RouteService,
                RegistrationKind::Fallback
            ]
        );
    }

    #[test]
    fn a_method_with_another_arity_is_not_a_registration() {
        let found = scan("fn f() { stats.merge(a, b); list.route(); map.nest(1); }");

        assert!(found.registrations.is_empty());
    }

    #[test]
    fn test_only_code_is_not_scanned() {
        let found = scan(
            r#"
            #[cfg(test)] mod probes { fn f() { r.route("/mod", get(h)); } }
            #[test] fn t() { r.route("/test", get(h)); }
            struct S;
            #[cfg(test)] impl S { fn f() { r.route("/impl", get(h)); } }
            impl S { #[cfg(test)] fn g() { r.route("/method", get(h)); } fn live() { r.route("/live", get(h)); } }
            fn real() { r.route("/real", get(h)); }
            "#,
        );

        let paths: Vec<_> = found
            .routes()
            .filter_map(|r| r.path.as_ref()?.literal())
            .collect();

        assert_eq!(paths, ["/live", "/real"]);
    }

    #[test]
    fn a_registration_inside_a_macro_body_is_found() {
        let found = scan(r#"fn f() { mount!(app.route("/in-macro", get(h)), other()); }"#);

        assert_eq!(found.routes().count(), 1);
        assert!(found.unreadable_macros.is_empty());
    }

    #[test]
    fn a_macro_that_registers_a_route_but_does_not_parse_is_flagged() {
        let found = scan(r#"fn f() { weird!(=> app.route("/hidden", h)); fine!(1 + 2); }"#);

        assert_eq!(found.unreadable_macros.len(), 1);
    }

    #[test]
    fn the_associated_function_form_is_a_registration() {
        let found = scan(r#"fn f() { Router::route(Router::new(), "/ufcs", get(h)); }"#);

        let routes: Vec<_> = found.routes().collect();

        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].path,
            Some(RoutePath::Literal("/ufcs".to_string()))
        );
        assert_eq!(routes[0].handlers, [handler("GET", "h")]);
    }

    #[test]
    fn a_method_router_built_elsewhere_is_listed_without_its_get() {
        let found = scan(r#"fn f() { r.route("/a", ask_routes("").delete(stop)); }"#);

        let routes: Vec<_> = found.routes().collect();

        assert_eq!(
            routes[0].handlers,
            [
                HandlerUse {
                    method: None,
                    handler: "ask_routes".to_string()
                },
                handler("DELETE", "stop")
            ]
        );
    }

    #[test]
    fn a_function_reports_the_listed_names_it_uses() {
        let file = syn::parse_str::<syn::File>(
            r#"
            async fn page(State(s): State<Gw>) -> String { helper(); format!("{}", caller_of(1)) }
            async fn clean() -> &'static str { "<html></html>" }
            #[test] fn page_in_test() {}
            "#,
        )
        .unwrap();
        let needles = ["State", "HeaderMap", "caller_of"];

        let page = names_used_by_fn(&file, "page", &needles).unwrap();
        let clean = names_used_by_fn(&file, "clean", &needles).unwrap();

        assert_eq!(page.into_iter().collect::<Vec<_>>(), ["State", "caller_of"]);
        assert!(clean.is_empty());
        assert!(names_used_by_fn(&file, "missing", &needles).is_none());
        assert!(names_used_by_fn(&file, "page_in_test", &needles).is_none());
    }
}

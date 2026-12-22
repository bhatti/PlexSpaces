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

//! Tests of the namespace authorization of the process group registry: the caller's own
//! context namespace and the namespace of a member actor.

use super::super::*;
use super::*;

/// An authenticated caller of the test tenant in `namespace` holding `held`.
fn caller(namespace: &str, held: &[&str]) -> RequestContext {
    let mut skeleton =
        RequestContext::new_without_auth(TEST_TENANT.to_string(), namespace.to_string());
    skeleton.allowed_namespaces = held.iter().map(|n| n.to_string()).collect();
    RequestContext::from_auth(skeleton, true, None).unwrap()
}

fn member_in(namespace: &str) -> ActorId {
    ActorId::new("member", "gen_server", namespace, TEST_NODE_ID).unwrap()
}

fn assert_permission_denied<T: std::fmt::Debug>(result: Result<T, ProcessGroupError>) {
    match result {
        Err(ProcessGroupError::PermissionDenied(message)) => {
            assert_eq!(
                message,
                plexspaces_common::RequestContextError::NamespaceNotAllowed.to_string()
            )
        }
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
}

#[tokio::test]
async fn a_restricted_caller_works_in_its_own_namespace_and_joins_its_own_members() {
    let registry = create_test_registry().await;
    let ctx = caller("ns-a", &["ns-a"]);

    registry.create_group(&ctx, "g").await.unwrap();
    registry
        .join_group(&ctx, "g", &member_in("ns-a"), vec![])
        .await
        .unwrap();

    assert_eq!(
        registry.get_members(&ctx, "g").await.unwrap(),
        [member_in("ns-a")]
    );
    assert_eq!(
        registry.get_local_members(&ctx, "g").await.unwrap().len(),
        1
    );
    assert_eq!(registry.list_groups(&ctx).await.unwrap().len(), 1);
    registry
        .leave_group(&ctx, "g", &member_in("ns-a"))
        .await
        .unwrap();
    registry.delete_group(&ctx, "g").await.unwrap();
}

#[tokio::test]
async fn a_member_of_a_namespace_outside_the_grant_is_refused_and_nothing_is_stored() {
    let registry = create_test_registry().await;
    let ctx = caller("ns-a", &["ns-a"]);
    registry.create_group(&ctx, "g").await.unwrap();

    assert_permission_denied(
        registry
            .join_group(&ctx, "g", &member_in("ns-b"), vec![])
            .await,
    );
    assert_permission_denied(registry.leave_group(&ctx, "g", &member_in("ns-b")).await);

    assert!(registry.get_members(&ctx, "g").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_restricted_caller_without_a_namespace_is_refused_by_every_operation() {
    let registry = create_test_registry().await;
    let ctx = caller("", &["ns-a"]);

    assert_permission_denied(registry.create_group(&ctx, "g").await);
    assert_permission_denied(registry.delete_group(&ctx, "g").await);
    assert_permission_denied(registry.get_members(&ctx, "g").await);
    assert_permission_denied(registry.get_local_members(&ctx, "g").await);
    assert_permission_denied(registry.list_groups(&ctx).await);
    assert_permission_denied(registry.recipients_for_publish(&ctx, "g", None).await);
    assert_permission_denied(
        registry
            .join_group(&ctx, "g", &member_in("ns-a"), vec![])
            .await,
    );
    assert_permission_denied(registry.leave_group(&ctx, "g", &member_in("ns-a")).await);
}

#[tokio::test]
async fn a_group_name_that_could_collide_with_a_member_key_is_refused() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();
    for invalid in [
        "",
        "a:member:x",
        "a:member",
        "x:y:member:z",
        "line\nbreak",
        "tab\t",
    ] {
        assert!(
            matches!(
                registry.create_group(&ctx, invalid).await,
                Err(ProcessGroupError::InvalidGroupName(_))
            ),
            "{invalid:?}"
        );
    }
    let too_long = "g".repeat(256);
    assert!(matches!(
        registry.create_group(&ctx, too_long).await,
        Err(ProcessGroupError::InvalidGroupName(_))
    ));
    registry
        .create_group(&ctx, "config-updates_1")
        .await
        .unwrap();
    registry.create_group(&ctx, "g".repeat(255)).await.unwrap();
}

#[test]
fn the_group_name_rule_accepts_a_member_like_word_and_refuses_a_member_segment() {
    for valid in [
        "a:members",
        "member",
        "member:x",
        "a:memberx:b",
        "channel:guild__general",
    ] {
        assert!(validate_group_name(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "x:member:",
        "x:member",
        ":member:y",
        "a:member:b:member:c",
        "\0",
        "a\u{7f}",
    ] {
        assert!(
            matches!(
                validate_group_name(invalid),
                Err(ProcessGroupError::InvalidGroupName(_))
            ),
            "{invalid:?}"
        );
    }
}

#[test]
fn invisible_format_characters_are_refused_in_a_group_name() {
    // Bidirectional override, zero-width space and joiner, byte order mark, soft hyphen, tag.
    for invisible in [
        "\u{202e}g",
        "g\u{200b}",
        "g\u{200d}h",
        "\u{feff}g",
        "g\u{ad}",
        "g\u{e0041}",
    ] {
        assert!(
            matches!(
                validate_group_name(invisible),
                Err(ProcessGroupError::InvalidGroupName(_))
            ),
            "{invisible:?}"
        );
    }
    // Ordinary non-ASCII letters stay valid.
    assert!(validate_group_name("gruppe-größe-グループ").is_ok());
}

#[test]
fn look_alike_whitespace_and_selector_characters_are_refused_in_a_group_name() {
    // Pins the table of `is_invisible_char`: line and paragraph separators, the no-break and
    // ideographic spaces, variation selectors, Hangul fillers and the half-width filler.
    let refused = [
        ('\u{2028}', "line separator"),
        ('\u{2029}', "paragraph separator"),
        ('\u{a0}', "no-break space"),
        ('\u{3000}', "ideographic space"),
        ('\u{2003}', "em space"),
        ('\u{fe00}', "variation selector 1"),
        ('\u{fe0f}', "variation selector 16"),
        ('\u{e0100}', "variation selector 17"),
        ('\u{115f}', "Hangul choseong filler"),
        ('\u{1160}', "Hangul jungseong filler"),
        ('\u{3164}', "Hangul filler"),
        ('\u{ffa0}', "half-width Hangul filler"),
        ('\u{34f}', "combining grapheme joiner"),
        ('\u{2800}', "blank braille pattern"),
        ('\u{17b4}', "Khmer inherent vowel AQ"),
        ('\u{17b5}', "Khmer inherent vowel AA"),
        ('\u{180b}', "Mongolian free variation selector 1"),
        ('\u{180c}', "Mongolian free variation selector 2"),
        ('\u{180d}', "Mongolian free variation selector 3"),
        ('\u{fffc}', "object replacement character"),
    ];
    for (c, what) in refused {
        let name = format!("g{c}h");
        assert!(
            matches!(
                validate_group_name(&name),
                Err(ProcessGroupError::InvalidGroupName(_))
            ),
            "{what} U+{:04X}",
            c as u32
        );
    }
    // A plain space and the characters next to the ranges stay valid.
    for valid in [
        "a group",
        "g\u{fdff}h",
        "g\u{3163}h",
        "g\u{ffa1}h",
        "g\u{2027}h",
        "g\u{2801}h",
    ] {
        assert!(validate_group_name(valid).is_ok(), "{valid:?}");
    }
}

#[test]
fn the_member_segment_rule_covers_the_name_end_without_allocating_a_key() {
    for invalid in ["g:member", "g:member:", "a:member:b"] {
        assert!(
            matches!(
                validate_group_name(invalid),
                Err(ProcessGroupError::InvalidGroupName(_))
            ),
            "{invalid}"
        );
    }
    for valid in ["g:members", "member", "g:memberx", "g:member-x"] {
        assert!(validate_group_name(valid).is_ok(), "{valid}");
    }
}

#[tokio::test]
async fn every_operation_refuses_a_name_that_would_address_another_groups_member_key() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();
    let member = member_in(ctx.namespace());
    registry.create_group(&ctx, "g").await.unwrap();
    registry
        .join_group(&ctx, "g", &member, vec![])
        .await
        .unwrap();
    // The member key of `g` spelled as a group name.
    let forged = format!("g:member:{member}");
    let refused = |result: Result<(), ProcessGroupError>| {
        assert!(
            matches!(result, Err(ProcessGroupError::InvalidGroupName(_))),
            "{result:?}"
        );
    };

    refused(registry.delete_group(&ctx, &forged).await);
    refused(registry.join_group(&ctx, &forged, &member, vec![]).await);
    refused(registry.leave_group(&ctx, &forged, &member).await);
    refused(registry.create_group(&ctx, &forged).await.map(|_| ()));
    refused(registry.get_members(&ctx, &forged).await.map(|_| ()));
    refused(registry.get_local_members(&ctx, &forged).await.map(|_| ()));
    refused(
        registry
            .recipients_for_publish(&ctx, &forged, None)
            .await
            .map(|_| ()),
    );

    // The membership the forged delete would have removed is intact.
    assert_eq!(registry.get_members(&ctx, "g").await.unwrap(), [member]);
}

#[tokio::test]
async fn a_colon_namespaced_group_name_works_without_touching_a_shorter_group() {
    let registry = create_test_registry().await;
    let ctx = test_ctx();
    // `channel:{id}` and `user-session:{id}` are the names deployed guests use.
    for name in [
        "channel:guild__general",
        "user-session:alice",
        "member:x",
        "member",
    ] {
        registry.create_group(&ctx, name).await.unwrap();
    }
    // The member of the colon-named group is not a member of the group named by its prefix.
    registry.create_group(&ctx, "channel").await.unwrap();
    registry
        .join_group(
            &ctx,
            "channel:guild__general",
            &member_in(ctx.namespace()),
            vec![],
        )
        .await
        .unwrap();
    assert!(registry
        .get_members(&ctx, "channel")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        registry
            .get_members(&ctx, "channel:guild__general")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_wildcard_holder_and_an_unauthenticated_context_reach_any_namespace() {
    let registry = create_test_registry().await;

    for ctx in [caller("ns-a", &["*"]), test_ctx()] {
        let ctx = ctx.with_namespace("ns-a".to_string());
        registry.create_group(&ctx, "g").await.unwrap();
        registry
            .join_group(&ctx, "g", &member_in("ns-b"), vec![])
            .await
            .unwrap();
        assert_eq!(
            registry.get_members(&ctx, "g").await.unwrap(),
            [member_in("ns-b")]
        );
        registry.delete_group(&ctx, "g").await.unwrap();
    }
}

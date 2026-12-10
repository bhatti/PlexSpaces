#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Rewrites the buf-generated Rust files in place, once per `make proto-buf`, so the committed
# code is exactly what is compiled (crates/proto/build.rs only verifies the result).
#   1. drops `Copy` from derives: message types hold non-Copy fields (Duration, Timestamp);
#   2. maps `::prost_types::Empty` to `()`;
#   3. gates each `include!("plexspaces.*")` of a tonic file behind the `grpc` feature, so
#      message-only users do not pull transport dependencies.
# Idempotent: running it on processed files changes nothing.
set -euo pipefail

dir="${1:?usage: postprocess-proto.sh <generated dir>}"
[ -d "$dir" ] || { echo "no such directory: $dir" >&2; exit 1; }

find "$dir" -name '*.rs' -print0 | xargs -0 perl -i -e '
    my $gate = q{#[cfg(feature = "grpc")]};
    my $previous_is_gate = 0;
    while (my $line = <>) {
        if ($line =~ /^\s*\Q$gate\E\s*$/) {
            next if $previous_is_gate;      # collapse repeated gates
            $previous_is_gate = 1;
            print $line;
            next;
        }
        $line =~ s/, ?Copy,/,/g;
        $line =~ s/, Copy\)/)/g;
        $line =~ s/\(Copy,/(/g;
        $line =~ s/\(Copy\)/()/g;
        $line =~ s/::prost_types::Empty/()/g;
        if ($line =~ /^\s*include!\("plexspaces\./ && !$previous_is_gate) {
            print $gate, "\n";
        }
        print $line;
        $previous_is_gate = 0;
    } continue {
        $previous_is_gate = 0 if eof;
        close ARGV if eof;
    }
'

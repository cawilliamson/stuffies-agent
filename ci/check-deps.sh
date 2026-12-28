#!/usr/bin/env bash
# dependency-rule gate. see crates/stuffies-agent-daemon/tests/specs/engineering_constraints.rs.
set -euo pipefail

fail() { echo "check-deps: $*" >&2; exit 1; }

# every check below shells out to cargo, and a missing cargo makes each `if ... | grep`
# evaluate false rather than fail. refuse to report ok without a toolchain.
command -v cargo >/dev/null 2>&1 || fail "cargo not found; run inside the devshell"

# sa-core must not pull in a terminal crate. it does use reqwest (and so hyper) for the
# model client; the ban on http *servers* belongs to sa-web at v2.0.
if cargo tree -p sa-core | grep -qE 'ratatui|crossterm'; then
  fail "sa-core depends on a terminal crate"
fi

# sa-proto must stay serde-only: no workspace crates, no tokio, no terminal, no http.
# a deny-list, not an allow-list: serde's own transitive tree is not our business.
if cargo tree -p sa-proto --edges normal | tail -n +2 \
    | grep -qE 'sa-(core|daemon|client|paths) v|stuffies-agent-(client|daemon) v|tokio v|ratatui|crossterm|hyper v|axum'; then
  cargo tree -p sa-proto --edges normal
  fail "sa-proto depends on a workspace crate, tokio, a terminal or an http stack"
fi

# the daemon must not depend on a terminal crate.
if cargo tree -p stuffies-agent-daemon | grep -qE 'ratatui|crossterm'; then
  fail "the daemon depends on a terminal crate"
fi

# the client is a disposable front end: it must not link the daemon. the two sides of the
# repository meet at the wire, not at a crate boundary.
if cargo tree -p stuffies-agent-client | grep -qE 'sa-daemon|stuffies-agent-daemon'; then
  fail "the client links the daemon"
fi

# sa-tui is a view: it must not reach the daemon or the engine directly.
if cargo metadata --no-deps --format-version 1 | grep -q '"name":"sa-tui"'; then
  if cargo tree -p sa-tui | grep -qE 'stuffies-agent-daemon|sa-core'; then
    fail "sa-tui depends on the daemon or the engine"
  fi
fi

# sa-web is optional until v2.0.
if cargo metadata --no-deps --format-version 1 | grep -q '"name":"sa-web"'; then
  if cargo tree -p sa-web | grep -qE 'stuffies-agent-daemon|ratatui|crossterm'; then
    fail "sa-web depends on the daemon or a terminal crate"
  fi
fi

echo "check-deps: ok"

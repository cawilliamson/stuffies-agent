#!/usr/bin/env bash
# the pre-commit gate: every check the project requires, in one command.
#
# run it before committing. a red gate means do not commit.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n==> %s\n' "$1"; }

step "format"
cargo fmt --check

step "clippy"
cargo clippy --all-targets --all-features --locked -- -D warnings

# the code documents itself: missing_docs is denied in the workspace lints and
# rustdoc warns are errors here, so a public item without a doc comment or a broken
# intra-doc link is a red gate.
step "docs"
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

step "test"
cargo test --workspace --locked

step "llm parity"
cargo build -p sa --locked
python3 ./ci/parity.py

step "dependencies"
./ci/check-deps.sh

step "unused dependencies"
if ! command -v cargo-machete >/dev/null 2>&1; then
  echo "gate: cargo-machete not found. run inside the devShell:" >&2
  echo "      nix develop -c ./ci/gate.sh" >&2
  exit 1
fi
cargo machete

step "outdated"
if ! command -v cargo-outdated >/dev/null 2>&1; then
  echo "gate: cargo-outdated not found. run inside the devShell:" >&2
  echo "      nix develop -c ./ci/gate.sh" >&2
  exit 1
fi
# every dependency stays current (design.md: nothing is kept for compatibility). the ignore
# is deliberate: rig-core speaks reqwest 0.12 while rmcp speaks 0.13, so both are in the
# tree on purpose and neither can be bumped on its own.
cargo outdated --workspace --root-deps-only --exit-code 1 --ignore reqwest

step "anti-patterns"
if ! command -v ast-grep >/dev/null 2>&1; then
  echo "gate: ast-grep not found. run inside the devShell:" >&2
  echo "      nix develop -c ./ci/gate.sh" >&2
  exit 1
fi
ast-grep scan --config sgconfig.yml

step "complexity"
./ci/complexity.sh

step "supply chain"
cargo deny check

printf '\ngate: ok\n'

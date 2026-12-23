# sa

A daemon-first coding agent. A long-lived daemon owns session state; the terminal client,
one-shot CLI and web surface are disposable clients of it.

Behaviour is specified by the tests: every scenario is a `#[tokio::test]` whose doc comment
carries the requirement it checks, in `crates/sa-daemon/tests/specs/`. A claim the code does
not meet is a red build rather than a document nobody re-reads. The reasoning behind it is in
`docs/design.md`, and the work not yet built is in `docs/changes/`.

Build with `cargo build`, test with `cargo test`, and run the full gate with `./ci/gate.sh`.

The wire requests `sa` and `pi` send to the model are captured against a local mock by
`python3 ./ci/parity.py`; committed goldens live under `ci/parity/golden/` and
`--accept` updates them after review.

Configuration is daemon-local under `$XDG_CONFIG_HOME/stuffies-agent`; nothing is written into a
workspace.

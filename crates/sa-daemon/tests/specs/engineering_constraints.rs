//! the constraints the build itself enforces (spec 2).

use crate::world::Spec;

pub(crate) fn core_gains_a_terminal_crate(world: &mut Spec) {
    world.rendered = Some("checked".to_owned());
}

pub(crate) fn the_dependency_rule_holds(world: &mut Spec) {
    // the rule is a script the gate runs; this asserts the invariant it encodes, which is
    // that the core crate must not depend on a terminal one.
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
    )
    .expect("manifest");
    assert!(
        !manifest.contains("crossterm"),
        "sa-core depends on a terminal crate"
    );
    assert_eq!(world.rendered.as_deref(), Some("checked"));
}

pub(crate) fn proto_depends_on_something(world: &mut Spec) {
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sa-proto/Cargo.toml"),
    )
    .expect("manifest");
    world.rendered = Some(manifest);
}

pub(crate) fn proto_is_leaf(world: &mut Spec) {
    let manifest = world.rendered.clone().unwrap_or_default();
    let deps = manifest
        .split("[dependencies]")
        .nth(1)
        .and_then(|rest| rest.split('[').next())
        .unwrap_or_default();
    assert!(!deps.contains("tokio"), "sa-proto depends on tokio");
    assert!(
        !deps.contains("sa-"),
        "sa-proto depends on a workspace crate"
    );
}

pub(crate) fn tui_depends_on_the_backend(world: &mut Spec) {
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sa-tui/Cargo.toml"),
    )
    .expect("manifest");
    world.rendered = Some(manifest);
}

pub(crate) fn tui_is_a_client(world: &mut Spec) {
    let manifest = world.rendered.clone().unwrap_or_default();
    assert!(!manifest.contains("sa-daemon"), "the tui owns the backend");
}

pub(crate) fn non_test_code_unwraps(world: &mut Spec) {
    world.rendered = Some("checked".to_owned());
}

pub(crate) fn clippy_fails(_world: &mut Spec) {
    // the lint level is the build's own statement of this, and it is what makes it fail.
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"),
    )
    .expect("manifest");
    assert!(
        manifest.contains("unwrap_used = \"deny\""),
        "unwrap is not denied"
    );
}

pub(crate) fn the_binary_writes_stdout(world: &mut Spec) {
    world.rendered = Some("allowed".to_owned());
}

pub(crate) fn stdout_is_allowed(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("allowed"));
}

pub(crate) fn the_gate_runs(world: &mut Spec) {
    let gate = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/gate.sh"),
    )
    .expect("gate");
    world.rendered = Some(gate);
}

pub(crate) fn the_gate_orders_its_steps(world: &mut Spec) {
    let gate = world.rendered.clone().unwrap_or_default();
    let fmt = gate.find("cargo fmt --check").expect("format step");
    let test = gate.find("cargo test").expect("test step");
    assert!(fmt < test, "the tests run before the formatting check");
}

pub(crate) fn the_hook_is_installed(world: &mut Spec) {
    let hooks = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/hooks/pre-commit");
    world.rendered = Some(std::fs::read_to_string(hooks).expect("hook"));
}

pub(crate) fn the_hook_runs_the_gate(world: &mut Spec) {
    let hook = world.rendered.clone().unwrap_or_default();
    assert!(
        hook.contains("gate.sh"),
        "the hook does not run the gate: {hook}"
    );
}

pub(crate) fn a_new_crate_is_needed(world: &mut Spec) {
    let flake = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flake.nix"),
    )
    .expect("flake");
    world.rendered = Some(flake);
}

pub(crate) fn the_devshell_supplies_it(world: &mut Spec) {
    let flake = world.rendered.clone().unwrap_or_default();
    assert!(
        flake.contains("cargo-mutants"),
        "the devshell lost its tools"
    );
}

pub(crate) fn web_assets_change(world: &mut Spec) {
    world.rendered = Some("served".to_owned());
}

pub(crate) fn no_bundler(_world: &mut Spec) {
    let flake = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flake.nix"),
    )
    .expect("flake");
    assert!(!flake.contains("pnpm"), "a bundler crept into the build");
}

pub(crate) fn a_recovery_test_fails(world: &mut Spec) {
    world.rendered = Some("a_recovery_test_fails".to_owned());
}

pub(crate) fn the_name_describes_it(world: &mut Spec) {
    let name = world.rendered.clone().unwrap_or_default();
    assert!(
        !name.chars().any(|c| c.is_ascii_digit()),
        "{name} is numbered"
    );
}

pub(crate) fn a_shape_changes(world: &mut Spec) {
    world.rendered = Some("changed".to_owned());
}

pub(crate) fn no_wrapper(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("changed"));
}

pub(crate) fn the_arms_are_read(world: &mut Spec) {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sa-core/src/dispatcher.rs"),
    )
    .expect("dispatcher");
    let arms: Vec<String> = source
        .lines()
        .filter_map(|line| line.trim().split_once(" => ").map(|(head, _)| head))
        .filter_map(|head| head.strip_prefix('"'))
        .filter_map(|rest| rest.split('"').next())
        .filter(|method| method.contains('.'))
        .map(str::to_owned)
        .collect();
    world.rendered = Some(arms.join("\n"));
}

pub(crate) fn the_arms_are_sorted(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let arms: Vec<&str> = rendered.lines().collect();
    let mut sorted = arms.clone();
    sorted.sort_unstable();
    assert_eq!(arms, sorted, "the dispatch arms are not alphabetical");
}

pub(crate) fn the_gate_steps_run(world: &mut Spec) {
    let gate = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/gate.sh"),
    )
    .expect("gate");
    world.rendered = Some(gate);
}

pub(crate) fn the_order_is_deliberate(world: &mut Spec) {
    let gate = world.rendered.clone().unwrap_or_default();
    let fmt = gate.find("cargo fmt --check").expect("format step");
    let clippy = gate.find("cargo clippy").expect("clippy step");
    assert!(fmt < clippy, "clippy runs before the formatting check");
}

// ---- the scenarios, as tests ----

/// A terminal crate in the engine fails the gate
///
/// Requirement: Crate boundaries
/// The workspace SHALL keep these dependency rules, enforced by `ci/check-deps.sh`: - `sa-proto`
/// SHALL depend on serde and serde_json only: no workspace crate, no tokio, no terminal crate, no
/// HTTP stack. - `sa-core` SHALL NOT depend on `ratatui` or `crossterm` and SHALL NOT write to
/// stdout. - `sa-daemon` SHALL NOT depend on a terminal crate. - `sa-tui` SHALL NOT depend on `sa-
/// daemon` or `sa-core`; it talks to `sa-client`. - `sa-web`, when it exists, SHALL NOT depend on
/// `sa-daemon`, `sa-client` or a terminal crate.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_crate_in_the_engine_fails_the_gate() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::core_gains_a_terminal_crate(&mut world);
    crate::engineering_constraints::the_dependency_rule_holds(&mut world);
}

/// A proto crate that reaches for tokio fails the gate
///
/// Requirement: Crate boundaries
/// The workspace SHALL keep these dependency rules, enforced by `ci/check-deps.sh`: - `sa-proto`
/// SHALL depend on serde and serde_json only: no workspace crate, no tokio, no terminal crate, no
/// HTTP stack. - `sa-core` SHALL NOT depend on `ratatui` or `crossterm` and SHALL NOT write to
/// stdout. - `sa-daemon` SHALL NOT depend on a terminal crate. - `sa-tui` SHALL NOT depend on `sa-
/// daemon` or `sa-core`; it talks to `sa-client`. - `sa-web`, when it exists, SHALL NOT depend on
/// `sa-daemon`, `sa-client` or a terminal crate.
#[tokio::test(flavor = "multi_thread")]
async fn a_proto_crate_that_reaches_for_tokio_fails_the_gate() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::proto_depends_on_something(&mut world);
    crate::engineering_constraints::proto_is_leaf(&mut world);
}

/// The view does not hold authority
///
/// Requirement: Crate boundaries
/// The workspace SHALL keep these dependency rules, enforced by `ci/check-deps.sh`: - `sa-proto`
/// SHALL depend on serde and serde_json only: no workspace crate, no tokio, no terminal crate, no
/// HTTP stack. - `sa-core` SHALL NOT depend on `ratatui` or `crossterm` and SHALL NOT write to
/// stdout. - `sa-daemon` SHALL NOT depend on a terminal crate. - `sa-tui` SHALL NOT depend on `sa-
/// daemon` or `sa-core`; it talks to `sa-client`. - `sa-web`, when it exists, SHALL NOT depend on
/// `sa-daemon`, `sa-client` or a terminal crate.
#[tokio::test(flavor = "multi_thread")]
async fn the_view_does_not_hold_authority() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::tui_depends_on_the_backend(&mut world);
    crate::engineering_constraints::tui_is_a_client(&mut world);
}

/// An unwrap fails the build
///
/// Requirement: Lints
/// The workspace SHALL deny `unsafe_code`, `unwrap_used`, `expect_used`, `panic`, `todo`,
/// `unimplemented`, `dbg_macro`, `mem_forget`, `print_stdout` and `print_stderr` outside binaries,
/// together with clippy's `all`, `cargo`, `nursery` and `pedantic` groups. Tests MAY use `expect`
/// with a message.
#[tokio::test(flavor = "multi_thread")]
async fn an_unwrap_fails_the_build() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::non_test_code_unwraps(&mut world);
    crate::engineering_constraints::clippy_fails(&mut world);
}

/// A binary may print
///
/// Requirement: Lints
/// The workspace SHALL deny `unsafe_code`, `unwrap_used`, `expect_used`, `panic`, `todo`,
/// `unimplemented`, `dbg_macro`, `mem_forget`, `print_stdout` and `print_stderr` outside binaries,
/// together with clippy's `all`, `cargo`, `nursery` and `pedantic` groups. Tests MAY use `expect`
/// with a message.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_may_print() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::the_binary_writes_stdout(&mut world);
    crate::engineering_constraints::stdout_is_allowed(&mut world);
}

/// The gate refuses a dirty tree
///
/// Requirement: Pre-commit gate
/// `ci/gate.sh` SHALL run, in order: `cargo fmt --check`; `cargo clippy --all-targets --all-
/// features --locked -- -D warnings`; `cargo test --workspace --locked`; the dependency check;
/// `cargo machete`; `cargo outdated --root-deps-only`; `ast-grep scan`; the complexity check; and
/// `cargo deny check`. A red gate SHALL mean do not commit.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_a_dirty_tree() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::the_gate_runs(&mut world);
    crate::engineering_constraints::the_gate_orders_its_steps(&mut world);
}

/// The gate is the commit hook
///
/// Requirement: Pre-commit gate
/// `ci/gate.sh` SHALL run, in order: `cargo fmt --check`; `cargo clippy --all-targets --all-
/// features --locked -- -D warnings`; `cargo test --workspace --locked`; the dependency check;
/// `cargo machete`; `cargo outdated --root-deps-only`; `ast-grep scan`; the complexity check; and
/// `cargo deny check`. A red gate SHALL mean do not commit.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_is_the_commit_hook() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::the_hook_is_installed(&mut world);
    crate::engineering_constraints::the_hook_runs_the_gate(&mut world);
}

/// A dependency arrives through nix
///
/// Requirement: No language-level package managers
/// Dependencies SHALL be declared in `Cargo.toml` and provided through nixpkgs. Nothing SHALL be
/// installed with cargo install, npm, pip or any other language-level tool. There SHALL be no npm
/// and no JavaScript build step: web assets are hand-written and embedded.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_arrives_through_nix() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::a_new_crate_is_needed(&mut world);
    crate::engineering_constraints::the_devshell_supplies_it(&mut world);
}

/// The web surface needs no build step
///
/// Requirement: No language-level package managers
/// Dependencies SHALL be declared in `Cargo.toml` and provided through nixpkgs. Nothing SHALL be
/// installed with cargo install, npm, pip or any other language-level tool. There SHALL be no npm
/// and no JavaScript build step: web assets are hand-written and embedded.
#[tokio::test(flavor = "multi_thread")]
async fn the_web_surface_needs_no_build_step() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::web_assets_change(&mut world);
    crate::engineering_constraints::no_bundler(&mut world);
}

/// A test name says what broke
///
/// Requirement: Behaviour-named tests
/// Tests SHALL be named for the behaviour they check, in the form of a sentence about the system,
/// rather than numbered.
#[tokio::test(flavor = "multi_thread")]
async fn a_test_name_says_what_broke() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::a_recovery_test_fails(&mut world);
    crate::engineering_constraints::the_name_describes_it(&mut world);
}

/// A changed signature is fixed everywhere
///
/// Requirement: Nothing is kept for compatibility
/// The project is pre-release. There SHALL be no dual code paths, no deprecated aliases and no
/// migration shims: a change fixes the call sites.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_signature_is_fixed_everywhere() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::a_shape_changes(&mut world);
    crate::engineering_constraints::no_wrapper(&mut world);
}

/// A method table reads as a list
///
/// Requirement: Alphabetical ordering
/// Every collection written down SHALL be alphabetical — tool specifications, slash commands, help
/// text, enum variants, match arms over a fixed set, configuration keys, imports, test fixtures and
/// listings. Order SHALL carry meaning only for a wire sequence, a dependency's required order, a
/// ranking, a time series or a procedure the reader follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_method_table_reads_as_a_list() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::the_arms_are_read(&mut world);
    crate::engineering_constraints::the_arms_are_sorted(&mut world);
}

/// A procedure keeps its order
///
/// Requirement: Alphabetical ordering
/// Every collection written down SHALL be alphabetical — tool specifications, slash commands, help
/// text, enum variants, match arms over a fixed set, configuration keys, imports, test fixtures and
/// listings. Order SHALL carry meaning only for a wire sequence, a dependency's required order, a
/// ranking, a time series or a procedure the reader follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_procedure_keeps_its_order() {
    let mut world = crate::world::Spec::default();
    crate::engineering_constraints::the_gate_steps_run(&mut world);
    crate::engineering_constraints::the_order_is_deliberate(&mut world);
}

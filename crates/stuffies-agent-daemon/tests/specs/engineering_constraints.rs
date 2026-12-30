//! the constraints the build itself enforces.

use crate::world::Spec;

pub(crate) fn the_dependency_rule_holds(_world: &mut Spec) {
    // the rule is a script the gate runs; this asserts the invariant it encodes, which is
    // that the core crate must not depend on a terminal one.
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sa-core/Cargo.toml"),
    )
    .expect("manifest");
    assert!(
        !manifest.contains("crossterm") && !manifest.contains("ratatui"),
        "sa-core depends on a terminal crate"
    );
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
    assert!(
        !manifest.contains("stuffies-agent-daemon"),
        "the tui owns the backend"
    );
}

pub(crate) fn clippy_fails(_world: &mut Spec) {
    // the lint level is the build's own statement of this, and it is what makes it fail.
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"),
    )
    .expect("manifest");
    assert!(
        manifest.contains("unsafe_code = \"forbid\""),
        "unsafe is not forbidden"
    );
    let clippy = manifest
        .split("[workspace.lints.clippy]")
        .nth(1)
        .and_then(|rest| rest.split('[').next())
        .unwrap_or_default();
    for lint in [
        "dbg_macro",
        "expect_used",
        "mem_forget",
        "panic",
        "print_stderr",
        "print_stdout",
        "todo",
        "unimplemented",
        "unwrap_used",
    ] {
        assert!(
            clippy.lines().any(|line| {
                let line = line.trim();
                line.starts_with(&format!("{lint} =")) && line.contains("\"deny\"")
            }),
            "{lint} is not denied"
        );
    }
    for group in ["all", "cargo", "nursery", "pedantic"] {
        assert!(
            clippy.contains(&format!("{group} = {{ level = \"deny\"")),
            "the {group} group is not denied"
        );
    }
}

fn compile(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../crates/{name}")),
    )
    .expect("source")
}

pub(crate) fn the_binary_writes_stdout(world: &mut Spec) {
    let main = compile("stuffies-agent-client/src/main.rs");
    world.rendered = Some(main.contains("clippy::print_stdout").to_string());
}

pub(crate) fn stdout_is_allowed(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("true"),
        "the user-facing binary may not print"
    );
    let manifest = compile("../Cargo.toml");
    assert!(
        manifest.contains("print_stdout = \"deny\""),
        "print_stdout is not denied outside binaries"
    );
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
    // the order the requirement names: each step found after the one before it.
    let order = [
        "cargo fmt --check",
        "cargo clippy",
        "cargo doc",
        "cargo test",
        "ci/check-deps.sh",
        "cargo machete",
        "cargo outdated",
        "ast-grep scan",
        "ci/complexity.sh",
        "cargo deny check",
    ];
    let mut at = 0usize;
    for step in order {
        let found = gate
            .get(at..)
            .and_then(|rest| rest.find(step))
            .unwrap_or_else(|| panic!("{step} is missing or out of order in the gate"));
        at = at.saturating_add(found).saturating_add(step.len());
    }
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
    // the devshell is where the tools come from, so it names them from nixpkgs rather than
    // leaving them to be installed by a language-level package manager.
    for tool in [
        "pkgs.cargo",
        "pkgs.cargo-deny",
        "pkgs.cargo-machete",
        "pkgs.clippy",
    ] {
        assert!(flake.contains(tool), "the devshell lost {tool}");
    }
}

pub(crate) fn a_rule_is_broken(world: &mut Spec) {
    // every script the gate runs, so an installer hiding in one is found.
    let ci = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci");
    let mut found = Vec::new();
    for path in std::fs::read_dir(ci)
        .expect("ci")
        .flatten()
        .map(|entry| entry.path())
    {
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in body.lines() {
            let line = line.trim();
            // a comment may name the rule it states; an invocation breaks it.
            if line.starts_with('#') {
                continue;
            }
            for installer in ["cargo install", "npm install", "pip install", "yarn add"] {
                if line.contains(installer) {
                    found.push(format!("{}: {line}", path.display()));
                }
            }
        }
    }
    world.rendered = Some(found.join("\n"));
}

pub(crate) fn no_installer_runs(world: &mut Spec) {
    let found = world.rendered.clone().unwrap_or_default();
    assert!(
        found.is_empty(),
        "a language-level package manager is installed with: {found}"
    );
}

pub(crate) fn web_assets_change(world: &mut Spec) {
    // any javascript project at all is the build step this rule forbids: the web assets are
    // hand-written and embedded, so nothing in the tree declares one.
    let mut manifests: Vec<String> = sources_named("package.json")
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let flake = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flake.nix"),
    )
    .expect("flake");
    if flake.contains("pnpm") || flake.contains("nodejs") {
        manifests.push("flake.nix".to_owned());
    }
    world.rendered = Some(manifests.join("\n"));
}

pub(crate) fn no_bundler(world: &mut Spec) {
    let found = world.rendered.clone().unwrap_or_default();
    assert!(found.is_empty(), "a javascript build crept in: {found}");
}

/// every rust source in the workspace, so a rule can be checked against all of it.
fn workspace_sources() -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        &mut out,
    );
    out
}

/// every file in the workspace with this name, whatever its extension, so a rule can be
/// checked against a manifest the build would otherwise never look at.
fn sources_named(name: &str) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, name: &str, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|dir| dir == "target") {
                    continue;
                }
                walk(&path, name, out);
            } else if path.file_name().is_some_and(|file| file == name) {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        name,
        &mut out,
    );
    out
}

/// every rust source file in a crate's library or binary, not the tests.
fn src_sources() -> Vec<std::path::PathBuf> {
    workspace_sources()
        .into_iter()
        .filter(|path| path.components().any(|part| part.as_os_str() == "src"))
        .collect()
}

pub(crate) fn a_recovery_test_fails(world: &mut Spec) {
    let mut names = Vec::new();
    for path in workspace_sources() {
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = body.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed != "#[test]" && !trimmed.starts_with("#[tokio::test") {
                continue;
            }
            for next in lines
                .get(index..lines.len().min(index.saturating_add(4)))
                .unwrap_or_default()
            {
                let Some(rest) = next.split("fn ").nth(1) else {
                    continue;
                };
                let name = rest.split('(').next().unwrap_or_default().trim();
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    names.push(name.to_owned());
                    break;
                }
            }
        }
    }
    world.rendered = Some(names.join("\n"));
}

pub(crate) fn the_name_describes_it(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let names: Vec<&str> = rendered.lines().collect();
    assert!(!names.is_empty(), "no test was found to name");
    for name in names {
        assert!(name.matches('_').count() >= 2, "{name} names no behaviour");
        assert!(
            !name.starts_with("test_") && name != "test",
            "{name} is numbered rather than named"
        );
    }
}

pub(crate) fn a_shape_changes(world: &mut Spec) {
    let shims: Vec<String> = src_sources()
        .into_iter()
        .filter_map(|path| {
            let body = std::fs::read_to_string(&path).ok()?;
            body.contains("#[deprecated")
                .then(|| path.display().to_string())
        })
        .collect();
    world.rendered = Some(shims.join("\n"));
}

pub(crate) fn no_wrapper(world: &mut Spec) {
    let shims = world.rendered.clone().unwrap_or_default();
    assert!(
        shims.is_empty(),
        "a deprecated shim is kept for compatibility: {shims}"
    );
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
    crate::engineering_constraints::a_rule_is_broken(&mut world);
    crate::engineering_constraints::no_installer_runs(&mut world);
}

/// The devshell is where the tools come from
///
/// Requirement: No language-level package managers
/// Dependencies SHALL be declared in `Cargo.toml` and provided through nixpkgs. Nothing SHALL be
/// installed with cargo install, npm, pip or any other language-level tool. There SHALL be no npm
/// and no JavaScript build step: web assets are hand-written and embedded.
#[tokio::test(flavor = "multi_thread")]
async fn the_devshell_is_where_the_tools_come_from() {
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

//! context and skills are read from the sa dir's context roots, never written.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::path::PathBuf;

use sa_core::workspace::{
    context_files_in, context_listing_in, context_roots_in, skills_in, CONTEXT_FILES,
};

fn root(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, body) in files {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
        std::fs::write(full, body).expect("write");
    }
    dir
}

fn names(files: &[sa_core::workspace::ContextFile]) -> Vec<String> {
    files.iter().map(|f| f.name.clone()).collect()
}

#[test]
fn all_four_pi_context_files_are_recognised() {
    assert_eq!(
        CONTEXT_FILES,
        [
            "PERSONALITY.md",
            "AGENTS.md",
            "RULES.md",
            "APPEND_SYSTEM.md"
        ]
    );

    let dir = root(&[
        ("PERSONALITY.md", "persona"),
        ("AGENTS.md", "project"),
        ("RULES.md", "rules"),
        ("APPEND_SYSTEM.md", "extra"),
    ]);
    let found = context_files_in(&[dir.path().to_path_buf()]);
    assert_eq!(
        names(&found),
        vec![
            "PERSONALITY.md",
            "AGENTS.md",
            "RULES.md",
            "APPEND_SYSTEM.md"
        ],
        "injection order must match pi-contexts"
    );
}

#[test]
fn the_deployed_root_takes_precedence_over_the_workspace() {
    let deployed = root(&[("AGENTS.md", "deployed copy")]);
    let workspace = root(&[("AGENTS.md", "workspace copy")]);

    let found = context_files_in(&[
        deployed.path().to_path_buf(),
        workspace.path().to_path_buf(),
    ]);
    assert_eq!(found.len(), 1, "only one AGENTS.md may be injected");
    assert_eq!(found[0].body, "deployed copy");
}

#[test]
fn a_file_missing_from_the_first_root_falls_through() {
    let deployed = root(&[("PERSONALITY.md", "persona")]);
    let workspace = root(&[("AGENTS.md", "project")]);

    let found = context_files_in(&[
        deployed.path().to_path_buf(),
        workspace.path().to_path_buf(),
    ]);
    assert_eq!(names(&found), vec!["PERSONALITY.md", "AGENTS.md"]);
}

#[test]
fn skills_are_discovered_with_a_summary() {
    let dir = root(&[(
        "skills/rust-fix/SKILL.md",
        "---\nname: rust-fix\ndescription: Fix common rust errors\n---\n\nbody\n",
    )]);
    let found = skills_in(&[dir.path().to_path_buf()]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "rust-fix");
    assert_eq!(found[0].summary, "Fix common rust errors");
}

#[test]
fn reading_context_writes_nothing_into_the_workspace() {
    let workspace = root(&[
        ("AGENTS.md", "project"),
        ("skills/fix/SKILL.md", "description: fixes things\n"),
    ]);
    let before: Vec<PathBuf> = std::fs::read_dir(workspace.path())
        .expect("read")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();

    drop(context_files_in(&[workspace.path().to_path_buf()]));
    drop(skills_in(&[workspace.path().to_path_buf()]));

    let after: Vec<PathBuf> = std::fs::read_dir(workspace.path())
        .expect("read")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    let mut before = before;
    let mut after = after;
    before.sort();
    after.sort();
    assert_eq!(before, after, "context loading must not create anything");
}

#[test]
fn the_listing_groups_by_root_and_sorts_files_and_skills() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::write(root.join("PERSONALITY.md"), "soul").expect("write");
    std::fs::write(root.join("AGENTS.md"), "agents").expect("write");
    std::fs::create_dir_all(root.join("skills/ponytail")).expect("dirs");
    std::fs::write(root.join("skills/ponytail/SKILL.md"), "# ponytail").expect("write");

    let groups = context_listing_in(&[root.to_path_buf()]);
    assert_eq!(groups.len(), 1, "one root provided everything: {groups:?}");
    assert_eq!(groups[0].root, root.display().to_string());

    let names: Vec<String> = groups[0]
        .files
        .iter()
        .filter_map(|file| file.path.rsplit('/').next().map(str::to_owned))
        .collect();
    assert_eq!(names, ["AGENTS.md", "PERSONALITY.md", "SKILL.md"], "sorted");
    let agents = groups[0]
        .files
        .iter()
        .find(|file| file.path.ends_with("AGENTS.md"))
        .expect("agents");
    assert!(agents.tokens > 0, "a file with a body costs tokens");
}

#[test]
fn a_projects_roots_are_global_then_group_then_project() {
    let app = tempfile::tempdir().expect("app");
    let projects = app.path().join("projects");
    let context = app.path().join("context");
    let project = projects.join("work").join("sa");
    std::fs::create_dir_all(&project).expect("dirs");
    std::fs::create_dir_all(&context).expect("dirs");

    let roots = context_roots_in(&project, &projects, &context);
    assert_eq!(
        roots,
        [
            context.clone(),
            context.join("_global"),
            context.join("work"),
            context.join("work").join("sa"),
        ],
        "global, _global, group, project"
    );
}

#[test]
fn group_and_project_context_files_are_both_injected() {
    let app = tempfile::tempdir().expect("app");
    let projects = app.path().join("projects");
    let context = app.path().join("context");
    let project = projects.join("work").join("sa");
    std::fs::create_dir_all(&project).expect("dirs");
    std::fs::create_dir_all(context.join("work").join("sa")).expect("dirs");
    std::fs::write(context.join("AGENTS.md"), "global").expect("write");
    std::fs::write(context.join("work").join("AGENTS.md"), "group").expect("write");
    std::fs::write(context.join("work").join("sa").join("AGENTS.md"), "project").expect("write");

    let roots = context_roots_in(&project, &projects, &context);
    let bodies: Vec<String> = roots
        .iter()
        .flat_map(|root| context_files_in(std::slice::from_ref(root)))
        .map(|file| file.body)
        .collect();
    assert_eq!(bodies, ["global", "group", "project"]);
}

#[test]
fn the_global_layer_is_read_from_context_global_first() {
    let app = tempfile::tempdir().expect("app");
    let projects = app.path().join("projects");
    let context = app.path().join("context");
    let project = projects.join("work").join("sa");
    std::fs::create_dir_all(&project).expect("dirs");
    std::fs::create_dir_all(context.join("_global")).expect("dirs");
    std::fs::write(context.join("_global").join("AGENTS.md"), "global").expect("write");

    let roots = context_roots_in(&project, &projects, &context);
    let bodies: Vec<String> = roots
        .iter()
        .flat_map(|root| context_files_in(std::slice::from_ref(root)))
        .map(|file| file.body)
        .collect();
    assert_eq!(bodies, ["global"]);
}

#[test]
fn a_directory_outside_projects_sees_only_global_context() {
    let app = tempfile::tempdir().expect("app");
    let projects = app.path().join("projects");
    let context = app.path().join("context");
    std::fs::create_dir_all(&projects).expect("dirs");
    let elsewhere = tempfile::tempdir().expect("outside");

    let roots = context_roots_in(elsewhere.path(), &projects, &context);
    assert_eq!(roots, [context.clone(), context.join("_global")]);
}

#[test]
fn a_deployed_file_is_reported_by_the_path_it_was_found_at() {
    // pi-contexts deploys by symlinking into the store. the store path says nothing about
    // where the file came from, so the path shown must be the one that was searched.
    let target = tempfile::tempdir().expect("target");
    let root = tempfile::tempdir().expect("root");
    let real = target.path().join("real.md");
    std::fs::write(&real, "deployed rules").expect("write");
    let link = root.path().join("AGENTS.md");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let found = context_files_in(&[root.path().to_path_buf()]);
    assert_eq!(found.len(), 1, "the file is found through the link");
    assert_eq!(
        found[0].path, link,
        "the logical path, not the store target"
    );
    assert_eq!(found[0].body, "deployed rules");
}

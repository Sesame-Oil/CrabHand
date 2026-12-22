//! Make personal and project sources compete in a temporary workspace to test precedence and
//! ensure that project trust controls which files can influence a command.

use std::{fs, path::Path, process::Command};

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn skill_and_command_precedence_obey_project_trust() {
    use freehand_rs::commands::{expand, skills};
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let home = cwd.join("home");
    write(
        &home,
        "skills/docs/SKILL.md",
        "---\nname: docs\ndescription: 'Personal notes'\n---\nDo it.",
    );
    write(
        &cwd,
        ".agents/skills/docs/SKILL.md",
        "---\nname: docs\ndescription: Agent source\n---\nDo it.",
    );
    write(
        &cwd,
        ".freehand/skills/docs/SKILL.md",
        "---\nname: docs\ndescription: >-\n  Project\n  docs\ndisable-model-invocation: yes\n---\nDo it.",
    );
    write(&home, "commands/notes.md", "Write personal notes.\n");
    write(
        &cwd,
        ".freehand/commands/notes.md",
        "---\ndescription: For this project\n---\nWrite notes about $ARGUMENTS.\n",
    );
    write(
        &cwd,
        ".freehand/commands/retry.md",
        "Do not shadow a control command.",
    );
    let untrusted = skills(&home, &cwd, false);
    let trusted = skills(&home, &cwd, true);
    assert_eq!(untrusted[0].description, "Personal notes");
    assert!(untrusted[0].model_invocation);
    assert_eq!(trusted[0].description, "Project docs");
    assert!(!trusted[0].model_invocation);
    assert_eq!(
        expand(&home, &cwd, false, "/notes topic").unwrap(),
        "Write personal notes.\n\ntopic"
    );
    assert_eq!(
        expand(&home, &cwd, true, "/NOTES topic").unwrap(),
        "Write notes about topic."
    );
    let skill = expand(&home, &cwd, true, "/docs topic").unwrap();
    assert!(skill.contains(&trusted[0].path.display().to_string()));
    assert!(skill.ends_with("\n\ntopic"));
    assert!(expand(&home, &cwd, true, "/retry").is_none());
    assert!(
        expand(&home, &cwd, false, "/review focus on tests")
            .unwrap()
            .ends_with("focus on tests")
    );

    let run = |flags: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_crabhand"))
            .current_dir(&cwd)
            .env("FREEHAND_HOME", &home)
            .args(flags)
            .arg("skills")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(!run(&[]).contains("Project docs"));
    assert!(run(&["--trust-project"]).contains("Project docs"));
}

#[test]
fn commands_do_not_shadow_session_controls_or_drop_the_end_of_a_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    for name in [
        "model",
        "fork",
        "status",
        "login",
        "mcp",
        "auto-reset",
        "resume",
    ] {
        write(home, &format!("commands/{name}.md"), "unrelated");
        assert!(freehand_rs::commands::expand(home, home, false, &format!("/{name}")).is_none());
    }
    write(
        home,
        "commands/long.md",
        &format!("{} $ARGUMENTS", "가".repeat(95000)),
    );
    let text = freehand_rs::commands::expand(home, home, false, "/long end").unwrap();
    assert_eq!(text.chars().count(), 95004);
    assert!(text.ends_with(" end"));
}

#[test]
fn inline_skills_ignore_code_paths_and_duplicate_names() {
    use freehand_rs::commands::expand_prompt;
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    for name in ["docs", "test", "other"] {
        write(home, &format!("skills/{name}/SKILL.md"), "Instructions");
    }
    let text = "/docs use /test, /TEST and /docs. ` /other `\n~~~\n/other\n~~~\n/other/path";
    let prompt = expand_prompt(home, home, false, text).unwrap();
    assert_eq!(prompt.matches("`test` skill").count(), 1);
    assert_eq!(prompt.matches("`docs` skill").count(), 1);
    assert!(!prompt.contains("`other` skill"));
    assert!(
        expand_prompt(home, home, false, "check /docs now")
            .unwrap()
            .contains("`docs` skill")
    );
    assert!(expand_prompt(home, home, false, "example\n```text\n/docs").is_none());
}

#![cfg(unix)]
use std::{fs, path::Path, process::Command};

#[test]
fn shared_skills_respect_profile_isolation_and_precedence() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    let custom = home.path().join("isolated");
    let write = |base: &Path, dir: &str, desc: &str| {
        let skill = base.join(dir).join("skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: demo\ndescription: {desc}\ndisable-model-invocation: true\n---\n"),
        )
        .unwrap();
    };
    let list = |cwd: &Path, isolated: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.env("HOME", home.path())
            .env_remove("FREEHAND_HOME")
            .current_dir(cwd);
        if isolated {
            cmd.env("FREEHAND_HOME", &custom);
        }
        let out = cmd.arg("skills").output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    write(&project, ".agents", "local");
    write(home.path(), ".agents", "shared");
    assert!(list(&project, false).contains("demo [manual-only]  shared"));
    write(home.path(), ".freehand", "personal");
    let personal = list(&project, false);
    assert!(personal.contains("demo [manual-only]  personal"));
    assert_eq!(personal.matches("demo [manual-only]").count(), 1);
    fs::create_dir_all(&custom).unwrap();
    let config = serde_json::json!({"projects":{
        (project.canonicalize().unwrap().to_string_lossy().to_string()):"trusted",
        (home.path().canonicalize().unwrap().to_string_lossy().to_string()):"trusted"}});
    fs::write(custom.join("config.json"), config.to_string()).unwrap();
    assert!(list(&project, true).contains("demo [manual-only]  local"));
    assert!(!list(home.path(), true).contains("demo [manual-only]"));
}

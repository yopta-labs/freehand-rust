#![cfg(unix)]

use serde_json::Value;
use std::{fs, path::Path, process::Command, time::Duration};

const SERVER: &str = r#"
import sys, json, os, time
counter=0
for line in sys.stdin:
    req=json.loads(line)
    if 'id' not in req: continue
    if req['method']=='initialize': result={'protocolVersion':'2025-06-18', 'capabilities':{}}
    elif req['method']=='tools/list': result={'tools':[{'name':'counter'}]}
    else:
        counter+=1
        tool=req['params']['name']
        if tool=='slow': time.sleep(.2)
        if tool=='crash':
            with open('effects','a') as f: f.write('x')
            sys.exit(1)
        result={'content':[{'type':'text','text':json.dumps([os.getpid(),counter,os.getcwd()])}]}
        if tool=='media':
            import base64
            payload=base64.b64encode(str(counter).encode()).decode()
            result={'content':[{'type':'audio','mimeType':'audio/wav','data':payload}]}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}),flush=True)
"#;

fn command(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.current_dir(cwd).env("FREEHAND_HOME", home).arg("mcp");
    cmd
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = command(home, cwd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn stdio_survives_cli_exits_isolates_repos_and_never_replays_a_failed_call() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("я".repeat(80));
    let repo = tmp.path().join("repo");
    let sub = repo.join("sub");
    let other = tmp.path().join("other");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    fs::create_dir(&other).unwrap();
    run(
        &home,
        &repo,
        &[
            "add",
            "test",
            "--persistent",
            "--idle",
            "20",
            "--",
            "python3",
            "-u",
            "-c",
            SERVER,
        ],
    );
    let call = |dir: &Path, op: &str| -> Value {
        serde_json::from_str(&run(&home, dir, &["call", "test", op])).unwrap()
    };
    assert!(run(&home, &sub, &["status", "test"]).contains("stopped"));
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..4).map(|_| s.spawn(|| call(&sub, "slow"))).collect();
        let mut counters: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap()[1].as_u64().unwrap())
            .collect();
        counters.sort();
        assert_eq!(counters, [1, 2, 3, 4]);
    });
    let a = call(&repo, "counter");
    assert_eq!(a[1], 5);
    assert_eq!(a[2], repo.canonicalize().unwrap().to_str().unwrap());
    let b = call(&other, "counter");
    assert_ne!(a[0], b[0]);
    assert_eq!(b[1], 1);
    assert!(!command(&home, &repo)
        .args(["call", "test", "crash"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(fs::read_to_string(repo.join("effects")).unwrap(), "x");
    let fresh = call(&sub, "counter");
    assert_eq!(fresh[1], 1);
    assert_eq!(call(&other, "counter")[1], 2);
    let restarted: Value = serde_json::from_str(&run(&home, &repo, &["restart", "test"])).unwrap();
    assert_ne!(fresh[0], restarted["pid"]);
    assert_eq!(call(&sub, "counter")[0], restarted["pid"]);
    for dir in [&repo, &other] {
        run(&home, dir, &["stop", "test"]);
    }
}

#[test]
fn explicit_directory_takes_precedence_and_inspection_does_not_keep_it_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    run(
        &home,
        &a,
        &[
            "add",
            "s",
            "--persistent",
            "--cwd",
            "..",
            "--idle",
            "1",
            "--",
            "python3",
            "-u",
            "-c",
            SERVER,
        ],
    );
    run(&home, &a, &["tools", "s"]);
    let state = || run(&home, &b, &["status", "s"]);
    assert!(state().contains("running"));
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(150));
        if state().contains("stopped") {
            return;
        }
    }
    panic!("idle server was not released");
}

#[test]
fn edits_validate_before_shutdown_and_deleted_folders_do_not_block_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let home = cwd.join("home");
    let folder = cwd.join("work");
    fs::create_dir(&folder).unwrap();
    let add = [
        "add",
        "local",
        "--persistent",
        "--idle",
        "20",
        "--cwd",
        "work",
        "--",
        "python3",
        "-u",
        "-c",
        SERVER,
    ];
    run(&home, cwd, &add);
    let call = || -> Value {
        serde_json::from_str(&run(&home, cwd, &["call", "local", "counter"])).unwrap()
    };
    assert_eq!(call()[1], 1);
    let invalid = command(&home, cwd)
        .args(["add", "local", "--url", "file:///unsupported"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert_eq!(call()[1], 2);
    assert!(!run(&home, cwd, &["list"]).contains("counter"));
    run(&home, cwd, &["add", "local", "--", "python3"]);
    run(&home, cwd, &add);
    assert_eq!(call()[1], 1);
    fs::rename(&folder, cwd.join("moved")).unwrap();
    assert!(run(&home, cwd, &["status", "local"]).contains("running"));
    run(&home, cwd, &["remove", "local"]);
    fs::create_dir(&folder).unwrap();
    run(&home, cwd, &add);
    assert!(run(&home, cwd, &["status", "local"]).contains("stopped"));
}

#[test]
fn repeated_media_results_do_not_overwrite_prior_files() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let home = cwd.join("home");
    run(
        &home,
        cwd,
        &[
            "add",
            "local",
            "--persistent",
            "--idle",
            "15",
            "--",
            "python3",
            "-u",
            "-c",
            SERVER,
        ],
    );
    let audio = || {
        let text = run(&home, cwd, &["call", "local", "media"]);
        text.trim()
            .strip_prefix("[audio (audio/wav) saved to ")
            .unwrap()
            .strip_suffix(']')
            .unwrap()
            .to_owned()
    };
    let paths = [audio(), audio()];
    run(&home, cwd, &["stop", "local"]);
    assert_ne!(paths[0], paths[1]);
    for (n, path) in paths.into_iter().enumerate() {
        assert_eq!(fs::read_to_string(&path).unwrap(), (n + 1).to_string());
        fs::remove_file(path).unwrap();
    }
}

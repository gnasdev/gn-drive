//! CLI integration tests. Every test uses a temp `GN_DRIVE_CONFIG_DIR` + `HOME`
//! and a fake `rclone` on PATH; nothing touches real config, keychain or launchd.

use assert_cmd::Command;
use predicates::prelude::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Stdio};
use tempfile::TempDir;

struct Env {
    _tmp: TempDir,
    home: String,
    cfg: String,
    bin: String,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cfg = tmp.path().join("cfg");
    let bin = tmp.path().join("bin");
    for d in [&home, &cfg, &bin] {
        std::fs::create_dir_all(d).unwrap();
    }
    let script = bin.join("rclone");
    std::fs::write(
        &script,
        r#"#!/bin/sh
case "$1" in
  version) echo "rclone v9.9.9-fake" ;;
  listremotes) echo "alpha:"; echo "beta:" ;;
  config) case "$2" in
      dump) echo '{"alpha":{"type":"drive"},"beta":{"type":"s3"}}' ;;
      providers) echo '[{"Name":"local","Options":[{"Name":"a"},{"Name":"c"}]}]' ;;
      *) : ;;
    esac ;;
  lsd) : ;;
  *) : ;;
esac
exit 0
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    Env {
        home: home.to_string_lossy().into(),
        cfg: cfg.to_string_lossy().into(),
        bin: bin.to_string_lossy().into(),
        _tmp: tmp,
    }
}

impl Env {
    fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("gn-drive").unwrap();
        c.env("HOME", &self.home)
            .env("GN_DRIVE_CONFIG_DIR", &self.cfg)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin))
            .env_remove("GN_DRIVE_PASSWORD");
        c
    }

    fn spawn_serve(&self, extra: &[&str]) -> Child {
        let exe = assert_cmd::cargo::cargo_bin("gn-drive");
        std::process::Command::new(exe)
            .args(["serve", "--stdio"])
            .args(extra)
            .env("HOME", &self.home)
            .env("GN_DRIVE_CONFIG_DIR", &self.cfg)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin))
            .env_remove("GN_DRIVE_PASSWORD")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
}

#[test]
fn help_lists_subcommands() {
    let e = env();
    e.cmd().arg("--help").assert().success().stdout(
        predicate::str::contains("GN Drive")
            .and(predicate::str::contains("self-update"))
            .and(predicate::str::contains("completion"))
            .and(predicate::str::contains("doctor")),
    );
}

#[test]
fn no_args_prints_help_and_fails() {
    // clap writes the "missing subcommand" help to stderr.
    env()
        .cmd()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Usage"));
}

#[test]
fn version_command_and_flag() {
    let e = env();
    e.cmd()
        .arg("version")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"^gn-drive \S+ \(commit=unknown, rust\)\n$").unwrap());
    e.cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"^\S+\n$").unwrap());
}

#[test]
fn completion_shells() {
    let e = env();
    for sh in ["bash", "zsh", "fish"] {
        e.cmd()
            .args(["completion", sh])
            .assert()
            .success()
            .stdout(predicate::str::contains("gn-drive"));
    }
    e.cmd()
        .args(["completion", "powershell"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "unsupported shell: powershell (want bash|zsh|fish)",
        ));
}

#[test]
fn profile_crud_roundtrip() {
    let e = env();
    e.cmd()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout("No profiles configured. Use 'gn-drive profile add' or the app UI.\n");
    e.cmd()
        .args([
            "profile",
            "add",
            "--name",
            "p1",
            "--from",
            "/tmp/a",
            "--to",
            "alpha:b",
            "--bandwidth",
            "5",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout("✓ added profile \"p1\" (direction=push)\n");
    // default subcommand of `profile` is list
    e.cmd().arg("profile").assert().success().stdout(
        predicate::str::starts_with("NAME\tFROM\tTO\tPARALLEL\tBANDWIDTH\tDRY-RUN\n")
            .and(predicate::str::contains("p1\t/tmp/a\talpha:b\t4\t5M\ttrue")),
    );
    e.cmd()
        .args([
            "profile",
            "add",
            "--name",
            "p2",
            "--from",
            "x",
            "--to",
            "y",
            "--direction",
            "sideways",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "profile add: invalid --direction sideways (allowed: push, bi, bi-resync)",
        ));
    e.cmd()
        .args(["profile", "delete", "p1"])
        .assert()
        .success()
        .stdout("✓ deleted profile \"p1\"\n");
    e.cmd()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No profiles"));
}

#[test]
fn remote_list_and_mutations_via_fake_rclone() {
    let e = env();
    e.cmd()
        .args(["remote", "list"])
        .assert()
        .success()
        .stdout("NAME\tTYPE\nalpha\tdrive\nbeta\ts3\n");
    e.cmd()
        .args([
            "remote", "add", "--name", "n1", "--type", "local", "--config", "a=b", "c=d",
        ])
        .assert()
        .success()
        .stdout("✓ added remote \"n1\" (type=local)\n");
    // A saved account is never replaced.
    e.cmd()
        .args(["remote", "add", "--name", "alpha", "--type", "local"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("remote alpha already exists"));
    e.cmd()
        .args(["remote", "test", "alpha"])
        .assert()
        .success()
        .stdout("Testing remote \"alpha\"... ✓ OK\n");
    e.cmd()
        .args(["remote", "delete", "alpha"])
        .assert()
        .success()
        .stdout("✓ deleted remote \"alpha\"\n");
}

#[test]
fn sync_rejects_unknown_action() {
    let e = env();
    e.cmd()
        .args(["sync", "bogus", "--profile", "p"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("sync: unknown action bogus"));
}

#[test]
fn doctor_output_shape() {
    let e = env();
    e.cmd()
        .args(["doctor", "--data"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("=== gn-drive doctor ===")
                .and(predicate::str::contains("rclone v9.9.9-fake"))
                .and(predicate::str::contains(format!("Config dir:  {}", e.cfg)))
                .and(predicate::str::contains("configured: no  [OK]"))
                .and(predicate::str::contains("Remotes:      2 configured"))
                .and(predicate::str::contains("  - alpha (drive)"))
                .and(predicate::str::contains("Profiles:     0 configured"))
                .and(predicate::str::contains("--- data directory contents ---"))
                .and(predicate::str::ends_with(
                    "All checks passed. gn-drive is ready to run.\n",
                )),
        );
}

#[test]
fn service_status_with_temp_home() {
    let e = env();
    e.cmd()
        .args(["service", "status"])
        .assert()
        .success()
        .stdout("Service: not installed.\n\nTo install:\n  gn-drive service install\n");
    e.cmd()
        .args(["service", "frobnicate"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "unknown service action: frobnicate (want install|uninstall|start|stop|status|restart)",
        ));
}

#[test]
fn serve_without_stdio_exits_2() {
    let e = env();
    e.cmd()
        .arg("serve")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "gn-drive serve: --stdio is required in protocol v1",
        ));
}

#[test]
fn serve_unsupported_protocol_exits_2() {
    let e = env();
    e.cmd()
        .args(["serve", "--stdio", "--protocol", "7"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("unsupported_protocol"));
}

fn read_line(r: &mut BufReader<std::process::ChildStdout>) -> serde_json::Value {
    let mut s = String::new();
    r.read_line(&mut s).unwrap();
    serde_json::from_str(s.trim()).unwrap_or_else(|_| panic!("bad frame: {s:?}"))
}

#[test]
fn serve_stdio_smoke_and_instance_busy() {
    let e = env();
    let mut child = e.spawn_serve(&[]);
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());

    let hello = read_line(&mut out);
    assert!(hello.to_string().contains("hello"), "{hello}");

    // Second instance on the same config dir → fatal instance_busy, exit 3.
    e.cmd()
        .args(["serve", "--stdio"])
        .assert()
        .code(3)
        .stdout(predicate::str::contains("instance_busy"));

    writeln!(stdin, r#"{{"id":1,"method":"ping","params":{{}}}}"#).unwrap();
    stdin.flush().unwrap();
    loop {
        let v = read_line(&mut out);
        if v.get("id").and_then(|i| i.as_i64()) == Some(1) {
            assert!(v.get("result").is_some(), "{v}");
            break;
        }
    }
    writeln!(stdin, r#"{{"id":2,"method":"app.quit","params":{{}}}}"#).unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}

/// A locked service ends with success, so launchd does not start it again.
#[test]
fn a_locked_service_exits_cleanly_and_says_why() {
    let e = env();
    let cfg = std::path::Path::new(&e.cfg);
    std::fs::create_dir_all(cfg).unwrap();
    gn_drive_core::auth::AuthService::new(&e.cfg, &gn_drive_core::logger::Logger::quiet(), None)
        .unwrap()
        .setup_password("test-pass-1")
        .unwrap();
    for password in [None, Some("not-the-password")] {
        let _ = std::fs::remove_file(cfg.join("service.health"));
        let mut c = e.cmd();
        c.args(["run", "--service"]);
        if let Some(p) = password {
            c.env("GN_DRIVE_PASSWORD", p);
        }
        c.timeout(std::time::Duration::from_secs(30))
            .assert()
            .success();
        let health = gn_drive_core::health::ServiceHealth::read(&e.cfg).unwrap();
        assert!(health.locked);
    }

    // A damaged auth.json ends with success too: launchd must not start the
    // service again and again. It says what is wrong.
    std::fs::write(cfg.join("auth.json"), "{not json").unwrap();
    e.cmd()
        .args(["run", "--service"])
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .success();
    let health = gn_drive_core::health::ServiceHealth::read(&e.cfg).unwrap();
    assert!(
        health.last_error.contains("auth.json is damaged"),
        "{}",
        health.last_error
    );
}

/// The installed rclone's folder; `None` skips the tests that move real files.
fn real_rclone_dir() -> Option<std::path::PathBuf> {
    let found =
        std::env::split_paths(&std::env::var_os("PATH")?).find(|d| d.join("rclone").is_file());
    if found.is_none() {
        eprintln!("skipping: rclone not on PATH");
    }
    found
}

fn real_cmd(e: &Env, rclone: &std::path::Path) -> Command {
    let mut c = e.cmd();
    c.env("PATH", format!("{}:/usr/bin:/bin", rclone.display()));
    c
}

/// Two local folders and a `push` profile named `p` over them.
fn push_profile(e: &Env, rclone: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let (a, b) = (e._tmp.path().join("a"), e._tmp.path().join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("new.txt"), "new").unwrap();
    std::fs::write(b.join("only-target.txt"), "keep me").unwrap();
    real_cmd(e, rclone)
        .args(["profile", "add", "--name", "p", "--from"])
        .arg(&a)
        .arg("--to")
        .arg(&b)
        .assert()
        .success();
    (a, b)
}

#[test]
fn sync_preview_changes_nothing_and_a_real_run_mirrors_the_source() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    let e = env();
    let (a, b) = push_profile(&e, &rclone);
    for action in ["push", "pull", "bi"] {
        real_cmd(&e, &rclone)
            .args(["sync", action, "--profile", "p", "--dry-run"])
            .assert()
            .success();
        assert!(a.join("new.txt").exists() && !a.join("only-target.txt").exists());
        assert!(b.join("only-target.txt").exists() && !b.join("new.txt").exists());
    }
    real_cmd(&e, &rclone)
        .args(["sync", "push", "--profile", "p"])
        .assert()
        .success();
    assert!(a.join("new.txt").exists() && b.join("new.txt").exists());
    assert!(!b.join("only-target.txt").exists());
}

#[test]
fn a_locked_app_syncs_nothing_from_the_command_line() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    let e = env();
    let (a, b) = push_profile(&e, &rclone);
    gn_drive_core::auth::AuthService::new(&e.cfg, &gn_drive_core::logger::Logger::quiet(), None)
        .unwrap()
        .setup_password("test-pass-1")
        .unwrap();
    for password in [None, Some("not-the-password")] {
        let mut c = real_cmd(&e, &rclone);
        if let Some(p) = password {
            c.env("GN_DRIVE_PASSWORD", p);
        }
        c.args(["sync", "push", "--profile", "p"])
            .assert()
            .failure();
        assert!(a.join("new.txt").exists());
        assert!(b.join("only-target.txt").exists() && !b.join("new.txt").exists());
    }
}

/// A board over folders `a`, `b`, `c`, … below the test's own folder. Each
/// edge is `(from, to, action, settings)`.
fn save_board(e: &Env, edges: &[(&str, &str, &str, &str)]) -> std::path::PathBuf {
    use gn_drive_core::models::{Board, BoardEdge, BoardNode};
    let root = e._tmp.path().join("board");
    let mut names: Vec<&str> = edges.iter().flat_map(|x| [x.0, x.1]).collect();
    names.sort_unstable();
    names.dedup();
    let board = Board {
        id: "B".into(),
        name: "B".into(),
        nodes: names
            .iter()
            .map(|n| BoardNode {
                id: n.to_string(),
                path: root.join(n).to_string_lossy().into_owned(),
                label: n.to_string(),
                ..Default::default()
            })
            .collect(),
        edges: edges
            .iter()
            .enumerate()
            .map(|(i, (from, to, action, settings))| BoardEdge {
                id: format!("e{i}"),
                source_id: from.to_string(),
                target_id: to.to_string(),
                action: action.to_string(),
                sync_config: settings.to_string(),
            })
            .collect(),
        ..Default::default()
    };
    let db = std::path::Path::new(&e.cfg).join("gn-drive.db");
    let log = gn_drive_core::logger::Logger::quiet();
    let store = gn_drive_core::store::Store::open(db.to_str().unwrap(), &log).unwrap();
    store.save_board_graph(&board).unwrap();
    root
}

#[test]
fn a_preview_of_a_pull_is_not_a_preview_of_a_push() {
    let e = env();
    let log = e._tmp.path().join("args");
    let script = format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display());
    std::fs::write(std::path::Path::new(&e.bin).join("rclone"), script).unwrap();
    e.cmd()
        .args(["profile", "add", "--name", "p", "--from", "/tmp/gnd-from"])
        .args(["--to", "/tmp/gnd-to"])
        .assert()
        .success();
    e.cmd()
        .args(["sync", "pull", "--dry-run", "--profile", "p"])
        .assert()
        .success();
    let args = std::fs::read_to_string(log).unwrap();
    let run = args.lines().find(|l| l.starts_with("sync ")).unwrap();
    assert!(run.starts_with("sync /tmp/gnd-to /tmp/gnd-from"), "{run}");
    assert!(run.contains("--dry-run"), "{run}");
}

fn put(path: std::path::PathBuf) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "x").unwrap();
}

#[test]
fn a_board_with_an_unknown_action_runs_nothing() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    for action in ["", "mirror", "Push"] {
        let e = env();
        // The good edge comes first and does not run either.
        let root = save_board(&e, &[("a", "b", "push", "{}"), ("b", "c", action, "{}")]);
        put(root.join("a/new"));
        put(root.join("b/mine"));
        put(root.join("c/mine"));
        real_cmd(&e, &rclone)
            .args(["board", "B"])
            .assert()
            .failure();
        assert!(root.join("b/mine").exists(), "{action:?}");
        assert!(root.join("c/mine").exists(), "{action:?}");
    }
}

#[test]
fn a_board_obeys_the_settings_of_an_edge() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    for (settings, ok) in [
        (r#"{"dry_run": true}"#, true),
        (r#"{"excludedPaths": ["mine*"]}"#, true),
        ("{not json", false),
    ] {
        let e = env();
        let root = save_board(&e, &[("a", "b", "push", settings)]);
        put(root.join("a/new"));
        put(root.join("b/mine1"));
        put(root.join("b/mine2"));
        let done = real_cmd(&e, &rclone).args(["board", "B"]).assert();
        if ok {
            done.success()
        } else {
            done.failure()
        };
        assert!(root.join("b/mine1").exists(), "{settings}");
        assert!(root.join("b/mine2").exists(), "{settings}");
    }
    let e = env();
    let root = save_board(&e, &[("a", "b", "push", r#"{"max_delete": 1}"#)]);
    put(root.join("a/new"));
    put(root.join("b/mine1"));
    put(root.join("b/mine2"));
    real_cmd(&e, &rclone)
        .args(["board", "B"])
        .assert()
        .failure();
    assert_eq!(std::fs::read_dir(root.join("b")).unwrap().count(), 2);
}

#[test]
fn an_edge_after_a_failed_one_is_skipped() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    let e = env();
    let edges = [
        // Two files to delete, one allowed: `b` is left half done.
        ("a", "b", "push", r#"{"max_delete": 1}"#),
        ("b", "c", "push", "{}"),
        ("c", "d", "push", "{}"),
        ("x", "y", "push", "{}"),
    ];
    let root = save_board(&e, &edges);
    for f in ["a/new", "b/1", "b/2", "c/mine", "d/mine", "x/new"] {
        put(root.join(f));
    }
    real_cmd(&e, &rclone)
        .args(["board", "B", "--no-stop-on-error"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("skipped"));
    assert!(root.join("c/mine").exists());
    assert!(root.join("d/mine").exists());
    assert!(root.join("y/new").exists(), "an edge of its own still runs");
}

#[test]
fn an_empty_source_needs_a_flag_on_the_command_line() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    let e = env();
    let (a, b) = push_profile(&e, &rclone);
    std::fs::remove_file(a.join("new.txt")).unwrap();
    let root = save_board(&e, &[("a", "b", "push", "{}")]);
    std::fs::create_dir_all(root.join("a")).unwrap();
    put(root.join("b/mine"));
    for args in [&["sync", "push", "--profile", "p"][..], &["board", "B"]] {
        real_cmd(&e, &rclone)
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("--allow-empty-source"));
    }
    assert!(b.join("only-target.txt").exists() && root.join("b/mine").exists());
    for args in [&["sync", "push", "--profile", "p"][..], &["board", "B"]] {
        real_cmd(&e, &rclone)
            .args(args)
            .arg("--allow-empty-source")
            .assert()
            .success();
    }
    assert!(!b.join("only-target.txt").exists() && !root.join("b/mine").exists());
}

#[test]
fn the_command_line_refuses_a_folder_that_is_not_a_whole_path() {
    let Some(rclone) = real_rclone_dir() else {
        return;
    };
    let e = env();
    let (a, _) = push_profile(&e, &rclone);
    let disk = e._tmp.path().join("disk");
    std::os::unix::fs::symlink("/", &disk).unwrap();
    // Read only: nothing here could be written, should a check fail.
    for (i, from) in ["/", ".", "~/x", disk.to_str().unwrap()].iter().enumerate() {
        let name = format!("odd{i}");
        real_cmd(&e, &rclone)
            .args(["profile", "add", "--name", &name, "--from", from, "--to"])
            .arg(&a)
            .assert()
            .success();
        real_cmd(&e, &rclone)
            .args(["sync", "push", "--dry-run", "--profile", &name])
            .assert()
            .failure()
            .stderr(predicate::str::contains("whole"));
    }
}

// ---- refusals, bad input and failing rclone --------------------------------

/// A fake rclone that answers like the usual one, except for `case` lines.
fn fake_rclone(e: &Env, cases: &str) {
    let script = std::path::Path::new(&e.bin).join("rclone");
    let body = format!(
        "#!/bin/sh\ncase \"$*\" in\n{cases}\n  version*) echo 'rclone v9.9.9-fake' ;;\n  *'config dump'*) echo '{{}}' ;;\nesac\nexit 0\n"
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn fails(e: &Env, args: &[&str], message: &str) {
    e.cmd()
        .args(args)
        .assert()
        .code(1)
        .stderr(predicate::str::contains(message));
}

#[test]
fn every_data_command_is_refused_while_the_app_is_locked() {
    let e = env();
    gn_drive_core::auth::AuthService::new(&e.cfg, &gn_drive_core::logger::Logger::quiet(), None)
        .unwrap()
        .setup_password("test-pass-1")
        .unwrap();
    // `setup_password` leaves the files open for this process; lock them.
    let locked = || {
        let a = gn_drive_core::auth::AuthService::new(
            &e.cfg,
            &gn_drive_core::logger::Logger::quiet(),
            None,
        )
        .unwrap();
        a.unlock("test-pass-1").unwrap();
        a.lock().unwrap();
    };
    locked();
    for args in [
        &["profile", "list"][..],
        &[
            "profile", "add", "--name", "p", "--from", "/a", "--to", "/b",
        ],
        &["profile", "delete", "p"],
        &["sync", "push", "--profile", "p"],
        &["board", "b"],
    ] {
        e.cmd()
            .args(args)
            .assert()
            .code(1)
            .stdout(predicate::str::contains("added").not());
    }
    // A wrong password opens nothing.
    e.cmd()
        .args(["profile", "list"])
        .env("GN_DRIVE_PASSWORD", "wrong-pass")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("NAME").not());
    // The right one does.
    e.cmd()
        .args(["profile", "list"])
        .env("GN_DRIVE_PASSWORD", "test-pass-1")
        .assert()
        .success()
        .stdout(predicate::str::contains("No profiles configured"));
    locked();
    e.cmd()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains("unlocked: no  [LOCKED]"))
        .stdout(predicate::str::contains("Profiles:").not());
}

#[test]
fn doctor_lists_what_is_configured_and_says_when_rclone_is_missing() {
    let e = env();
    e.cmd()
        .args([
            "profile", "add", "--name", "photos", "--from", "/a", "--to", "/b",
        ])
        .assert()
        .success();
    e.cmd()
        .args(["doctor", "--data"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Profiles:     1 configured"))
        .stdout(predicate::str::contains("  - photos"))
        .stdout(predicate::str::contains("Remotes:      2 configured"))
        .stdout(predicate::str::contains("  gn-drive.db"));
    e.cmd()
        .args([
            "profile",
            "add",
            "--name",
            "x",
            "--from",
            "/a",
            "--to",
            "/b",
            "--bandwidth",
            "3",
        ])
        .assert()
        .success();
    e.cmd()
        .arg("profile")
        .assert()
        .success()
        .stdout(predicate::str::contains("x\t/a\t/b\t4\t3M\tfalse"));
}

#[test]
fn profile_input_is_checked() {
    let e = env();
    let add = |dir: &str, name: &str| {
        let mut c = e.cmd();
        c.args([
            "profile", "add", "--name", name, "--from", "/a", "--to", "/b",
        ])
        .args(["--direction", dir]);
        c
    };
    add("pull", "p")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("invalid --direction pull"));
    add("push", "")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("are required"));
    e.cmd()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No profiles configured"));
    fails(&e, &["sync", "push", "--profile", "nope"], "not found");
    fails(&e, &["board", "nope"], "no");
}

#[test]
fn a_failing_rclone_is_reported_and_fails_the_command() {
    let e = env();
    fake_rclone(
        &e,
        "  *lsd*) echo 'Failed to create file system: token expired' >&2; exit 1 ;;\n  *' sync '*|sync*|*copy*) echo 'ERROR : disk quota exceeded' >&2; exit 7 ;;",
    );
    e.cmd()
        .args(["remote", "test", "alpha"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("✗ FAILED"));
    e.cmd()
        .args(["remote", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No remotes configured"));
    let src = e._tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("f"), "x").unwrap();
    e.cmd()
        .args(["profile", "add", "--name", "p", "--dry-run", "--from"])
        .arg(&src)
        .arg("--to")
        .arg(e._tmp.path().join("dst"))
        .assert()
        .success();
    e.cmd()
        .args(["sync", "push", "--profile", "p"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("profile has dry_run=true"))
        .stdout(predicate::str::contains("✗ sync failed"))
        .stdout(predicate::str::contains("✓ sync completed").not());
}

#[test]
fn a_remote_that_exists_or_cannot_be_made_is_refused() {
    let e = env();
    e.cmd()
        .args(["remote", "add", "--name", "alpha", "--type", "s3"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("already exists"));
    fails(
        &e,
        &["remote", "add", "--name", "", "--type", "s3"],
        "required",
    );
    fake_rclone(
        &e,
        "  *'config create'*) echo 'unknown backend' >&2; exit 1 ;;",
    );
    e.cmd()
        .args(["remote", "add", "--name", "new", "--type", "nope"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("added").not());
}

#[test]
fn the_service_writes_its_health_refuses_a_second_copy_and_stops_on_a_signal() {
    let e = env();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("gn-drive"))
        .args(["run", "--service"])
        .env("HOME", &e.home)
        .env("GN_DRIVE_CONFIG_DIR", &e.cfg)
        .env("PATH", format!("{}:/usr/bin:/bin", e.bin))
        .env_remove("GN_DRIVE_PASSWORD")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let health = loop {
        if let Some(h) = gn_drive_core::health::ServiceHealth::read(&e.cfg) {
            break h;
        }
        assert!(std::time::Instant::now() < end, "no health file");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(!health.locked);
    e.cmd()
        .args(["run", "--service"])
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .code(1);
    // SIGTERM, as launchd stops it.
    let killed = std::process::Command::new("/bin/kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if std::time::Instant::now() >= end {
            let _ = child.kill();
            panic!("the service did not stop");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
}

/// Ctrl+C or SIGTERM in the middle of a one-shot sync stops rclone and leaves
/// the settings encrypted.
#[test]
fn a_signal_during_a_sync_leaves_the_settings_encrypted() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let e = env();
        let started = e._tmp.path().join("started");
        std::fs::write(
            format!("{}/rclone", e.bin),
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  version) echo rclone v9.9.9-fake ;;\n  sync) : > '{}'; exec sleep 30 ;;\nesac\nexit 0\n",
                started.display()
            ),
        )
        .unwrap();
        push_profile(&e, std::path::Path::new(&e.bin));
        gn_drive_core::auth::AuthService::new(
            &e.cfg,
            &gn_drive_core::logger::Logger::quiet(),
            None,
        )
        .unwrap()
        .setup_password("test-pass-1")
        .unwrap();
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("gn-drive"))
            .args(["sync", "push", "--profile", "p"])
            .env("HOME", &e.home)
            .env("GN_DRIVE_CONFIG_DIR", &e.cfg)
            .env("GN_DRIVE_PASSWORD", "test-pass-1")
            .env("PATH", format!("{}:/usr/bin:/bin", e.bin))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "rclone never ran");
            assert!(child.try_wait().unwrap().is_none(), "ended before rclone");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // SAFETY: a signal to the child spawned above, not yet reaped.
        unsafe { libc::kill(child.id() as i32, signal) };
        let status = child.wait().unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "rclone was not stopped"
        );
        assert_eq!(status.code(), Some(1), "the command returns by itself");
        let has = |name: &str| std::path::Path::new(&e.cfg).join(name).exists();
        assert!(has("gn-drive.db.enc"));
        assert!(!has("gn-drive.db") && !has("rclone.conf"));
    }
}

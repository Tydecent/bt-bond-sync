use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};
const BIN: &str = env!("CARGO_BIN_EXE_bt-bond-sync");
const HIVE: &str = "tests/fixtures/SYSTEM";
const A: &str = "102030405060";
const P: &str = "223344556677";
const POLICY: &str = r#"
[[device]]
adapter="102030405060"
peer="223344556677"
classic_type=5
pin_length=0
le_role="central"
irk_order="direct"
allow_encryption_only=true
evidence="TEST-EVIDENCE-private"
"#;
fn run(args: &[&str], expected: i32) -> (String, String) {
    let out = Command::new(BIN).args(args).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    for s in [&stdout, &stderr] {
        for secret in [
            "000102030405060708090a0b0c0d0e0f",
            "0f0e0d0c0b0a09080706050403020100",
            "test-evidence-private",
            "0123456789abcdef0123456789abcdef",
            "private-ini-comment",
        ] {
            assert!(!s.to_ascii_lowercase().contains(secret), "secret in output")
        }
    }
    assert_eq!(out.status.code(), Some(expected), "{stderr} {stdout}");
    (stdout, stderr)
}
#[test]
fn inspect_control_sets_and_redaction() {
    let (s, w) = run(&["-vv", "inspect", "--hive", HIVE], 0);
    for expected in [
        "ControlSet002",
        "10:20:30:40:50:60",
        "10:20:30:40:50:61",
        "classic+le",
        "冲突",
        "static",
    ] {
        assert!(s.contains(expected))
    }
    assert!(w.contains("IRK-only"));
    assert!(!s.contains("AA:11:22:33:44:55"));
    let (s, _) = run(&["inspect", "--hive", HIVE, "--control-set", "1"], 0);
    assert!(s.contains("explicit") && s.contains("AA:11:22:33:44:55"));
    run(&["inspect", "--hive", HIVE, "--control-set", "9"], 3);
}
#[test]
fn argument_errors_are_sanitized() {
    run(&[], 2);
    run(&["--version"], 0);
    run(&["--help"], 0);
    for args in [
        vec!["-vvv", "discover"],
        vec!["plan"],
        vec!["plan", "--mount", "--all"],
        vec!["apply", "--all", "--commit", "--dry-run"],
        vec!["apply", "--mount", "--partition", "/dev/no", "--all"],
        vec![
            "apply",
            "--adapter",
            A,
            "--create",
            "--device",
            P,
            "--device",
            "223344556688",
        ],
        vec!["apply", "--all", "--device", P],
        vec!["inspect", "--partition", "/dev/no", "--hive", HIVE],
        vec!["inspect", "--mount"],
        vec!["inspect", "--control-set", "0"],
        vec!["apply", "--device", "0123456789abcdef0123456789abcdef"],
        vec!["rollback", "ABC"],
        vec!["recover", "../../other"],
    ] {
        run(&args, 2);
    }
}
#[test]
fn source_errors() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("SYSTEM");
    run(
        &["inspect", "--partition", "/dev/no-bt-bond-sync-device"],
        3,
    );
    run(&["inspect", "--hive", f.to_str().unwrap()], 3);
    fs::write(&f, b"bad").unwrap();
    run(&["inspect", "--hive", f.to_str().unwrap()], 4);
    let link = t.path().join("link");
    symlink(&f, &link).unwrap();
    run(&["inspect", "--hive", link.to_str().unwrap()], 3);
    if !rustix::process::geteuid().is_root() {
        fs::set_permissions(&f, fs::Permissions::from_mode(0o0)).unwrap();
        run(&["inspect", "--hive", f.to_str().unwrap()], 6);
        run(&["apply", "--commit", "--all", "--hive", HIVE], 6);
    }
}
fn tree(path: &Path) -> Vec<(PathBuf, u32, i64, Vec<u8>)> {
    let mut out = vec![];
    for entry in fs::read_dir(path).unwrap() {
        let p = entry.unwrap().path();
        let m = p.metadata().unwrap();
        if m.is_dir() {
            out.extend(tree(&p))
        }
        let data = if m.is_file() {
            fs::read(&p).unwrap()
        } else {
            vec![]
        };
        out.push((p, m.mode(), m.ctime_nsec(), data))
    }
    out.sort();
    out
}
#[test]
fn config_is_strict_and_cannot_authorize_actions() {
    let t = tempfile::tempdir().unwrap();
    let cfg = t.path().join("config.toml");
    for text in [
        "commit=true",
        "mount=true",
        "[source]\npartition='a'\nhive='b'",
        "[source]\ncontrol_set=1000",
        "[source]\nunknown=1",
        "[source]\nhive='a'\nhive='b'",
        &format!("{POLICY}\nextra=true"),
        &format!("{POLICY}{POLICY}"),
        &POLICY.replace("TEST-EVIDENCE-private", ""),
        &POLICY.replace("classic_type=5", "classic_type=3"),
    ] {
        fs::write(&cfg, text).unwrap();
        run(
            &["--config", cfg.to_str().unwrap(), "inspect", "--hive", HIVE],
            2,
        );
    }
}
#[test]
fn equivalent_previews_and_stable_refusals() {
    // The privileged CLI correctly rejects configuration below mutable /tmp.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let cfg = t.path().join("config.toml");
    let root = t.path().join("bluez");
    let adapter = root.join("10:20:30:40:50:60");
    fs::create_dir_all(&adapter).unwrap();
    for dir in [&adapter, &root] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap()
    }
    let local = adapter.join("AB:11:22:33:44:55");
    fs::create_dir(&local).unwrap();
    fs::write(
        &cfg,
        format!(
            "bluez_dir='{}'\n[source]\nhive='{HIVE}'\n{POLICY}",
            root.display()
        ),
    )
    .unwrap();
    let config = cfg.to_str().unwrap();
    let before = tree(t.path());
    let (s, w) = run(
        &[
            "plan",
            "--config",
            config,
            "--create",
            "--adapter",
            A,
            "--device",
            P,
        ],
        0,
    );
    assert!(
        s.contains("LinkKey.Key") && s.contains("LongTermKey.Rand") && !s.contains("SignatureKey.")
    );
    let (preview, notes) = run(
        &[
            "apply",
            "--config",
            config,
            "--create",
            "--adapter",
            A,
            "--device",
            P,
            "--dry-run",
        ],
        0,
    );
    assert!(s == preview && w == notes);
    assert!(
        s == run(
            &[
                "apply",
                "--config",
                config,
                "--create",
                "--adapter",
                A,
                "--device",
                P
            ],
            0
        )
        .0
    );
    assert!(tree(t.path()) == before);
    let (s, _) = run(&["plan", "--config", config, "--all", "--adapter", A], 5);
    assert!(s.contains("AB:11:22:33:44:55 skipped") && s.contains("LTK 别名"));
    for (peer, reason) in [
        (P, "多个适配器"),
        ("AA1122334455", "未配对"),
        ("C234567890AB", "别名"),
    ] {
        assert!(
            run(&["plan", "--config", config, "--device", peer], 5)
                .0
                .contains(reason)
        )
    }
    let file = adapter.join("22:33:44:55:66:77").join("info");
    fs::create_dir(file.parent().unwrap()).unwrap();
    fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&file,"# private-ini-comment\n[LinkKey]\nKey=0123456789abcdef0123456789abcdef\nType=5\nPINLength=0\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let before = tree(t.path());
    run(
        &[
            "-vv",
            "apply",
            "--config",
            config,
            "--adapter",
            A,
            "--device",
            P,
        ],
        0,
    );
    assert!(tree(t.path()) == before);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o0)).unwrap();
    run(
        &["plan", "--config", config, "--adapter", A, "--device", P],
        6,
    );
}

#[test]
fn desktop_commands_show_names_and_accept_one_number() {
    let (listing, _) = run(&["devices", HIVE], 0);
    assert!(listing.contains("1.  Desk Keyboard"));
    assert!(listing.contains("2.  蓝牙耳机"));
    assert!(listing.contains("Travel Mouse"));
    assert!(
        !listing.contains("Unpaired scan result")
            && !listing.contains("bad")
            && !listing.contains("[LinkKey]")
    );
    assert!(!listing.contains("ControlSet"));
    run(&["add", HIVE, "0", "--dry-run"], 2);
    run(&["add", HIVE, "55", "--dry-run"], 2);
    run(&["add", HIVE, "1", "--bluez-dir", "/tmp"], 2);
    run(&["add", HIVE, "3", "--dry-run"], 5);
    if rustix::process::geteuid().is_root() {
        return;
    }
    let t = tempfile::tempdir().unwrap();
    fs::set_permissions(t.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let a = t.path().join("10:20:30:40:50:60");
    fs::create_dir(&a).unwrap();
    fs::set_permissions(&a, fs::Permissions::from_mode(0o700)).unwrap();
    let before = tree(t.path());
    for n in ["1", "2", "4"] {
        let (s, _) = run(
            &[
                "add",
                HIVE,
                n,
                "--dry-run",
                "--bluez-dir",
                t.path().to_str().unwrap(),
            ],
            0,
        );
        assert!(s.contains("新增配对") && s.contains("仅预览") && !s.contains("已连接"));
    }
    run(
        &[
            "add",
            HIVE,
            "5",
            "--dry-run",
            "--bluez-dir",
            t.path().to_str().unwrap(),
        ],
        5,
    );
    assert!(tree(t.path()) == before);
}

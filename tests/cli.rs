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
        "Address=D2:34:56:78:90:AB AddressType=static",
        "Address=missing AddressType=static",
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
    let (s, e) = run(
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
    assert!(s.contains("Address=missing AddressType=static") && e.contains("缺 Address，"));
    assert!(tree(t.path()) == before);
}

#[test]
fn offline_ble_identity_through_inspect_and_add() {
    if rustix::process::geteuid().is_root() {
        return; // Privileged CLI refuses stores under /tmp.
    }
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("SYSTEM");
    assert!(
        Command::new("python3")
            .args(["tests/fixtures/generate.py", "--identity-fixture"])
            .arg(&f)
            .status()
            .unwrap()
            .success()
    );
    let hive = f.to_str().unwrap();
    let root = t.path().join("bluez");
    let store = root.to_str().unwrap();
    let adapter = root.join("10:20:30:40:50:60");
    let wrong = root.join("10:20:30:40:50:61");
    for dir in [&root, &adapter, &wrong] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let write_info = |dir: &Path, mac: &str, body: &str| {
        let device = dir.join(mac);
        fs::create_dir_all(&device).unwrap();
        fs::set_permissions(&device, fs::Permissions::from_mode(0o700)).unwrap();
        let file = device.join("info");
        fs::write(&file, body).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let preview = |args: &[&str], code| {
        let before = tree(t.path());
        let result = run(args, code);
        assert!(tree(t.path()) == before);
        result
    };
    let inspect = || preview(&["inspect", "--hive", hive, "--bluez-dir", store], 0).0;
    let add = |n, code| preview(&["add", hive, n, "--dry-run", "--bluez-dir", store], code);

    const X: &str = "FF:11:22:33:44:01";
    const Y: &str = "FF:11:22:33:44:02";
    const Z: &str = "FF:11:22:33:44:03";
    const KEY: &str = "000102030405060708090A0B0C0D0E0F";
    const REVERSED: &str = "0F0E0D0C0B0A09080706050403020100";
    const OTHER: &str = "0123456789abcdef0123456789abcdef";
    let header =
        "# private-ini-comment\n[General]\nAddressType=static\nSupportedTechnologies=LE;\n";
    let bond = format!(
        "{header}[LongTermKey]\nKey={OTHER}\nAuthenticated=1\nEncSize=16\nEDiv=4660\nRand=72623859790382856\n"
    );
    let matched = format!("{bond}[IdentityResolvingKey]\nKey={REVERSED}\n");

    // Neither the unscoped metadata, an RPA directory, a cache entry, nor
    // another adapter's valid matching bond can authorize the import.
    write_info(&wrong, X, &matched);
    write_info(&adapter, "40:00:00:00:00:04", &matched);
    fs::create_dir(adapter.join("cache")).unwrap();
    fs::write(adapter.join("cache").join(X), &matched).unwrap();
    let s = inspect();
    assert!(s.contains("Address=FF:11:22:33:44:01 AddressType=missing"));
    assert!(s.contains("LEAddressType:REG_DWORD/4=1"));
    assert!(s.contains("Devices[400000000004]=AddressType:REG_BINARY/16"));
    assert!(s.contains("Address=missing AddressType=missing"));
    assert!(s.contains("已读取（Windows PnP 核验身份）"));
    assert!(s.contains("Address=FF:11:22:33:44:04 AddressType=static"));
    assert!(!s.contains("resolved="));
    let (s, e) = add("1", 5);
    assert!(s.contains("info=无") && e.contains("缺 AddressType") && e.contains("--config"));
    write_info(&adapter, X, header);
    assert!(add("1", 5).0.contains("无对应角色的配对"));
    write_info(&adapter, X, &matched.replace("AddressType=static\n", ""));
    assert!(add("1", 5).1.contains("缺 AddressType"));
    write_info(
        &adapter,
        X,
        &matched.replace("SupportedTechnologies=LE;", "SupportedTechnologies=BR/EDR;"),
    );
    assert!(add("1", 5).1.contains("SupportedTechnologies 冲突"));
    write_info(&adapter, X, &bond);
    assert!(add("1", 5).0.contains("LTK及参数=不一致"));

    // A rotated LTK is expected across pairings. A matching peer IRK
    // correlates the old bond to Keys.Address, in either byte order.
    for info in [&matched, &matched.replace(REVERSED, KEY)] {
        write_info(&adapter, X, info);
        assert!(inspect().contains("resolved=static"));
        let (s, _) = add("1", 0);
        assert!(s.contains("更新 Ubuntu") && s.contains("仅预览") && s.contains("resolved=static"));
    }

    // No IRK for Y. Only an exact LTK + EDIV + Rand + size match qualifies.
    let public = bond.replace("static", "public").replace(OTHER, KEY);
    write_info(&adapter, Y, &public.replace("EDiv=4660", "EDiv=4661"));
    assert!(add("2", 5).1.contains("换钥"));
    write_info(&adapter, Y, &public);
    assert!(add("2", 0).0.contains("resolved=public"));
    write_info(&adapter, Z, &matched);
    assert!(add("3", 5).1.contains("缺 Address 和 AddressType"));
    // Windows PnP properties bind the same adapter/address/type; conflicting
    // or non-static random evidence still cannot complete identity metadata.
    let (s, _) = add("4", 0);
    assert!(
        s.contains("PnP身份已核验")
            && s.contains("已核验 resolved=static 来源=Windows PnP")
            && s.contains("在 Ubuntu 中新增配对")
    );
    assert!(add("5", 5).1.contains("缺 Address 和 AddressType"));

    // Explicit identity is still possible, but cannot override a conflict.
    let cfg = t.path().join("policy.toml");
    fs::write(&cfg, "[[device]]\nadapter='102030405060'\npeer='ff1122334403'\nwindows_le_subkey='ff1122334403'\nidentity_type='static'\nevidence='TEST-EVIDENCE-private'\n").unwrap();
    let config_add = [
        "add",
        hive,
        "3",
        "--dry-run",
        "--bluez-dir",
        store,
        "--config",
        cfg.to_str().unwrap(),
    ];
    assert!(preview(&config_add, 0).0.contains("来源=--config"));
    write_info(&adapter, Z, &matched.replace("static", "public"));
    assert!(preview(&config_add, 5).1.contains("冲突"));
    // Even an exact LTK cannot override contradictory peer identity evidence.
    write_info(
        &adapter,
        X,
        &matched.replace(OTHER, KEY).replace(REVERSED, OTHER),
    );
    assert!(inspect().contains("peer IRK 冲突"));
    assert!(add("1", 5).1.contains("peer IRK 冲突"));
    write_info(&adapter, X, &matched.replace("static", "random"));
    assert!(add("1", 5).1.contains("AddressType 无效"));

    // A bad store is not evidence. Windows inspection still works.
    let missing = t.path().join("missing");
    let unavailable = preview(
        &[
            "inspect",
            "--hive",
            hive,
            "--bluez-dir",
            missing.to_str().unwrap(),
        ],
        0,
    )
    .0;
    assert!(unavailable.contains("AddressType=missing") && unavailable.contains("无法打开 BlueZ"));
}

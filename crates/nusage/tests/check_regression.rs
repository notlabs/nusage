use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-check-reg-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn check_reports_each_missing_import_once() {
    let dir = temp_dir("missing-imports");
    let script = dir.join("imports.nu");
    fs::write(
        &script,
        "#!/usr/bin/env nus\nuse missing-a.nu\nuse missing-b.nu\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("check")
        .arg(script)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in [2, 3] {
        assert_eq!(
            stderr
                .matches(&format!("line {line} [nu_parse_error]"))
                .count(),
            1,
            "{stderr}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nus_check_rejects_broken_nu_syntax_type_errors_and_usage_arg_typos() {
    let dir = temp_dir("syntax-and-usage");
    let nus = env!("CARGO_BIN_EXE_nus");

    // 1. Broken Nu syntax in a `#!/usr/bin/env nus` script must fail `nus check`.
    let broken_syntax = dir.join("broken_syntax.nu");
    fs::write(
        &broken_syntax,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nlet x = (\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&broken_syntax)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check must fail on broken Nu syntax: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nu_parse_error"), "{stderr}");

    // 2. Nu type mismatch must fail `nus check`.
    let type_err = dir.join("type_err.nu");
    fs::write(
        &type_err,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nlet x: int = \"not_an_int\"\n$x\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&type_err)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check must fail on Nu type mismatch: {out:?}"
    );

    // 3. `$usage.args.typo` must fail `nus check` instead of silently exiting 0.
    let typo = dir.join("usage_typo.nu");
    fs::write(
        &typo,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n$usage.args.typo\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&typo)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check must fail on $usage.args.typo: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$usage.args.typo"), "{stderr}");

    // 4. Aliased `$usage.args` typo (`let a = $usage.args; $a.missing`) must also fail.
    let alias_typo = dir.join("alias_typo.nu");
    fs::write(
        &alias_typo,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nlet a = $usage.args\n$a.missing\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&alias_typo)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check must fail on aliased $usage.args.missing: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$usage.args.missing"), "{stderr}");

    // 5. Plain `.nu` script with broken syntax must also fail `nus check`.
    let plain_broken = dir.join("plain_broken.nu");
    fs::write(&plain_broken, "def f [] {\n  let y = [\n}\n").unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&plain_broken)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check must fail on broken plain .nu syntax: {out:?}"
    );

    // 6. Valid control passes cleanly.
    let valid = dir.join("valid.nu");
    fs::write(
        &valid,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n$usage.args.name\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&valid)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected valid script to pass nus check: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_distinguishes_standalone_headers_from_plain_nushell() {
    let dir = temp_dir("standalone-header");
    let script = dir.join("hello.nu");
    let check = |src: &str| {
        fs::write(&script, src).unwrap();
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("check")
            .arg(&script)
            .output()
            .unwrap()
    };
    let src = "#USAGE arg \"<name>\"\nprint $usage.args.name\n";
    let valid = check(src);
    assert!(valid.status.success(), "{valid:?}");
    let invalid = check(&src.replace(".name", ".nme"));
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("line 2 [undeclared_usage_field]"),
        "{invalid:?}"
    );
    let plain = check(&format!("#!/usr/bin/env nu\n{src}"));
    assert!(!plain.status.success());
    assert!(
        String::from_utf8_lossy(&plain.stderr).contains("#!/usr/bin/env nus"),
        "{plain:?}"
    );
    let local = check(
        "#!/usr/bin/env nu\n#USAGE arg \"<name>\"\ndef main [usage: string] { print $usage }\n",
    );
    assert!(local.status.success(), "{local:?}");
    fs::write(dir.join(".hello.nu.usage.kdl"), "arg \"<name>\"\n").unwrap();
    let first = check("print $usage.args.nme\n");
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("line 1 [undeclared_usage_field]"),
        "{first:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nus_check_directory_traverses_mod_nu_and_child_subcommands() {
    let dir = temp_dir("dir-tree");
    let tree = dir.join("cli");
    fs::create_dir_all(tree.join("sub")).unwrap();
    fs::write(
        tree.join("mod.nu"),
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n",
    )
    .unwrap();
    fs::write(
        tree.join("good.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n$usage.args.id\n",
    )
    .unwrap();
    fs::write(
        tree.join("bad_syntax.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\nlet x = (\n",
    )
    .unwrap();
    fs::write(
        tree.join("sub/mod.nu"),
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n",
    )
    .unwrap();
    fs::write(
        tree.join("sub/typo.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<target>\"\n$usage.args.nonexistent\n",
    )
    .unwrap();

    let nus = env!("CARGO_BIN_EXE_nus");
    let out = Command::new(nus)
        .args(["check"])
        .arg(&tree)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "nus check <dir> must fail when child subcommands are broken: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("bad_syntax.nu"),
        "expected bad_syntax.nu in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("typo.nu") && stderr.contains("$usage.args.nonexistent"),
        "expected sub/typo.nu in stderr:\n{stderr}"
    );

    // Fix both broken children; now `nus check <dir>` must pass cleanly.
    fs::write(
        tree.join("bad_syntax.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n$usage.args.id\n",
    )
    .unwrap();
    fs::write(
        tree.join("sub/typo.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<target>\"\n$usage.args.target\n",
    )
    .unwrap();
    let ok = Command::new(nus)
        .args(["check"])
        .arg(&tree)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "expected fixed command tree to pass nus check:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nus_check_emits_warn_diagnostics_to_stderr() {
    let dir = temp_dir("warn-stderr");
    let spec = dir.join("gate.usage.kdl");
    fs::write(
        &spec,
        r#"name "gate"
bin "gate"
cmd "verify" {
    nusage-error "Drift" code=2 channel="none"
}
"#,
    )
    .unwrap();

    // Generate the wrapper module so `gate verify` resolves in `nu_parser` cleanly.
    let mod_path = dir.join("gate.nu");
    let generated = nusage::generate(&spec, Some(&mod_path)).unwrap();
    fs::write(&mod_path, generated).unwrap();

    // Script handles `Ok` and `Drift` exhaustively, plus an extra `Ghost` arm that triggers `unknown_error_variant` (level == "warn").
    let script = dir.join("check_warn.nu");
    fs::write(
        &script,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nmatch (gate verify) {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n    {{ _tag: \"Err\", error: {{ _tag: \"Drift\", data: $_ }} }} => \"drift\"\n    {{ _tag: \"Err\", error: {{ _tag: \"Ghost\", data: $_ }} }} => \"ghost\"\n}}\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();

    let nus = env!("CARGO_BIN_EXE_nus");
    let out = Command::new(nus)
        .args(["check", "--spec"])
        .arg(&spec)
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "warning-only check should still exit 0:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:")
            && stderr.contains("unknown_error_variant")
            && stderr.contains("Ghost"),
        "expected unknown_error_variant warning on stderr, got:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nus_check_usage_external_hidden_and_ancestor_bindings() {
    let dir = temp_dir("usage-fields");
    let nus = env!("CARGO_BIN_EXE_nus");

    // 1. Mentioning `external_subcommand` only in a comment must NOT allow `$usage.external`.
    let fake_ext = dir.join("fake_ext.nu");
    fs::write(
        &fake_ext,
        "#!/usr/bin/env nus\n# external_subcommand is mentioned in a comment\n#USAGE arg \"<name>\"\n$usage.external\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&fake_ext)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "comment-only external_subcommand must not allow $usage.external: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$usage.external"), "{stderr}");

    // 2. Declared `external_subcommand #true` allows `$usage.external`.
    let real_ext = dir.join("real_ext.nu");
    fs::write(
        &real_ext,
        "#!/usr/bin/env nus\n#USAGE external_subcommand #true\n$usage.external\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&real_ext)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "declared external_subcommand must allow $usage.external:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Hidden flags (`hide=#true`) are valid in `$usage.flags`.
    let hidden_flag = dir.join("hidden.nu");
    fs::write(
        &hidden_flag,
        "#!/usr/bin/env nus\n#USAGE flag \"--secret <val>\" hide=#true\n$usage.flags.secret\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&hidden_flag)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "hidden flag access $usage.flags.secret must pass nus check:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Ancestor-only non-global flags and args are valid in child subcommand `$usage`.
    let tree = dir.join("tree");
    fs::create_dir_all(&tree).unwrap();
    fs::write(
        tree.join("mod.nu"),
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE flag \"--parent-flag\"\n#USAGE arg \"[parent_arg]\"\n",
    )
    .unwrap();
    fs::write(
        tree.join("child.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n[$usage.args.id $usage.args.parent_arg $usage.flags.parent_flag]\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(tree.join("child.nu"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ancestor-only bindings must pass nus check:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nus_check_and_inspect_share_error_and_output_diagnostics() {
    let dir = temp_dir("shared-pipeline");
    let spec = dir.join("gate.usage.kdl");
    fs::write(
        &spec,
        "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Blocked\" code=2 channel=\"none\"\n}\n",
    )
    .unwrap();

    let script = dir.join("check_shared.nu");
    fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n#USAGE output (int)\"nuon\" default=#true\nprint $usage.args.nme\nmatch (gate check) {\n    { _tag: \"Ok\", value: $v } => $v\n}\n\"not_an_int\"\n",
    )
    .unwrap();

    let nus = env!("CARGO_BIN_EXE_nus");
    let check_out = Command::new(nus)
        .args(["check", "--spec"])
        .arg(&spec)
        .arg(&script)
        .output()
        .unwrap();
    assert!(!check_out.status.success());
    let check_stderr = String::from_utf8_lossy(&check_out.stderr);
    assert_eq!(
        check_stderr
            .matches("line 4 [undeclared_usage_field]")
            .count(),
        1,
        "{check_stderr}"
    );
    assert!(
        check_stderr.contains("non_exhaustive_result_match") && check_stderr.contains("Blocked"),
        "{check_stderr}"
    );
    assert!(
        check_stderr.contains("output_type_mismatch"),
        "{check_stderr}"
    );

    let inspect_out = Command::new(nus)
        .args(["inspect", "--spec"])
        .arg(&spec)
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        inspect_out.status.success(),
        "{}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    let codes: Vec<&str> = report["error_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(
        codes.contains(&"non_exhaustive_result_match")
            && codes.contains(&"output_type_mismatch")
            && codes.contains(&"undeclared_usage_field"),
        "expected nus inspect to report the exact same error_diagnostics as nus check: {report}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nus_check_resolves_what_nu_loads_at_startup() {
    let dir = temp_dir("startup-context");
    let nus = env!("CARGO_BIN_EXE_nus");
    let check = |name: &str, body: &str| {
        let script = dir.join(name);
        fs::write(&script, format!("#!/usr/bin/env nus\n{body}\n")).unwrap();
        let out = Command::new(nus)
            .arg("check")
            .arg(&script)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // The standard library, and the commands `nu` adds from `nu-cmd-extra`.
    for (name, body) in [
        (
            "std_assert.nu",
            "use std/assert\nassert equal 1 1\nassert true",
        ),
        ("std_log.nu", "use std/log\nlog info \"ready\""),
        ("std_rfc.nu", "use std-rfc/iter\n[1 2] | iter only"),
        (
            "format_pattern.nu",
            "[[name size]; [a 1]] | format pattern \"{name}: {size}\"",
        ),
    ] {
        let (ok, stderr) = check(name, body);
        assert!(
            ok,
            "{name} runs in nu, so it must pass nus check:\n{stderr}"
        );
    }

    // Resolving the modules must not hide mistakes in how a script uses them.
    for (name, body) in [
        ("std_missing.nu", "use std/no-such-module"),
        ("std_misuse.nu", "use std/assert\nassert equal 1"),
        ("format_misuse.nu", "[[name]; [a]] | format pattern"),
    ] {
        let (ok, stderr) = check(name, body);
        assert!(!ok, "{name} must fail nus check");
        assert!(stderr.contains("nu_parse_error"), "{stderr}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn subcommand_handlers_can_use_the_standard_library() {
    let dir = temp_dir("std-handlers");
    let script = dir.join("tool.nu");
    fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"show\"\nuse std/assert\nexport def show [usage: record] { assert true; \"shown\" }\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg(&script)
        .arg("show")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "shown");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn script_beside_or_below_plain_mod_nu_runs_and_checks() {
    let dir = temp_dir("plain-mod-nu");
    let nus = env!("CARGO_BIN_EXE_nus");

    // 1. Plain `mod.nu` beside a `nus` script is a normal Nu module, not a command tree.
    let beside = dir.join("beside");
    fs::create_dir_all(&beside).unwrap();
    fs::write(beside.join("mod.nu"), "export def greet [] { \"hi\" }\n").unwrap();
    let script = beside.join("script.nu");
    fs::write(&script, "#!/usr/bin/env nus\nuse ./mod.nu greet\ngreet\n").unwrap();

    let checked = Command::new(nus)
        .args(["check"])
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "nus check must accept script beside plain mod.nu:\n{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let ran = Command::new(nus).arg(&script).output().unwrap();
    assert!(
        ran.status.success(),
        "nus must run script beside plain mod.nu:\n{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "hi");

    // 2. Plain `mod.nu` in an ancestor does not hijack a nested script or command tree,
    //    and a plain `helpers/mod.nu` inside a real command tree is ignored as a subcommand.
    let ancestor = dir.join("ancestor");
    fs::create_dir_all(ancestor.join("tree/helpers")).unwrap();
    fs::write(ancestor.join("mod.nu"), "export def helper [] { \"ok\" }\n").unwrap();
    fs::write(
        ancestor.join("tree/mod.nu"),
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE flag \"--loud\" global=#true\n",
    )
    .unwrap();
    fs::write(
        ancestor.join("tree/helpers/mod.nu"),
        "export def fmt [s: string] { $s | str uppercase }\n",
    )
    .unwrap();
    let sub = ancestor.join("tree/say.nu");
    fs::write(
        &sub,
        "#!/usr/bin/env nus\n#USAGE arg \"<word>\"\nuse ./helpers fmt\nif $usage.flags.loud { fmt $usage.args.word } else { $usage.args.word }\n",
    )
    .unwrap();

    let checked_sub = Command::new(nus)
        .args(["check"])
        .arg(&sub)
        .output()
        .unwrap();
    assert!(
        checked_sub.status.success(),
        "nus check must stop at real tree root below plain ancestor mod.nu:\n{}",
        String::from_utf8_lossy(&checked_sub.stderr)
    );
    let checked_tree = Command::new(nus)
        .args(["check"])
        .arg(ancestor.join("tree"))
        .output()
        .unwrap();
    assert!(
        checked_tree.status.success(),
        "nus check <tree> must ignore plain helper subdirectory mod.nu:\n{}",
        String::from_utf8_lossy(&checked_tree.stderr)
    );
    let ran_sub = Command::new(nus)
        .arg(&sub)
        .args(["--loud", "hello"])
        .output()
        .unwrap();
    assert!(
        ran_sub.status.success(),
        "nus must run subcommand below plain ancestor mod.nu:\n{}",
        String::from_utf8_lossy(&ran_sub.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ran_sub.stdout).trim(), "HELLO");

    // 3. A `mod.nu` with a `.mod.nu.usage.kdl` sidecar (and no shebang) still forms a command tree.
    let sidecar_dir = dir.join("sidecar-tree");
    fs::create_dir_all(&sidecar_dir).unwrap();
    fs::write(sidecar_dir.join("mod.nu"), "export def helper [] { 1 }\n").unwrap();
    fs::write(
        sidecar_dir.join(".mod.nu.usage.kdl"),
        "subcommand_required #true\nflag \"--loud\" global=#true\n",
    )
    .unwrap();
    let leaf = sidecar_dir.join("leaf.nu");
    fs::write(&leaf, "#!/usr/bin/env nus\n$usage.flags.loud\n").unwrap();

    let checked_leaf = Command::new(nus)
        .args(["check"])
        .arg(&leaf)
        .output()
        .unwrap();
    assert!(
        checked_leaf.status.success(),
        "nus check must treat sidecar-backed mod.nu as a command tree:\n{}",
        String::from_utf8_lossy(&checked_leaf.stderr)
    );
    let ran_leaf = Command::new(nus).arg(&leaf).arg("--loud").output().unwrap();
    assert!(
        ran_leaf.status.success(),
        "nus must inherit global flag from sidecar-backed mod.nu:\n{}",
        String::from_utf8_lossy(&ran_leaf.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ran_leaf.stdout).trim(), "true");

    // A command of the tree needs no shebang when it has a sidecar, and gets the tree's flags too.
    let side = sidecar_dir.join("side.nu");
    fs::write(&side, "def main [usage] { $usage.flags.loud }\n").unwrap();
    fs::write(sidecar_dir.join(".side.nu.usage.kdl"), "arg \"<name>\"\n").unwrap();
    let checked_side = Command::new(nus).arg("check").arg(&side).output().unwrap();
    assert!(checked_side.status.success(), "{checked_side:?}");

    // 4. A `mod.nu` that declares `#USAGE` without a shebang still fails with the shebang error.
    let broken = dir.join("broken-mod");
    fs::create_dir_all(&broken).unwrap();
    let broken_mod = broken.join("mod.nu");
    fs::write(
        &broken_mod,
        "#USAGE flag \"--loud\" global=#true\nexport def greet [] { \"hi\" }\n",
    )
    .unwrap();
    let broken_sibling = broken.join("script.nu");
    fs::write(&broken_sibling, "#!/usr/bin/env nus\n\"hi\"\n").unwrap();

    for args in [
        vec![broken_mod.to_string_lossy().into_owned()],
        vec!["check".into(), broken_mod.to_string_lossy().into_owned()],
        vec![broken_sibling.to_string_lossy().into_owned()],
        vec![
            "check".into(),
            broken_sibling.to_string_lossy().into_owned(),
        ],
    ] {
        let out = Command::new(nus).args(&args).output().unwrap();
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("a script's usage header is only read after a shebang line"),
            "expected shebang diagnostic for {args:?}, got:\n{stderr}"
        );
    }

    // 5. A `helpers/mod.nu` with `#!/usr/bin/env nu` (not `nus` and no usage declaration)
    //    is not a command tree to either the spec assembler or `place_in_tree`.
    let nu_shebang_tree = dir.join("nu-shebang-tree");
    fs::create_dir_all(nu_shebang_tree.join("helpers")).unwrap();
    let root_mod = nu_shebang_tree.join("mod.nu");
    fs::write(
        &root_mod,
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE flag \"--loud\" global=#true\n",
    )
    .unwrap();
    fs::write(
        nu_shebang_tree.join("helpers/mod.nu"),
        "#!/usr/bin/env nu\n",
    )
    .unwrap();
    let helper_sub = nu_shebang_tree.join("helpers/sub.nu");
    fs::write(
        &helper_sub,
        "#!/usr/bin/env nus\n#USAGE flag \"--local\"\n$usage.flags.local\n",
    )
    .unwrap();

    let via_root = Command::new(nus)
        .arg(&root_mod)
        .args(["helpers", "sub", "--loud"])
        .output()
        .unwrap();
    assert!(
        !via_root.status.success(),
        "assembler must not treat #!/usr/bin/env nu helpers/mod.nu as a subcommand group:\n{}",
        String::from_utf8_lossy(&via_root.stdout)
    );
    let via_sub_loud = Command::new(nus)
        .arg(&helper_sub)
        .arg("--loud")
        .output()
        .unwrap();
    assert!(
        !via_sub_loud.status.success(),
        "place_in_tree must not inherit --loud through #!/usr/bin/env nu helpers/mod.nu"
    );
    let via_sub_local = Command::new(nus)
        .arg(&helper_sub)
        .arg("--local")
        .output()
        .unwrap();
    assert!(
        via_sub_local.status.success(),
        "standalone subcommand under #!/usr/bin/env nu helpers/mod.nu must run:\n{}",
        String::from_utf8_lossy(&via_sub_local.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&via_sub_local.stdout).trim(),
        "true"
    );
    let checked_nu_tree = Command::new(nus)
        .args(["check"])
        .arg(&nu_shebang_tree)
        .output()
        .unwrap();
    assert!(
        checked_nu_tree.status.success(),
        "nus check <tree> must ignore #!/usr/bin/env nu helpers/mod.nu:\n{}",
        String::from_utf8_lossy(&checked_nu_tree.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn nus_check_resolves_mise_extends_and_task_types_when_unresolved() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("mise-extends");
    let nus = env!("CARGO_BIN_EXE_nus");
    let mise_cmd = |root: &std::path::Path, cwd: &std::path::Path, args: &[&str]| {
        let home = root.join(".home");
        fs::create_dir_all(&home).unwrap();
        let mut cmd = Command::new(nus);
        cmd.current_dir(cwd)
            .args(args)
            .env("HOME", &home)
            .env("MISE_DATA_DIR", root.join(".mise-data"))
            .env("MISE_STATE_DIR", root.join(".mise-state"))
            .env("MISE_CACHE_DIR", root.join(".mise-cache"))
            .env("MISE_CONFIG_DIR", root.join(".mise-config"))
            .env(
                "MISE_GLOBAL_CONFIG_FILE",
                root.join(".mise-config/config.toml"),
            )
            .env("XDG_CONFIG_HOME", root.join(".xdg-config"))
            .env("XDG_DATA_HOME", root.join(".xdg-data"))
            .env("XDG_STATE_HOME", root.join(".xdg-state"))
            .env("XDG_CACHE_HOME", root.join(".xdg-cache"))
            .env("MISE_TRUSTED_CONFIG_PATHS", root)
            .env("MISE_CEILING_PATHS", root.parent().unwrap_or(root))
            .env_remove("MISE_ENV");
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("MISE_TASK_")
                || name.starts_with("NUS_")
                || name.starts_with("__MISE_")
            {
                cmd.env_remove(&*name);
            }
        }
        cmd
    };
    let write_exec = |path: &std::path::Path, text: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };

    // 1. Template and task type declared in the same `mise.toml`.
    let single = dir.join("single");
    fs::create_dir_all(&single).unwrap();
    fs::write(
        single.join("mise.toml"),
        r#"[task_templates.base]
usage = 'flag (int)"--count <n>" default="1"'

[tasks."demo:item"]
file = "item.nu"
"#,
    )
    .unwrap();
    write_exec(
        &single.join("item.nu"),
        "#!/usr/bin/env nus\nexport def parse [raw: string]: nothing -> record<id: string> { {id: $raw} }\n",
    );
    let hello = single.join(".mise/tasks/hello.nu");
    write_exec(
        &hello,
        "#!/usr/bin/env nus\n#MISE extends=\"base\"\n#USAGE arg \"<name>\"\n$\"($usage.args.name): ($usage.flags.count + 1)\"\n",
    );
    let typed = single.join(".mise/tasks/typed.nu");
    write_exec(
        &typed,
        "#!/usr/bin/env nus\n#USAGE flag (demo:item)\"--item <id>\" default=\"a\"\n$usage.flags.item.id\n",
    );

    for target in [&hello, &typed] {
        let out = mise_cmd(&single, &single, &["check", target.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nus check must resolve Mise template/task type for {}:\n{}",
            target.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Closed `$usage` checking still catches typos after resolving the template.
    let typo = single.join(".mise/tasks/typo.nu");
    write_exec(
        &typo,
        "#!/usr/bin/env nus\n#MISE extends=\"base\"\n$usage.flags.nonexistent\n",
    );
    let typo_out = mise_cmd(&single, &single, &["check", typo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!typo_out.status.success(), "typo must still fail nus check");
    assert!(
        String::from_utf8_lossy(&typo_out.stderr).contains("$usage.flags.nonexistent"),
        "{}",
        String::from_utf8_lossy(&typo_out.stderr)
    );

    // 2. With `--context-json`, stay offline and strict.
    let offline = mise_cmd(
        &single,
        &single,
        &[
            "check",
            "--context-json",
            r#"{"usage_env": {}}"#,
            hello.to_str().unwrap(),
        ],
    )
    .output()
    .unwrap();
    assert!(
        !offline.status.success(),
        "--context-json without template must stay strict and fail"
    );
    let offline_err = String::from_utf8_lossy(&offline.stderr);
    assert!(
        offline_err.contains("unresolved") && offline_err.contains("base"),
        "{offline_err}"
    );

    // 3. Without Mise on PATH, `#MISE extends` still fails.
    let no_mise = mise_cmd(&single, &single, &["check", hello.to_str().unwrap()])
        .env("PATH", single.join("no-such-bin"))
        .output()
        .unwrap();
    assert!(
        !no_mise.status.success(),
        "missing mise must still fail nus check on #MISE extends"
    );
    let no_mise_err = String::from_utf8_lossy(&no_mise.stderr);
    assert!(no_mise_err.contains("base"), "{no_mise_err}");

    // 4. A script with no unresolved templates or task types must not start Mise at all.
    let spy_bin = single.join("spy-bin");
    let spy_log = single.join("mise-started");
    write_exec(
        &spy_bin.join("mise"),
        &format!("#!/bin/sh\necho ran > {:?}\nexit 99\n", spy_log),
    );
    let standalone = single.join("standalone.nu");
    write_exec(
        &standalone,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n$usage.args.name\n",
    );
    let spy_out = mise_cmd(&single, &single, &["check", standalone.to_str().unwrap()])
        .env("PATH", &spy_bin)
        .output()
        .unwrap();
    assert!(
        spy_out.status.success(),
        "script without extends/task types must pass without starting mise:\n{}",
        String::from_utf8_lossy(&spy_out.stderr)
    );
    assert!(
        !spy_log.exists(),
        "script without extends/task types must never invoke mise"
    );

    // 5. Template declared in a parent config of a Mise monorepo.
    let mono = dir.join("mono");
    fs::create_dir_all(mono.join("packages/app")).unwrap();
    fs::write(
        mono.join("mise.toml"),
        r#"monorepo_root = true

[monorepo]
config_roots = ["packages/*"]

[task_templates.base]
usage = 'flag (int)"--count <n>" default="2"'
"#,
    )
    .unwrap();
    fs::write(
        mono.join("packages/app/mise.toml"),
        "[task_config]\nincludes = [\".mise/tasks\"]\n",
    )
    .unwrap();
    let mono_hello = mono.join("packages/app/.mise/tasks/hello.nu");
    write_exec(
        &mono_hello,
        "#!/usr/bin/env nus\n#MISE extends=\"base\"\n#USAGE arg \"<name>\"\n$\"($usage.args.name): ($usage.flags.count + 1)\"\n",
    );
    let mono_out = mise_cmd(&mono, &mono, &["check", mono_hello.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        mono_out.status.success(),
        "nus check must resolve parent monorepo template:\n{}",
        String::from_utf8_lossy(&mono_out.stderr)
    );

    // 6. Calling a script that uses `#MISE extends` or a Mise task type passes `nus check`,
    //    and invalid flags against the resolved callee signature are caught.
    let caller_ext = single.join(".mise/tasks/caller_ext.nu");
    write_exec(&caller_ext, "#!/usr/bin/env nus\n./hello.nu hi --count 2\n");
    let caller_typed = single.join(".mise/tasks/caller_typed.nu");
    write_exec(&caller_typed, "#!/usr/bin/env nus\n./typed.nu --item a\n");
    for caller in [&caller_ext, &caller_typed] {
        let out = mise_cmd(&single, &single, &["check", caller.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nus check must resolve Mise template/task type in called script {}:\n{}",
            caller.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let caller_bad_flag = single.join(".mise/tasks/caller_bad_flag.nu");
    write_exec(
        &caller_bad_flag,
        "#!/usr/bin/env nus\n./hello.nu hi --bogus\n",
    );
    let bad_flag_out = mise_cmd(
        &single,
        &single,
        &["check", caller_bad_flag.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert!(
        !bad_flag_out.status.success(),
        "nus check must still reject unknown flags on resolved callee"
    );

    // 7. Checking a script that calls a script with a `mount` (even combined with `#MISE extends`)
    //    must never execute the mount command, and neither must a plan, however deep the call is.
    let mount_marker = single.join("mount-ran");
    let mount_cmd = format!("touch '{}'", mount_marker.display());
    let mounted = single.join(".mise/tasks/mounted.nu");
    write_exec(
        &mounted,
        &format!(
            "#!/usr/bin/env nus\n#MISE extends=\"base\"\n#USAGE cmd tasks {{ mount run={mount_cmd:?} }}\n$usage\n"
        ),
    );
    let caller_mounted = single.join(".mise/tasks/caller_mounted.nu");
    write_exec(
        &caller_mounted,
        "#!/usr/bin/env nus\n./mounted.nu tasks list\n",
    );
    let mounted_out = mise_cmd(
        &single,
        &single,
        &["check", caller_mounted.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert!(
        !mount_marker.exists(),
        "nus check must never execute a mount command on a called script"
    );
    assert!(
        !mounted_out.status.success(),
        "nus check on caller of unresolved mount must fail without executing it"
    );
    let mounted_err = String::from_utf8_lossy(&mounted_out.stderr);
    assert!(mounted_err.contains("unresolved mount"), "{mounted_err}");

    let outer = single.join(".mise/tasks/outer.nu");
    write_exec(&outer, "#!/usr/bin/env nus\n./caller_mounted.nu\n");
    for script in [&caller_mounted, &outer] {
        let planned = mise_cmd(&single, &single, &["plan", script.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(planned.status.success(), "{planned:?}");
        assert!(
            !mount_marker.exists(),
            "nus plan must never execute a mount command: {}",
            script.display()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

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
fn nus_check_permits_hidden_flags_ancestor_bindings_and_model_external_subcommand() {
    let dir = temp_dir("usage-fields-model");
    let nus = env!("CARGO_BIN_EXE_nus");

    // 1. Hidden flag (`hide=#true`) accessed via `$usage.flags.secret?` and `$usage.flags.secret`.
    let hidden_script = dir.join("hidden.nu");
    fs::write(
        &hidden_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--visible"
#USAGE flag "--secret <token>" hide=#true
[$usage.flags.visible $usage.flags.secret? $usage.flags.secret]
"#,
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&hidden_script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected hidden flag access to pass nus check:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Ancestor-only non-global flag & positional arg accessed in child subcommand script.
    let tree = dir.join("tree");
    fs::create_dir_all(&tree).unwrap();
    fs::write(
        tree.join("mod.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag "--root-only <v>"
#USAGE arg "<root-arg>"
#USAGE subcommand_required #true
"#,
    )
    .unwrap();
    let child = tree.join("sub.nu");
    fs::write(
        &child,
        r#"#!/usr/bin/env nus
#USAGE flag "--local"
[$usage.flags.local $usage.flags.root_only? $usage.args.root_arg?]
"#,
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&child)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected ancestor-only bindings in child script to pass nus check:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A genuine typo in the child script still fails nus check.
    let child_typo = tree.join("typo.nu");
    fs::write(
        &child_typo,
        r#"#!/usr/bin/env nus
#USAGE flag "--local"
$usage.flags.does_not_exist?
"#,
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&child_typo)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected undeclared flag typo in child script to fail nus check"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$usage.flags.does_not_exist"), "{stderr}");

    // 3. Sidecar-declared `external_subcommand #true` (NO `external_subcommand` text in `.nu`!) passes.
    let sidecar_script = dir.join("ext_sidecar.nu");
    fs::write(&sidecar_script, "#!/usr/bin/env nus\n$usage.external?\n").unwrap();
    fs::write(
        dir.join(".ext_sidecar.nu.usage.kdl"),
        "external_subcommand #true\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&sidecar_script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected sidecar-declared external_subcommand to allow $usage.external:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Plain comment mentioning `external_subcommand` MUST NOT allow `$usage.external`.
    let comment_only = dir.join("comment_external.nu");
    fs::write(
        &comment_only,
        "#!/usr/bin/env nus\n# external_subcommand #true (comment only!)\n#USAGE flag \"--ok\"\n$usage.external?\n",
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&comment_only)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "comment mentioning external_subcommand must NOT allow $usage.external"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("$usage.external"), "{stderr}");

    // 5. Multi-command handler module accessing hidden flag passes nus check.
    let handler_mod = dir.join("handler_hidden.nu");
    fs::write(
        &handler_mod,
        r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "apply" {
#USAGE   flag "--secret <v>" hide=#true
#USAGE }
export def apply [usage] {
    $usage.flags.secret?
}
"#,
    )
    .unwrap();
    let out = Command::new(nus)
        .args(["check"])
        .arg(&handler_mod)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected handler module accessing hidden flag to pass nus check:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 6. Optional and default-valued `def main` parameters still receive `$usage` field checking.
    for (filename, main_sig) in [
        ("opt_main_typo.nu", "def main [usage?] { $usage.args.typo }"),
        (
            "default_main_typo.nu",
            "def main [usage = {}] { $usage.args.typo }",
        ),
    ] {
        let script = dir.join(filename);
        fs::write(
            &script,
            format!("#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n{main_sig}\n"),
        )
        .unwrap();
        let res = Command::new(nus)
            .args(["check"])
            .arg(&script)
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "nus check must reject undeclared $usage.args.typo in `{main_sig}`"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(stderr.contains("$usage.args.typo"), "{stderr}");
    }

    let opt_main_ok = dir.join("opt_main_ok.nu");
    fs::write(
        &opt_main_ok,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\ndef main [usage?] { $usage.args.name }\n",
    )
    .unwrap();
    let res_ok = Command::new(nus)
        .args(["check"])
        .arg(&opt_main_ok)
        .output()
        .unwrap();
    assert!(
        res_ok.status.success(),
        "expected valid optional main param script to pass nus check:\n{}",
        String::from_utf8_lossy(&res_ok.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

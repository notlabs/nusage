//! The calls people and agents write by habit, against the module of `fixtures/binary-everyday`.
//! The fixture's cases say what each call runs and returns.
//! These tests cover what a case cannot: `nus check`, and stderr while a command runs.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/binary-everyday")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-everyday-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `nus check` on a script that loads the fixture's module and makes one call.
fn check(dir: &Path, call: &str) -> Output {
    check_with(&fixture().join("expected/repo.nu"), dir, call)
}

fn check_with(module: &Path, dir: &Path, call: &str) -> Output {
    let module = nusage_nu::word(&module.to_string_lossy());
    let script = dir.join("script.nu");
    fs::write(&script, format!("use {module} *\n{call}\n")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("check")
        .arg(&script)
        .output()
        .unwrap()
}

#[test]
fn check_accepts_every_way_to_write_a_call() {
    let dir = temp_dir("accepts");
    for call in [
        // Aliases of the spec, of a level above, hidden, and of an overlay.
        "repo lg -r @-",
        "repo b l",
        "repo bookmark ls",
        "repo st -R there",
        // An alias has the output type of its target.
        "let id: string = (repo lg).id; $id",
        "repo b l | get at | first | format date '%F'",
        // One value and several.
        "repo describe -m hello",
        "repo describe -m [hello world]",
        "let text = 'hello'; repo describe -m $text",
        "let texts = [a b]; repo describe -m $texts",
        "repo log -n 2",
        // What the spec knows and the module does not define.
        "repo --version",
        "repo help",
        "repo -p log",
        "repo debug --all",
        // A word that only a run can tell.
        "let word = 'mine'; repo $word",
        "let words = [mine --all]; repo ...$words",
        // The binary itself.
        "^repo stauts",
    ] {
        let out = check(&dir, call);
        assert!(out.status.success(), "{call}: {out:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_reports_what_a_shell_would_hand_to_the_binary() {
    let dir = temp_dir("reports");
    for (call, finding) in [
        (
            "repo stauts",
            "`repo` has no command `stauts`, did you mean `status`? To run it anyway, call the binary: `^repo stauts`",
        ),
        (
            "def helper [] { if true { repo stauts | lines } }",
            "`repo` has no command `stauts`",
        ),
        ("repo -R there stauts", "`repo` has no command `stauts`"),
        (
            "repo --versoin",
            "`repo` has no flag `--versoin`, did you mean `--version`?",
        ),
        (
            "repo -R there log -r x",
            "flags before `log` make this a call of `repo`, which returns text; write `repo log` first and then `-R there`",
        ),
        (
            "repo describe -m one -m two",
            "`repo describe` has `--message` more than once, and Nushell keeps only the last; write `--message [a b]`",
        ),
        // Commands themselves stay strict, under an alias as well.
        ("repo b list extra", "xtra positional"),
        ("repo st --nope", "nope"),
        ("let id: int = (repo lg).id; $id", "mismatch"),
        ("repo log -n two", "[Int, List(Int)]"),
    ] {
        let out = check(&dir, call);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{call} passed");
        assert!(stderr.contains(finding), "{call}: {stderr}");
        assert!(stderr.contains("line 2"), "{call}: {stderr}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// A list with an error in it is a string to Nushell, where the value can also be one.
#[test]
fn check_reports_a_list_that_is_text() {
    let dir = temp_dir("lists");
    let vcs = fixture().join("../binary-args/expected/vcs.nu");
    let repo = fixture().join("expected/repo.nu");
    for (module, call) in [
        (
            &repo,
            "let id = 'b'; repo describe -m [a $id ($id) $\"($id)..c\" \"true\"]",
        ),
        (&repo, "repo describe -m [a, \"b ] c\", 5]"),
        (&repo, "repo describe -m \"[a $id]\""),
        (&repo, "repo describe -m [a]b"),
        (&repo, "repo describe -m [$]"),
        (&repo, "repo describe -m [^$]"),
        (
            &vcs,
            "vcs push [ab] [a-z][0-9] [5$] [$_] [$a-z] [[:alpha:]] [a|b] [a,b] ...[a b]",
        ),
    ] {
        let out = check_with(module, &dir, call);
        assert!(out.status.success(), "{call}: {out:?}");
    }
    for (module, call, finding) in [
        (
            &repo,
            "repo describe -m [a $typo]",
            "`repo describe` gets `[a $typo]` as one text and not as a list; check the variables in it, and quote `true`, `false`, `null` and a word that starts with code",
        ),
        (
            &repo,
            "let id = 'b'; repo describe --message=[($id)..c a]",
            "`repo describe` gets `[($id)..c a]` as one text",
        ),
        (
            &repo,
            "repo describe -m [true \"*.log\"]",
            "`repo describe` gets `[true \"*.log\"]` as one text",
        ),
        (
            &repo,
            "repo describe -m [...$typo]",
            "`repo describe` gets `[...$typo]` as one text",
        ),
        (
            &vcs,
            "let more = [a]; vcs push [...$more]",
            "`vcs push` gets `[...$more]` as one text",
        ),
        (
            &repo,
            "repo describe -m [true]",
            "`repo describe` gets `[true]` as one text",
        ),
        (
            &vcs,
            "let dir = 'a'; vcs push [$dir]",
            "`vcs push` gets `[$dir]` as one text and not as a list; write `...[$dir]` for the words in it, or quote all of it",
        ),
        (
            &vcs,
            "let dir = 'a'; vcs push [$dir \"b c\"]",
            "`vcs push` gets `[$dir \"b c\"]` as one text and not as a list; write `...[$dir \"b c\"]` for the words in it, or quote all of it",
        ),
    ] {
        let out = check_with(module, &dir, call);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{call} passed");
        assert!(stderr.contains(finding), "{call}: {stderr}");
        // One finding for one mistake.
        assert!(!stderr.contains("quotes_inside"), "{call}: {stderr}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Nushell takes these words for something else than the binary would, without a word about it.
#[test]
fn check_reports_what_nushell_would_change() {
    let dir = temp_dir("changes");
    let module = fixture().join("../binary-args/expected/vcs.nu");
    for call in [
        "vcs push --force-with-lease=main origin",
        "vcs push --force-with-lease true origin",
        "let lease = 'main'; vcs push --force-with-lease=$lease origin",
        "vcs push --force-with-lease null origin",
        // Named in the help of a flag with an optional value.
        "vcs push --port 5 origin",
        "vcs push --port \"~/a\" ~/a ~",
        "let dir = 'a'; vcs push $\"($dir)/b\" ($\"($dir)/*\") *.md \"*.md\" true",
        // The binary takes the next word too.
        "vcs push --sign key origin",
        "vcs push origin \"--\" main",
        "vcs push --port \"a 'b'\" 'a \"b\"' r#'a \"b\"'# `a b` $\"it's\"",
        "let dir = 'a'; vcs push ($dir)/\"b\" (\"a *.md\" | into glob) x=$\"y z\" ...[a\"b c\" \"a\"\"b\"]",
        "let dir = 'a'; vcs push --port=$\"it's \\\"($dir | str replace \"a\" \"b\")\\\"\"",
        "vcs push --port=$'a \"b\"'",
        // `^vcs` expands the pattern too.
        "let dir = 'a'; vcs push b/($dir)-*.md ~/($dir)/*.md",
        // The only quotes are in the code.
        "'a' | each { vcs push --port b($in | str replace \"a\" \"b\") c/($in | str join \",\") }",
        "'a' | each { vcs push --port ($in)\" b\" }",
        "let dir = 'a'; vcs push --port b:($dir | split row ')' | str join '')",
        "vcs push --port=r#'a \"b\"'#",
        "vcs push origin -f # -- not a word of the call",
    ] {
        let out = check_with(&module, &dir, call);
        assert!(out.status.success(), "{call}: {out:?}");
    }
    for (call, finding) in [
        (
            "vcs push --force-with-lease origin",
            "`vcs push` takes `origin` for the value of `--force-with-lease`; write `--force-with-lease=origin` if it is, and `--force-with-lease true origin` if not",
        ),
        (
            "let fork = 'fork'; vcs push --force-with-lease $fork",
            "write `--force-with-lease=$fork` if it is, and `--force-with-lease true $fork` if not",
        ),
        (
            "vcs push --force-with-lease=a --force-with-lease=b origin",
            "`vcs push` has `--force-with-lease` more than once, and Nushell keeps only the last; call the binary: `^vcs push`",
        ),
        (
            "let dir = 'a'; vcs push $\"($dir)/*\"",
            "Nushell expands the pattern in `$\"($dir)/*\"` for `vcs push`; write `($\"($dir)/*\")` to pass it as it is",
        ),
        (
            "let dir = 'a'; vcs push ...[b $\"($dir)/*\"]",
            "Nushell expands the pattern in `$\"($dir)/*\"` for `vcs push`",
        ),
        (
            "let dir = 'a'; vcs push ($dir)/*.md",
            "Nushell expands the pattern in `($dir)/*.md` for `vcs push`; write `($\"($dir)/*.md\")` to pass it as it is",
        ),
        (
            "vcs push --port ~/a origin",
            "`vcs push` gets the `~` of `--port ~/a` as it is written; write `$\"($nu.home-dir)/a\"` for the home directory, or quote it",
        ),
        (
            "vcs push ...[a ...[$\"($env.PWD)/*\"]]",
            "Nushell expands the pattern in `$\"($env.PWD)/*\"` for `vcs push`",
        ),
        (
            "vcs push --port `~/a b` origin",
            "`vcs push` gets the `~` of `--port `~/a b`` as it is written; write `$\"($nu.home-dir)/a b\"` for the home directory",
        ),
        (
            "vcs push --port ~/\"a b\" origin",
            "write `$\"($nu.home-dir)/a b\"` for the home directory",
        ),
        (
            "vcs push --port=fix:\"a b\" origin",
            "`vcs push` gets the quotes inside `fix:\"a b\"` as they are written; write `\"fix:a b\"`",
        ),
        (
            "vcs push --port a\"\\\"b\\\"\"'c d' origin",
            "as they are written; write `\"a\\\"b\\\"c d\"`",
        ),
        (
            "vcs push origin dir/`a b`/*.md",
            "write `(\"dir/a b/*.md\" | into glob)`",
        ),
        ("vcs push a~/'b c'", "write `\"a~/b c\"`"),
        (
            "vcs push --port fix:\"a (1 + 1)\" origin",
            "`vcs push` gets the quotes inside `fix:\"a (1 + 1)\"` as they are written; write `\"fix:a (1 + 1)\"`",
        ),
        (
            "let dir = 'a'; vcs push x($dir)\"b c\"",
            "write `$\"x($dir)b c\"`",
        ),
        (
            "vcs push \"a b\"/*.md",
            "gets the quotes inside `\"a b\"/*.md` as they are written; write `(\"a b/*.md\" | into glob)`",
        ),
        ("vcs push \"v\"1.0", "write `\"v1.0\"`"),
        // Code that is right only with the variables and commands of the script.
        (
            "let n = 2; vcs push --port a($n..5 | length)\" (b)\"",
            "write `$\"a($n..5 | length) \\(b)\"`",
        ),
        (
            "def \"str slug\" [] { }; vcs push \"v\"('a' | str slug)",
            "write `$\"v('a' | str slug)\"`",
        ),
        (
            "def fill [w: string] { }; vcs push (fill 'w')/*.md",
            "write `($\"(fill 'w')/*.md\")` to pass it as it is",
        ),
        (
            "let n = 2; vcs push --port ~/($n..5 | length)",
            "write `$\"($nu.home-dir)/($n..5 | length)\"` for the home directory",
        ),
        (
            "'a' | each { vcs push --port b:($in)\" c\" }",
            "write `$\"b:($in) c\"`",
        ),
        ("'a' | each { vcs push \"b\"($in) }", "write `$\"b($in)\"`"),
        (
            "let dir = 'a'; vcs push --port x($dir | split row ')' | str join '')' y'",
            "write `$\"x($dir | split row ')' | str join '') y\"`",
        ),
        (
            "let dir = 'a'; vcs push ...[?($dir)\"b c\"]",
            "write `($\"?($dir)\\\"b c\\\"\")` to pass it as it is",
        ),
        (
            "vcs push --port ~/x\"\\d\"",
            "gets the `~` of `--port ~/x\"\\d\"` as it is written; quote all of it",
        ),
        // `^vcs` would not run with that escape.
        (
            "vcs push --port \"a\" x\"\\d (1 + 1)\"",
            "gets the quotes inside `x\"\\d (1 + 1)\"` as they are written; quote all of it",
        ),
        ("vcs push ...[a \"v\"/*]", "write `(\"v/*\" | into glob)`"),
        ("vcs push 'v'(1 + 1)", "write `$\"v(1 + 1)\"`"),
        ("vcs push --port `a b`/c", "write `\"a b/c\"`"),
        (
            "let dir = 'a'; vcs push --port=($dir)\": b\"",
            "write `$\"($dir): b\"`",
        ),
        (
            "let dir = 'a'; vcs push --port=$\"($dir)\"/\"a b\"",
            "write `$\"($dir)/a b\"`",
        ),
        ("vcs push refs/\"*\"", "write `(\"refs/*\" | into glob)`"),
        (
            "let dir = 'a'; vcs push ($dir)/\"a b\"/*.md",
            "write `($\"($dir)/\\\"a b\\\"/*.md\")` to pass it as it is",
        ),
        ("vcs push ~/'b c'", "write `$\"($nu.home-dir)/b c\"`"),
        (
            "vcs push origin -- main",
            "Nushell drops the `--` of `vcs push`; write `\"--\"` to pass it on",
        ),
        (
            "vcs push -ff origin",
            "`vcs push` has `--force` more than once, and Nushell counts it once; call the binary: `^vcs push`",
        ),
    ] {
        let out = check_with(&module, &dir, call);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{call} passed");
        assert!(stderr.contains(finding), "{call}: {stderr}");
    }
    // A word without its end takes in the next one, so only that is reported.
    for call in [
        "let dir = 'a'; print (vcs push b/($dir)[ c)",
        "print (vcs push --port ~/x[ c)",
        "vcs push it's",
    ] {
        let out = check_with(&module, &dir, call);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{call} passed");
        assert!(!stderr.contains("`vcs push`"), "{call}: {stderr}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// `nus plan` sees the command a generated one runs through its error helper, and nothing the helper adds.
#[test]
fn plan_sees_through_the_error_helper() {
    let dir = temp_dir("plan");
    let module = nusage_nu::word(&fixture().join("expected/repo.nu").to_string_lossy());
    let script = dir.join("script.nu");
    fs::write(&script, format!("use {module} *\nrepo b l\n")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("plan")
        .arg(&script)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["analysis"]["kind"], "closed", "{plan:#}");
    let script = plan["partial_eval"]["residual_script"].as_str().unwrap();
    assert!(script.contains("^repo bookmark list --json"), "{script}");
    assert!(!script.contains("complete"), "{script}");
    fs::remove_dir_all(dir).unwrap();
}

/// A module written before the generator knew an alias does not carry the spec.
#[test]
fn check_reports_a_module_without_an_alias() {
    let dir = temp_dir("stale");
    let module = dir.join("repo.nu");
    let text = fs::read_to_string(fixture().join("expected/repo.nu")).unwrap();
    let line = "export alias \"repo b ls\" = repo bookmark list\n";
    assert!(text.contains(line));
    let check = |text: String| {
        fs::write(&module, text).unwrap();
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("check")
            .arg(fixture().join("repo.usage.kdl"))
            .arg(&module)
            .arg("--overlay")
            .arg(fixture().join("repo.overlay.kdl"))
            .output()
            .unwrap()
    };
    let missing = check(text.replace(line, ""));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("`repo b ls`: no alias of `repo bookmark list`"),
        "{stderr}"
    );
    let wrong = check(text.replace(line, "export alias \"repo b ls\" = repo describe\n"));
    let stderr = String::from_utf8_lossy(&wrong.stderr);
    assert!(stderr.contains("`repo b ls`: the spec has it as an alias of `repo bookmark list`, whose parameters differ"), "{stderr}");
    assert!(check(text).status.success());
    fs::remove_dir_all(dir).unwrap();
}

/// The binary holds until the test has read its first line, so the line can only have come while it ran.
#[test]
fn stderr_shows_while_a_command_runs_and_becomes_its_error() {
    let dir = temp_dir("stderr");
    let fake = dir.join("repo");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo "fetching" >&2
tries=0
while [ ! -e "$SEEN" ] && [ $tries -lt 200 ]; do sleep 0.05; tries=$((tries + 1)); done
[ -e "$SEEN" ] || { echo "nobody read stderr" >&2; exit 9; }
echo "disk is full" >&2
exit 3
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let module = nusage_nu::word(&fixture().join("expected/repo.nu").to_string_lossy());
    let seen = dir.join("seen");
    let path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(dir.clone()).chain(std::env::split_paths(&path)))
            .unwrap();
    let mut nu = Command::new("nu")
        .args(["-n", "-c"])
        .arg(format!(
            "use {module} *; try {{ repo log }} catch {{|e| $e.msg | to json --raw }}"
        ))
        .env("PATH", path)
        .env("SEEN", &seen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A `nu` that mise wraps can say something of its own first.
    let mut lines = BufReader::new(nu.stderr.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap() == "fetching"));
    fs::write(&seen, "").unwrap();
    assert!(lines.any(|line| line.unwrap() == "disk is full"));
    let out = nu.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        r#""fetching\ndisk is full""#
    );
    fs::remove_dir_all(dir).unwrap();
}

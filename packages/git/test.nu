#!/usr/bin/env nus
#USAGE about "Hold Git's typed commands to what the Git on PATH does"
use std/assert
$env.NUS_MODULES = {
    git: ($env.FILE_PWD | path join dist git.nu)
} | to nuon
let dir = mktemp --directory
# Nothing of the user's, and settings that change what the commands print for people.
$env.HOME = $dir
$env.XDG_CONFIG_HOME = $dir
$env.GIT_CONFIG_NOSYSTEM = "1"
$env.GIT_CONFIG_GLOBAL = $dir | path join config
for setting in [
    [user.name "A Person"]
    [user.email person@example.com]
    [init.defaultBranch main]
    [protocol.file.allow always]
    [column.ui always]
    [color.ui always]
    [core.quotePath true]
    [log.showSignature true]
    [log.decorate short]
    [log.date relative]
    [log.abbrevCommit true]
    [status.short true]
    [status.branch true]
    [status.showStash true]
    [diff.noprefix true]
    [versionsort.suffix -rc]
] {
    ^git config set --global ...$setting
}
"[core]\n\tvalueless\n" | save --append $env.GIT_CONFIG_GLOBAL

# Runs a script the way a user does, and returns what its last line does.
def script [body: string]: nothing -> any {
    let file = $dir | path join script.nu
    $"#!/usr/bin/env nus\n($body)\n| to nuon\n" | save --force $file
    ^nus $file | from nuon
}

let repo = $dir | path join repo
^git init --quiet $repo
cd $repo
"one\n" | save "a file.txt"
"kept\n" | save kept.txt
^git add .
^git commit --quiet --message "The first, with | and ü\n\nIts body\nin two lines"
let first = ^git rev-parse HEAD

# A tag is made by the same command that lists them.
assert equal (script 'git tag light; git tag --annotate v1.0.0 --message "Version 1"; git tag | select name type peeled subject') [
    [name type peeled subject];
    [light commit null "The first, with | and ü"]
    [v1.0.0 tag $first "Version 1"]
]
let annotated = ^git rev-parse v1.0.0

# Another repository's tags, which is what the package was asked for.
let remote = $dir | path join remote.git
^git clone --quiet --bare $repo $remote
^git remote add upstream $remote
assert equal (script 'git ls-remote --tags upstream') [
    [ref name oid peeled];
    [refs/tags/light light $first null]
    [refs/tags/v1.0.0 v1.0.0 $annotated $first]
]
assert equal (script 'git ls-remote --tags --refs upstream | get name') [light v1.0.0]
assert equal (script 'git ls-remote --tags upstream "v*" | get name') [v1.0.0]
assert equal (script 'git ls-remote upstream | get name') [HEAD main light v1.0.0]
assert equal (script 'git ls-remote --tags upstream "none*"') []
# An address stays as it is, quoted or not.
assert equal (script $"git ls-remote --tags --refs file://($remote) | get name") [light v1.0.0]

# `~` is the home directory in an option's value too, unless it is quoted.
"From a file" | save ($dir | path join message)
assert equal (script 'git tag noted --file ~/message; git tag --list noted | get subject') ["From a file"]
^git tag --delete noted | ignore

# A pattern goes on as it is written, unless it is an operand of its own, and `true` is a word too.
assert equal (script 'git config set test.on true; ^git config get test.on') "true"
^git checkout-index --all $"--prefix=($dir)/plain/"
assert equal (script 'git checkout-index --all --prefix ~/typed/; ls ~/typed | get name | path basename') (ls ($dir | path join plain) | get name | path basename)
"" | save x.log
"" | save y.log
"" | save z.txt
assert equal (script 'git ls-files --others --exclude=*.log') [z.txt]
assert equal (script 'git ls-files --others --exclude *.log') [z.txt]
assert equal (script 'git ls-files --others *.log') [x.log y.log]
rm x.log y.log z.txt

# A side branch, merged.
assert equal (script 'git branch side; git branch | select name current') [[name current]; [main true] [side false]]
^git switch --quiet side
^git mv "a file.txt" "moved ü.txt"
^git commit --quiet --message Second
^git switch --quiet main
"more\n" | save --append kept.txt
^git commit --quiet --all --message Third
^git merge --quiet --no-edit side
let log = script 'git log'
assert equal ($log.subject | sort) ["Merge branch 'side'" Second "The first, with | and ü" Third]
assert equal ($log.0 | select parents refs) {
    parents: [(^git rev-parse HEAD^1) (^git rev-parse HEAD^2)]
    refs: [HEAD refs/heads/main]
}
let oldest = $log | last
assert equal ($oldest | select oid parents refs body) {oid: $first, parents: [], refs: [refs/tags/v1.0.0 refs/tags/light], body: "Its body\nin two lines"}
assert equal ($oldest.author | select name email) {name: "A Person", email: person@example.com}
assert equal ($oldest.author.date | describe) datetime
assert equal (script 'git log --max-count 1 --no-merges --grep [Second nothing] | get subject') [Second]
assert equal (script 'git log --branches=si* --first-parent | get subject | first') Second
assert equal (script 'git log --diff-filter [A R] | get subject | sort') [Second "The first, with | and ü"]
assert equal (script 'git log v1.0.0..side | get subject') [Second]
assert equal (script 'git log v1.0.0..v1.0.0') []
assert equal (script 'git diff v1.0.0 HEAD') [
    [path status from];
    [kept.txt modified null]
    ["moved ü.txt" renamed "a file.txt"]
]
assert equal (script 'git for-each-ref refs/tags --contains $"v1.0.0" | select name type') [[name type]; [light commit] [v1.0.0 tag]]
assert equal (script 'git ls-tree HEAD | select path type mode') [[path type mode]; [kept.txt blob "100644"] ["moved ü.txt" blob "100644"]]
assert equal (script 'git ls-files') [kept.txt "moved ü.txt"]

# The push that a fork needs, with an option whose value may be left out.
^git remote add --fetch origin $remote o+e>| ignore
assert equal (script 'git push --quiet --force-with-lease true --set-upstream origin main; git branch | where current | get upstream') [origin/main]
assert equal (^git -C $remote rev-parse main) (^git rev-parse main)
assert equal (script 'git branch tracked origin/main') []
assert equal (script 'git tag light main --force') []
assert equal (^git rev-parse light) (^git rev-parse main)
^git switch --quiet --create fork v1.0.0
assert equal (script 'git pull --quiet --no-rebase --no-edit upstream main; ^git rev-parse HEAD') (^git rev-parse main)
^git switch --quiet main

# Changes in the index and the working tree.
^git mv kept.txt renamed.txt
"changed\n" | save --append "moved ü.txt"
"" | save "new file"
assert equal (script 'git status') [
    [path index worktree conflict from];
    ["moved ü.txt" null modified false null]
    [renamed.txt renamed null false kept.txt]
    ["new file" untracked untracked false null]
]
assert equal (script 'git diff --cached | get path') [renamed.txt]
assert equal (script 'git diff | get path') ["moved ü.txt"]
^git stash push --quiet --message "put away"
assert equal (script 'git stash list | select name subject') [[name subject]; ["stash@{0}" "On main: put away"]]
assert equal (script 'git stash list | get date.0 | describe') datetime
rm "new file"
assert equal (script 'git status') []

# Both sides of a conflict.
^git switch --quiet --create left
"left\n" | save --force kept.txt
^git commit --quiet --all --message Left
^git switch --quiet main
"right\n" | save --force kept.txt
^git commit --quiet --all --message Right
^git merge --quiet left | complete | ignore
assert equal (script 'git status | where conflict | select path index worktree') [[path index worktree]; [kept.txt unmerged unmerged]]
^git merge --abort

# A HEAD on no branch, and a second working tree.
let tree = $dir | path join "work tree"
^git worktree add --quiet --detach $tree v1.0.0
^git worktree lock --reason "in use" $tree
assert equal (script 'git worktree list | select path oid branch detached locked') [
    [path oid branch detached locked];
    [$repo (^git rev-parse HEAD) main false false]
    [$tree $first null true true]
]
cd $tree
assert equal (script 'git branch | where current | select ref name oid') [[ref name oid]; [HEAD HEAD $first]]
cd $repo

# What is no UTF-8, no date, and no ref.
let odd = $dir | path join "odd\nname"
^git clone --quiet --depth 1 $"file://($remote)" $odd e>| ignore
cd $odd
assert equal (script 'git log | get refs.0') [HEAD refs/heads/main refs/remotes/origin/main refs/remotes/origin/HEAD]
assert equal (script 'git branch | get worktree') [$odd]
0x[63 61 66 e9 0a] | save message
let tree = ^git rev-parse HEAD^{tree}
let undated = $"tree ($tree)\nauthor A Person <person@example.com>\ncommitter A Person <person@example.com> 1700000000 +0000\n\ncaf"
| into binary
| append 0x[e9 0a]
| bytes collect
| ^git hash-object -t commit -w --stdin --literally
^git update-ref refs/heads/odd $undated
let odd_commit = script 'git log odd' | first
assert equal ($odd_commit | select subject author.date) {subject: "caf\u{fffd}", author.date: null}
assert equal (script 'git for-each-ref refs/heads/odd | get subject') ["caf\u{fffd}"]
rm message
1..40 | each {|n| $"line ($n)" } | str join "\n" | save --force kept.txt
^git add kept.txt
^git commit --quiet --message Long
41..80 | each {|n| $"line ($n * 1000) changed" } | str join "\n" | save --force kept.txt
assert equal (script 'git diff --break-rewrites true | get status') [modified]
cd $repo

let config = script 'git config list --global'
assert equal ($config | where name in [user.name core.valueless] | select name value scope) [
    [name value scope];
    [user.name "A Person" global]
    [core.valueless null global]
]
# The rest is Git's own text.
assert equal (script 'git config get user.name') "A Person"
assert equal (script '[(git rev-parse HEAD) (^git rev-parse HEAD)] | uniq | length') 1

# Every option that a command completes is one of the spec, unless it is hidden there, and has a value
# if Git says so with a `=`.
def commands [cmd: record, words: list<string>]: nothing -> list<record> {
    [{words: $words, long: ($cmd.flags | each {|flag| $flag.long | append ($flag.negate? | default [] | str trim --left --char "-") } | flatten), valued: ($cmd.flags | where {|flag| $flag.arg? != null } | get long | flatten), hidden: ($cmd.hide? | default false)}]
    | append ($cmd.subcommands | transpose word cmd | each {|sub| commands $sub.cmd ($words | append $sub.word) } | flatten)
}
let known = commands (^usage generate json --file ($env.FILE_PWD | path join dist git.usage.kdl) | from json | get cmd) []
| skip 1
| where not hidden
assert greater ($known | length) 100
let missing = $known | par-each --keep-order {|command|
    let completed = ^git ...$command.words --git-completion-helper-all | complete
    if $completed.exit_code != 0 { [] } else {
        $completed.stdout
        | split row --regex '\s+'
        | where $it starts-with "--" and $it != "--"
        | str trim --left --char "-"
        | where {|option|
            let long = $option | str trim --right --char "="
            $long not-in $command.long or ($option ends-with "=" and $long not-in $command.valued)
        }
        | each {|option| $"($command.words | str join ' ') --($option)" }
    }
} | flatten
assert equal $missing []
cd /
rm --recursive --force $dir
print $"(^git --version): typed commands and text agree"

use std/assert
use std/testing *
use common.nu task-targets
const here = path self | path dirname

@test
def "Checks that read the whole repository never reuse a graph-only result" [] {
    let config = open ($here | path join .mise conf.d tasks.toml)
    for task in [check acceptance] {
        assert not ($config.tasks | get $task | get -o cache.enabled | default $config.task_config.cache.enabled)
    }
}

@test
def "Task selectors preserve ellipses and resolve relative project paths" [] {
    let tasks = [{name: '//crates/a:test'} {name: '//crates/b:test'} {name: '//crates/a:doc'}]
    for target in ['//crates/...:test' './crates/...:test'] {
        assert equal (task-targets $tasks $target '.') [crates/a crates/b]
    }
    assert equal (task-targets $tasks '../crates/...:test' app) [crates/a crates/b]
}

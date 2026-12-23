# Run a command for its output, and fail with what the command said when it fails.
# Nushell's own error has only the exit code, since stderr went to the terminal. Here
# `tee` shows stderr as it arrives and `complete` keeps a copy for the error.
def "nus output" [
    command: string  # The command as an error names it.
    run: closure
]: nothing -> any {
    let ran = do $run | tee --stderr { print --stderr --raw --no-newline } | complete
    if $ran.exit_code != 0 {
        let said = $ran.stderr | ansi strip | str trim
        let why = if $ran.exit_code < 0 {
            $"`($command)` was stopped by signal (0 - $ran.exit_code)"
        } else {
            $"`($command)` exited with code ($ran.exit_code)"
        }
        error make --unspanned (if ($said | is-empty) { {msg: $why} } else { {msg: $said, help: $why} })
    }
    # A captured external loses its last newline, as in `let text = ^command`.
    if ($ran.stdout | describe) == string {
        $ran.stdout | str replace --regex '\r?\n\z' ""
    } else {
        $ran.stdout
    }
}

# Run a command for its output, and fail with what the command said when it fails.
# Nushell's own error has only the exit code, since stderr went to the terminal. Here
# `tee` shows stderr as it arrives and `complete` keeps a copy for the error.
def "nus output" [
    command: string  # The command as an error names it.
    run: closure
]: any -> any {
    # At a prompt the person sees stderr, so the command keeps the terminal for its colors and
    # progress bars, and a failure is Nushell's own error.
    if $nu.is-interactive {
        let out = do $run
        $out
    } else {
        let ran = do $run | tee --stderr { print --stderr --raw --no-newline } | complete
        if $ran.exit_code != 0 { nus failed $command $ran }
        # A captured external loses its last newline, as in `let text = ^command`.
        if ($ran.stdout | describe) == string {
            $ran.stdout | str replace --regex '\r?\n\z' ""
        } else {
            $ran.stdout
        }
    }
}

# The error of a command that `complete` collected: what it said on stderr, and its exit code
# in `$err.details.code`, as only Nushell's own error for an external can have an `exit_code`.
def "nus failed" [command: string, ran: record]: nothing -> error {
    let said = $ran.stderr | ansi strip | str trim
    let why = if $ran.exit_code < 0 {
        $"`($command)` was stopped by signal (0 - $ran.exit_code)"
    } else {
        $"`($command)` exited with code ($ran.exit_code)"
    }
    let code = $"nus::exit::($ran.exit_code)"
    error make --unspanned (if ($said | is-empty) {
        {msg: $why, code: $code}
    } else {
        {msg: $said, code: $code, help: $why}
    })
}

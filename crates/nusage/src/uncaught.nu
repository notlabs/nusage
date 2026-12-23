# Exit as the tool did when a script leaves its failure uncaught. `error make` can't set an exit
# code, so `nus failed` puts it in the error's code. Every other error goes on as it was.
def __nus_uncaught [error: record]: nothing -> nothing {
    let code = $error.details.code? | default ""
    if $code not-starts-with "nus::exit::" { error make $error }
    # The help says how the tool ended. The message is what it printed, which was already shown.
    let ended = $error.details.help? | default $error.msg
    try { error make --unspanned {msg: $ended} } catch {|short|
        print --stderr --no-newline $short.rendered
    }
    exit ($code | str replace "nus::exit::" "" | into int)
}

# Print a result as Nushell does at the end of a script. A `try` with a `catch` collects what
# leaves it, so a slow list has to be printed inside.
def __nus_show []: any -> nothing {
    if (term size).columns >= 100 { table -e } else { table } | print
}

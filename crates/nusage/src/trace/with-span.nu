# Run a step of the script as a span of its trace. The span has this name, how long the step took and
# whether it failed. Programs the step starts and requests it makes are inside the span. With tracing
# off the step just runs. What the step returns arrives as a whole, also when it is a stream.
def with-span [name: string, step: closure]: any -> any {
    # In one pipeline, so that the step reads the input, or leaves it.
    nus span around $name $step (nus span start)
}

def "nus span around" [name: string, step: closure, span: record]: any -> any {
    try {
        with-env (
            $span
            | select traceparent
            | compact --empty
            | rename TRACEPARENT
        ) { do $step }
    } finally {|result|
        # An error, unlike a result, has all of these, though a step may also return one it has caught.
        # One of a program has its exit code too.
        let failed = try {
            if $result has msg and $result has raw and $result has rendered {
                $result.exit_code? | default error | into string
            }
        }
        nus span end $span $name internal {} $failed
    }
}

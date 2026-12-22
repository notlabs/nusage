#!/bin/sh
# A stand-in for `pitchfork`, linked into the directory of the test that uses it. It notes each
# call in `calls` there, and "starts" a bridge by putting `next.json` where its endpoint file goes.
here=$(dirname "$0")
echo "$*" >>"$here/calls"
case "$1" in
list) echo '[]' ;;
run)
    if [ ! -f "$here/next.json" ]; then
        echo "nothing to run" >&2
        exit 1
    fi
    while [ $# -gt 0 ]; do
        if [ "$1" = "--endpoint-file" ]; then
            cp -p "$here/next.json" "$2"
        fi
        shift
    done
    ;;
esac

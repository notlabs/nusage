#!/usr/bin/env nus
#USAGE about "Look a record up"
#USAGE arg "<id>" help="The record's id"
#USAGE arg "[tags]…" help="Tags the record must have" var=#true
#USAGE flag (int)"--times <n>" help="How often to try" default="1"
#USAGE flag (duration)"--wait <d>" help="How long to wait between tries"
#USAGE flag (filesize)"--max-size <s>" help="The largest record to return"
#USAGE flag "--format <f>" help="Archive format" { choices "tar" "zip" }
#USAGE flag "-v --verbose" help="Say more" count=#true
#USAGE flag "--dry-run" help="Look, and change nothing"
#USAGE flag "--cache" help="Read the cache first" negate="--no-cache" default=#true
#USAGE flag ("record<owner: string, level: int>")"--filter <f>" help="What the record must match"
#USAGE output ("record<id: string, tags: list<string>, times: int, wait: duration, format: any, verbose: int, dry_run: bool, cache: bool, filter: any>")"json" framing="json" default=#true
#NUSAGE nusage-error ("record<id: string>")"NotFound"
#NUSAGE nusage-error "Forbidden"
match $usage.args.id {
    "missing" => { {_tag: "Err", error: {_tag: "NotFound", data: {id: "missing"}}} }
    "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: null}} }
    "crash" => { error make { msg: "the database is gone" } }
    $id => {
        {
            _tag: "Ok"
            value: {
                id: $id
                tags: ($usage.args.tags? | default [])
                times: $usage.flags.times
                wait: ($usage.flags.wait? | default 0sec)
                format: $usage.flags.format?
                verbose: ($usage.flags.verbose? | default 0)
                dry_run: ($usage.flags.dry_run? | default false)
                cache: ($usage.flags.cache? | default false)
                filter: $usage.flags.filter?
            }
        }
    }
}

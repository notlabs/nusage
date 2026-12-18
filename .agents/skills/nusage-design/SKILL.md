---
name: nusage-design
description: Designing or reviewing how nusage binds, checks, generates, replays and runs commands across Usage, Nushell and Mise.
---

# nusage design

Imagine opening a valid command in an editor, changing nothing and getting a conflict on Save.
The editor sent back every value it displayed. One of them was a default.
Usage can tell whether the caller supplied it, but by the time a handler sees `$usage` that distinction is gone.

Much of nusage design comes down to who can still answer a question when we need the answer.
Usage sees the original arguments. Nu knows what an expression means.
Mise knows which tasks need to run.

| Design note | Question |
| --- | --- |
| [[Binding]] | Which details let an editor save a call without changing its meaning? |
| [[Dispatch]] | How can a command pass parsing and quietly do nothing? |
| [[Representations]] | Why would a draft accept a flag that the generated Nu command omits? |
| [[Providers]] | Can we accept a value that the completer never suggested? |
| [[partial evaluation]] | How could simplifying an expression turn failure into success? |
| [[expected failures]] | When does a failed review belong in `Ok`? |
| [[Mise]] | Do two identical rows mean the task ran twice? |
| [[Execution]] | How can a slow reader prevent cancellation? |
| [[metamorphic testing]] | When a handler moves, which parts of its plan should change? |

[Binding]: references/binding.md "How can two calls agree on every value and disagree on validity?"
[Dispatch]: references/dispatch.md "What stays the same when a handler moves?"
[Representations]: references/representations.md "What belongs in the shared representation?"
[Providers]: references/providers.md "When does an answer require running code?"
[partial evaluation]: <references/partial evaluation.md> "When can a known result replace its computation?"
[expected failures]: <references/expected failures.md> "Did the checker fail or did the check fail?"
[Mise]: references/mise.md "Who owns the run?"
[Execution]: references/execution.md "What changes just because someone is watching?"
[metamorphic testing]: <references/metamorphic testing.md> "What should change between two runs?"

---
name: nusage-design
description: Designing or reviewing how nusage binds, checks, generates, replays and runs commands across Usage, Nushell and Mise.
---

# nusage design

A change in physical organization is a useful test of whether an abstraction has accidentally incorporated its environment.

Moving a handler into its own file should change where the planner says it lives.
Why would it change which arguments the handler receives?
Asking both halves of that question gives us a much better test than comparing two plans for equality.
It's an example of [[metamorphic testing]].

Much of nusage consists of finding the right place to make a decision.
Usage knows which words the caller supplied. Nu knows what an expression means.
Mise knows which tasks need to run.
The interesting work is often in getting an answer from one of them while it still has the information to give it.

- [[Dispatch]] — What stays the same when a handler moves?
- [[Binding]] — How can two calls agree on every value and disagree on validity?
- [[Representations]] — What can a concrete value, a generated expression and an editable draft share?
- [[Providers]] — When does an answer require running code?
- [[partial evaluation]] — When can a known result replace its computation?
- [[expected failures]] — Did the checker fail or did the check fail?
- [[Mise]] — How far can typed results go while Mise still owns the run?
- [[Execution]] — What changes just because someone is watching?

[metamorphic testing]: <references/metamorphic testing.md> "What should change between two runs?"
[Dispatch]: references/dispatch.md "What stays the same when a handler moves?"
[Binding]: references/binding.md "How can two calls agree on every value and disagree on validity?"
[Representations]: references/representations.md "What belongs in the shared representation?"
[Providers]: references/providers.md "When does an answer require running code?"
[partial evaluation]: <references/partial evaluation.md> "When can a known result replace its computation?"
[expected failures]: <references/expected failures.md> "Did the checker fail or did the check fail?"
[Mise]: references/mise.md "Who owns the run?"
[Execution]: references/execution.md "What changes just because someone is watching?"

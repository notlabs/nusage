# Reading a Usage spec from Clap

An extractor builds the same Clap command as the binary on PATH.
It has its own Cargo workspace and lockfile so building `nus` does not build the external CLI.
Run the JJ extractor from the repository root with the desired output path.

```sh
nus crates/clap-usage/spec.nu crates/clap-usage/jj --out jj.usage.kdl
```

`spec.nu` reads `[package.metadata.clap-spec]`, pins the registry dependency to the installed version and writes the spec when the version changes.
Use `--force` after changing the extractor. Git and path dependencies are only checked.

Use `clap_spec::main` for static commands.
The [JJ extractor](jj/src/main.rs) uses `main_with` to attach a Usage completer to each argument with a Clap provider.
JJ supplies the live values and descriptions on Tab.
The Fish protocol is a tab-separated output format and requires no Fish installation.
The extractor also adds the aliases of JJ's built-in config, such as `jj st`.
The user's own are left out, since a spec is shared.
Keep local adjustments in overlays so the base spec can be regenerated.

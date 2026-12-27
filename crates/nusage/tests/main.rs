//! All integration tests, as one program: linking one for each file took most of the build.

mod activate;
mod bridges;
mod check_regression;
mod clauses;
mod corpus;
mod draft_conformance;
mod draft_encoding;
mod everyday_calls;
mod explain;
mod extract;
mod fixtures;
mod hardening_issue_99;
mod help;
mod http;
mod inline_script;
mod inspect;
mod interpret;
mod layouts;
mod lsp;
mod mise_lookups;
mod mise_results;
mod mise_secrets;
mod mise_shapes;
mod mise_surface;
mod missing_nushell;
mod model;
mod observe;
mod offline;
mod plan;
mod plugin_use;
mod prelude;
mod protocols;
mod providers;
mod requirements;
mod results;
mod resume;
mod route;
mod schema_soundness;
mod schemas;
mod trace;
mod typed_errors;
mod typed_input;
mod typed_replay;
mod uncaught;
mod usage_env;
mod wrapper_preview;

/// Cargo doesn't notice a file that no module declares, and its tests would not run.
#[test]
fn every_test_file_is_a_module() {
    let missing: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .map(|path| path.file_stem().unwrap().to_str().unwrap().to_owned())
        .filter(|name| name != "main")
        .filter(|name| !include_str!("main.rs").contains(&format!("\nmod {name};\n")))
        .collect();
    assert!(missing.is_empty(), "declare in tests/main.rs: {missing:?}");
}

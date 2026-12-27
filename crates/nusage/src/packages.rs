//! The modules of the packages Mise installed, which nothing has to list.
//!
//! A Packslip release declares a Nushell module as a resource of the kind `nu-module`, named by the first word of its commands, beside the program of that name.
//! Mise puts the program on PATH in the package's own `.mise-bins`, and keeps the release's manifest and files beside that directory.
//! A release can also have a module without a program, for one that its users have anyway, such as `git`: Mise then puts the install itself on PATH, and the module types whichever `git` PATH runs.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// The kind of a resource that is a Nushell module.
const KIND: &str = "nu-module";
/// The directory of an install that Mise puts on PATH, holding the programs the release declares.
const BINS: &str = ".mise-bins";
/// The release's verified manifest, in the install.
const MANIFEST: &str = ".mise-packslip.json";
/// Where Mise puts the files a release has apart from its archives, in the install.
const ASSETS: &str = ".mise-packslip/assets";

/// The modules of the packages on `path`, by their first word, passing over wrappers.
/// A module that its release declares and the install does not have is among them, for its caller to report.
/// One that comes with its program is preferred to one that comes without.
pub fn modules(path: &str) -> BTreeMap<String, String> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    let mut found = BTreeMap::new();
    for (at, dir) in dirs.iter().enumerate() {
        // The name alone says which directories to read: PATH can have many, and on WSL those of Windows are slow to ask.
        if dir.file_name() != Some(OsStr::new(BINS)) {
            continue;
        }
        let Some(root) = dir.parent() else {
            continue;
        };
        for (word, file) in declared(root) {
            // A nus script can wrap the typed call and make one itself.
            let first = !found.contains_key(&word)
                && program_in(dir, &word).is_some()
                && dirs[..at]
                    .iter()
                    .filter_map(|d| program_in(d, &word))
                    .all(|path| nus_script(&path));
            if first {
                found.insert(word, file.to_string_lossy().into_owned());
            }
        }
    }
    for root in dirs.iter().filter(|dir| installed(dir)) {
        for (word, file) in declared(root) {
            if !found.contains_key(&word) && dirs.iter().any(|dir| program_in(dir, &word).is_some())
            {
                found.insert(word, file.to_string_lossy().into_owned());
            }
        }
    }
    found
}

/// Whether a directory on PATH can be an install that Mise put there itself, by its name alone as above.
/// Mise keeps installs in `installs`, or where the user says, in a directory named by the backend.
fn installed(dir: &Path) -> bool {
    dir.file_name() != Some(OsStr::new(BINS))
        && dir.components().any(|part| {
            part.as_os_str() == "installs"
                || part.as_os_str().to_string_lossy().starts_with("packslip-")
        })
}

/// The modules that the release installed at `root` declares, and the file of each.
fn declared(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    // Most packages declare none, and their manifests need no parsing.
    let Some(text) = std::fs::read_to_string(root.join(MANIFEST))
        .ok()
        .filter(|text| text.contains(KIND))
    else {
        return found;
    };
    let manifest: Value = serde_json::from_str(&text).unwrap_or_default();
    let resources = manifest["predicate"]["resources"].as_array();
    for resource in resources.into_iter().flatten() {
        if resource["kind"] != KIND {
            continue;
        }
        let (Some(name), Some(file)) = (resource["name"].as_str(), file(root, resource)) else {
            continue;
        };
        // A release can declare a file for each platform, and an install has its own platform's.
        if !found.contains_key(name) || file.is_file() {
            found.insert(name.to_string(), file);
        }
    }
    found
}

/// Where the install has a resource: in the archive it unpacked, or among the release's other files.
fn file(root: &Path, resource: &Value) -> Option<PathBuf> {
    let archived = resource["archive"].as_str();
    let (dir, name) = match (archived, resource["asset"].as_str()) {
        (Some(path), _) => (root.to_path_buf(), path),
        (None, Some(name)) => (root.join(ASSETS), name),
        (None, None) => return None,
    };
    let mut parts = Path::new(name).components();
    if !parts
        .clone()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let file = dir.join(name);
    // Mise unpacks an archive without the one folder that holds all of it, and the manifest's path starts with that folder.
    if archived.is_some() && !file.is_file() {
        parts.next();
        let unpacked = dir.join(parts.as_path());
        if unpacked.is_file() {
            return Some(unpacked);
        }
    }
    Some(file)
}

/// The program `name` in PATH's `dir`, if any.
/// Mise's own shims and wrappers do not count, as they start the program that comes after them.
fn program_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    suffixes
        .iter()
        .map(|suffix| dir.join(format!("{name}{suffix}")))
        .find(|file| {
            crate::plugin_cmd::is_executable_file(file)
                && (name == "mise"
                    || std::fs::canonicalize(file).is_ok_and(|real| {
                        real.file_stem() != Some(OsStr::new("mise")) && !crate::nu::mises(&real)
                    }))
        })
}

fn nus_script(path: &Path) -> bool {
    // A binary may have no newline.
    // Never treat a truncated interpreter name as `nus`.
    const LIMIT: usize = 4096;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut line = String::new();
    BufReader::new(file.take(LIMIT as u64))
        .read_line(&mut line)
        .is_ok_and(|n| n < LIMIT && crate::calls::names_nusage(&line))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nusage-packages-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn program(file: &Path) {
        use std::os::unix::fs::PermissionsExt;
        write(file, "");
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An install of a release that has the program `greet` and declares these resources; the directory it has on PATH.
    fn install(root: &Path, resources: Value) -> PathBuf {
        let bins = root.join(BINS);
        program(&bins.join("greet"));
        let manifest = json!({"predicate": {"version": "1.0.0", "resources": resources}});
        write(&root.join(MANIFEST), &manifest.to_string());
        bins
    }

    fn joined(dirs: &[&Path]) -> String {
        std::env::join_paths(dirs).unwrap().into_string().unwrap()
    }

    #[test]
    fn a_release_brings_the_module_of_the_program_that_path_runs() {
        let dir = scratch("first");
        let asset = json!([
            {"kind": "completion", "shell": "zsh", "asset": "_greet"},
            {"kind": KIND, "name": "greet", "asset": "greet.nu"},
        ]);
        let one = install(&dir.join("one"), asset.clone());
        let two = install(&dir.join("two"), asset);
        let found = modules(&joined(&[&one, &two]));
        let module = dir.join("one").join(ASSETS).join("greet.nu");
        assert_eq!(
            found.get("greet").map(PathBuf::from),
            Some(module),
            "{found:?}"
        );
        assert_eq!(found.len(), 1);
        // Another `greet` that comes first is what `^greet` runs, and the module describes a different one.
        let other = dir.join("other");
        program(&other.join("greet"));
        assert!(modules(&joined(&[&other, &one])).is_empty());
        // A file that is not a program is passed over, as `^greet` passes it over.
        let data = dir.join("data");
        write(&data.join("greet"), "");
        assert_eq!(modules(&joined(&[&data, &one])), found);
        // Mise's shim starts the package's.
        let shims = dir.join("links/shims");
        program(&dir.join("mise"));
        std::fs::create_dir_all(&shims).unwrap();
        std::os::unix::fs::symlink(dir.join("mise"), shims.join("greet")).unwrap();
        assert_eq!(modules(&joined(&[&shims, &one])), found);
        // So does one that is a copy of its launcher, as on Windows.
        let copies = dir.join("copies/shims");
        program(&copies.join("greet"));
        write(&copies.join(".mode"), "exe");
        assert_eq!(modules(&joined(&[&copies, &one])), found);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_nus_script_leaves_the_next_program_to_choose_the_module() {
        let dir = scratch("script");
        let bins = install(
            &dir.join("package"),
            json!([
                {"kind": KIND, "name": "greet", "asset": "greet.nu"}
            ]),
        );
        let wrapper = dir.join("wrapper");
        let script = dir.join("wrap.nu");
        program(&script);
        write(&script, "#!/usr/bin/env nus\n");
        std::fs::create_dir_all(&wrapper).unwrap();
        std::os::unix::fs::symlink(&script, wrapper.join("greet")).unwrap();
        let found = modules(&joined(&[&bins]));
        assert_eq!(modules(&joined(&[&wrapper, &bins])), found);

        let other = dir.join("other");
        let greet = other.join("greet");
        write(&greet, "#!/bin/sh\n");
        assert_eq!(modules(&joined(&[&wrapper, &other, &bins])), found);
        program(&greet);
        for contents in [
            b"#!/bin/sh\n".as_slice(),
            b"#!/usr/bin/env nu\n",
            b"\x7fELF\xff",
        ] {
            std::fs::write(&greet, contents).unwrap();
            assert!(modules(&joined(&[&other, &bins])).is_empty());
            assert!(modules(&joined(&[&wrapper, &other, &bins])).is_empty());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_release_without_a_program_types_the_one_on_path() {
        let dir = scratch("programless");
        let resources = json!([{"kind": KIND, "name": "greet", "archive": "greet.nu"}]);
        let manifest = json!({"predicate": {"version": "1.0.0", "resources": resources}});
        let programless = |root: PathBuf| {
            write(&root.join(MANIFEST), &manifest.to_string());
            write(&root.join("greet.nu"), "");
            root
        };
        let root = programless(dir.join("installs/packslip-greet/1.0.0"));
        let module = root.join("greet.nu").to_string_lossy().into_owned();
        // The module describes no program when PATH has none.
        assert!(modules(&joined(&[&root])).is_empty());
        // Any program will do, wherever it is on PATH.
        let bin = dir.join("bin");
        program(&bin.join("greet"));
        assert_eq!(modules(&joined(&[&root, &bin]))["greet"], module);
        assert_eq!(modules(&joined(&[&bin, &root]))["greet"], module);
        // A package that has the program too describes that one.
        let whole = install(
            &dir.join("whole"),
            json!([{"kind": KIND, "name": "greet", "asset": "greet.nu"}]),
        );
        let own = dir.join("whole").join(ASSETS).join("greet.nu");
        assert_eq!(
            modules(&joined(&[&root, &whole]))["greet"],
            own.to_string_lossy()
        );
        // Not when another program comes before its own.
        assert_eq!(modules(&joined(&[&bin, &whole, &root]))["greet"], module);
        // Wherever the user has Mise keep its installs, and nowhere else.
        let moved = programless(dir.join("tools/packslip-greet/1.0.0"));
        assert_eq!(modules(&joined(&[&moved, &bin])).len(), 1);
        let copy = programless(dir.join("copy"));
        assert!(modules(&joined(&[&copy, &bin])).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_module_is_in_the_archive_or_beside_it() {
        let dir = scratch("where");
        let archive = json!([{"kind": KIND, "name": "greet", "archive": "lib/greet.nu"}]);
        let bins = install(&dir.join("archive"), archive);
        assert_eq!(
            modules(&joined(&[&bins]))["greet"],
            dir.join("archive/lib/greet.nu").to_string_lossy()
        );
        // Mise leaves out the one folder that an archive has at its top, and the manifest names it.
        let folder =
            json!([{"kind": KIND, "name": "greet", "archive": "greet-1.0.0/lib/greet.nu"}]);
        let root = dir.join("folder");
        let bins = install(&root, folder);
        write(&root.join("lib/greet.nu"), "");
        assert_eq!(
            modules(&joined(&[&bins]))["greet"],
            root.join("lib/greet.nu").to_string_lossy()
        );
        // The file this platform's install has, of those the release declares.
        let each = json!([
            {"kind": KIND, "name": "greet", "asset": "linux.nu", "os": "linux"},
            {"kind": KIND, "name": "greet", "asset": "darwin.nu", "os": "darwin"},
        ]);
        let root = dir.join("each");
        let bins = install(&root, each);
        write(&root.join(ASSETS).join("darwin.nu"), "");
        assert!(modules(&joined(&[&bins]))["greet"].ends_with("darwin.nu"));
        // A path that leads out of the install, and a module with no program of its name, are neither.
        let outside = json!([
            {"kind": KIND, "name": "greet", "archive": "../greet.nu"},
            {"kind": KIND, "name": "library", "asset": "library.nu"},
        ]);
        let bins = install(&dir.join("outside"), outside);
        assert!(modules(&joined(&[&bins])).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

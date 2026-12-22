use std::{collections::BTreeMap, ffi::OsString, path::Path};

use anyhow::{Context, Result, ensure};

/// Keep native link inputs equal across leased build slots.
pub(super) fn configure(
    vars: &mut BTreeMap<OsString, OsString>,
    build: &Path,
    alias: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<()> {
    let build = build.to_str().context("native build path must be UTF-8")?;
    let alias = alias.to_str().context("native build alias must be UTF-8")?;
    // Both cc-rs and cmake-rs pass these flags to the native compiler.
    // CMake joins compiler arguments into a flags string.
    ensure!(
        !build.chars().chain(alias.chars()).any(char::is_whitespace),
        "native CI build paths must contain no whitespace"
    );
    for name in ["CFLAGS", "CXXFLAGS"] {
        let mut flags = var(name).unwrap_or_default();
        flags.push(format!(" -ffile-prefix-map={build}={alias}"));
        vars.insert(name.into(), flags);
    }
    // __DATE__ and __TIME__ otherwise change native archives on each build.
    vars.insert("SOURCE_DATE_EPOCH".into(), "0".into());
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, process::Command};

    use super::*;

    #[test]
    fn native_timestamp_ignores_an_inherited_epoch() {
        let mut vars = BTreeMap::new();
        configure(
            &mut vars,
            Path::new("/build/slot"),
            Path::new("/build/alias"),
            &|name| (name == "SOURCE_DATE_EPOCH").then(|| "1735689600".into()),
        )
        .unwrap();
        assert_eq!(vars[&OsString::from("SOURCE_DATE_EPOCH")], "0");
    }

    #[test]
    fn native_objects_do_not_embed_the_slot_or_compile_time() {
        let root = tempfile::tempdir().unwrap();
        for (name, text) in [
            (
                "source.c",
                "const char stamp[] = __DATE__ \" \" __TIME__;\n",
            ),
            ("source.S", ".text\n.globl proof\nproof:\nret\n"),
        ] {
            let source = root.path().join(name);
            fs::write(&source, text).unwrap();
            let mut objects = Vec::new();
            for slot in ["first", "second"] {
                let build = root.path().join(slot);
                fs::create_dir_all(&build).unwrap();
                let mut vars = BTreeMap::new();
                configure(&mut vars, &build, Path::new("/kithara/build"), &|name| {
                    (name == "CFLAGS").then(|| "-g".into())
                })
                .unwrap();
                let output = build.join("source.o");
                let flags = vars[&OsString::from("CFLAGS")].to_str().unwrap();
                let status = Command::new("cc")
                    .current_dir(&build)
                    .envs(&vars)
                    .args(flags.split_whitespace())
                    .arg("-c")
                    .arg(&source)
                    .arg("-o")
                    .arg(&output)
                    .status()
                    .unwrap();
                assert!(status.success());
                objects.push(fs::read(output).unwrap());
            }
            assert_eq!(objects[0], objects[1], "{name} contains no slot path");
            if name == "source.c" {
                assert!(objects[0].windows(20).any(|s| s == b"Jan  1 1970 00:00:00"));
            }
        }
    }
}

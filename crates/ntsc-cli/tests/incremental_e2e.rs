use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn ntsc(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ntsc"))
        .args(args)
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap()
}

fn run(project: &Path, args: &[&str], expected: &str) -> String {
    let output = ntsc(project, args);
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    log
}

#[test]
fn incremental_rebuilds_are_persistent_and_dependency_aware() {
    let root = std::env::temp_dir().join(format!("ntsc_incremental_{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("neutron.toml"),
        "[package]\nentry='main.nt'\noutput='app'\ncompiler='>=0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join("stable.nt"), "fun stable() -> int { return 11 }").unwrap();
    for (profile, flag) in [("debug", "--debug"), ("release", "--release")] {
        fs::write(
            root.join("main.nt"),
            "use \"stable.nt\"\nuse \"other.nt\"\nfun main() { say(\"\" + (stable() + other())) }",
        )
        .unwrap();
        let args = ["run", flag];
        let changed = root.join("other.nt");
        fs::write(&changed, "fun other() -> int { return 2 }").unwrap();
        run(&root, &args, "13");
        let binary = root
            .join("build")
            .join(profile)
            .join(ntsc_codegen::with_executable_extension("app"));
        let before = fs::metadata(&binary).unwrap().modified().unwrap();
        let warm = run(&root, &args, "13");
        assert!(
            warm.contains("3 code units reused")
                && !warm.contains("Linking ")
                && !warm.contains("Parsed "),
            "{warm}"
        );
        assert_eq!(fs::metadata(&binary).unwrap().modified().unwrap(), before);
        fs::write(&changed, "fun other() -> int { return 5 }").unwrap();
        let edit = run(&root, &args, "16");
        assert!(
            edit.contains("Parsed 1 of 3")
                && edit.contains("Compiling other.nt")
                && !edit.contains("Compiling stable.nt"),
            "{edit}"
        );
        fs::write(&changed, "fun other() -> int { return missing() }").unwrap();
        let error = ntsc(&root, &args);
        assert!(!error.status.success() && error.stdout.is_empty());
        fs::write(&changed, "fun other() -> int { return 5 }").unwrap();
        fs::remove_file(&binary).unwrap();
        let relink = run(&root, &args, "16");
        assert!(
            relink.contains("3 code units reused") && relink.contains("Linking "),
            "{relink}"
        );
        let cache = root
            .join("build/.incremental")
            .join(profile)
            .join("program");
        let object = fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.extension()
                    .is_some_and(|ext| ext == ntsc_codegen::object_extension())
            })
            .unwrap();
        fs::write(object, b"bad object").unwrap();
        let repaired = run(&root, &args, "16");
        assert!(repaired.contains("2 code units reused"), "{repaired}");
        fs::write(&binary, b"damaged executable").unwrap();
        let relink = run(&root, &args, "16");
        assert!(
            relink.contains("Linking ") && !relink.contains("Parsed "),
            "{relink}"
        );

        fs::write(
            root.join("main.nt"),
            r#"use "stable.nt"
fun main() { say("" + stable()) }"#,
        )
        .unwrap();
        run(&root, &args, "11");
        assert_eq!(fs::read_dir(cache.join("parsed")).unwrap().count(), 2);
    }
    fs::remove_dir_all(root).unwrap();
}

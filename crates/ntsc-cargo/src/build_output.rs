//! Cargo identifies each build script's output directory by package ID.
//! Resolve that ID from the library artifact, including for renamed lib targets.
use crate::{CargoError, CargoResult, cache::CacheRoot};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn configure_cargo(
    command: &mut Command,
    shared: Option<&CacheRoot>,
) -> CargoResult<()> {
    if let Some(cache) = shared {
        let dir = cache.shared_build_dir();
        crate::cache::touch_last_use(&dir)?;
        command.env("CARGO_BUILD_BUILD_DIR", dir);
    }
    if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
        let jobs = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
    if std::env::var_os("CARGO_INCREMENTAL").is_none() {
        command.env("CARGO_INCREMENTAL", "0");
    }
    Ok(())
}

pub(crate) struct BuildOutput {
    pub directory: PathBuf,
    pub features: BTreeSet<String>,
    pub cfgs: BTreeSet<String>,
}

fn probe_manifest(project: &Path, name: &str, manifest: &str) -> CargoResult<PathBuf> {
    let probe = project.join(".ntsc/.cargo-discovery").join(name);
    std::fs::create_dir_all(probe.join("src"))?;
    super::adaptor::write_if_changed(
        &probe.join("Cargo.toml"),
        &format!("{manifest}\n[workspace]\n"),
    )?;
    super::adaptor::write_if_changed(&probe.join("src/lib.rs"), "")?;
    Ok(probe.join("Cargo.toml"))
}

/// Ask the selected Rust compiler to expand precisely this dependency. Cargo
/// supplies build-script cfgs, generated files and procedural macro binaries.
pub(crate) fn expanded(
    project: &Path,
    cache: &CacheRoot,
    name: &str,
    version: &str,
    manifest: &str,
    release: bool,
) -> CargoResult<String> {
    let probe = probe_manifest(project, name, manifest)?;
    let mut command = Command::new("cargo");
    configure_cargo(&mut command, Some(cache))?;
    command
        .args(["rustc", "--lib", "--manifest-path"])
        .arg(probe)
        .arg("--package")
        .arg(format!("{name}@{version}"))
        .arg("--target-dir")
        .arg(cache.build_dir().join("api-expansion"))
        .env("RUSTFLAGS", "--cap-lints allow -C debuginfo=0");
    if release {
        command.arg("--release");
    }
    crate::cache::touch_last_use(&cache.build_dir().join("api-expansion"))?;
    let output = command.args(["--", "-Zunpretty=expanded"]).output()?;
    if !output.status.success() {
        return Err(CargoError(format!(
            "compiler discovery for `{name}` requires a nightly Rust toolchain with expanded output:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|e| CargoError(format!("invalid expanded source for `{name}`: {e}")))
}

pub(crate) fn read(
    project: &Path,
    cache: &CacheRoot,
    name: &str,
    manifest: &str,
    library: &Path,
    release: bool,
) -> CargoResult<BuildOutput> {
    let probe = probe_manifest(project, name, manifest)?;
    let mut command = Command::new("cargo");
    configure_cargo(&mut command, Some(cache))?;
    command
        .args([
            "check",
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(probe)
        .arg("--target-dir")
        .arg(cache.build_dir().join("api-discovery"))
        .env("RUSTFLAGS", "--cap-lints allow -C debuginfo=0");
    if release {
        command.arg("--release");
    }
    // Use Cargo's freshness checks on every visit. A build script can
    // depend on an environment variable or an input outside the crate.
    crate::cache::touch_last_use(&cache.build_dir().join("api-discovery"))?;
    let output = command.output()?;
    if !output.status.success() {
        return Err(CargoError(format!(
            "reading generated Rust API for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let library = library.canonicalize()?;
    let mut scripts = std::collections::HashMap::new();
    let mut artifact = None;
    for line in output.stdout.split(|&b| b == b'\n') {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(id) = message["package_id"].as_str() else {
            continue;
        };
        match message["reason"].as_str() {
            Some("build-script-executed") => {
                scripts.insert(id.to_owned(), message);
            }
            Some("compiler-artifact")
                if message["target"]["src_path"]
                    .as_str()
                    .and_then(|s| Path::new(s).canonicalize().ok())
                    .as_ref()
                    == Some(&library) =>
            {
                artifact = Some((id.to_owned(), strings(&message["features"])));
            }
            _ => {}
        }
    }
    let missing = || {
        CargoError(format!(
            "Cargo did not report build-script output for `{name}`"
        ))
    };
    let (package, features) = artifact.ok_or_else(missing)?;
    let script = scripts.get(&package).ok_or_else(missing)?;
    Ok(BuildOutput {
        // Included files are canonicalized before checking containment. Cargo's
        // OUT_DIR may use a symlinked temp directory, e.g. /var on macOS.
        directory: Path::new(script["out_dir"].as_str().ok_or_else(missing)?).canonicalize()?,
        features,
        cfgs: strings(&script["cfgs"]),
    })
}

fn strings(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

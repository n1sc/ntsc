use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::CliError;

struct Package {
    directory: PathBuf,
    dependencies: Vec<String>,
    hook: Option<Hook>,
}

struct Hook {
    package: String,
    version: String,
    source: String,
    arguments: Vec<String>,
}

/// The installer has already committed the lockfile and copied every dependency.
pub(crate) fn run(project: &Path) -> Result<(), CliError> {
    let packages = load_packages(project)?;
    let hooks = order(&packages)
        .into_iter()
        .filter_map(|name| {
            let package = &packages[name];
            package.hook.as_ref().map(|hook| (package, hook))
        })
        .collect::<Vec<_>>();
    if hooks.is_empty() {
        return Ok(());
    }

    let stdin = io::stdin();
    let stderr = io::stderr();
    if !stdin.is_terminal() || !stderr.is_terminal() {
        writeln!(
            stderr.lock(),
            "Skipped {} package post-install script(s). Run `ntsc pkg install` in a terminal to review them.",
            hooks.len()
        )?;
        return Ok(());
    }

    let mut approved = Vec::new();
    {
        let mut input = stdin.lock();
        let mut output = stderr.lock();
        for (package, hook) in hooks {
            if confirm(&mut input, &mut output, project, hook)? {
                approved.push((package, hook));
            }
        }
    }
    for (package, hook) in approved {
        let mut command = Command::new(&hook.arguments[0]);
        let status = command
            .args(&hook.arguments[1..])
            .current_dir(project)
            .env("NTSC_PROJECT_DIR", project)
            .env("NTSC_PACKAGE_DIR", &package.directory)
            .env("NTSC_PACKAGE_NAME", &hook.package)
            .env("NTSC_PACKAGE_VERSION", &hook.version)
            .stdin(Stdio::null())
            .status()
            .map_err(|error| hook_error(hook, &error.to_string()))?;
        if !status.success() {
            return Err(hook_error(hook, &status.to_string()));
        }
    }
    Ok(())
}

fn hook_error(hook: &Hook, reason: &str) -> CliError {
    CliError::Plain(format!(
        "Post-install script for {:?} {:?} failed: {reason}. Dependencies are installed; rerun `ntsc pkg install` to retry.",
        hook.package, hook.version
    ))
}

fn confirm(
    input: &mut impl BufRead,
    output: &mut impl Write,
    project: &Path,
    hook: &Hook,
) -> io::Result<bool> {
    writeln!(
        output,
        "\nPost-install script for {:?} {:?}\nSource: {:?}\nWorking directory: {:?}\nCommand: {:?}\nThe command runs with your account's permissions.",
        hook.package, hook.version, hook.source, project, hook.arguments,
    )?;
    write!(output, "Allow this script once? [y/N] ")?;
    output.flush()?;
    let mut reply = String::new();
    input.read_line(&mut reply)?;
    Ok(matches!(
        reply.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn load_packages(project: &Path) -> Result<BTreeMap<String, Package>, CliError> {
    let lock = read_table(&project.join("neutron.lock"))?;
    let Some(versions) = lock.get("packages").and_then(toml::Value::as_table) else {
        return Ok(BTreeMap::new());
    };
    if versions.is_empty() {
        return Ok(BTreeMap::new());
    }

    let vendor = project.join(".ntsc").canonicalize()?;
    let sources = lock.get("sources").and_then(toml::Value::as_table);
    let mut packages = BTreeMap::new();
    for (name, version) in versions {
        if name == "."
            || name == ".."
            || name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(CliError::Plain(format!(
                "Invalid locked package name {name:?}"
            )));
        }
        let version = version
            .as_str()
            .ok_or_else(|| CliError::Plain(format!("Invalid locked version for {name:?}")))?;
        let directory = vendor.join(name);
        let manifest = directory.join("neutron.toml").canonicalize()?;
        if directory.canonicalize()? != directory || !manifest.starts_with(&directory) {
            return Err(CliError::Plain(format!(
                "Manifest for {name:?} escapes the vendored package"
            )));
        }

        let document = read_table(&manifest)?;
        let dependencies = document
            .get("dependencies")
            .and_then(toml::Value::as_table)
            .map(|table| table.keys().cloned().collect())
            .unwrap_or_default();
        let hook = script(&document, &manifest)?.map(|arguments| Hook {
            package: name.clone(),
            version: version.to_owned(),
            source: sources
                .and_then(|table| table.get(name))
                .and_then(toml::Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            arguments,
        });
        packages.insert(
            name.clone(),
            Package {
                directory,
                dependencies,
                hook,
            },
        );
    }
    Ok(packages)
}

fn read_table(path: &Path) -> Result<toml::Table, CliError> {
    fs::read_to_string(path)?
        .parse()
        .map_err(|error| CliError::Plain(format!("Cannot read {path:?}: {error}")))
}

fn script(document: &toml::Table, manifest: &Path) -> Result<Option<Vec<String>>, CliError> {
    let Some(value) = document
        .get("scripts")
        .and_then(|table| table.get("postinstall"))
    else {
        return Ok(None);
    };
    let arguments = value.as_array().and_then(|values| {
        values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|arg| !arg.contains('\0'))
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
    });
    match arguments {
        Some(arguments)
            if arguments
                .first()
                .is_some_and(|program| !program.trim().is_empty()) =>
        {
            Ok(Some(arguments))
        }
        _ => Err(CliError::Plain(format!(
            "{manifest:?}: scripts.postinstall must be a non-empty array of command arguments"
        ))),
    }
}

fn order(packages: &BTreeMap<String, Package>) -> Vec<&str> {
    let mut visited = HashSet::new();
    let mut ordered = Vec::new();
    for name in packages.keys() {
        let mut stack = vec![(name.as_str(), false)];
        while let Some((name, dependencies_visited)) = stack.pop() {
            if dependencies_visited {
                ordered.push(name);
            } else if visited.insert(name) {
                stack.push((name, true));
                stack.extend(
                    packages[name]
                        .dependencies
                        .iter()
                        .rev()
                        .filter_map(|dependency| {
                            packages
                                .contains_key(dependency)
                                .then_some((dependency.as_str(), false))
                        }),
                );
            }
        }
    }
    ordered
}

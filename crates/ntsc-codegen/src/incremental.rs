//! Native code units. The frontend sees the whole program, including inferred
//! ownership and exception behavior. Fingerprinting the resulting IR catches
//! changes to those contracts even when the caller's source did not change.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use inkwell::module::{Linkage, Module};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::TargetMachine;
use inkwell::values::{FunctionValue, GlobalValue};
use inkwell::{GlobalVisibility, OptimizationLevel};
use ntsc_ast::stmt::{Stmt, declaration_name};
use ntsc_build::modules::ModuleLoadResult;
use ring::digest::{self as hash, Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::{CodegenError, context, emit};

const INLINE_IMPORT_LIMIT: usize = 64;

pub(crate) struct UnitOwners<'a> {
    loaded: &'a ModuleLoadResult,
    symbols: HashMap<Vec<u8>, PathBuf>,
}

impl UnitOwners<'_> {
    fn owner(&self, name: &[u8]) -> &Path {
        self.symbols.get(name).unwrap_or(&self.loaded.graph.entry)
    }

    pub(crate) fn record<'ctx>(
        &mut self,
        stmt: &Stmt,
        module: &Module<'ctx>,
        last_function: Option<FunctionValue<'ctx>>,
        last_global: Option<GlobalValue<'ctx>>,
    ) {
        let token = match stmt {
            Stmt::Test { name, .. } => Some(name),
            _ => declaration_name(stmt),
        };
        let Some(owner) = token.and_then(|t| self.loaded.file_for_span(t.span)) else {
            return;
        };
        // Free functions are forward-declared. Methods, class thunks and
        // async helpers are appended while lowering the owning declaration.
        if let Stmt::Function { name, .. } = stmt {
            let symbol = if name.lexeme() == "main" {
                "__ntsc_user_main"
            } else {
                name.lexeme()
            };
            self.symbols
                .insert(symbol.as_bytes().to_vec(), owner.to_owned());
        }
        let mut function = match last_function {
            Some(f) => f.get_next_function(),
            None => module.get_first_function(),
        };
        while let Some(f) = function {
            if f.count_basic_blocks() > 0 {
                self.symbols
                    .insert(f.get_name().to_bytes().to_vec(), owner.to_owned());
            }
            function = f.get_next_function();
        }
        let mut global = match last_global {
            Some(g) => g.get_next_global(),
            None => module.get_first_global(),
        };
        while let Some(g) = global {
            self.symbols
                .insert(g.get_name().to_bytes().to_vec(), owner.to_owned());
            global = g.get_next_global();
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(DIGITS[usize::from(byte >> 4)] as char);
        result.push(DIGITS[usize::from(byte & 15)] as char);
    }
    result
}

fn digest(data: &[u8]) -> String {
    hex(hash::digest(&SHA256, data).as_ref())
}

fn file_digest(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Context::new(&SHA256);
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hex(hash.finish().as_ref()))
}

// Compiler and runtime binaries are large and normally immutable. Unix ctime
// also changes on in-place edits that restore mtime. Hash the contents when
// that information is unavailable or the filesystem has coarse timestamps.
fn tool_identity(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path)?;
        if metadata.is_file() && metadata.ctime_nsec() != 0 {
            return Ok(format!(
                "unix:{}:{}:{}:{}:{}:{}:{}",
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ));
        }
    }
    file_digest(path)
}

fn runtime_identity(path: &Path) -> io::Result<String> {
    // A fresh Cargo build on macOS can replace the archive link without
    // changing the runtime. Only its contents should invalidate the link.
    if cfg!(target_os = "macos") {
        file_digest(path)
    } else {
        tool_identity(path)
    }
}

fn field(hash: &mut Context, value: &[u8]) {
    hash.update(&value.len().to_le_bytes());
    hash.update(value);
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    source_key: String,
    units: BTreeMap<String, CachedUnit>,
}

#[derive(Serialize, Deserialize)]
struct CachedUnit {
    ir_key: String,
    object_hash: String,
}

pub struct Objects {
    pub paths: Vec<PathBuf>,
    pub rebuilt: usize,
    pub reused: usize,
}

pub struct BuildCache {
    dir: PathBuf,
    compiler: String,
    tests: bool,
}

impl BuildCache {
    pub fn new(root: &Path, tests: bool) -> io::Result<Self> {
        Ok(Self {
            dir: root.join(if tests { "tests" } else { "program" }),
            tests,
            compiler: tool_identity(&std::env::current_exe()?)?,
        })
    }

    /// Hold this lock from cache publication until the executable is linked.
    pub fn lock(&self, loaded: &mut ModuleLoadResult) -> io::Result<File> {
        fs::create_dir_all(self.dir.join("parsed"))?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join("build.lock"))?;
        lock.lock()?;
        loaded.persist_parse_cache()?;
        Ok(lock)
    }

    pub fn load(
        &self,
        entry: &Path,
    ) -> Result<ModuleLoadResult, ntsc_build::modules::ModuleLoadError> {
        ntsc_build::modules::load_program_cached(entry, &self.dir.join("parsed"), &self.compiler)
    }

    fn object(&self, id: &str) -> PathBuf {
        self.dir
            .join(format!("{}.{}", id, crate::object_extension()))
    }

    pub fn compile(
        &self,
        loaded: &ModuleLoadResult,
        target: &str,
        opt: OptimizationLevel,
        rust_deps: bool,
        mut compiling: impl FnMut(&Path),
    ) -> Result<Objects, CodegenError> {
        let tests = self.tests;
        let state_path = self.dir.join("units.json");
        let mut previous: State = fs::read(&state_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        previous
            .units
            .retain(|id, _| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let mut tool = Context::new(&SHA256);
        field(&mut tool, self.compiler.as_bytes());
        field(&mut tool, crate::llvm_version().as_bytes());
        field(&mut tool, target.as_bytes());
        field(&mut tool, &[opt as u8, tests as u8]);
        let source_key = source_key(tool.clone(), loaded, rust_deps);
        let valid: BTreeSet<_> = previous
            .units
            .iter()
            .filter(|(path, unit)| {
                file_digest(&self.object(path)).ok().as_ref() == Some(&unit.object_hash)
            })
            .map(|(path, _)| path.clone())
            .collect();
        // Rust export manifests and dump mode are consulted during lowering.
        // Take the IR path for them, where unit keys include their actual effects.
        if !rust_deps
            && std::env::var_os("NTSC_DUMP_IR").is_none()
            && previous.source_key == source_key
            && !valid.is_empty()
            && valid.len() == previous.units.len()
        {
            return Ok(Objects {
                paths: valid.iter().map(|p| self.object(p)).collect(),
                reused: valid.len(),
                rebuilt: 0,
            });
        }

        let prepared =
            ntsc_typeck::prepare_program(&loaded.program).map_err(CodegenError::TypeCheck)?;
        ntsc_typeck::check_program(&prepared).map_err(CodegenError::TypeCheck)?;
        context::init_llvm();
        let _guard = context::CodegenLockGuard::acquire();
        let machine = context::create_target_machine(target, opt)?;
        let llvm = inkwell::context::Context::create();
        let optimized = opt != OptimizationLevel::None;
        let mut owners = UnitOwners {
            loaded,
            symbols: HashMap::new(),
        };
        let module = emit::lower_module(
            &llvm,
            &machine,
            &prepared,
            tests,
            !optimized,
            optimized,
            Some(&mut owners),
        )?;
        module.set_triple(&machine.get_triple());
        let members: BTreeSet<PathBuf> = definitions(&module)
            .map(|s| owners.owner(s.get_name().to_bytes()).to_owned())
            .collect();
        if members.len() > 1 {
            for symbol in definitions(&module)
                .filter(|s| matches!(s.get_linkage(), Linkage::Internal | Linkage::Private))
            {
                let old = symbol.get_name().to_bytes().to_vec();
                let owner = owners.owner(&old).to_owned();
                // Other objects must refer to exactly the same vtable, global
                // slot or helper function, including on address comparisons.
                symbol.set_name(&format!("__ntsc_unit_local_{}", digest(&old)));
                symbol.set_linkage(Linkage::External);
                symbol.set_visibility(GlobalVisibility::Hidden);
                owners
                    .symbols
                    .insert(symbol.get_name().to_bytes().to_vec(), owner);
            }
        }

        // Only import small bodies into other optimized units. Importing a
        // whole dependency closure makes O3 repeatedly optimize the program.
        let large: BTreeSet<_> = if optimized && members.len() > 1 {
            module
                .get_functions()
                .filter(|f| {
                    f.get_basic_blocks()
                        .iter()
                        .flat_map(|b| b.get_instructions())
                        .nth(INLINE_IMPORT_LIMIT)
                        .is_some()
                })
                .map(|f| f.get_name().to_bytes().to_vec())
                .collect()
        } else {
            BTreeSet::new()
        };
        let mut current = State {
            source_key,
            units: BTreeMap::new(),
        };
        let mut result = Objects {
            paths: vec![],
            rebuilt: 0,
            reused: 0,
        };
        let members_count = members.len();
        for owner in members {
            let unit = if members_count == 1 {
                module.clone()
            } else {
                partition(&module, &machine, &owners, &owner, optimized, &large)?
            };
            let mut hash = tool.clone();
            hash.update(unit.write_bitcode_to_memory().as_slice());
            let ir_key = hex(hash.finish().as_ref());
            let id = digest(owner.as_os_str().as_encoded_bytes());
            let object = self.object(&id);
            let object_hash = if let Some(old) = previous.units.get(&id)
                && old.ir_key == ir_key
                && valid.contains(&id)
            {
                result.reused += 1;
                old.object_hash.clone()
            } else {
                compiling(&owner);
                if optimized {
                    context::run_optimization_passes(&unit, &machine)?;
                }
                let temp = object.with_extension("tmp");
                context::write_object_file(&unit, &machine, &temp)?;
                let fingerprint = file_digest(&temp)?;
                fs::rename(temp, &object)?;
                result.rebuilt += 1;
                fingerprint
            };
            result.paths.push(object);
            current.units.insert(
                id,
                CachedUnit {
                    ir_key,
                    object_hash,
                },
            );
        }
        let bytes = serde_json::to_vec(&current).map_err(io::Error::other)?;
        let temp = state_path.with_extension("tmp");
        fs::write(&temp, bytes)?;
        fs::rename(temp, state_path)?;
        for owner in previous
            .units
            .keys()
            .filter(|p| !current.units.contains_key(*p))
        {
            let stale = self.object(owner);
            if stale.try_exists()? {
                fs::remove_file(stale)?;
            }
        }
        if previous.source_key != current.source_key && !previous.source_key.is_empty() {
            self.prune_parse_cache(loaded)?;
        }
        result.paths.sort();
        Ok(result)
    }

    fn prune_parse_cache(&self, loaded: &ModuleLoadResult) -> io::Result<()> {
        let dir = self.dir.join("parsed");
        if !dir.symlink_metadata()?.is_dir() {
            return Ok(());
        }
        let active: BTreeSet<_> = loaded
            .modules
            .iter()
            .map(|module| digest(module.path.as_os_str().as_encoded_bytes()))
            .collect();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name.to_str()
                && id.len() == 64
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && !active.contains(id)
                && entry.file_type()?.is_file()
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    pub fn link(
        &self,
        objects: &[PathBuf],
        runtime: &Path,
        archives: &[PathBuf],
        args: &[String],
        output: &Path,
        linking: impl FnOnce(),
    ) -> Result<bool, CodegenError> {
        let mut key = Context::new(&SHA256);
        field(&mut key, self.compiler.as_bytes());
        for path in objects
            .iter()
            .map(PathBuf::as_path)
            .chain([runtime])
            .chain(archives.iter().map(PathBuf::as_path))
        {
            field(&mut key, path.as_os_str().as_encoded_bytes());
            let identity = if path == runtime {
                runtime_identity(path)?
            } else {
                file_digest(path)?
            };
            field(&mut key, identity.as_bytes());
        }
        field(&mut key, output.as_os_str().as_encoded_bytes());
        for name in [
            "PATH",
            "LIB",
            "LIBRARY_PATH",
            "SDKROOT",
            "MACOSX_DEPLOYMENT_TARGET",
            "COMPILER_PATH",
            "GCC_EXEC_PREFIX",
        ] {
            field(
                &mut key,
                std::env::var_os(name)
                    .unwrap_or_default()
                    .as_encoded_bytes(),
            );
        }
        let key = hex(key.finish().as_ref());
        let stamp = self.dir.join("link");
        // Native flags can resolve against files outside our dependency graph.
        if args.is_empty()
            && let Ok(old) = fs::read_to_string(&stamp)
            && let Some((inputs, binary)) = old.split_once('\n')
            && inputs == key
            && is_executable(output)
            && file_digest(output).ok().as_deref() == Some(binary)
        {
            return Ok(false);
        }
        // Keep the original filename for linkers that encode it in the image.
        linking();
        let staging = self.dir.join("link-output");
        fs::create_dir_all(&staging)?;
        let name = output
            .file_name()
            .ok_or_else(|| io::Error::other("missing binary filename"))?;
        let staged = staging.join(name);
        crate::link_objects(objects, runtime, archives, args, &staged)?;
        let binary = file_digest(&staged)?;
        fs::rename(staged, output)?;
        if args.is_empty() {
            fs::write(stamp, format!("{key}\n{binary}"))?;
        } else if stamp.exists() {
            fs::remove_file(stamp)?;
        }
        Ok(true)
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn source_key(mut inputs: Context, loaded: &ModuleLoadResult, rust_deps: bool) -> String {
    field(&mut inputs, &[rust_deps as u8]);
    field(
        &mut inputs,
        loaded.graph.entry.as_os_str().as_encoded_bytes(),
    );
    for (parent, child) in &loaded.graph.edges {
        field(&mut inputs, parent.as_os_str().as_encoded_bytes());
        field(&mut inputs, child.as_os_str().as_encoded_bytes());
    }
    for module in &loaded.modules {
        let path = &module.path;
        field(&mut inputs, path.as_os_str().as_encoded_bytes());
        field(
            &mut inputs,
            loaded
                .graph
                .aliases
                .get(path)
                .map(String::as_bytes)
                .unwrap_or_default(),
        );
        field(&mut inputs, module.source_digest.as_ref());
    }
    hex(inputs.finish().as_ref())
}

fn partition<'ctx>(
    module: &Module<'ctx>,
    machine: &TargetMachine,
    owners: &UnitOwners<'_>,
    owner: &Path,
    optimized: bool,
    large: &BTreeSet<Vec<u8>>,
) -> Result<Module<'ctx>, CodegenError> {
    let unit = module.clone();
    if optimized {
        for function in unit.get_functions() {
            let name = function.get_name().to_bytes();
            if large.contains(name) && owners.owner(name) != owner {
                function.set_linkage(Linkage::AvailableExternally);
            }
        }
        prune(&unit, machine, "elim-avail-extern")?;
    }
    for symbol in definitions(&unit) {
        if owners.owner(symbol.get_name().to_bytes()) != owner {
            symbol.set_linkage(Linkage::AvailableExternally);
        }
    }
    // Release keeps reachable callee bodies available to the inliner.
    // Debug needs their ABI declarations only.
    let passes = if optimized {
        "globaldce,strip-dead-prototypes"
    } else {
        "elim-avail-extern,globaldce,strip-dead-prototypes"
    };
    prune(&unit, machine, passes)?;
    Ok(unit)
}

fn definitions<'ctx>(module: &Module<'ctx>) -> impl Iterator<Item = GlobalValue<'ctx>> {
    module
        .get_functions()
        .map(|f| f.as_global_value())
        .chain(module.get_globals())
        .filter(|g| !g.is_declaration())
}

fn prune(module: &Module<'_>, machine: &TargetMachine, passes: &str) -> Result<(), CodegenError> {
    module
        .run_passes(passes, machine, PassBuilderOptions::create())
        .map_err(|e| CodegenError::LLVMError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn identical_runtime_replacement_keeps_the_link_fresh() {
        let dir = std::env::temp_dir().join(format!("ntsc_archive_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("runtime.a");
        let replacement = dir.join("new.a");
        fs::write(&archive, b"abc").unwrap();
        let initial = runtime_identity(&archive).unwrap();
        fs::copy(&archive, &replacement).unwrap();
        fs::rename(&replacement, &archive).unwrap();
        assert_eq!(initial, runtime_identity(&archive).unwrap());
        fs::write(&archive, b"xyz").unwrap();
        assert_ne!(initial, runtime_identity(&archive).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tool_replacement_invalidates_cache_even_with_same_size_and_mtime() {
        let dir = std::env::temp_dir().join(format!("ntsc_tool_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("runtime");
        let replacement = dir.join("replacement");
        fs::write(&file, b"abc").unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        let original = tool_identity(&file).unwrap();
        assert_eq!(original, tool_identity(&file).unwrap());
        fs::write(&replacement, b"xyz").unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(&replacement, &file).unwrap();
        assert_ne!(original, tool_identity(&file).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}

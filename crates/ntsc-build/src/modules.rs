//! Multi-module loading: resolves `use "file.nt"` imports into a single
//! merged program.
//!
//! Files are discovered by walking the `use`-file closure of the entry
//! source, then parsed in parallel. The resulting ASTs are merged (imported
//! modules first, deduplicated by canonical path) so the rest of the compiler
//! sees one flat program — the language keeps a single namespace.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ntsc_ast::expr::Expr;
use ntsc_ast::span::Span;
use ntsc_ast::stmt::{Program, Stmt};
use ntsc_ast::token::{Token, TokenKind};
use ntsc_ast::types::TypeAnnotation;
use ntsc_diag::Diagnostic;
use ntsc_diag::Label;
use ntsc_diag::SourceBuffer;
use ntsc_diag::codes;

/// Errors that can occur while loading a module closure.
#[derive(Debug)]
pub enum ModuleLoadError {
    /// The file could not be read.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    /// A file failed to parse. Errors carry their original spans, so they
    /// can be rendered against the file's source.
    Parse {
        path: PathBuf,
        errors: Vec<ntsc_parser::ParseError>,
    },

    /// A module imports itself, directly or transitively.
    Cycle { path: PathBuf, chain: Vec<String> },

    /// A file import resolves outside the project root.
    EscapesProjectRoot { path: PathBuf, import: String },

    /// An imported file could not be resolved against the parsed closure.
    Internal(String),

    /// A vendored package declares a compiler requirement this compiler
    /// cannot satisfy, or declares none at all.
    CompilerRequirement { path: PathBuf, message: String },

    /// One or more `private` declarations were referenced from another file.
    /// Each diagnostic is already attributed to its source file and carries a
    /// file-local span.
    Visibility(Vec<Diagnostic>),
}

impl ModuleLoadError {
    /// Convert into one or more ready-to-render diagnostics.
    ///
    /// A `Parse` failure yields one diagnostic per parse error, each
    /// attached to its source file. Other failures yield a single
    /// diagnostic with no span.
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        match self {
            Self::Parse { path, errors } => errors
                .into_iter()
                .map(|error| Diagnostic::from(&error).with_file(path.display().to_string()))
                .collect(),
            Self::Io { path, source } => vec![
                Diagnostic::error(format!("cannot read `{}`: {source}", path.display()))
                    .with_code(codes::BUILD),
            ],
            Self::Cycle { path, chain } => vec![
                Diagnostic::error(format!(
                    "import cycle detected for `{}`:\n  {}",
                    path.display(),
                    chain.join(" -> ")
                ))
                .with_code(codes::BUILD),
            ],
            Self::EscapesProjectRoot { path, import } => vec![
                Diagnostic::error(format!(
                    "file import `{import}` in `{}` resolves outside the project root",
                    path.display()
                ))
                .with_code(codes::BUILD),
            ],
            Self::Internal(msg) => vec![Diagnostic::error(msg).with_code(codes::BUILD)],
            Self::CompilerRequirement { path, message } => vec![
                Diagnostic::error(format!("{}: {message}", path.display())).with_code(codes::BUILD),
            ],
            Self::Visibility(errors) => errors,
        }
    }
}

impl std::fmt::Display for ModuleLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot read `{}`: {source}", path.display()),
            Self::Parse { path, errors } => write!(
                f,
                "parse errors in `{}`:\n  {}",
                path.display(),
                errors
                    .iter()
                    .map(|e| e.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            ),
            Self::Cycle { path, chain } => write!(
                f,
                "import cycle detected for `{}`:\n  {}",
                path.display(),
                chain.join(" -> ")
            ),
            Self::EscapesProjectRoot { path, import } => write!(
                f,
                "file import `{import}` in `{}` resolves outside the project root",
                path.display()
            ),
            Self::Internal(msg) => write!(f, "{msg}"),
            Self::CompilerRequirement { path, message } => {
                write!(f, "{}: {message}", path.display())
            }
            Self::Visibility(errors) => write!(f, "{} visibility error(s)", errors.len()),
        }
    }
}

impl std::error::Error for ModuleLoadError {}

/// The `use`-import dependency graph of an entry source.
#[derive(Debug, Clone)]
pub struct ModuleGraph {
    /// Entry source path (canonical).
    pub entry: PathBuf,

    /// All files in the closure, in discovery order (imports before
    /// importer).
    pub files: Vec<PathBuf>,

    /// Edges `(importer, importee)`, all canonical.
    pub edges: Vec<(PathBuf, PathBuf)>,

    /// Namespace alias of each file that is imported with `use "F" as name`.
    /// Files imported bare (or the entry) are absent.
    pub aliases: HashMap<PathBuf, String>,
}

/// Information about one compiled module.
#[derive(Debug, Clone)]
pub struct ModuleInfo {
    /// Canonical path of the module file.
    pub path: PathBuf,

    /// Wall time spent lexing and parsing this module.
    pub parse_duration: Duration,
    /// True when the unmerged syntax tree came from the incremental cache.
    pub reused: bool,
    /// Digest of the source snapshot used to produce this module.
    pub source_digest: ring::digest::Digest,
}

/// The merged program plus per-module build information.
#[derive(Debug)]
pub struct ModuleLoadResult {
    pub program: Program,
    pub modules: Vec<ModuleInfo>,
    pub graph: ModuleGraph,
    pending_cache: Vec<(PathBuf, Vec<u8>)>,

    /// Source text of every file in the closure, keyed by canonical path.
    pub sources: ntsc_diag::SourceMap,

    /// Source file of each top-level statement in `program`, in order.
    origins: Vec<PathBuf>,

    /// Byte range of each top-level statement in `program`, in order.
    ranges: Vec<(usize, usize)>,

    /// Byte shift applied to each top-level statement's span, in order.
    bases: Vec<usize>,
}

impl ModuleLoadResult {
    /// Publish new syntax trees after preflight checks, under the profile's build lock.
    pub fn persist_parse_cache(&mut self) -> std::io::Result<()> {
        for (file, bytes) in self.pending_cache.drain(..) {
            let tmp = file.with_extension("tmp");
            fs::write(&tmp, bytes)?;
            fs::rename(tmp, file)?;
        }
        Ok(())
    }

    /// Index of the most specific (smallest) top-level statement whose
    /// merged byte range contains `span`, together with that range's
    /// width.
    fn span_index(&self, span: Span) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for (i, (min, max)) in self.ranges.iter().enumerate() {
            if span.start >= *min && span.end <= *max {
                let width = max.saturating_sub(*min);
                if best.is_none_or(|(_, best_width)| width < best_width) {
                    best = Some((i, width));
                }
            }
        }
        best
    }

    /// The source file that a span belongs to, when it can be determined.
    ///
    /// Attribution walks the top-level statements of the merged program
    /// and finds the one whose byte range contains the span. Merged
    /// ranges are globally unique because every module's spans were
    /// shifted by a base during merge.
    pub fn file_for_span(&self, span: Span) -> Option<&Path> {
        self.span_index(span)
            .map(|(i, _)| self.origins[i].as_path())
    }

    /// Attribute a merged span to its source file, returning the file and
    /// the byte base that was added to its spans during merge.
    ///
    /// Subtracting the base from a merged span yields the file-local byte
    /// coordinates; line and column numbers are already file-local and
    /// need no adjustment.
    pub fn localize(&self, span: Span) -> Option<(PathBuf, usize)> {
        let (i, _) = self.span_index(span)?;
        Some((self.origins[i].clone(), self.bases[i]))
    }
}

/// Resolve the `use`-file closure of `entry`, parsing every file in
/// parallel and merging the ASTs into one program.
pub fn load_program(entry: &Path) -> Result<ModuleLoadResult, ModuleLoadError> {
    load_program_with_buffers(entry, &HashMap::new())
}

/// Load the same module closure as a build, using open editor buffers in
/// preference to files on disk. Buffer keys are absolute, canonical paths.
pub fn load_program_with_buffers(
    entry: &Path,
    buffers: &HashMap<PathBuf, &str>,
) -> Result<ModuleLoadResult, ModuleLoadError> {
    load(entry, buffers, None)
}

pub fn load_program_cached(
    entry: &Path,
    dir: &Path,
    compiler: &str,
) -> Result<ModuleLoadResult, ModuleLoadError> {
    load(entry, &HashMap::new(), Some((dir, compiler)))
}

fn load(
    entry: &Path,
    buffers: &HashMap<PathBuf, &str>,
    cache: Option<(&Path, &str)>,
) -> Result<ModuleLoadResult, ModuleLoadError> {
    let graph = discover_with_buffers(entry, buffers)?;

    // Parse all files concurrently; each module is independent once the
    // import graph is known.
    let mut modules = std::thread::scope(|scope| {
        let handles: Vec<_> = graph
            .files
            .iter()
            .map(|path| scope.spawn(move || parse_file(path, buffers, cache)))
            .collect();

        handles
            .into_iter()
            .map(|handle| {
                handle.join().map_err(|_| ModuleLoadError::Io {
                    path: entry.to_owned(),
                    source: std::io::Error::other("parser thread panicked"),
                })?
            })
            .collect::<Result<Vec<_>, _>>()
    })?;

    let (program, origins, bases) = merge(&graph, &mut modules, buffers)?;

    let mut sources = ntsc_diag::SourceMap::new();
    for module in &modules {
        sources.add(SourceBuffer::new(
            &module.source,
            module.path.display().to_string(),
        ));
    }

    let ranges = program.statements.iter().map(stmt_byte_range).collect();

    let pending_cache = modules
        .iter_mut()
        .filter_map(|m| m.pending.take())
        .collect();
    let infos = modules
        .into_iter()
        .map(|m| ModuleInfo {
            path: m.path,
            parse_duration: m.parse_duration,
            reused: m.reused,
            source_digest: ring::digest::digest(&ring::digest::SHA256, m.source.as_bytes()),
        })
        .collect();

    Ok(ModuleLoadResult {
        program,
        modules: infos,
        pending_cache,
        graph,
        sources,
        origins,
        ranges,
        bases,
    })
}

/// Walk the `use`-file imports of `entry`, producing the dependency
/// graph.
///
/// Imports are located by scanning tokens for `use "<path>"` and vendored
/// package names (a quoted string names a file; an identifier such as
/// `use process` names a stdlib module and is ignored unless a matching
/// vendored package exists). The returned file order is
/// post-order DFS: every import comes before its importer, so merging in
/// this order puts library code ahead of entry code.
///
/// The project root is the entry file's directory: every resolved import
/// must stay inside it, so no file can reach outside the project through
/// `../`.
pub fn discover(entry: &Path) -> Result<ModuleGraph, ModuleLoadError> {
    discover_with_buffers(entry, &HashMap::new())
}

fn discover_with_buffers(
    entry: &Path,
    buffers: &HashMap<PathBuf, &str>,
) -> Result<ModuleGraph, ModuleLoadError> {
    let entry = buffer_path(entry, buffers)?;
    let root = entry.parent().unwrap_or(&entry);
    let mut graph = ModuleGraph {
        entry: entry.clone(),
        files: Vec::new(),
        edges: Vec::new(),
        aliases: HashMap::new(),
    };
    visit(
        &entry,
        root,
        &mut graph,
        &mut HashSet::new(),
        &mut Vec::new(),
        buffers,
    )?;
    Ok(graph)
}

fn visit(
    path: &Path,
    root: &Path,
    graph: &mut ModuleGraph,
    seen: &mut HashSet<PathBuf>,
    stack: &mut Vec<PathBuf>,
    buffers: &HashMap<PathBuf, &str>,
) -> Result<(), ModuleLoadError> {
    if !seen.insert(path.to_path_buf()) {
        return Ok(());
    }
    stack.push(path.to_path_buf());

    for (import, alias) in file_imports(path, root, buffers)? {
        graph.edges.push((path.to_path_buf(), import.clone()));
        if let Some(alias) = alias {
            graph.aliases.insert(import.clone(), alias);
        }
        if stack.contains(&import) {
            let mut chain: Vec<String> = stack.iter().map(|p| p.display().to_string()).collect();
            chain.push(import.display().to_string());
            return Err(ModuleLoadError::Cycle {
                path: path.to_path_buf(),
                chain,
            });
        }
        visit(&import, root, graph, seen, stack, buffers)?;
    }

    stack.pop();
    graph.files.push(path.to_path_buf());
    Ok(())
}

fn canonicalize(path: &Path) -> Result<PathBuf, ModuleLoadError> {
    fs::canonicalize(path).map_err(|e| ModuleLoadError::Io {
        path: path.to_path_buf(),
        source: e,
    })
}

fn buffer_path(path: &Path, buffers: &HashMap<PathBuf, &str>) -> Result<PathBuf, ModuleLoadError> {
    if !buffers.is_empty()
        && !path.exists()
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        let candidate = parent.join(name);
        if buffers.contains_key(&candidate) {
            return Ok(candidate);
        }
    }
    canonicalize(path)
}

fn source_text(path: &Path, buffers: &HashMap<PathBuf, &str>) -> Result<String, ModuleLoadError> {
    if let Some(text) = buffers.get(path) {
        return Ok((*text).to_owned());
    }
    fs::read_to_string(path).map_err(|source| ModuleLoadError::Io {
        path: path.into(),
        source,
    })
}

/// Lex a file and return the canonical paths of every file or vendored-package
/// import, along with the namespace alias if the import names one with
/// `... as X`. A vendored package can therefore be used like a stdlib module:
/// `use toml` is equivalent to importing `.ntsc/toml/lib.nt` as `toml`.
///
/// A string literal after `use` (or after `from` in a selective import)
/// names a file; an `as` immediately after it names the import alias.
fn file_imports(
    path: &Path,
    root: &Path,
    buffers: &HashMap<PathBuf, &str>,
) -> Result<Vec<(PathBuf, Option<String>)>, ModuleLoadError> {
    let source = source_text(path, buffers)?;
    let tokens = ntsc_lexer::tokenize(&source);
    let parent = path.parent().unwrap_or(Path::new("."));

    let mut imports = Vec::new();
    let mut tokens = tokens.iter().peekable();
    while let Some(token) = tokens.next() {
        if token.kind != TokenKind::Use {
            continue;
        }
        // Collect the path/package token and optional alias until the
        // statement terminator so a string on a later statement is never
        // misread as this import.
        let mut import: Option<String> = None;
        let mut package: Option<String> = None;
        let mut alias: Option<String> = None;
        loop {
            match tokens.next() {
                Some(t) if matches!(t.kind, TokenKind::StringLiteral(_)) => {
                    import = Some(t.lexeme().to_string());
                }
                Some(t) if package.is_none() && matches!(t.kind, TokenKind::Identifier(_)) => {
                    package = Some(t.lexeme().to_string());
                }
                Some(t) if t.kind == TokenKind::As => {
                    if let Some(a) = tokens.next() {
                        alias = Some(a.lexeme().to_string());
                    }
                }
                Some(t) if t.kind == TokenKind::Semicolon || t.kind == TokenKind::Newline => break,
                Some(_) => {}
                None => break,
            }
        }
        if let Some(import) = import {
            imports.push((resolve_import(root, parent, &import, buffers)?, alias));
        } else if let Some(package_name) = package
            && let Some(package_path) = vendored_import(root, &package_name)
        {
            imports.push((package_path, Some(alias.unwrap_or(package_name))));
        }
    }
    Ok(imports)
}

/// Resolve a `use "path"` import against the importing file's directory.
///
/// The `.nt` extension is inferred when the path has none, matching how
/// the parser reports the imported name. A bare name that has no sibling
/// file falls back to the vendor directory populated by `ntsc pkg install`,
/// so `use "json"` reaches `.ntsc/json/lib.nt` without a relative path.
/// The resolved path must stay inside `root` (or inside a vendor directory):
/// a file cannot reach outside the project through `../`.
fn resolve_import(
    root: &Path,
    parent: &Path,
    import: &str,
    buffers: &HashMap<PathBuf, &str>,
) -> Result<PathBuf, ModuleLoadError> {
    let candidate = if import.ends_with(".nt") {
        parent.join(import)
    } else {
        parent.join(format!("{import}.nt"))
    };
    let candidate = if candidate.is_file() || buffers.contains_key(&candidate) {
        candidate
    } else {
        vendored_import(root, import).unwrap_or(candidate)
    };
    let canonical = buffer_path(&candidate, buffers)?;
    if !canonical.starts_with(root) && !is_vendored(root, &canonical) {
        return Err(ModuleLoadError::EscapesProjectRoot {
            path: canonical,
            import: import.to_string(),
        });
    }
    Ok(canonical)
}

/// The vendor directories that may hold installed packages.
///
/// `ntsc pkg install` vendors into the project root — the directory holding
/// `neutron.toml`, which is usually the entry file's parent but is one level
/// up when the entry lives in `src/`. Both locations are accepted so a
/// project keeps working wherever its manifest sits.
fn vendor_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.join(".ntsc")];
    if let Some(parent) = root.parent()
        && parent.join("neutron.toml").is_file()
    {
        roots.push(parent.join(".ntsc"));
    }
    roots
}

fn is_vendored(root: &Path, path: &Path) -> bool {
    vendor_roots(root).iter().any(|dir| path.starts_with(dir))
}

/// The entry file of a vendored package, if `import` names one.
///
/// A package's entry module is either `lib.nt` at the package root or
/// `src/lib.nt` for a package that keeps its sources under `src/`. Anything
/// containing a path separator or an `.nt` suffix stays purely relative.
pub fn vendored_import(root: &Path, import: &str) -> Option<PathBuf> {
    if import.is_empty() || import.ends_with(".nt") || import.contains('/') || import.contains('\\')
    {
        return None;
    }
    for vendor in vendor_roots(root) {
        let package = vendor.join(import);
        let found = [package.join("lib.nt"), package.join("src").join("lib.nt")]
            .into_iter()
            .find(|candidate| candidate.is_file());
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Verify that every vendored package in `graph` accepts `compiler_version`.
///
/// A package that declares no `[package].compiler` requirement is rejected
/// too: the field is required so a module can never be silently built by a
/// compiler it was not published for.
pub fn check_vendored_compilers(
    graph: &ModuleGraph,
    compiler_version: &str,
) -> Result<(), ModuleLoadError> {
    let root = graph
        .entry
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| graph.entry.clone());
    let mut checked = HashSet::new();
    for file in &graph.files {
        let Some(package) = vendored_package(&root, file) else {
            continue;
        };
        if !checked.insert(package.clone()) {
            continue;
        }
        let manifest = package.join("neutron.toml");
        let name = package
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source = fs::read_to_string(&manifest).map_err(|source| ModuleLoadError::Io {
            path: manifest.clone(),
            source,
        })?;
        let requirement = crate::module_compiler_requirement(&source).map_err(|error| {
            ModuleLoadError::CompilerRequirement {
                path: manifest.clone(),
                message: format!("package `{name}`: {error}"),
            }
        })?;
        if !crate::version::compiler_satisfies(&requirement, compiler_version) {
            return Err(ModuleLoadError::CompilerRequirement {
                path: manifest,
                message: format!(
                    "package `{name}` requires ntsc {requirement}, but ntsc {compiler_version} is running"
                ),
            });
        }
    }
    Ok(())
}

/// The vendored package directory containing `file`, if any.
fn vendored_package(root: &Path, file: &Path) -> Option<PathBuf> {
    for vendor in vendor_roots(root) {
        let Ok(relative) = file.strip_prefix(&vendor) else {
            continue;
        };
        let name = relative.components().next()?;
        return Some(vendor.join(name));
    }
    None
}

fn parse_file(
    path: &Path,
    buffers: &HashMap<PathBuf, &str>,
    cache: Option<(&Path, &str)>,
) -> Result<ParsedModule, ModuleLoadError> {
    let start = Instant::now();
    let source = source_text(path, buffers)?;
    let slot = cache.map(|(dir, compiler)| {
        use ring::digest::{Context, SHA256, digest};
        let file_id = digest(&SHA256, path.as_os_str().as_encoded_bytes());
        let mut input = Context::new(&SHA256);
        input.update(compiler.as_bytes());
        input.update(source.as_bytes());
        let name: String = file_id
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        (dir.join(name), input.finish())
    });
    if let Some((file, key)) = &slot
        && let Ok(bytes) = fs::read(file)
        && let Some((header, payload)) = bytes.split_at_checked(64)
        && &header[..32] == key.as_ref()
        && &header[32..] == ring::digest::digest(&ring::digest::SHA256, payload).as_ref()
        && let Ok(tree) = bincode::deserialize(payload)
    {
        return Ok(ParsedModule {
            path: path.to_owned(),
            program: tree,
            source,
            reused: true,
            parse_duration: start.elapsed(),
            pending: None,
        });
    }
    let tokens = ntsc_lexer::tokenize(&source);
    let program = ntsc_parser::parse(&tokens).map_err(|errors| ModuleLoadError::Parse {
        path: path.to_path_buf(),
        errors,
    })?;
    let pending = if let Some((file, key)) = slot {
        let mut bytes = vec![0u8; 64];
        bincode::serialize_into(&mut bytes, &program).map_err(|e| ModuleLoadError::Io {
            path: file.clone(),
            source: std::io::Error::other(e),
        })?;
        let checksum = ring::digest::digest(&ring::digest::SHA256, &bytes[64..]);
        bytes[..32].copy_from_slice(key.as_ref());
        bytes[32..64].copy_from_slice(checksum.as_ref());
        Some((file, bytes))
    } else {
        None
    };
    Ok(ParsedModule {
        path: path.to_owned(),
        source,
        program,
        reused: false,
        parse_duration: start.elapsed(),
        pending,
    })
}

struct ParsedModule {
    pending: Option<(PathBuf, Vec<u8>)>,
    reused: bool,
    path: PathBuf,
    source: String,
    program: Program,
    parse_duration: Duration,
}

/// Merge the parsed modules into one program.
///
/// `graph.files` is post-order (imports before importer), so each
/// module's statements are simply appended in that order and file-import
/// `use` statements are dropped — their content already appears earlier
/// in the list. Deduplication happened during discovery. `private`
/// declarations are renamed to a file-scoped internal name, and references
/// that cross a module boundary into a private name become diagnostics.
///
/// Every module's byte offsets are shifted by a cumulative base so that
/// merged spans are globally unique across files (line/column numbers
/// stay file-local). Returns the merged program, the source file of every
/// merged top-level statement, and the per-module shift base of each
/// statement.
fn merge(
    graph: &ModuleGraph,
    modules: &mut [ParsedModule],
    buffers: &HashMap<PathBuf, &str>,
) -> Result<(Program, Vec<PathBuf>, Vec<usize>), ModuleLoadError> {
    let mut by_path: HashMap<PathBuf, &mut ParsedModule> =
        modules.iter_mut().map(|m| (m.path.clone(), m)).collect();

    let root = graph
        .entry
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| graph.entry.clone());

    // First pass: strip `private` wrappers and collect the visibility tables
    // every module is rewritten against.
    let mut private: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut private_owners: HashMap<String, PathBuf> = HashMap::new();
    let mut public_names: HashSet<String> = HashSet::new();
    for path in &graph.files {
        let module = by_path.get_mut(path).ok_or_else(|| {
            ModuleLoadError::Internal(format!(
                "discovered module `{}` was not parsed",
                path.display()
            ))
        })?;
        let (statements, private_names) =
            crate::aliases::split_visibility(std::mem::take(&mut module.program.statements));
        module.program.statements = statements;

        let own = crate::aliases::top_level_names(&module.program.statements);
        // Public names of an aliased module are reachable as `alias.name`,
        // not unqualified, so they do not mask another module's private name.
        let unqualified = !graph.aliases.contains_key(path);
        for name in &own {
            if private_names.contains(name) {
                private_owners
                    .entry(name.clone())
                    .or_insert_with(|| path.clone());
            } else if unqualified {
                public_names.insert(name.clone());
            }
        }
        private.insert(path.clone(), private_names);
    }

    let display_names: HashMap<PathBuf, String> = graph
        .files
        .iter()
        .map(|path| (path.clone(), display_module(&root, path)))
        .collect();

    let mut statements = Vec::new();
    let mut origins = Vec::new();
    let mut bases = Vec::new();
    let mut base = 0usize;
    let mut visibility_errors = Vec::new();

    for (index, path) in graph.files.iter().enumerate() {
        let module = by_path.get_mut(path).ok_or_else(|| {
            ModuleLoadError::Internal(format!(
                "discovered module `{}` was not parsed",
                path.display()
            ))
        })?;
        module.program.shift_spans(base);

        let own = crate::aliases::top_level_names(&module.program.statements);
        let module_private = private.get(path).cloned().unwrap_or_default();
        let imported = module_imports(&module.program.statements);
        let aliases = module_aliases(&module.program.statements, path, &root, buffers);
        let renames = crate::aliases::renames(
            &own,
            &module_private,
            graph.aliases.get(path).map(String::as_str),
            index,
        );
        let visibility = crate::aliases::Visibility {
            path,
            aliases: &aliases,
            private: &private,
            private_owners: &private_owners,
            public_names: &public_names,
            imported: &imported,
            display_names: &display_names,
            span_base: base,
        };
        let (rewritten, errors) = crate::aliases::namespaced(
            std::mem::take(&mut module.program.statements),
            &renames,
            &own,
            &visibility,
        );
        module.program.statements = rewritten;
        visibility_errors.extend(errors);

        for stmt in &module.program.statements {
            let stmt = external_package_use(stmt, path, &graph.edges, &graph.aliases);
            visibility_errors.extend(check_selective_import(
                &stmt,
                path,
                &root,
                &private,
                &display_names,
                base,
                buffers,
            ));
            // Bare file imports are dropped (their content is already part of
            // the flat program); aliased imports are preserved so the resolver
            // learns the namespace name.
            let keep = match &stmt {
                Stmt::Use {
                    is_file_path: true,
                    alias: Some(_),
                    ..
                } => true,
                Stmt::Use {
                    is_file_path: true, ..
                } => false,
                _ => true,
            };
            if keep {
                statements.push(stmt);
                origins.push(path.clone());
                bases.push(base);
            }
        }
        base += module.source.len() + 1;
    }

    if !visibility_errors.is_empty() {
        return Err(ModuleLoadError::Visibility(visibility_errors));
    }

    Ok((Program { statements }, origins, bases))
}

/// How a module is named in visibility diagnostics: its path relative to the
/// project root.
fn display_module(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Names a module imports selectively through `use (a, b) = from ...`.
fn module_imports(statements: &[Stmt]) -> HashSet<String> {
    let mut imported = HashSet::new();
    for stmt in statements {
        if let Stmt::Use {
            imported_symbols, ..
        } = stmt
        {
            imported.extend(
                imported_symbols
                    .iter()
                    .map(|symbol| symbol.lexeme().to_string()),
            );
        }
    }
    imported
}

/// Aliases bound in one module: alias name -> imported module. Covers both
/// `use "file.nt" as name` and vendored packages imported by bare name.
fn module_aliases(
    statements: &[Stmt],
    importer: &Path,
    root: &Path,
    buffers: &HashMap<PathBuf, &str>,
) -> HashMap<String, PathBuf> {
    let parent = importer.parent().unwrap_or(Path::new("."));
    let mut aliases = HashMap::new();
    for stmt in statements {
        let Stmt::Use {
            library,
            is_file_path,
            is_rust: false,
            alias,
            ..
        } = stmt
        else {
            continue;
        };
        if *is_file_path {
            if let Some(alias) = alias
                && let Ok(target) = resolve_import(root, parent, library.lexeme(), buffers)
            {
                aliases.insert(alias.lexeme().to_string(), target);
            }
        } else {
            let name = alias
                .as_ref()
                .map_or_else(|| library.lexeme(), |name| name.lexeme());
            if let Some(target) = vendored_import(root, library.lexeme()) {
                aliases.insert(name.to_string(), target);
            }
        }
    }
    aliases
}

/// Report `use (a, b) = from "file"` when one of the names is private to the
/// imported module.
fn check_selective_import(
    stmt: &Stmt,
    importer: &Path,
    root: &Path,
    private: &HashMap<PathBuf, HashSet<String>>,
    display_names: &HashMap<PathBuf, String>,
    span_base: usize,
    buffers: &HashMap<PathBuf, &str>,
) -> Vec<Diagnostic> {
    let Stmt::Use {
        is_file_path: true,
        library,
        imported_symbols,
        ..
    } = stmt
    else {
        return Vec::new();
    };
    if imported_symbols.is_empty() {
        return Vec::new();
    }
    let parent = importer.parent().unwrap_or(Path::new("."));
    let Ok(target) = resolve_import(root, parent, library.lexeme(), buffers) else {
        return Vec::new();
    };
    let Some(private_names) = private.get(&target) else {
        return Vec::new();
    };
    let display = display_names
        .get(&target)
        .cloned()
        .unwrap_or_else(|| target.display().to_string());

    imported_symbols
        .iter()
        .filter(|symbol| private_names.contains(symbol.lexeme()))
        .map(|symbol| {
            let span = Span::new(
                symbol.span.start.saturating_sub(span_base),
                symbol.span.end.saturating_sub(span_base),
                symbol.span.line,
                symbol.span.column,
            );
            Diagnostic::error(format!("`{}` is private to `{display}`", symbol.lexeme()))
                .with_code(codes::BUILD)
                .with_file(importer.display().to_string())
                .with_label(Label::primary(
                    span,
                    format!("not visible outside `{display}`"),
                ))
                .with_help(format!(
                    "remove `private` from `{}` in `{display}` to export it",
                    symbol.lexeme()
                ))
        })
        .collect()
}

/// Rewrite `use package` into the same namespaced file-import form used by
/// `use "package" as package`. Standard-library imports are left untouched;
/// only a package path recorded in the discovered graph is rewritten.
fn external_package_use(
    stmt: &Stmt,
    importer: &Path,
    edges: &[(PathBuf, PathBuf)],
    aliases: &HashMap<PathBuf, String>,
) -> Stmt {
    let Stmt::Use {
        library,
        is_file_path: false,
        is_rust: false,
        imported_symbols,
        imported_is_rust,
        alias,
    } = stmt
    else {
        return stmt.clone();
    };

    let import_name = alias
        .as_ref()
        .map_or_else(|| library.lexeme(), |name| name.lexeme());
    let Some((_, package_path)) = edges.iter().find(|(from, to)| {
        from == importer && aliases.get(to).is_some_and(|name| name == import_name)
    }) else {
        return stmt.clone();
    };
    let Some(package_alias) = aliases.get(package_path) else {
        return stmt.clone();
    };

    Stmt::Use {
        library: library.clone(),
        is_file_path: true,
        is_rust: false,
        imported_symbols: imported_symbols.clone(),
        imported_is_rust: imported_is_rust.clone(),
        alias: Some(Token::new(
            TokenKind::Identifier(package_alias.clone()),
            library.span,
        )),
    }
}

/// Byte range `(start, end)` covered by a top-level statement subtree.
///
/// Computed from the statement's own token spans and its nested
/// expressions and statements. Only real spans are counted
/// (dummy/placeholder spans are ignored). Used to attribute error spans
/// to source files.
fn stmt_byte_range(stmt: &Stmt) -> (usize, usize) {
    use Stmt::*;

    let add_span = |span: Span, (mut lo, mut hi): (usize, usize)| -> (usize, usize) {
        if span.start == 0 && span.end == 0 {
            return (lo, hi);
        }
        lo = lo.min(span.start);
        hi = hi.max(span.end);
        (lo, hi)
    };

    let add_expr = |e: &Expr, (mut lo, mut hi): (usize, usize)| -> (usize, usize) {
        let (s, en) = (e.span().start, e.span().end);
        if s == 0 && en == 0 {
            return (lo, hi);
        }
        lo = lo.min(s);
        hi = hi.max(en);
        (lo, hi)
    };

    let add_sub = |s: &Stmt, (mut lo, mut hi): (usize, usize)| -> (usize, usize) {
        let (s1, e1) = stmt_byte_range(s);
        lo = lo.min(s1);
        hi = hi.max(e1);
        (lo, hi)
    };

    let add_ty = |t: &TypeAnnotation, (mut lo, mut hi): (usize, usize)| -> (usize, usize) {
        if let Some(s) = ta_span(t) {
            lo = lo.min(s.start);
            hi = hi.max(s.end);
        }
        (lo, hi)
    };

    let mut acc: (usize, usize) = (usize::MAX, 0);

    acc = match stmt {
        Private { statement } => add_sub(statement, acc),
        Expression { expression } => add_expr(expression, acc),
        Say {
            expression,
            keyword_span,
        } => {
            acc = add_span(*keyword_span, acc);
            add_expr(expression, acc)
        }
        Var {
            name,
            type_annotation,
            initializer,
            ..
        } => {
            acc = add_span(name.span, acc);
            if let Some(ta) = type_annotation {
                acc = add_ty(ta, acc);
            }
            if let Some(initializer) = initializer {
                acc = add_expr(initializer, acc);
            }
            acc
        }
        Block {
            statements,
            open_span,
            close_span,
        } => {
            acc = add_span(*open_span, acc);
            acc = add_span(*close_span, acc);
            for s in statements {
                acc = add_sub(s, acc);
            }
            acc
        }
        If {
            condition,
            then_branch,
            elif_branches,
            else_branch,
        } => {
            acc = add_expr(condition, acc);
            acc = add_sub(then_branch, acc);
            for branch in elif_branches {
                acc = add_span(branch.elif_span, acc);
                acc = add_expr(&branch.condition, acc);
                acc = add_sub(&branch.body, acc);
            }
            if let Some(else_branch) = else_branch {
                acc = add_sub(else_branch, acc);
            }
            acc
        }
        While { condition, body } => {
            acc = add_expr(condition, acc);
            add_sub(body, acc)
        }
        DoWhile { body, condition } => {
            acc = add_sub(body, acc);
            add_expr(condition, acc)
        }
        For {
            init,
            condition,
            update,
            body,
        } => {
            if let Some(init) = init {
                acc = add_sub(init, acc);
            }
            if let Some(condition) = condition {
                acc = add_expr(condition, acc);
            }
            if let Some(update) = update {
                acc = add_expr(update, acc);
            }
            add_sub(body, acc)
        }
        ForIn {
            variable,
            iterable,
            body,
        } => {
            acc = add_span(variable.span, acc);
            acc = add_expr(iterable, acc);
            add_sub(body, acc)
        }
        ForAwait {
            variable,
            producer,
            body,
        } => {
            acc = add_span(variable.span, acc);
            acc = add_expr(producer, acc);
            add_sub(body, acc)
        }
        Function {
            name,
            params,
            return_type,
            body,
            ..
        }
        | AsyncFunction {
            name,
            params,
            return_type,
            body,
        } => {
            acc = add_span(name.span, acc);
            for param in params {
                acc = add_span(param.name.span, acc);
                if let Some(ta) = &param.type_annotation {
                    acc = add_ty(ta, acc);
                }
            }
            if let Some(rt) = return_type {
                acc = add_span(rt.arrow_span, acc);
                acc = add_ty(&rt.ty, acc);
            }
            for s in body {
                acc = add_sub(s, acc);
            }
            acc
        }
        ExternFunction {
            abi,
            name,
            params,
            return_type,
            ..
        } => {
            acc = add_span(abi.span, acc);
            acc = add_span(name.span, acc);
            for param in params {
                acc = add_span(param.name.span, acc);
                if let Some(ta) = &param.type_annotation {
                    acc = add_ty(ta, acc);
                }
            }
            if let Some(rt) = return_type {
                acc = add_span(rt.arrow_span, acc);
                acc = add_ty(&rt.ty, acc);
            }
            acc
        }
        ExternBlock { abi, functions } => {
            acc = add_span(abi.span, acc);
            for function in functions {
                acc = add_sub(function, acc);
            }
            acc
        }
        Return { value } => {
            if let Some(value) = value {
                acc = add_expr(value, acc);
            }
            acc
        }
        Class {
            name, parent, body, ..
        } => {
            acc = add_span(name.span, acc);
            if let Some(parent) = parent {
                acc = add_span(parent.span, acc);
            }
            for s in body {
                acc = add_sub(s, acc);
            }
            acc
        }
        Break { span } | Continue { span } => add_span(*span, acc),
        Match {
            expression,
            cases,
            default_case,
        } => {
            acc = add_expr(expression, acc);
            for case in cases {
                acc = add_span(case.case_span, acc);
                acc = add_expr(&case.value, acc);
                if let Some(guard) = &case.guard {
                    acc = add_expr(guard, acc);
                }
                acc = add_sub(&case.body, acc);
            }
            if let Some(default_case) = default_case {
                acc = add_sub(default_case, acc);
            }
            acc
        }
        Try {
            try_block,
            catch_var,
            catch_block,
            finally_block,
        } => {
            acc = add_sub(try_block, acc);
            if let Some(catch_var) = catch_var {
                acc = add_span(catch_var.span, acc);
            }
            if let Some(catch_block) = catch_block {
                acc = add_sub(catch_block, acc);
            }
            if let Some(finally_block) = finally_block {
                acc = add_sub(finally_block, acc);
            }
            acc
        }
        Throw { value } => add_expr(value, acc),
        Retry {
            count,
            body,
            catch_var,
            catch_block,
        } => {
            acc = add_expr(count, acc);
            acc = add_sub(body, acc);
            if let Some(catch_var) = catch_var {
                acc = add_span(catch_var.span, acc);
            }
            if let Some(catch_block) = catch_block {
                acc = add_sub(catch_block, acc);
            }
            acc
        }
        Unsafe { body } => add_sub(body, acc),
        Defer { statement, .. } => add_sub(statement, acc),
        Quiet { body, .. } => add_sub(body, acc),
        Destructure {
            names, initializer, ..
        } => {
            for name in names {
                acc = add_span(name.span, acc);
            }
            add_expr(initializer, acc)
        }
        Use {
            library,
            imported_symbols,
            alias,
            ..
        } => {
            acc = add_span(library.span, acc);
            for symbol in imported_symbols {
                acc = add_span(symbol.span, acc);
            }
            if let Some(alias) = alias {
                acc = add_span(alias.span, acc);
            }
            acc
        }
        Enum { name, members, .. } => {
            acc = add_span(name.span, acc);
            for member in members {
                acc = add_span(member.name.span, acc);
                if let Some(value) = &member.value {
                    acc = add_expr(value, acc);
                }
            }
            acc
        }
        TypeAlias {
            name,
            generic_params,
            target,
        } => {
            acc = add_span(name.span, acc);
            for param in generic_params {
                acc = add_span(param.name.span, acc);
                for bound in &param.bounds {
                    acc = add_span(bound.span, acc);
                }
            }
            add_ty(target, acc)
        }
        Test { name, body } => {
            acc = add_span(name.span, acc);
            for s in body {
                acc = add_sub(s, acc);
            }
            acc
        }
        Trait {
            name,
            parents,
            associated_types,
            methods,
        } => {
            acc = add_span(name.span, acc);
            for parent in parents {
                acc = add_span(parent.span, acc);
            }
            for associated_type in associated_types {
                acc = add_span(associated_type.span, acc);
            }
            for method in methods {
                acc = add_sub(method, acc);
            }
            acc
        }
        Impl {
            trait_name,
            type_name,
            body,
        } => {
            acc = add_span(trait_name.span, acc);
            acc = add_span(type_name.span, acc);
            for method in body {
                acc = add_sub(method, acc);
            }
            acc
        }
        ChanRecvFor {
            variable,
            channel,
            body,
        } => {
            acc = add_span(variable.span, acc);
            acc = add_expr(channel, acc);
            add_sub(body, acc)
        }
        Go {
            call,
            block,
            keyword_span,
        } => {
            acc = add_span(*keyword_span, acc);
            acc = add_expr(call, acc);
            if let Some(block) = block {
                for s in block {
                    acc = add_sub(s, acc);
                }
            }
            acc
        }
    };

    if acc.0 == usize::MAX { (0, 0) } else { acc }
}

/// The real source span of a type annotation, if it names a token.
fn ta_span(ty: &TypeAnnotation) -> Option<Span> {
    match ty {
        TypeAnnotation::Named(token) => Some(token.span),
        TypeAnnotation::Array(Some(inner)) => ta_span(inner),
        TypeAnnotation::Option(inner) => ta_span(inner),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestProject {
        dir: PathBuf,
    }

    impl TestProject {
        fn new() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("ntsc_modules_test_{}_{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("src")).unwrap();
            Self { dir }
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            let path = self.dir.join(rel);
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn loads_transitive_closure() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"lib.nt\"\n\nfun main() {\n    say(value())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "use \"util.nt\"\n\nfun value() -> int {\n    return 42;\n}\n",
        );
        project.write("src/util.nt", "fun value() -> int {\n    return 42;\n}\n");

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        assert_eq!(result.modules.len(), 3);

        // Post-order: util, lib, then the entry.
        let canon = |rel: &str| project.dir.join(rel).canonicalize().unwrap();
        assert_eq!(result.graph.files[0], canon("src/util.nt"));
        assert_eq!(result.graph.files[1], canon("src/lib.nt"));
        assert_eq!(result.graph.files[2], canon("src/main.nt"));
    }

    #[test]
    fn deduplicates_shared_modules() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"a.nt\"\nuse \"b.nt\"\n\nfun main() {\n    say(a_thing() + b_thing())\n}\n",
        );
        project.write(
            "src/a.nt",
            "use \"util.nt\"\n\nfun a_thing() -> int {\n    return util_value();\n}\n",
        );
        project.write(
            "src/b.nt",
            "use \"util.nt\"\n\nfun b_thing() -> int {\n    return util_value();\n}\n",
        );
        project.write(
            "src/util.nt",
            "fun util_value() -> int {\n    return 1;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        assert_eq!(result.modules.len(), 4);
        let util = project.dir.join("src/util.nt").canonicalize().unwrap();
        let count = result.graph.files.iter().filter(|p| **p == util).count();
        assert_eq!(count, 1);
    }

    #[test]
    fn resolves_a_vendored_package_by_bare_name() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"json\"\n\nfun main() {\n    say(encode())\n}\n",
        );
        fs::create_dir_all(project.dir.join("src/.ntsc/json")).unwrap();
        project.write(
            "src/.ntsc/json/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let vendored = project
            .dir
            .join("src/.ntsc/json/lib.nt")
            .canonicalize()
            .unwrap();
        assert!(result.graph.files.contains(&vendored));
    }

    #[test]
    fn rejects_vendored_packages_whose_compiler_requirement_is_unsatisfied() {
        let project = TestProject::new();
        let entry = project.write("src/main.nt", "use json\n\nfun main() {\n    say(1)\n}\n");
        fs::create_dir_all(project.dir.join("src/.ntsc/json")).unwrap();
        project.write(
            "src/.ntsc/json/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );
        project.write(
            "src/.ntsc/json/neutron.toml",
            "[package]\ncompiler = \">=0.2.0\"\n",
        );

        let graph = discover(&entry).expect("graph should load");
        let message = check_vendored_compilers(&graph, "0.1.0")
            .expect_err("an older compiler must refuse the package")
            .to_string();
        assert!(message.contains("requires ntsc >=0.2.0"), "{message}");
        assert!(message.contains("ntsc 0.1.0 is running"), "{message}");

        check_vendored_compilers(&graph, "0.2.0").expect("a satisfying compiler is accepted");
    }

    #[test]
    fn rejects_vendored_packages_without_a_compiler_requirement() {
        let project = TestProject::new();
        let entry = project.write("src/main.nt", "use json\n\nfun main() {\n    say(1)\n}\n");
        fs::create_dir_all(project.dir.join("src/.ntsc/json")).unwrap();
        project.write(
            "src/.ntsc/json/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );
        project.write("src/.ntsc/json/neutron.toml", "[package]\n");

        let graph = discover(&entry).expect("graph should load");
        let message = check_vendored_compilers(&graph, "0.1.0")
            .expect_err("the requirement is mandatory")
            .to_string();
        assert!(
            message.contains("missing required key `compiler`"),
            "{message}"
        );
    }

    #[test]
    fn bare_vendored_package_is_namespaced_like_a_module() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use json\n\nfun main() {\n    say(json.encode())\n}\n",
        );
        fs::create_dir_all(project.dir.join("src/.ntsc/json")).unwrap();
        project.write(
            "src/.ntsc/json/lib.nt",
            "fun encode() -> string {\n    return \"ok\"\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        assert!(result.program.statements.iter().any(|stmt| matches!(
            stmt,
            Stmt::Use {
                is_file_path: true,
                alias: Some(alias),
                ..
            } if alias.lexeme() == "json"
        )));
        assert!(result.program.statements.iter().any(|stmt| matches!(
            stmt,
            Stmt::Function { name, .. } if name.lexeme() == "json::encode"
        )));
    }

    #[test]
    fn a_vendored_package_may_keep_its_sources_under_src() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"json\"\n\nfun main() {\n    say(encode())\n}\n",
        );
        fs::create_dir_all(project.dir.join("src/.ntsc/json/src")).unwrap();
        project.write(
            "src/.ntsc/json/src/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let vendored = project
            .dir
            .join("src/.ntsc/json/src/lib.nt")
            .canonicalize()
            .unwrap();
        assert!(result.graph.files.contains(&vendored));
    }

    #[test]
    fn resolves_a_package_vendored_at_the_project_root() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"json\"\n\nfun main() {\n    say(encode())\n}\n",
        );
        project.write(
            "neutron.toml",
            "[package]\nentry = \"src/main.nt\"\n\n[dependencies]\njson = \"1.0.0\"\n",
        );
        fs::create_dir_all(project.dir.join(".ntsc/json")).unwrap();
        project.write(
            ".ntsc/json/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let vendored = project
            .dir
            .join(".ntsc/json/lib.nt")
            .canonicalize()
            .unwrap();
        assert!(result.graph.files.contains(&vendored));
    }

    #[test]
    fn a_sibling_file_wins_over_the_vendor_directory() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"json\"\n\nfun main() {\n    say(encode())\n}\n",
        );
        project.write("src/json.nt", "fun encode() -> int {\n    return 2;\n}\n");
        fs::create_dir_all(project.dir.join("src/.ntsc/json")).unwrap();
        project.write(
            "src/.ntsc/json/lib.nt",
            "fun encode() -> int {\n    return 1;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let sibling = project.dir.join("src/json.nt").canonicalize().unwrap();
        let vendored = project
            .dir
            .join("src/.ntsc/json/lib.nt")
            .canonicalize()
            .unwrap();
        assert!(result.graph.files.contains(&sibling));
        assert!(!result.graph.files.contains(&vendored));
    }

    #[test]
    fn detects_import_cycles() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"a.nt\"\n\nfun main() {}\n");
        project.write("src/a.nt", "use \"b.nt\"\n\nfun a() {}\n");
        project.write("src/b.nt", "use \"a.nt\"\n\nfun b() {}\n");

        let err = load_program(&project.dir.join("src/main.nt")).unwrap_err();
        assert!(
            matches!(err, ModuleLoadError::Cycle { .. }),
            "expected cycle: {err}"
        );
    }

    #[test]
    fn reports_missing_import() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"nope.nt\"\n\nfun main() {}\n");

        let err = load_program(&project.dir.join("src/main.nt")).unwrap_err();
        assert!(
            matches!(err, ModuleLoadError::Io { .. }),
            "expected io: {err}"
        );
    }

    #[test]
    fn ignores_builtin_imports() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use process\n\nfun main() {\n    say(\"hi\")\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        assert_eq!(result.modules.len(), 1);
    }

    #[test]
    fn infers_nt_extension() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"lib\"\n\nfun main() {}\n");
        project.write("src/lib.nt", "fun answer() -> int {\n    return 42;\n}\n");

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let lib = project.dir.join("src/lib.nt").canonicalize().unwrap();
        assert_eq!(result.modules.len(), 2);
        assert!(result.graph.files.contains(&lib));
    }

    #[test]
    fn rejects_imports_outside_project_root() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"../outside.nt\"\n\nfun main() {}\n");
        project.write("outside.nt", "fun hidden() {}\n");

        let err = load_program(&project.dir.join("src/main.nt")).unwrap_err();
        assert!(
            matches!(err, ModuleLoadError::EscapesProjectRoot { .. }),
            "expected escape rejection: {err}"
        );
    }

    #[test]
    fn merges_imported_statements_in_place() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"lib.nt\"\n\nfun main() {\n    say(answer())\n}\n",
        );
        project.write("src/lib.nt", "fun answer() -> int {\n    return 42;\n}\n");

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        // The import is replaced by the library's statements; no `use`
        // remains.
        let merged: Vec<String> = result
            .program
            .statements
            .iter()
            .map(|s| match s {
                Stmt::Function { name, .. } => format!("fn {}", name.lexeme()),
                Stmt::Use { .. } => "use".to_string(),
                _ => "other".to_string(),
            })
            .collect();

        assert_eq!(merged, vec!["fn answer".to_string(), "fn main".to_string()]);
    }

    #[test]
    fn sources_map_covers_all_modules() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"lib.nt\"\n\nfun main() {}\n");
        project.write("src/lib.nt", "fun answer() -> int {\n    return 42;\n}\n");

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        assert_eq!(result.sources.len(), 2);
        for module in &result.modules {
            let display = module.path.display().to_string();
            assert!(result.sources.get(&display).is_some(), "missing {display}");
        }
    }

    #[test]
    fn attributes_span_to_imported_file() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"lib.nt\"\n\nfun main() {\n    say(util_answer())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "fun util_answer() -> int {\n    return 40 + 2;\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let lib = project.dir.join("src/lib.nt").canonicalize().unwrap();
        let main = project.dir.join("src/main.nt").canonicalize().unwrap();

        let mut lib_span = Span::new(0, 0, 1, 1);
        let mut main_span = Span::new(0, 0, 1, 1);
        for (stmt, file) in result.program.statements.iter().zip(&result.origins) {
            if let Stmt::Function { name, .. } = stmt {
                let (start, end) = stmt_byte_range(stmt);
                let span = Span::new(start, end, 1, 1);
                if name.lexeme() == "util_answer" {
                    lib_span = span;
                    assert_eq!(file, &lib);
                } else if name.lexeme() == "main" {
                    main_span = span;
                    assert_eq!(file, &main);
                }
            }
        }
        assert_eq!(result.file_for_span(lib_span), Some(lib.as_path()));
        assert_eq!(result.file_for_span(main_span), Some(main.as_path()));
    }

    /// Regression: merged byte ranges used to stay file-local, so
    /// top-level statements from different files could occupy overlapping
    /// byte ranges and a span could be attributed to the wrong file.
    /// Per-module shift bases make merged ranges globally unique.
    ///
    /// l.nt's `"oops"` literal spans bytes [13, 19) (line 2 col 13);
    /// main.nt's line-2 `say("hi")` statement spans bytes [11, 20) in its
    /// own coordinates — an overlapping range that used to steal the
    /// attribution.
    #[test]
    fn attributes_spans_that_collide_across_files() {
        let project = TestProject::new();
        project.write("src/main.nt", "use \"l.nt\"\nsay(\"hi\")\n");
        project.write("src/l.nt", "\nvar int x = \"oops\"\n");

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let lib = project.dir.join("src/l.nt").canonicalize().unwrap();
        let main = project.dir.join("src/main.nt").canonicalize().unwrap();

        let mut oops_span = Span::dummy();
        let mut say_span = Span::dummy();
        for stmt in &result.program.statements {
            match stmt {
                Stmt::Var {
                    initializer:
                        Some(Expr::Literal {
                            value: ntsc_ast::expr::LiteralValue::String(s),
                            span,
                        }),
                    ..
                } if s == "oops" => oops_span = *span,
                Stmt::Say {
                    expression:
                        Expr::Literal {
                            value: ntsc_ast::expr::LiteralValue::String(s),
                            span,
                        },
                    ..
                } if s == "hi" => say_span = *span,
                _ => {}
            }
        }
        assert_ne!(oops_span, Span::dummy());
        assert_ne!(say_span, Span::dummy());

        assert_eq!(oops_span, Span::new(13, 19, 2, 13));

        // l.nt is merged first (base 0), so it keeps its file-local
        // offsets. The lib span must be attributed to lib, not to main's
        // colliding line.
        assert_eq!(result.file_for_span(oops_span), Some(lib.as_path()));
        assert_eq!(result.file_for_span(say_span), Some(main.as_path()));

        // Rebase back to file-local byte coordinates.
        assert_eq!(result.localize(oops_span), Some((lib, 0)));
        let (path, base) = result.localize(say_span).expect("say span localizes");
        assert_eq!(path, main);
        assert_eq!(base, 21);
        assert_eq!(say_span.start.saturating_sub(base), 15);
        assert_eq!(say_span.end.saturating_sub(base), 19);
    }

    #[test]
    fn parse_errors_become_diagnostics() {
        let project = TestProject::new();
        project.write("src/main.nt", "fun main() {\n    say(\"hi\"\n}\n");

        let err = load_program(&project.dir.join("src/main.nt")).unwrap_err();
        let diags = err.into_diagnostics();
        assert!(!diags.is_empty());
        let parse = diags.first().unwrap();
        assert_eq!(parse.code.as_deref(), Some(codes::PARSE));
        assert_eq!(parse.labels.len(), 1);
        assert!(parse.file_path.is_some());
    }

    #[test]
    fn private_declarations_stay_usable_inside_their_module() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"lib.nt\"\n\nfun main() {\n    say(answer())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "private fun helper() -> int {\n    return 41\n}\n\nfun answer() -> int {\n    return helper() + 1\n}\n",
        );

        let result = load_program(&project.dir.join("src/main.nt")).expect("loads");
        let names: Vec<&str> = result
            .program
            .statements
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Function { name, .. } => Some(name.lexeme()),
                _ => None,
            })
            .collect();

        assert!(names.contains(&"answer"));
        assert!(names.iter().any(|name| name.ends_with("::helper")));
        assert!(!names.contains(&"helper"));
    }

    #[test]
    fn private_declarations_are_not_visible_to_importers() {
        let project = TestProject::new();
        let main = project.write(
            "src/main.nt",
            "use \"lib.nt\"\n\nfun main() {\n    say(helper())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "private fun helper() -> int {\n    return 41\n}\n",
        );

        let err =
            load_program(&project.dir.join("src/main.nt")).expect_err("private access rejected");
        let ModuleLoadError::Visibility(errors) = err else {
            panic!("expected visibility error, got {err:?}");
        };
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .message
                .contains("`helper` is private to `lib.nt`")
        );

        let main_display = main.canonicalize().unwrap().display().to_string();
        assert_eq!(errors[0].file_path.as_deref(), Some(main_display.as_str()));
        let source = fs::read_to_string(&main).unwrap();
        assert_eq!(
            errors[0].labels[0].span.start,
            source.find("helper()").unwrap()
        );
    }

    #[test]
    fn private_declarations_are_not_visible_through_an_alias() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"lib.nt\" as lib\n\nfun main() {\n    say(lib.helper())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "private fun helper() -> int {\n    return 41\n}\n",
        );

        let err =
            load_program(&project.dir.join("src/main.nt")).expect_err("private access rejected");
        let ModuleLoadError::Visibility(errors) = err else {
            panic!("expected visibility error, got {err:?}");
        };
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .message
                .contains("`helper` is private to `lib.nt`")
        );
    }

    #[test]
    fn selective_import_of_a_private_symbol_is_rejected() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use (helper) = from \"lib.nt\"\n\nfun main() {\n    say(helper())\n}\n",
        );
        project.write(
            "src/lib.nt",
            "private fun helper() -> int {\n    return 41\n}\n",
        );

        let err =
            load_program(&project.dir.join("src/main.nt")).expect_err("private import rejected");
        let ModuleLoadError::Visibility(errors) = err else {
            panic!("expected visibility error, got {err:?}");
        };
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .message
                .contains("`helper` is private to `lib.nt`")
        );
    }

    #[test]
    fn a_public_name_elsewhere_keeps_unqualified_access_working() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"a.nt\"\nuse \"b.nt\"\n\nfun main() {\n    say(util())\n}\n",
        );
        project.write("src/a.nt", "private fun util() -> int {\n    return 1\n}\n");
        project.write("src/b.nt", "fun util() -> int {\n    return 2\n}\n");

        load_program(&project.dir.join("src/main.nt")).expect("public name wins");
    }
    #[test]
    fn an_aliased_public_name_does_not_mask_a_private_one() {
        let project = TestProject::new();
        project.write(
            "src/main.nt",
            "use \"a.nt\"\nuse \"b.nt\" as b\n\nfun main() {\n    say(helper())\n}\n",
        );
        project.write(
            "src/a.nt",
            "private fun helper() -> int {\n    return 1\n}\n",
        );
        project.write("src/b.nt", "fun helper() -> int {\n    return 2\n}\n");

        let err =
            load_program(&project.dir.join("src/main.nt")).expect_err("private access rejected");
        let ModuleLoadError::Visibility(errors) = err else {
            panic!("expected visibility error, got {err:?}");
        };
        assert!(errors[0].message.contains("`helper` is private to `a.nt`"));
    }
}

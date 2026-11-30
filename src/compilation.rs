//! Which packages compile each file.
//!
//! The walk starts at every Cargo target root and follows `mod`
//! declarations, `#[path]` modules, and include macros the way rustc resolves
//! them (`rustc_expand::module` and `expand_include`), so a file is credited to
//! every package whose module tree reaches it, wherever it lives. Every indexed
//! source is also walked as a root for the package that owns its directory, so
//! a source mounted in ways the walk cannot see (a `cfg_if!` arm, a
//! proc-macro) still credits what it reaches to its own package.
//!
//! Anything the walk cannot follow (a computed include path, a module declared
//! inside `macro_rules!`, a file outside the repository or one that does not
//! parse) marks its package uncertain instead of being dropped. An include
//! whose path is only partly known but confined to a directory of its own
//! package does not, because a change beneath that directory already selects
//! the package.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::affected::{package_for_path, path_is_in_workspace};
use crate::model::{
    CompilationIndex, FileReaders, IncludeOrigin, IndexMetadata, ModuleDeclarationNode,
    ModuleScope, Reach, SourceDependencyKind, SourceDependencyNode, UncertainPackage,
};
use crate::parser::{ModuleDeclaration, normalize_lexical_path, parse_compilation_facts};

/// Build the compilation index for `metadata`, whose paths are relative to
/// `repo_root`. Reachable sources the index did not parse, such as those
/// outside the analysis root, are read from disk.
pub fn compilation_index(metadata: &IndexMetadata, repo_root: &Path) -> CompilationIndex {
    let mut walker = Walker::new(metadata, repo_root);
    for target in &metadata.targets {
        let Some(package) = metadata
            .packages
            .iter()
            .find(|package| package.id == target.package_id)
        else {
            continue;
        };
        let owner = Owner {
            package_id: &package.id,
            package_root: &package.root_path,
            target_id: Some(target.id.as_str()),
        };
        match ModuleFile::loaded(Path::new(&target.src_path)) {
            Some(root) => walker.walk(&owner, vec![(root, Reach::TargetRoot)]),
            None => walker.uncertain(
                &owner,
                format!(
                    "target root {} lies outside the repository",
                    target.src_path
                ),
            ),
        }
    }
    for file in &metadata.files {
        let Some(package) = package_for_path(metadata, &file.path) else {
            continue;
        };
        if walker
            .walked
            .contains(&(file.path.clone(), package.id.clone()))
        {
            continue;
        }
        let owner = Owner {
            package_id: &package.id,
            package_root: &package.root_path,
            target_id: None,
        };
        // Whether the file is loaded as a `mod.rs`-like file or as `name.rs`
        // is unknown, so both interpretations are walked.
        let path = Path::new(&file.path);
        let mut roots = Vec::new();
        if let Some(root) = ModuleFile::loaded(path) {
            roots.push((root.clone(), Reach::DirectoryOwner));
            if let Some(stem) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|stem| *stem != "mod")
            {
                roots.push((
                    ModuleFile {
                        relative: Some(stem.to_string()),
                        ..root
                    },
                    Reach::DirectoryOwner,
                ));
            }
        }
        walker.walk(&owner, roots);
    }
    walker.finish()
}

struct Owner<'a> {
    package_id: &'a str,
    package_root: &'a str,
    target_id: Option<&'a str>,
}

/// A source file as rustc loads it: `dir` is the directory its child modules
/// resolve against, and `relative` the extra component a non-`mod.rs` file
/// adds for them (`foo.rs` looks for children in `foo/`).
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ModuleFile {
    path: PathBuf,
    dir: PathBuf,
    relative: Option<String>,
}

impl ModuleFile {
    /// A file that owns its directory: a crate root, a `mod.rs`, a `#[path]`
    /// module, or an included file. `None` when it escapes the repository.
    fn loaded(path: &Path) -> Option<Self> {
        let path = normalize_lexical_path(path)?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Some(Self {
            path,
            dir,
            relative: None,
        })
    }
}

/// How a module scope owns its directory (rustc's `DirOwnership`).
#[derive(Clone, Debug)]
enum Ownership {
    Owned {
        relative: Option<String>,
    },
    /// Inside a block, where only `#[path]` modules may be declared.
    UnownedViaBlock,
}

#[derive(Clone, Debug, Default)]
struct Facts {
    modules: Vec<ModuleDeclaration>,
    includes: Vec<SourceDependencyNode>,
}

struct Walker<'a> {
    repo_root: &'a Path,
    package_roots: Vec<&'a str>,
    indexed: HashMap<&'a str, Facts>,
    /// Facts of sources read from disk, or `None` when unreadable or invalid.
    unindexed: HashMap<String, Option<Facts>>,
    readers: BTreeMap<String, Readers>,
    uncertain: BTreeMap<String, BTreeSet<String>>,
    /// Sources whose modules and includes were followed, by package id.
    walked: HashSet<(String, String)>,
}

#[derive(Default)]
struct Readers {
    package_ids: BTreeSet<String>,
    target_ids: BTreeSet<String>,
    reaches: BTreeSet<Reach>,
}

impl<'a> Walker<'a> {
    fn new(metadata: &'a IndexMetadata, repo_root: &'a Path) -> Self {
        let paths_by_id = metadata
            .files
            .iter()
            .map(|file| (file.id.as_str(), file.path.as_str()))
            .collect::<HashMap<_, _>>();
        let mut indexed = metadata
            .files
            .iter()
            .map(|file| (file.path.as_str(), Facts::default()))
            .collect::<HashMap<_, _>>();
        for declaration in &metadata.module_declarations {
            if let Some(facts) = paths_by_id
                .get(declaration.file_id.as_str())
                .and_then(|path| indexed.get_mut(path))
            {
                facts.modules.push(module_declaration(declaration));
            }
        }
        for dependency in &metadata.source_dependencies {
            if let Some(facts) = indexed.get_mut(dependency.source_path.as_str()) {
                facts.includes.push(dependency.clone());
            }
        }
        Self {
            repo_root,
            package_roots: metadata
                .packages
                .iter()
                .map(|package| package.root_path.as_str())
                .collect(),
            indexed,
            unindexed: HashMap::new(),
            readers: BTreeMap::new(),
            uncertain: BTreeMap::new(),
            walked: HashSet::new(),
        }
    }

    fn walk(&mut self, owner: &Owner<'_>, roots: Vec<(ModuleFile, Reach)>) {
        let mut pending = roots;
        let mut visited = HashSet::new();
        while let Some((file, reach)) = pending.pop() {
            let Some(path) = file.path.to_str().map(|path| path.replace('\\', "/")) else {
                continue;
            };
            self.record(&path, owner, reach);
            if !visited.insert(file.clone()) {
                continue;
            }
            let Some(facts) = self.facts(owner, &path) else {
                continue;
            };
            self.walked
                .insert((path.clone(), owner.package_id.to_string()));
            for declaration in &facts.modules {
                let (children, escapes) = child_modules(&file, declaration);
                pending.extend(children);
                if escapes {
                    self.uncertain(
                        owner,
                        format!(
                            "{path}: module {} lies outside the repository",
                            declaration.name
                        ),
                    );
                }
            }
            for include in &facts.includes {
                let target = match include.origin {
                    IncludeOrigin::File => Path::new(&include.target_path).to_path_buf(),
                    IncludeOrigin::ManifestDir => {
                        Path::new(owner.package_root).join(&include.target_path)
                    }
                    IncludeOrigin::Opaque => {
                        self.uncertain(owner, format!("{path}: {}", include.target_path));
                        continue;
                    }
                    IncludeOrigin::BeneathFile | IncludeOrigin::BeneathManifestDir => {
                        let directory = if include.origin == IncludeOrigin::BeneathFile {
                            Path::new(&include.target_path).to_path_buf()
                        } else {
                            Path::new(owner.package_root).join(&include.target_path)
                        };
                        if !self.confined_to_package(owner, &directory) {
                            self.uncertain(
                                owner,
                                format!(
                                    "{path}: an include beneath {} may reach outside the package",
                                    directory.display()
                                ),
                            );
                        }
                        continue;
                    }
                };
                let Some(target) = ModuleFile::loaded(&target) else {
                    self.uncertain(
                        owner,
                        format!(
                            "{path}: {} lies outside the repository",
                            include.target_path
                        ),
                    );
                    continue;
                };
                match include.kind {
                    SourceDependencyKind::Include => pending.push((target, Reach::Include)),
                    SourceDependencyKind::IncludeStr | SourceDependencyKind::IncludeBytes => {
                        if let Some(target) = target.path.to_str() {
                            self.record(&target.replace('\\', "/"), owner, Reach::IncludedData);
                        }
                    }
                }
            }
        }
    }

    /// A source's facts, read from disk when the index did not parse it.
    /// `None` when the file does not exist, which the walk only records.
    fn facts(&mut self, owner: &Owner<'_>, path: &str) -> Option<Facts> {
        if let Some(facts) = self.indexed.get(path) {
            return Some(facts.clone());
        }
        if !self.repo_root.join(path).is_file() {
            return None;
        }
        let facts = self
            .unindexed
            .entry(path.to_string())
            .or_insert_with(|| read_facts(self.repo_root, path))
            .clone();
        if facts.is_none() {
            self.uncertain(owner, format!("{path} could not be read or parsed"));
        }
        facts
    }

    /// Whether every file beneath `directory` belongs to `owner`'s package,
    /// which a change to any of them already selects.
    fn confined_to_package(&self, owner: &Owner<'_>, directory: &Path) -> bool {
        let Some(directory) = normalize_lexical_path(directory)
            .and_then(|directory| directory.to_str().map(|path| path.replace('\\', "/")))
        else {
            return false;
        };
        path_is_in_workspace(&directory, owner.package_root)
            && !self
                .package_roots
                .iter()
                .any(|root| *root != owner.package_root && path_is_in_workspace(root, &directory))
    }

    fn record(&mut self, path: &str, owner: &Owner<'_>, reach: Reach) {
        let readers = self.readers.entry(path.to_string()).or_default();
        readers.package_ids.insert(owner.package_id.to_string());
        if let Some(target_id) = owner.target_id {
            readers.target_ids.insert(target_id.to_string());
        }
        readers.reaches.insert(reach);
    }

    fn uncertain(&mut self, owner: &Owner<'_>, reason: String) {
        self.uncertain
            .entry(owner.package_id.to_string())
            .or_default()
            .insert(reason);
    }

    fn finish(self) -> CompilationIndex {
        CompilationIndex {
            readers: self
                .readers
                .into_iter()
                .map(|(path, readers)| FileReaders {
                    path,
                    package_ids: readers.package_ids.into_iter().collect(),
                    target_ids: readers.target_ids.into_iter().collect(),
                    reaches: readers.reaches.into_iter().collect(),
                })
                .collect(),
            uncertain: self
                .uncertain
                .into_iter()
                .map(|(package_id, reasons)| UncertainPackage {
                    package_id,
                    reasons: reasons.into_iter().collect(),
                })
                .collect(),
        }
    }
}

/// Parse a source the index skipped. A path that resolves outside the
/// repository through a symlink is not read.
fn read_facts(repo_root: &Path, path: &str) -> Option<Facts> {
    let absolute = repo_root.join(path).canonicalize().ok()?;
    if !absolute.starts_with(repo_root.canonicalize().ok()?) {
        return None;
    }
    let source = fs::read_to_string(&absolute).ok()?;
    let facts = parse_compilation_facts(path, &source).ok()?;
    Some(Facts {
        modules: facts.module_declarations,
        includes: facts.source_dependencies,
    })
}

fn module_declaration(declaration: &ModuleDeclarationNode) -> ModuleDeclaration {
    ModuleDeclaration {
        name: declaration.name.clone(),
        scopes: declaration.scopes.clone(),
        paths: declaration.paths.clone(),
        unconditional_path: declaration.unconditional_path,
    }
}

/// The files `declaration` may load when it appears in `file`, and whether
/// one of them lies outside the repository. Without evaluating cfg predicates,
/// every `#[path]` alternative and, unless a plain `#[path]` applies, both
/// default locations are possible.
fn child_modules(
    file: &ModuleFile,
    declaration: &ModuleDeclaration,
) -> (Vec<(ModuleFile, Reach)>, bool) {
    let mut scopes = vec![(
        file.dir.clone(),
        Ownership::Owned {
            relative: file.relative.clone(),
        },
    )];
    for scope in &declaration.scopes {
        scopes = scopes
            .into_iter()
            .flat_map(|(dir, ownership)| enter_scope(dir, ownership, scope))
            .collect();
    }
    let mut children = Vec::new();
    let mut escapes = false;
    for (dir, ownership) in scopes {
        for path in &declaration.paths {
            match ModuleFile::loaded(&dir.join(path)) {
                Some(child) => children.push((child, Reach::PathModule)),
                None => escapes = true,
            }
        }
        if declaration.unconditional_path {
            continue;
        }
        let Ownership::Owned { relative } = ownership else {
            continue;
        };
        let base = match relative {
            Some(relative) => dir.join(relative),
            None => dir,
        };
        // The default locations of a module with conditional `#[path]`s are
        // reported like its `#[path]` alternatives.
        let reach = if declaration.paths.is_empty() {
            Reach::Module
        } else {
            Reach::PathModule
        };
        let name = &declaration.name;
        match normalize_lexical_path(&base.join(format!("{name}.rs"))) {
            Some(path) => children.push((
                ModuleFile {
                    path,
                    dir: base.clone(),
                    relative: Some(name.clone()),
                },
                reach,
            )),
            None => escapes = true,
        }
        match ModuleFile::loaded(&base.join(name).join("mod.rs")) {
            Some(child) => children.push((child, reach)),
            None => escapes = true,
        }
    }
    (children, escapes)
}

/// The directories and ownership inside `scope`, one per possible `#[path]`.
fn enter_scope(
    dir: PathBuf,
    ownership: Ownership,
    scope: &ModuleScope,
) -> Vec<(PathBuf, Ownership)> {
    match scope {
        ModuleScope::Block => vec![(dir, Ownership::UnownedViaBlock)],
        ModuleScope::Inline {
            name,
            paths,
            unconditional_path,
        } => {
            // An inline module's `#[path]` names its directory.
            let mut scopes = paths
                .iter()
                .map(|path| (dir.join(path), Ownership::Owned { relative: None }))
                .collect::<Vec<_>>();
            if !unconditional_path {
                let mut dir = dir;
                let ownership = match ownership {
                    Ownership::Owned { relative } => {
                        if let Some(relative) = relative {
                            dir.push(relative);
                        }
                        Ownership::Owned { relative: None }
                    }
                    Ownership::UnownedViaBlock => Ownership::UnownedViaBlock,
                };
                dir.push(name);
                scopes.push((dir, ownership));
            }
            scopes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FileNode, INDEX_VERSION, PackageNode, TargetNode};
    use crate::parser::parse_rust_file;

    fn module_file(path: &str, dir: &str, relative: Option<&str>) -> ModuleFile {
        ModuleFile {
            path: PathBuf::from(path),
            dir: PathBuf::from(dir),
            relative: relative.map(str::to_string),
        }
    }

    fn children(file: &ModuleFile, source: &str) -> Vec<String> {
        parse_compilation_facts(file.path.to_str().unwrap(), source)
            .unwrap()
            .module_declarations
            .iter()
            .flat_map(|declaration| child_modules(file, declaration).0)
            .map(|(child, _)| child.path.to_string_lossy().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn child_modules_follow_rustc_directory_ownership() {
        let root = module_file("src/lib.rs", "src", None);
        assert_eq!(children(&root, "mod a;"), ["src/a.rs", "src/a/mod.rs"]);

        // `src/foo.rs` keeps its children in `src/foo/`, but `#[path]` is
        // relative to the file's own directory.
        let foo = module_file("src/foo.rs", "src", Some("foo"));
        assert_eq!(
            children(&foo, "mod b;"),
            ["src/foo/b.rs", "src/foo/b/mod.rs"]
        );
        assert_eq!(children(&foo, "#[path = \"z.rs\"] mod z;"), ["src/z.rs"]);
        assert_eq!(
            children(&foo, "#[path = \"x\"] mod outer { mod child; }"),
            ["src/x/child.rs", "src/x/child/mod.rs"]
        );
        assert_eq!(
            children(&foo, "mod inner { mod c; }"),
            ["src/foo/inner/c.rs", "src/foo/inner/c/mod.rs"]
        );

        // A block drops the file's own directory component, and only allows
        // `#[path]` modules.
        assert_eq!(
            children(&foo, "fn f() { mod local { #[path = \"b.rs\"] mod b; } }"),
            ["src/local/b.rs"]
        );
        assert!(children(&foo, "fn f() { mod local { mod b; } }").is_empty());

        let facts =
            parse_compilation_facts("src/lib.rs", "#[path = \"../../outside.rs\"] mod outside;")
                .unwrap();
        let (children, escapes) = child_modules(&root, &facts.module_declarations[0]);
        assert!(children.is_empty());
        assert!(escapes);
    }

    fn package(id: &str, root_path: &str) -> PackageNode {
        PackageNode {
            id: id.to_string(),
            name: id.to_string(),
            workspace: "ws".to_string(),
            workspace_path: String::new(),
            manifest_path: format!("{root_path}/Cargo.toml"),
            root_path: root_path.to_string(),
        }
    }

    fn lib_target(package_id: &str, src_path: &str) -> TargetNode {
        TargetNode {
            id: format!("{package_id}:lib"),
            package_id: package_id.to_string(),
            name: package_id.to_string(),
            kind: vec!["lib".to_string()],
            test: true,
            src_path: src_path.to_string(),
        }
    }

    fn index(
        sources: &[(&str, &str)],
        packages: Vec<PackageNode>,
        targets: Vec<TargetNode>,
    ) -> IndexMetadata {
        let mut metadata = IndexMetadata {
            version: INDEX_VERSION,
            tool_version: "test".to_string(),
            repo_root_hint: String::new(),
            git_head: None,
            rust_file_list_hash: String::new(),
            tracked_file_list_hash: String::new(),
            cargo_metadata_hash: String::new(),
            generated_at_unix_ms: 0,
            files: Vec::new(),
            items: Vec::new(),
            packages,
            targets,
            package_dependencies: Vec::new(),
            module_declarations: Vec::new(),
            source_dependencies: Vec::new(),
            edges: Vec::new(),
            compilation: CompilationIndex::default(),
        };
        for (path, source) in sources {
            let file = FileNode {
                id: format!("file:{path}"),
                path: path.to_string(),
                hash: String::new(),
                byte_len: 0,
            };
            let parsed = parse_rust_file(path, &file, source).unwrap();
            metadata
                .module_declarations
                .extend(parsed.module_declarations.into_iter().map(|declaration| {
                    ModuleDeclarationNode {
                        file_id: file.id.clone(),
                        name: declaration.name,
                        scopes: declaration.scopes,
                        paths: declaration.paths,
                        unconditional_path: declaration.unconditional_path,
                    }
                }));
            metadata
                .source_dependencies
                .extend(parsed.source_dependencies);
            metadata.files.push(file);
        }
        metadata
    }

    fn uncertain_ids(compilation: &CompilationIndex) -> Vec<&str> {
        compilation
            .uncertain
            .iter()
            .map(|uncertain| uncertain.package_id.as_str())
            .collect()
    }

    fn package_ids<'a>(compilation: &'a CompilationIndex, path: &str) -> Vec<&'a str> {
        compilation
            .readers(path)
            .map(|readers| readers.package_ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    #[test]
    fn every_package_whose_module_tree_reaches_a_file_compiles_it() {
        let metadata = index(
            &[
                (
                    "helper/src/lib.rs",
                    "mod outer {\n    mod parent;\n}\ninclude!(\"gen/all.rs\");\n",
                ),
                ("helper/src/outer/parent.rs", "mod child;\n"),
                (
                    "helper/src/outer/parent/child.rs",
                    "const L: &str = include_str!(\"../../../Cargo.lock\");\n",
                ),
                ("helper/src/gen/all.rs", "mod bar;\n"),
                (
                    "helper/src/gen/bar.rs",
                    "const X: &[u8] = include_bytes!(env!(\"X\"));\n",
                ),
                (
                    "audit/src/extra.rs",
                    "const D: &str = include_str!(\"data.json\");\nconst S: &str = \
                     include_str!(\"plugin.rs\");\n",
                ),
                (
                    "audit/src/plugin.rs",
                    "const P: &str = include_str!(\"plugin.txt\");\n",
                ),
            ],
            vec![package("audit", "audit"), package("helper", "helper")],
            vec![
                lib_target("helper", "helper/src/lib.rs"),
                // `audit`'s library is rooted at `helper`'s source.
                lib_target("audit", "helper/src/lib.rs"),
            ],
        );

        let compilation = compilation_index(&metadata, Path::new("/nonexistent"));

        assert_eq!(
            package_ids(&compilation, "helper/Cargo.lock"),
            ["audit", "helper"]
        );
        // An included file's modules resolve against its own directory.
        assert_eq!(
            package_ids(&compilation, "helper/src/gen/bar.rs"),
            ["audit", "helper"]
        );
        // An unreached source still credits what it reaches to its own
        // directory's package.
        assert_eq!(package_ids(&compilation, "audit/src/data.json"), ["audit"]);
        assert!(
            compilation
                .readers("audit/src/data.json")
                .is_some_and(|readers| readers.target_ids.is_empty())
        );
        // A source embedded as data is still walked as a source for its own
        // package.
        assert_eq!(package_ids(&compilation, "audit/src/plugin.txt"), ["audit"]);
        assert_eq!(uncertain_ids(&compilation), ["audit", "helper"]);
    }

    #[test]
    fn includes_confined_to_their_package_are_not_uncertain() {
        let source = "macro_rules! idl {\n    ($path:literal) => { \
                      include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/\", $path)) };\n}\n";
        let metadata = index(
            &[
                ("decoders/src/lib.rs", source),
                ("outer/src/lib.rs", source),
                ("outer/inner/src/lib.rs", ""),
            ],
            vec![
                package("decoders", "decoders"),
                package("inner", "outer/inner"),
                package("outer", "outer"),
            ],
            vec![
                lib_target("decoders", "decoders/src/lib.rs"),
                lib_target("inner", "outer/inner/src/lib.rs"),
                lib_target("outer", "outer/src/lib.rs"),
            ],
        );

        let compilation = compilation_index(&metadata, Path::new("/nonexistent"));

        // A change beneath `outer` may belong to `inner`, so it would not select
        // `outer`.
        assert_eq!(uncertain_ids(&compilation), ["outer"]);
    }
}

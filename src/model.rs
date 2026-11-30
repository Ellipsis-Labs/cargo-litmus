use std::collections::BTreeMap;

use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};

pub const INDEX_VERSION: u32 = 12;

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct IndexMetadata {
    pub version: u32,
    pub tool_version: String,
    pub repo_root_hint: String,
    pub git_head: Option<String>,
    pub rust_file_list_hash: String,
    pub tracked_file_list_hash: String,
    pub cargo_metadata_hash: String,
    pub generated_at_unix_ms: u128,
    pub files: Vec<FileNode>,
    pub items: Vec<ItemNode>,
    pub packages: Vec<PackageNode>,
    pub targets: Vec<TargetNode>,
    pub package_dependencies: Vec<PackageDependency>,
    pub module_declarations: Vec<ModuleDeclarationNode>,
    pub source_dependencies: Vec<SourceDependencyNode>,
    pub edges: Vec<Edge>,
    /// Which packages compile each file, derived from the facts above.
    pub compilation: CompilationIndex,
}

impl IndexMetadata {
    pub fn sorted(mut self) -> Self {
        self.files.sort_by(|a, b| a.id.cmp(&b.id));
        self.items.sort_by(|a, b| a.id.cmp(&b.id));
        self.packages.sort_by(|a, b| a.id.cmp(&b.id));
        self.targets.sort_by(|a, b| a.id.cmp(&b.id));
        self.package_dependencies.sort_by(|a, b| {
            a.package_id
                .cmp(&b.package_id)
                .then_with(|| a.depends_on_package_id.cmp(&b.depends_on_package_id))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.target.cmp(&b.target))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.depends_on_path.cmp(&b.depends_on_path))
        });
        self.module_declarations.sort_by(|a, b| {
            a.file_id
                .cmp(&b.file_id)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.scopes.cmp(&b.scopes))
                .then_with(|| a.paths.cmp(&b.paths))
        });
        self.source_dependencies.sort_by(|a, b| {
            a.source_path
                .cmp(&b.source_path)
                .then_with(|| a.target_path.cmp(&b.target_path))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.origin.cmp(&b.origin))
        });
        self.edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.kind.cmp(&b.kind))
        });
        self
    }

    pub fn item_by_id(&self) -> BTreeMap<String, &ItemNode> {
        self.items
            .iter()
            .map(|item| (item.id.clone(), item))
            .collect()
    }
}

/// The files each package compiles, found by walking forward from every Cargo
/// target root the way rustc resolves modules and includes.
#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Debug,
    Default,
    Deserialize,
    PartialEq,
    Serialize,
)]
pub struct CompilationIndex {
    /// Sorted by path.
    pub readers: Vec<FileReaders>,
    /// Packages that compile inputs litmus cannot identify, sorted by id.
    pub uncertain: Vec<UncertainPackage>,
}

impl CompilationIndex {
    pub fn readers(&self, path: &str) -> Option<&FileReaders> {
        self.readers
            .binary_search_by(|readers| readers.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.readers[index])
    }
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct UncertainPackage {
    pub package_id: String,
    /// The includes or sources that make the package's inputs unknown.
    pub reasons: Vec<String>,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct FileReaders {
    pub path: String,
    /// Packages that compile the file, through a target or as the directory
    /// owner of a source that reaches it.
    pub package_ids: Vec<String>,
    /// Targets whose module tree reaches the file.
    pub target_ids: Vec<String>,
    pub reaches: Vec<Reach>,
}

/// How a file is reached from the source that compiles it.
#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// A Cargo target's root source.
    TargetRoot,
    /// A source walked from because its directory belongs to a package.
    DirectoryOwner,
    /// An out-of-line `mod name;` at its default location.
    Module,
    /// A module loaded through `#[path]`.
    PathModule,
    /// A source spliced in by `include!`.
    Include,
    /// A file embedded by `include_str!` or `include_bytes!`.
    IncludedData,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct SourceDependencyNode {
    pub source_path: String,
    /// The included path: repository-relative for `File`, relative to the
    /// compiling package's root for `ManifestDir`, the containing directory for
    /// `BeneathFile` and `BeneathManifestDir`, and a description of why it
    /// cannot be resolved for `Opaque`.
    pub target_path: String,
    pub kind: SourceDependencyKind,
    pub origin: IncludeOrigin,
}

/// How an include macro names its file.
#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IncludeOrigin {
    /// A string literal, relative to the including file's directory.
    File,
    /// `concat!(env!("CARGO_MANIFEST_DIR"), "/...")`.
    ManifestDir,
    /// An argument litmus cannot resolve, so the included file is unknown.
    Opaque,
    /// A path litmus cannot see in full, such as one built from a macro
    /// argument, that lies beneath the directory in `target_path`, relative to
    /// the repository.
    BeneathFile,
    /// As `BeneathFile`, with the directory relative to the compiling
    /// package's root.
    BeneathManifestDir,
}

#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceDependencyKind {
    Include,
    IncludeStr,
    IncludeBytes,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct ModuleDeclarationNode {
    pub file_id: String,
    /// The declared module's name, without any `r#` prefix.
    pub name: String,
    /// The inline modules and blocks enclosing the declaration, outermost
    /// first. They decide which directory the module file is looked up in.
    pub scopes: Vec<ModuleScope>,
    /// Every literal `#[path]` value, including `cfg_attr` alternatives,
    /// unresolved.
    pub paths: Vec<String>,
    /// Whether a plain `#[path]` applies, which rules out the default
    /// `name.rs` and `name/mod.rs` locations.
    pub unconditional_path: bool,
}

#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModuleScope {
    /// An inline `mod name { ... }`, with its own `#[path]` values.
    Inline {
        name: String,
        paths: Vec<String>,
        unconditional_path: bool,
    },
    /// A block, such as a function body.
    Block,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct FileNode {
    pub id: String,
    pub path: String,
    pub hash: String,
    pub byte_len: u64,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct ItemNode {
    pub id: String,
    pub file_id: String,
    pub kind: ItemKind,
    pub name: String,
    pub visibility: String,
    pub span: SpanRange,
    pub parent_item_id: Option<String>,
    pub is_test: bool,
}

impl ItemNode {
    pub fn contains_line_range(&self, start_line: usize, end_line: usize) -> bool {
        self.span.start_line <= end_line && self.span.end_line >= start_line
    }
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct PackageNode {
    pub id: String,
    pub name: String,
    pub workspace: String,
    pub workspace_path: String,
    pub manifest_path: String,
    pub root_path: String,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct TargetNode {
    pub id: String,
    pub package_id: String,
    pub name: String,
    pub kind: Vec<String>,
    pub test: bool,
    pub src_path: String,
}

impl TargetNode {
    pub fn is_bin(&self) -> bool {
        self.kind.iter().any(|kind| kind == "bin")
    }

    pub fn is_test(&self) -> bool {
        self.kind.iter().any(|kind| kind == "test")
    }
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct PackageDependency {
    pub package_id: String,
    pub depends_on_package_id: String,
    pub name: String,
    pub depends_on_path: String,
    pub kind: String,
    pub target: Option<String>,
}

#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
pub enum ItemKind {
    Const,
    Enum,
    Fn,
    ForeignMod,
    Impl,
    Macro,
    Mod,
    Static,
    Struct,
    Trait,
    TraitAlias,
    Type,
    Union,
    Use,
    Verbatim,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct SpanRange {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

#[derive(
    Archive, RkyvDeserialize, RkyvSerialize, Clone, Debug, Deserialize, PartialEq, Serialize,
)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
}

#[derive(
    Archive,
    RkyvDeserialize,
    RkyvSerialize,
    Clone,
    Debug,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
pub enum EdgeKind {
    Contains,
}

use std::path::{Component, Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::model::{
    Edge, EdgeKind, FileNode, IncludeOrigin, ItemKind, ItemNode, ModuleScope, SourceDependencyKind,
    SourceDependencyNode, SpanRange,
};

#[derive(Clone, Debug)]
pub struct ParsedFile {
    pub items: Vec<ItemNode>,
    pub edges: Vec<Edge>,
    pub module_declarations: Vec<ModuleDeclaration>,
    pub source_dependencies: Vec<SourceDependencyNode>,
}

/// An out-of-line `mod name;` as written; where its file lives depends on how
/// the declaring file was reached, which only the compilation map knows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleDeclaration {
    pub name: String,
    pub scopes: Vec<ModuleScope>,
    pub paths: Vec<String>,
    pub unconditional_path: bool,
}

/// What module resolution needs from one file.
#[derive(Clone, Debug, Default)]
pub struct CompilationFacts {
    pub module_declarations: Vec<ModuleDeclaration>,
    pub source_dependencies: Vec<SourceDependencyNode>,
}

/// Parse only the module declarations and includes of a file.
pub fn parse_compilation_facts(
    repo_relative_path: &str,
    source: &str,
) -> syn::Result<CompilationFacts> {
    Ok(compilation_facts(
        repo_relative_path,
        &syn::parse_file(source)?,
    ))
}

fn compilation_facts(repo_relative_path: &str, syntax: &syn::File) -> CompilationFacts {
    let mut collector = FactsCollector {
        source_path: repo_relative_path,
        file_parent: Path::new(repo_relative_path)
            .parent()
            .unwrap_or_else(|| Path::new("")),
        scopes: Vec::new(),
        facts: CompilationFacts::default(),
    };
    collector.visit_file(syntax);
    collector.facts
}

pub fn parse_rust_file(
    repo_relative_path: &str,
    file_node: &FileNode,
    source: &str,
) -> syn::Result<ParsedFile> {
    let syntax = syn::parse_file(source)?;
    let mut collector = Collector {
        repo_relative_path,
        file_node,
        parent_item_id: None,
        parent_path: Vec::new(),
        cfg_test_depth: 0,
        items: Vec::new(),
        edges: Vec::new(),
    };

    for item in &syntax.items {
        collector.collect_item(item);
    }
    let facts = compilation_facts(repo_relative_path, &syntax);

    Ok(ParsedFile {
        items: collector.items,
        edges: collector.edges,
        module_declarations: facts.module_declarations,
        source_dependencies: facts.source_dependencies,
    })
}

struct Collector<'a> {
    repo_relative_path: &'a str,
    file_node: &'a FileNode,
    parent_item_id: Option<String>,
    parent_path: Vec<String>,
    cfg_test_depth: usize,
    items: Vec<ItemNode>,
    edges: Vec<Edge>,
}

impl Collector<'_> {
    fn collect_item(&mut self, item: &syn::Item) {
        let Some((kind, local_name, visibility)) = item_descriptor(item) else {
            return;
        };

        let attrs = item_attrs(item);
        let in_cfg_test = has_cfg_test(attrs);
        let item_id = self.with_cfg_test(in_cfg_test, |collector| {
            collector.push_item(kind, local_name.clone(), visibility, item.span(), attrs)
        });

        if let syn::Item::Mod(syn::ItemMod {
            content: Some((_, items)),
            ..
        }) = item
        {
            self.with_cfg_test(in_cfg_test, |collector| {
                collector.with_parent(item_id, local_name, |collector| {
                    for child in items {
                        collector.collect_item(child);
                    }
                });
            });
        } else if let syn::Item::Impl(item_impl) = item {
            self.with_cfg_test(in_cfg_test, |collector| {
                collector.with_parent(item_id, local_name, |collector| {
                    for child in &item_impl.items {
                        collector.collect_impl_item(child);
                    }
                });
            });
        } else if let syn::Item::Trait(item_trait) = item {
            self.with_cfg_test(in_cfg_test, |collector| {
                collector.with_parent(item_id, local_name, |collector| {
                    for child in &item_trait.items {
                        collector.collect_trait_item(child);
                    }
                });
            });
        }
    }

    fn collect_impl_item(&mut self, item: &syn::ImplItem) {
        let (kind, local_name) = match item {
            syn::ImplItem::Const(item) => (ItemKind::Const, item.ident.to_string()),
            syn::ImplItem::Fn(item) => (ItemKind::Fn, item.sig.ident.to_string()),
            syn::ImplItem::Macro(item) => (
                ItemKind::Macro,
                item.mac
                    .path
                    .segments
                    .last()
                    .map_or_else(|| "macro".to_string(), |segment| segment.ident.to_string()),
            ),
            syn::ImplItem::Type(item) => (ItemKind::Type, item.ident.to_string()),
            syn::ImplItem::Verbatim(_) => (ItemKind::Verbatim, "verbatim".to_string()),
            _ => return,
        };

        self.push_item(
            kind,
            local_name,
            "inherited".to_string(),
            item.span(),
            impl_item_attrs(item),
        );
    }

    fn collect_trait_item(&mut self, item: &syn::TraitItem) {
        let (kind, local_name) = match item {
            syn::TraitItem::Const(item) => (ItemKind::Const, item.ident.to_string()),
            syn::TraitItem::Fn(item) => (ItemKind::Fn, item.sig.ident.to_string()),
            syn::TraitItem::Macro(item) => (
                ItemKind::Macro,
                item.mac
                    .path
                    .segments
                    .last()
                    .map_or_else(|| "macro".to_string(), |segment| segment.ident.to_string()),
            ),
            syn::TraitItem::Type(item) => (ItemKind::Type, item.ident.to_string()),
            syn::TraitItem::Verbatim(_) => (ItemKind::Verbatim, "verbatim".to_string()),
            _ => return,
        };

        self.push_item(
            kind,
            local_name,
            "inherited".to_string(),
            item.span(),
            trait_item_attrs(item),
        );
    }

    fn push_item(
        &mut self,
        kind: ItemKind,
        local_name: String,
        visibility: String,
        span: proc_macro2::Span,
        attrs: &[syn::Attribute],
    ) -> String {
        let span = span_range(span);
        let mut item_path = self.parent_path.clone();
        item_path.push(local_name);
        let qualified_name = item_path.join("::");
        let id = item_id(self.repo_relative_path, &kind, &qualified_name, &span);

        let item = ItemNode {
            id: id.clone(),
            file_id: self.file_node.id.clone(),
            kind,
            name: qualified_name,
            visibility,
            span,
            parent_item_id: self.parent_item_id.clone(),
            is_test: self.cfg_test_depth > 0 || has_test_attr(attrs),
        };

        let from = self
            .parent_item_id
            .clone()
            .unwrap_or_else(|| self.file_node.id.clone());
        self.edges.push(Edge {
            from,
            to: id.clone(),
            kind: EdgeKind::Contains,
        });
        self.items.push(item);
        id
    }

    fn with_cfg_test<T>(&mut self, enabled: bool, f: impl FnOnce(&mut Self) -> T) -> T {
        if enabled {
            self.cfg_test_depth += 1;
        }
        let result = f(self);
        if enabled {
            self.cfg_test_depth -= 1;
        }
        result
    }

    fn with_parent(
        &mut self,
        parent_item_id: String,
        path_segment: String,
        f: impl FnOnce(&mut Self),
    ) {
        let previous_parent = self.parent_item_id.replace(parent_item_id);
        self.parent_path.push(path_segment);
        f(self);
        self.parent_path.pop();
        self.parent_item_id = previous_parent;
    }
}

/// Collects the facts module resolution needs: out-of-line `mod`
/// declarations with their enclosing scopes, and include macros wherever they
/// appear, including inside other macros' arguments and attributes.
struct FactsCollector<'a> {
    source_path: &'a str,
    file_parent: &'a Path,
    scopes: Vec<ModuleScope>,
    facts: CompilationFacts,
}

impl<'ast> Visit<'ast> for FactsCollector<'_> {
    fn visit_item_mod(&mut self, item_mod: &'ast syn::ItemMod) {
        for attr in &item_mod.attrs {
            self.visit_attribute(attr);
        }
        let (paths, unconditional_path, opaque_path) = module_path_attributes(&item_mod.attrs);
        if opaque_path {
            self.push_opaque(
                SourceDependencyKind::Include,
                "a #[path] that is not a literal",
            );
        }
        let name = item_mod.ident.unraw().to_string();
        match &item_mod.content {
            Some((_, items)) => {
                self.scopes.push(ModuleScope::Inline {
                    name,
                    paths,
                    unconditional_path,
                });
                for item in items {
                    self.visit_item(item);
                }
                self.scopes.pop();
            }
            None => self.facts.module_declarations.push(ModuleDeclaration {
                name,
                scopes: self.scopes.clone(),
                paths,
                unconditional_path,
            }),
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.scopes.push(ModuleScope::Block);
        syn::visit::visit_block(self, block);
        self.scopes.pop();
    }

    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        // `cfg_attr(..., doc = include_str!(...))` keeps its arguments as tokens.
        if let syn::Meta::List(list) = &attr.meta {
            self.scan_tokens(list.tokens.clone(), MacroContext::Code);
        }
        syn::visit::visit_attribute(self, attr);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        let context = if !item.mac.path.is_ident("macro_rules") {
            MacroContext::Code
        } else if item
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("macro_export"))
        {
            MacroContext::ExportedMacroRules
        } else {
            MacroContext::MacroRules
        };
        self.visit_macro_in(&item.mac, context);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let context = if mac.path.is_ident("macro_rules") {
            MacroContext::MacroRules
        } else {
            MacroContext::Code
        };
        self.visit_macro_in(mac, context);
    }
}

/// Where tokens being scanned sit: ordinary code, or the body of a
/// `macro_rules!`, whose includes resolve wherever the macro is invoked.
#[derive(Clone, Copy, PartialEq)]
enum MacroContext {
    Code,
    /// A macro usable only inside its own package.
    MacroRules,
    /// A `#[macro_export]` macro, which other packages may invoke.
    ExportedMacroRules,
}

impl FactsCollector<'_> {
    fn visit_macro_in(&mut self, mac: &syn::Macro, context: MacroContext) {
        let name = mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string());
        match name.as_deref().and_then(include_kind) {
            Some(kind) => self.push_include(kind, mac.tokens.clone(), MacroContext::Code),
            None => self.scan_tokens(mac.tokens.clone(), context),
        }
    }

    fn push_include(
        &mut self,
        kind: SourceDependencyKind,
        arguments: TokenStream,
        context: MacroContext,
    ) {
        let argument = match (context, include_argument(arguments)) {
            (MacroContext::Code, argument) => argument,
            (_, IncludeArgument::OutDir) => return,
            (MacroContext::ExportedMacroRules, _) => IncludeArgument::Opaque,
            // A file-relative path resolves against the file that invokes
            // the macro, which lies somewhere in this package.
            (MacroContext::MacroRules, IncludeArgument::Literal(path))
            | (
                MacroContext::MacroRules,
                IncludeArgument::Beneath {
                    manifest_dir: false,
                    directory: path,
                },
            ) => within_package(&path),
            (MacroContext::MacroRules, argument) => argument,
        };
        let (origin, target_path) = match argument {
            IncludeArgument::Literal(path) => {
                match normalize_lexical_path(&self.file_parent.join(&path))
                    .and_then(|target| path_to_repo_string(&target))
                {
                    Some(target) => (IncludeOrigin::File, target),
                    None => (
                        IncludeOrigin::Opaque,
                        format!("{path:?} lies outside the repository"),
                    ),
                }
            }
            IncludeArgument::ManifestDir(suffix) => (IncludeOrigin::ManifestDir, suffix),
            IncludeArgument::Beneath {
                manifest_dir: true,
                directory,
            } => (IncludeOrigin::BeneathManifestDir, directory),
            IncludeArgument::Beneath {
                manifest_dir: false,
                directory,
            } => match normalize_lexical_path(&self.file_parent.join(&directory))
                .and_then(|target| path_to_repo_string(&target))
            {
                Some(target) => (IncludeOrigin::BeneathFile, target),
                None => (
                    IncludeOrigin::Opaque,
                    format!("{directory:?} lies outside the repository"),
                ),
            },
            IncludeArgument::OutDir => return,
            IncludeArgument::Opaque => (
                IncludeOrigin::Opaque,
                "an argument that is not a literal path".to_string(),
            ),
        };
        self.facts.source_dependencies.push(SourceDependencyNode {
            source_path: self.source_path.to_string(),
            target_path,
            kind,
            origin,
        });
    }

    fn push_opaque(&mut self, kind: SourceDependencyKind, reason: &str) {
        self.facts.source_dependencies.push(SourceDependencyNode {
            source_path: self.source_path.to_string(),
            target_path: reason.to_string(),
            kind,
            origin: IncludeOrigin::Opaque,
        });
    }

    /// Find includes and `mod name;` declarations in a macro's tokens, which
    /// syn leaves unparsed. A module file declared inside `macro_rules!`
    /// depends on where the macro is invoked, so it is opaque.
    fn scan_tokens(&mut self, tokens: TokenStream, context: MacroContext) {
        let tokens = tokens.into_iter().collect::<Vec<_>>();
        let mut context = context;
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => self.scan_tokens(group.stream(), context),
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    let bang = matches!(
                        tokens.get(index + 1),
                        Some(TokenTree::Punct(punct)) if punct.as_char() == '!'
                    );
                    if name == "macro_rules" && bang && context == MacroContext::Code {
                        context = MacroContext::MacroRules;
                    } else if let Some(kind) = include_kind(&name)
                        && bang
                        && let Some(TokenTree::Group(arguments)) = tokens.get(index + 2)
                    {
                        self.push_include(kind, arguments.stream(), context);
                    } else if name == "mod"
                        && context != MacroContext::Code
                        && declares_module_file(&tokens[index + 1..])
                    {
                        self.push_opaque(
                            SourceDependencyKind::Include,
                            "a module file declared inside macro_rules!",
                        );
                    } else if name == "mod"
                        && declares_module_file(&tokens[index + 1..])
                        && let Some(TokenTree::Ident(module)) = tokens.get(index + 1)
                    {
                        let (paths, unconditional_path, opaque_path) =
                            token_path_attributes(&tokens[..index]);
                        if opaque_path {
                            self.push_opaque(
                                SourceDependencyKind::Include,
                                "a #[path] that is not a literal",
                            );
                        }
                        self.facts.module_declarations.push(ModuleDeclaration {
                            name: module.unraw().to_string(),
                            scopes: self.scopes.clone(),
                            paths,
                            unconditional_path,
                        });
                    }
                }
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
    }
}

/// Whether the tokens after `mod` declare an out-of-line module, `name;`,
/// possibly named by a `macro_rules!` metavariable.
fn declares_module_file(after_mod: &[TokenTree]) -> bool {
    let after_mod = match after_mod {
        [TokenTree::Punct(dollar), rest @ ..] if dollar.as_char() == '$' => rest,
        rest => rest,
    };
    matches!(
        after_mod,
        [TokenTree::Ident(_), TokenTree::Punct(semicolon), ..] if semicolon.as_char() == ';'
    )
}

fn include_kind(name: &str) -> Option<SourceDependencyKind> {
    match name {
        "include" => Some(SourceDependencyKind::Include),
        "include_str" => Some(SourceDependencyKind::IncludeStr),
        "include_bytes" => Some(SourceDependencyKind::IncludeBytes),
        _ => None,
    }
}

/// What an include macro's argument says about the included path.
enum IncludeArgument {
    /// A literal path, relative to the including file.
    Literal(String),
    /// A path relative to the compiling package's root.
    ManifestDir(String),
    /// A path litmus cannot see in full, beneath `directory`: relative to the
    /// package root when `manifest_dir` is set, otherwise to the including
    /// file.
    Beneath {
        manifest_dir: bool,
        directory: String,
    },
    /// Build output under `OUT_DIR`.
    OutDir,
    Opaque,
}

/// Classify an include macro's argument from its tokens, so that macro
/// metavariables such as `$path` are understood: a string literal, or a
/// `concat!` of an optional `env!("CARGO_MANIFEST_DIR")` or `env!("OUT_DIR")`
/// followed by string literals and parts litmus cannot see. The literal
/// prefix before the first unseen part bounds where the file can be.
fn include_argument(arguments: TokenStream) -> IncludeArgument {
    let arguments = split_arguments(arguments);
    let [argument] = arguments.as_slice() else {
        return IncludeArgument::Opaque;
    };
    if let Some(path) = string_literal(argument) {
        return IncludeArgument::Literal(path);
    }
    let [
        TokenTree::Ident(concat),
        TokenTree::Punct(bang),
        TokenTree::Group(parts),
    ] = argument.as_slice()
    else {
        return IncludeArgument::Opaque;
    };
    if concat != "concat" || bang.as_char() != '!' {
        return IncludeArgument::Opaque;
    }
    let mut parts = split_arguments(parts.stream()).into_iter().peekable();
    let variable = parts.peek().and_then(|part| env_variable(part));
    if variable.is_some() {
        parts.next();
    }
    let mut prefix = String::new();
    let mut complete = true;
    for part in parts {
        match string_literal(&part) {
            Some(text) if complete => prefix.push_str(&text),
            Some(_) => {}
            None => complete = false,
        }
    }
    match (variable.as_deref(), complete) {
        (None, true) => IncludeArgument::Literal(prefix),
        (None, false) => beneath(false, &prefix),
        (Some("OUT_DIR"), _) if !prefix.split('/').any(|part| part == "..") => {
            IncludeArgument::OutDir
        }
        (Some("CARGO_MANIFEST_DIR"), _) if prefix.is_empty() && !complete => beneath(true, ""),
        (Some("CARGO_MANIFEST_DIR"), complete) => match prefix.strip_prefix('/') {
            Some(suffix) if complete => IncludeArgument::ManifestDir(suffix.to_string()),
            Some(suffix) => beneath(true, suffix),
            None => IncludeArgument::Opaque,
        },
        _ => IncludeArgument::Opaque,
    }
}

/// The directory a path that starts with `prefix` lies beneath. An unseen
/// part continues the prefix, so only its complete directories are known.
fn beneath(manifest_dir: bool, prefix: &str) -> IncludeArgument {
    let directory = prefix
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    if directory.starts_with('/') || directory.split('/').any(|part| part == "..") {
        return IncludeArgument::Opaque;
    }
    IncludeArgument::Beneath {
        manifest_dir,
        directory: directory.to_string(),
    }
}

/// A path that stays inside the package root, wherever in the package the
/// including file is.
fn within_package(path: &str) -> IncludeArgument {
    if path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return IncludeArgument::Opaque;
    }
    IncludeArgument::Beneath {
        manifest_dir: true,
        directory: String::new(),
    }
}

/// Split a macro's arguments on top-level commas, dropping a trailing one.
fn split_arguments(tokens: TokenStream) -> Vec<Vec<TokenTree>> {
    let mut arguments = vec![Vec::new()];
    for token in tokens {
        match &token {
            TokenTree::Punct(punct) if punct.as_char() == ',' => arguments.push(Vec::new()),
            _ => {
                if let Some(argument) = arguments.last_mut() {
                    argument.push(token);
                }
            }
        }
    }
    if arguments.last().is_some_and(Vec::is_empty) {
        arguments.pop();
    }
    arguments
}

fn string_literal(tokens: &[TokenTree]) -> Option<String> {
    let [TokenTree::Literal(literal)] = tokens else {
        return None;
    };
    syn::parse2::<syn::LitStr>(TokenTree::Literal(literal.clone()).into())
        .ok()
        .map(|literal| literal.value())
}

/// The variable `env!("NAME")` reads.
fn env_variable(tokens: &[TokenTree]) -> Option<String> {
    let [
        TokenTree::Ident(env),
        TokenTree::Punct(bang),
        TokenTree::Group(arguments),
    ] = tokens
    else {
        return None;
    };
    if env != "env" || bang.as_char() != '!' {
        return None;
    }
    let arguments = split_arguments(arguments.stream());
    let [name] = arguments.as_slice() else {
        return None;
    };
    string_literal(name)
}

/// A module's literal `#[path]` values, conditional ones included, whether a
/// plain `#[path]` applies, and whether a plain `#[path]` is not a literal.
fn module_path_attributes(attrs: &[syn::Attribute]) -> (Vec<String>, bool, bool) {
    let mut paths = Vec::new();
    let mut unconditional = false;
    let mut opaque = false;
    for attr in attrs {
        let before = paths.len();
        collect_path_attributes(&attr.meta, &mut paths);
        if attr.path().is_ident("path") {
            if paths.len() > before {
                unconditional = true;
            } else {
                opaque = true;
            }
        }
    }
    (paths, unconditional, opaque)
}

/// The `#[path]` attributes written as tokens just before a `mod` keyword,
/// skipping a `pub` or `pub(...)` visibility, as [`module_path_attributes`]
/// reports them.
fn token_path_attributes(before: &[TokenTree]) -> (Vec<String>, bool, bool) {
    let mut end = before.len();
    if end >= 2
        && matches!(&before[end - 1], TokenTree::Group(group) if group.delimiter() == Delimiter::Parenthesis)
        && matches!(&before[end - 2], TokenTree::Ident(ident) if ident == "pub")
    {
        end -= 2;
    } else if matches!(before.last(), Some(TokenTree::Ident(ident)) if ident == "pub") {
        end -= 1;
    }
    let mut paths = Vec::new();
    let mut unconditional = false;
    let mut opaque = false;
    while end >= 2 {
        let (TokenTree::Punct(hash), TokenTree::Group(group)) =
            (&before[end - 2], &before[end - 1])
        else {
            break;
        };
        if hash.as_char() != '#' || group.delimiter() != Delimiter::Bracket {
            break;
        }
        if let Ok(meta) = syn::parse2::<syn::Meta>(group.stream()) {
            let before_paths = paths.len();
            collect_path_attributes(&meta, &mut paths);
            if meta.path().is_ident("path") {
                if paths.len() > before_paths {
                    unconditional = true;
                } else {
                    opaque = true;
                }
            }
        }
        end -= 2;
    }
    (paths, unconditional, opaque)
}

fn collect_path_attributes(meta: &syn::Meta, paths: &mut Vec<String>) {
    if meta.path().is_ident("path") {
        if let syn::Meta::NameValue(value) = meta
            && let syn::Expr::Lit(expression) = &value.value
            && let syn::Lit::Str(path) = &expression.lit
        {
            paths.push(path.value());
        }
    } else if meta.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Ok(arguments) = list.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        )
    {
        // The first argument is a predicate, not an attribute. Nested
        // cfg_attr attributes can each contribute another possible path.
        for attribute in arguments.iter().skip(1) {
            collect_path_attributes(attribute, paths);
        }
    }
}

pub(crate) fn normalize_lexical_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(component) => normalized.push(component),
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(normalized)
}

fn item_descriptor(item: &syn::Item) -> Option<(ItemKind, String, String)> {
    Some(match item {
        syn::Item::Const(item) => (
            ItemKind::Const,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Enum(item) => (
            ItemKind::Enum,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Fn(item) => (
            ItemKind::Fn,
            item.sig.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::ForeignMod(_) => (
            ItemKind::ForeignMod,
            "foreign_mod".to_string(),
            "inherited".to_string(),
        ),
        syn::Item::Impl(item) => (
            ItemKind::Impl,
            format!("impl@{}", line_col_key(item.impl_token.span)),
            "inherited".to_string(),
        ),
        syn::Item::Macro(item) => (
            ItemKind::Macro,
            item.mac
                .path
                .segments
                .last()
                .map_or_else(|| "macro".to_string(), |segment| segment.ident.to_string()),
            "inherited".to_string(),
        ),
        syn::Item::Mod(item) => (ItemKind::Mod, item.ident.to_string(), visibility(&item.vis)),
        syn::Item::Static(item) => (
            ItemKind::Static,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Struct(item) => (
            ItemKind::Struct,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Trait(item) => (
            ItemKind::Trait,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::TraitAlias(item) => (
            ItemKind::TraitAlias,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Type(item) => (
            ItemKind::Type,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Union(item) => (
            ItemKind::Union,
            item.ident.to_string(),
            visibility(&item.vis),
        ),
        syn::Item::Use(item) => (
            ItemKind::Use,
            format!("use@{}", line_col_key(item.use_token.span)),
            visibility(&item.vis),
        ),
        syn::Item::Verbatim(_) => (
            ItemKind::Verbatim,
            "verbatim".to_string(),
            "inherited".to_string(),
        ),
        _ => return None,
    })
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        syn::Item::Verbatim(_) => &[],
        _ => &[],
    }
}

fn impl_item_attrs(item: &syn::ImplItem) -> &[syn::Attribute] {
    match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Verbatim(_) => &[],
        _ => &[],
    }
}

fn trait_item_attrs(item: &syn::TraitItem) -> &[syn::Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Verbatim(_) => &[],
        _ => &[],
    }
}

fn has_test_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        path.is_ident("test")
            || path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "test")
    })
}

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match &attr.meta {
            syn::Meta::List(list) => list.tokens.to_string().contains("test"),
            _ => false,
        }
    })
}

fn visibility(vis: &syn::Visibility) -> String {
    match vis {
        syn::Visibility::Public(_) => "pub".to_string(),
        syn::Visibility::Restricted(restricted) => {
            if restricted.in_token.is_some() {
                "pub(in ...)".to_string()
            } else {
                "pub(...)".to_string()
            }
        }
        syn::Visibility::Inherited => "private".to_string(),
    }
}

fn span_range(span: proc_macro2::Span) -> SpanRange {
    let start = span.start();
    let end = span.end();
    SpanRange {
        start_line: start.line,
        start_column: start.column,
        end_line: end.line,
        end_column: end.column,
    }
}

fn line_col_key(span: proc_macro2::Span) -> String {
    let start = span.start();
    format!("{}:{}", start.line, start.column)
}

fn item_id(path: &str, kind: &ItemKind, name: &str, span: &SpanRange) -> String {
    blake3::hash(
        format!(
            "item\0{path}\0{kind:?}\0{name}\0{}:{}-{}:{}",
            span.start_line, span.start_column, span.end_line, span.end_column
        )
        .as_bytes(),
    )
    .to_hex()
    .to_string()
}

fn path_to_repo_string(path: &Path) -> Option<String> {
    path.to_str().map(|path| path.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FileNode;

    fn file_node() -> FileNode {
        FileNode {
            id: "file".to_string(),
            path: "src/lib.rs".to_string(),
            hash: "hash".to_string(),
            byte_len: 0,
        }
    }

    #[test]
    fn parses_common_item_kinds_and_spans() {
        let source = r#"
mod nested {
    pub struct Thing;
    enum Choice { A }
    trait DoIt { fn go(&self); }
    impl Thing { pub fn run(&self) {} }
    #[test]
    fn checks_it() {}
}
const ANSWER: u8 = 42;
macro_rules! m { () => {} }
"#;

        let parsed = parse_rust_file("src/lib.rs", &file_node(), source).unwrap();
        let names: Vec<_> = parsed.items.iter().map(|item| item.name.as_str()).collect();

        assert!(names.contains(&"nested"));
        assert!(names.contains(&"nested::Thing"));
        assert!(names.contains(&"nested::Choice"));
        assert!(names.contains(&"nested::DoIt"));
        assert!(names.iter().any(|name| name.starts_with("nested::impl@")));
        assert!(names.contains(&"nested::checks_it"));
        assert!(names.contains(&"ANSWER"));
        assert!(
            parsed
                .items
                .iter()
                .any(|item| item.name == "nested::checks_it"
                    && item.kind == ItemKind::Fn
                    && item.is_test)
        );
        assert!(
            parsed
                .items
                .iter()
                .any(|item| item.contains_line_range(3, 3))
        );
    }

    #[test]
    fn marks_cfg_test_module_items_as_tests() {
        let source = r#"
#[cfg(test)]
mod tests {
    async fn helper() {}

    #[tokio::test]
    async fn async_case() {}
}
"#;

        let parsed = parse_rust_file("src/lib.rs", &file_node(), source).unwrap();

        assert!(
            parsed
                .items
                .iter()
                .any(|item| item.name == "tests::helper" && item.is_test)
        );
        assert!(
            parsed
                .items
                .iter()
                .any(|item| item.name == "tests::async_case" && item.is_test)
        );
    }

    #[test]
    fn ids_are_deterministic() {
        let source = "pub fn stable() {}\n";
        let first = parse_rust_file("src/lib.rs", &file_node(), source).unwrap();
        let second = parse_rust_file("src/lib.rs", &file_node(), source).unwrap();

        assert_eq!(first.items[0].id, second.items[0].id);
    }

    fn declaration(
        name: &str,
        scopes: Vec<ModuleScope>,
        paths: &[&str],
        unconditional_path: bool,
    ) -> ModuleDeclaration {
        ModuleDeclaration {
            name: name.to_string(),
            scopes,
            paths: paths.iter().map(ToString::to_string).collect(),
            unconditional_path,
        }
    }

    fn inline(name: &str, paths: &[&str], unconditional_path: bool) -> ModuleScope {
        ModuleScope::Inline {
            name: name.to_string(),
            paths: paths.iter().map(ToString::to_string).collect(),
            unconditional_path,
        }
    }

    #[test]
    fn records_mod_declarations_with_their_scopes() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
mod r#type;
#[path = "x"]
mod outer {
    mod child;
}
fn f() {
    mod local {
        #[path = "b.rs"]
        mod b;
    }
}
"#,
        )
        .unwrap();

        assert_eq!(
            parsed.module_declarations,
            vec![
                declaration("type", Vec::new(), &[], false),
                declaration("child", vec![inline("outer", &["x"], true)], &[], false),
                declaration(
                    "b",
                    vec![ModuleScope::Block, inline("local", &[], false)],
                    &["b.rs"],
                    true
                ),
            ]
        );
    }

    #[test]
    fn records_conditional_path_alternatives() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
#[cfg_attr(unix, path = "platform/unix.rs")]
#[cfg_attr(not(unix), cfg_attr(feature = "portable", path = "platform/portable.rs"))]
mod platform;
"#,
        )
        .unwrap();

        assert_eq!(
            parsed.module_declarations,
            vec![declaration(
                "platform",
                Vec::new(),
                &["platform/unix.rs", "platform/portable.rs"],
                false
            )]
        );
        assert!(parsed.source_dependencies.is_empty());
    }

    #[test]
    fn records_mod_declarations_inside_macros() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
cfg_if::cfg_if! {
    if #[cfg(unix)] {
        #[path = "sys/unix.rs"]
        pub mod sys;
    } else {
        mod fallback;
    }
}
"#,
        )
        .unwrap();

        assert_eq!(
            parsed.module_declarations,
            vec![
                declaration("sys", Vec::new(), &["sys/unix.rs"], true),
                declaration("fallback", Vec::new(), &[], false),
            ]
        );
    }

    fn dependencies(parsed: &ParsedFile) -> Vec<(&str, SourceDependencyKind, IncludeOrigin)> {
        parsed
            .source_dependencies
            .iter()
            .map(|dependency| {
                (
                    dependency.target_path.as_str(),
                    dependency.kind.clone(),
                    dependency.origin,
                )
            })
            .collect()
    }

    #[test]
    fn records_include_dependencies_anywhere_in_source() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
#![cfg_attr(docsrs, doc = include_str!("../README.md"))]
const SCHEMA: &str = include_str!("../schemas/api.json",);
const BYTES: &[u8] = include_bytes!("fixtures/data.bin");
include!("generated.rs");
const DATA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/x.json"));
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
fn check() {
    assert_eq!(include_str!("expected.txt"), "x");
}
"#,
        )
        .unwrap();

        assert_eq!(
            dependencies(&parsed),
            vec![
                (
                    "README.md",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::File
                ),
                (
                    "schemas/api.json",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::File
                ),
                (
                    "src/fixtures/data.bin",
                    SourceDependencyKind::IncludeBytes,
                    IncludeOrigin::File
                ),
                (
                    "src/generated.rs",
                    SourceDependencyKind::Include,
                    IncludeOrigin::File
                ),
                (
                    "data/x.json",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::ManifestDir
                ),
                (
                    "src/expected.txt",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::File
                ),
            ]
        );
    }

    #[test]
    fn records_partly_known_includes_beneath_their_directory() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
const ALL: &str = include_str!(concat!("fixtures/", "all.json"));
macro_rules! decode {
    ($path:literal) => { include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/idl/", $path)) };
}
macro_rules! fixture {
    ($name:literal) => { include_str!(concat!("fixtures/", $name, ".json")) };
}
#[macro_export]
macro_rules! exported {
    ($name:literal) => { include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/", $name)) };
}
"#,
        )
        .unwrap();

        assert_eq!(
            dependencies(&parsed),
            vec![
                (
                    "src/fixtures/all.json",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::File
                ),
                (
                    "idl",
                    SourceDependencyKind::IncludeBytes,
                    IncludeOrigin::BeneathManifestDir
                ),
                // Relative to whichever file in the package invokes the macro.
                (
                    "",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::BeneathManifestDir
                ),
                (
                    "an argument that is not a literal path",
                    SourceDependencyKind::IncludeStr,
                    IncludeOrigin::Opaque
                ),
            ]
        );
    }

    #[test]
    fn records_unresolvable_includes_as_opaque() {
        let parsed = parse_rust_file(
            "src/lib.rs",
            &file_node(),
            r#"
const EXTERNAL: &str = include_str!("../../schemas/api.json");
const COMPUTED: &str = include_str!(env!("SCHEMA"));
macro_rules! embed {
    ($path:literal) => { include_str!($path) };
}
macro_rules! module_file {
    ($name:ident) => { mod $name; };
}
macro_rules! inline_module {
    ($name:ident) => { mod $name { #[test] fn t() {} } };
}
"#,
        )
        .unwrap();

        // An inline module loads no file, so only the four above are opaque.
        assert_eq!(
            dependencies(&parsed)
                .into_iter()
                .map(|(_, _, origin)| origin)
                .collect::<Vec<_>>(),
            vec![IncludeOrigin::Opaque; 4]
        );
    }
}

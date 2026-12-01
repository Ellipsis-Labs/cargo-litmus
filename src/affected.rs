use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::changed_files::{
    ChangeSource, ChangedFileInput, ChangedLineRange, file_at, merge_changed_file_inputs,
    merge_target, repository_root,
};
use crate::config::{ConfiguredInput, LitmusConfig, RuleSelection};
use crate::error::Result;
use crate::ferris::{AffectedCrate, AffectedWorkspace, FerrisAffectedReport, FerrisRunner};
use crate::indexer::{IndexOptions, IndexSummary, build_or_update_index};
use crate::lockfile::{LockfileChange, dependency_change, lockfile_change};
use crate::model::{
    FileNode, INDEX_VERSION, IncludeOrigin, IndexMetadata, ItemKind, ItemNode, PackageNode, Reach,
    SpanRange, TargetNode,
};
use crate::nextest::{CommandNextestRunner, NextestRunner};
use crate::storage::load_index;

const REASON_BUILD_FROM_FERRIS: &str = "ferris-wheel ripples selected affected packages";
const REASON_BUILD_FROM_FERRIS_WITH_UNCERTAINTY: &str =
    "ferris-wheel ripples selected affected packages with workspace-local uncertainty";
const REASON_TEST_MODULES: &str =
    "changed lines are inside Rust test modules; selecting module filters";
const REASON_TEST_TARGET: &str = "changed integration test files; selecting owning test targets";
const REASON_TEST_SOURCE_PACKAGE: &str =
    "changed files are test sources; selecting only owning package tests";
const REASON_TEST_FERRIS_DAG: &str =
    "ferris-wheel ripples selected test packages from the dependency DAG";
const REASON_TEST_BIN_PACKAGE: &str =
    "changed files are binary entrypoints; selecting only owning package tests";
const REASON_TEST_PACKAGE_METADATA: &str =
    "changed package metadata or build script files; selecting owning package tests";
const REASON_TEST_SELF_CHECK_FAILED: &str =
    "test package closure self-check failed; running full workspace tests";
const REASON_WORKSPACE_LOCAL_UNCERTAINTY: &str =
    "workspace-local test selection uncertainty; running full workspace tests";
const REASON_WORKSPACE_INDEX_UNCERTAINTY: &str =
    "one or more changed files in this workspace were not represented in the index";
const REASON_REPOSITORY_SCOPED_UNCERTAINTY: &str =
    "Cargo configuration or Rust toolchain files apply to every workspace beneath them";

#[derive(Clone, Debug)]
pub struct AffectedOptions {
    pub root: PathBuf,
    pub files: Vec<String>,
    pub changed_files: Vec<ChangedFileInput>,
    pub base_cache: Option<PathBuf>,
    pub current_cache: Option<PathBuf>,
    /// The Git change set the changes came from, when known. A changed
    /// `Cargo.lock` is attributed to packages by comparing its copy at the
    /// change set's base with the working tree's; without one, the lockfile
    /// falls back to its owner.
    pub change_source: Option<ChangeSource>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    NoBaseCache,
    Warm,
    ColdRebuild,
    IncompatibleBase,
    UnreadableBase,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeStatus {
    Added,
    Modified,
    Removed,
    UnchangedStructureModified,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileChangeStatus,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub before_byte_len: Option<u64>,
    pub after_byte_len: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemChangeStatus {
    Added,
    Modified,
    Removed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChangedItem {
    pub path: String,
    pub status: ItemChangeStatus,
    pub before: Option<ItemSummary>,
    pub after: Option<ItemSummary>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ItemSummary {
    pub kind: ItemKind,
    pub name: String,
    pub visibility: String,
    pub span: SpanRange,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AffectedReport {
    pub schema_version: u32,
    pub nextest_validation: NextestValidation,
    pub configured_inputs: Vec<ConfiguredInput>,
    pub input_explanations: Vec<InputExplanation>,
    pub affected_crates: Vec<AffectedCrate>,
    pub affected_workspaces: Vec<AffectedWorkspace>,
    pub directly_affected_crates: Vec<String>,
    pub directly_affected_workspaces: Vec<AffectedWorkspace>,
    pub affected_test_crates: Vec<AffectedCrate>,
    pub directly_affected_test_crates: Vec<String>,
    pub selected_test_packages: Vec<PackageSelectionReason>,
    pub nextest_commands: Vec<NextestCommand>,
    pub test_selection_checks: Vec<TestSelectionCheck>,
    pub test_workspace_selections: Vec<WorkspaceSelection>,
    pub test_selection_reason: String,
    pub test_failed_wide: bool,
    pub workspace_selections: Vec<WorkspaceSelection>,
    pub changed_files: Vec<ChangedFile>,
    pub changed_items: Vec<ChangedItem>,
    pub unknown_files: Vec<String>,
    pub selection_reason: String,
    pub failed_wide: bool,
    pub current_index: Option<IndexSummary>,
    pub cache_status: CacheStatus,
    pub base_index: Option<IndexReference>,
    /// Packages with includes litmus cannot resolve. Any changed file that is
    /// not Rust source also selects them, since they may read it.
    #[serde(default)]
    pub uncertain_packages: Vec<UncertainPackageReport>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UncertainPackageReport {
    pub name: String,
    pub workspace: String,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InputExplanation {
    pub path: String,
    pub kind: InputKind,
    pub reason: String,
    pub packages: Vec<String>,
    pub direct_packages: Vec<String>,
    pub dependency_chains: Vec<PackageDependencyChain>,
    pub cargo_changes: Vec<CargoChangeKind>,
    pub workspaces: Vec<String>,
    pub failed_wide: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CargoChangeKind {
    Features,
    TargetSpecificDependencies,
    Profiles,
    WorkspaceInheritance,
    ManifestOther,
    Lockfile,
    BuildScript,
    CargoConfig,
    RustToolchain,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageDependencyChain {
    pub from_package: String,
    pub to_package: String,
    pub relationship: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    RustSource,
    CargoManifest,
    CargoLock,
    BuildScript,
    CargoConfig,
    RustToolchain,
    ConfiguredRepositoryInput,
    PathModule,
    IncludedSource,
    PackageInput,
    /// Classified as unable to affect a build or test: documentation, media,
    /// legal files, or CI, agent, and editor metadata.
    Inert,
    Uncertain,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NextestValidation {
    Skipped,
    Performed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NextestCommandMode {
    Module,
    TestTarget,
    Package,
    WorkspaceWide,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct NextestCommand {
    pub workspace: String,
    pub args: Vec<String>,
    pub mode: NextestCommandMode,
    pub module_filter: Option<String>,
    pub widened_from: Option<NextestCommandMode>,
    pub matched_tests: Vec<String>,
    pub reason: String,
    pub changed_files: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PackageSelectionReason {
    pub name: String,
    pub workspace: String,
    pub reason: String,
    pub changed_files: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct PackageRef {
    pub name: String,
    pub workspace: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TestSelectionCheck {
    pub changed_package: PackageRef,
    pub expected_dependents: Vec<PackageRef>,
    pub selected_dependents: Vec<PackageRef>,
    pub missing_dependents: Vec<PackageRef>,
    pub result: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct IndexReference {
    pub version: u32,
    pub git_head: Option<String>,
    pub rust_file_list_hash: String,
    pub tracked_file_list_hash: String,
    pub cargo_metadata_hash: String,
    pub files: usize,
    pub items: usize,
    pub packages: usize,
    pub targets: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkspaceSelection {
    pub workspace: AffectedWorkspace,
    pub failed_wide: bool,
    pub selection_reason: String,
    pub unknown_files: Vec<String>,
}

#[derive(Clone, Debug)]
struct BaseIndex {
    metadata: Option<IndexMetadata>,
    reference: Option<IndexReference>,
    status: CacheStatus,
}

fn load_base_index(path: Option<&std::path::Path>) -> Option<BaseIndex> {
    let path = path?;
    if !path.exists() {
        return Some(BaseIndex {
            metadata: None,
            reference: None,
            status: CacheStatus::ColdRebuild,
        });
    }
    match load_index(path) {
        Ok(metadata) if metadata.version == INDEX_VERSION => Some(BaseIndex {
            reference: Some(IndexReference::from_metadata(&metadata)),
            metadata: Some(metadata),
            status: CacheStatus::Warm,
        }),
        Ok(metadata) => Some(BaseIndex {
            reference: Some(IndexReference::from_metadata(&metadata)),
            metadata: None,
            status: CacheStatus::IncompatibleBase,
        }),
        Err(_) => Some(BaseIndex {
            metadata: None,
            reference: None,
            status: CacheStatus::UnreadableBase,
        }),
    }
}

impl IndexReference {
    fn from_metadata(metadata: &IndexMetadata) -> Self {
        Self {
            version: metadata.version,
            git_head: metadata.git_head.clone(),
            rust_file_list_hash: metadata.rust_file_list_hash.clone(),
            tracked_file_list_hash: metadata.tracked_file_list_hash.clone(),
            cargo_metadata_hash: metadata.cargo_metadata_hash.clone(),
            files: metadata.files.len(),
            items: metadata.items.len(),
            packages: metadata.packages.len(),
            targets: metadata.targets.len(),
        }
    }
}

pub fn compute_affected(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
) -> Result<AffectedReport> {
    compute_affected_internal(options, runner, &CommandNextestRunner, false)
}

/// Compute affected tests and dynamically validate filters with cargo-nextest.
///
/// This may compile repository code and execute build scripts. Callers must
/// only enable it for trusted repositories.
pub fn compute_affected_validated(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
) -> Result<AffectedReport> {
    compute_affected_internal(options, runner, &CommandNextestRunner, true)
}

pub fn compute_affected_with_nextest(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
    nextest: &impl NextestRunner,
) -> Result<AffectedReport> {
    compute_affected_internal(options, runner, nextest, true)
}

fn compute_affected_internal(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
    nextest: &impl NextestRunner,
    validate_nextest: bool,
) -> Result<AffectedReport> {
    let base = load_base_index(options.base_cache.as_deref());
    let cache_status = base
        .as_ref()
        .map(|base| base.status.clone())
        .unwrap_or(CacheStatus::NoBaseCache);
    let base_reference = base.as_ref().and_then(|base| base.reference.clone());
    let changed_file_inputs = selected_changed_file_inputs(options);
    // Changed paths are relative to the repository, which `root` may be a
    // subdirectory of.
    let repo_root = repository_root(&options.root).unwrap_or_else(|_| options.root.clone());
    // Read before indexing: `cargo metadata` may rewrite a lockfile that does
    // not match its manifests, and that rewrite must not be mistaken for the
    // change under test.
    let lockfile_snapshots = snapshot_lockfiles(&repo_root, &changed_file_inputs);
    let changed_file_inputs = account_for_manifest_removals(
        options,
        &repo_root,
        &lockfile_snapshots,
        changed_file_inputs,
    );
    let current = match build_or_update_index(
        &IndexOptions {
            root: options.root.clone(),
            cache_path: options.current_cache.clone(),
        },
        &changed_file_inputs,
    ) {
        Ok((metadata, summary)) if summary.parse_failures == 0 => Some((metadata, summary)),
        Ok((metadata, summary)) => {
            return fail_wide(
                options,
                runner,
                Some((metadata, summary)),
                "current index had parse or access failures",
                cache_status,
                base_reference,
            );
        }
        Err(_) => {
            return fail_wide(
                options,
                runner,
                None,
                "current index could not be built",
                cache_status,
                base_reference,
            );
        }
    };

    let Some((current_metadata, current_summary)) = current.as_ref() else {
        return fail_wide(
            options,
            runner,
            None,
            "current index could not be built",
            cache_status,
            base_reference,
        );
    };
    let base_metadata = base
        .as_ref()
        .and_then(|base| base.metadata.as_ref())
        .filter(|metadata| metadata.cargo_metadata_hash == current_metadata.cargo_metadata_hash);
    let cache_status = match (
        cache_status,
        base.as_ref().and_then(|base| base.metadata.as_ref()),
        base_metadata,
    ) {
        (CacheStatus::Warm, Some(_), None) => CacheStatus::IncompatibleBase,
        (status, _, _) => status,
    };
    let selected_files = changed_file_inputs
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    if selected_files.is_empty() {
        return fail_wide(
            options,
            runner,
            current,
            "no changed files were provided or discovered",
            cache_status,
            base_reference,
        );
    }

    let mut diff = match base_metadata {
        Some(base_metadata) => diff_indexes(base_metadata, current_metadata, &selected_files),
        None => diff_current_index(current_metadata, &selected_files),
    };
    let litmus_config = LitmusConfig::load_optional(&options.root)?;
    let configured_inputs = litmus_config.matches(selected_files.iter().cloned())?;
    let lockfile_selections = select_lockfile_packages(
        options,
        &repo_root,
        current_metadata,
        &lockfile_snapshots,
        &configured_inputs,
    );
    // An inert file cannot affect a build or test, so it must not reach
    // ferris-wheel either: upstream widens on files it cannot map, which would
    // run workspaces no change can reach. An all-inert change selects nothing
    // and skips the dependency walk entirely. Attributed lockfiles and
    // workspace manifests stay out for the same reason: ferris-wheel selects
    // every crate in their workspace.
    let ferris_files = selected_files
        .iter()
        .filter(|path| {
            inert_input_reason(path, current_metadata, &litmus_config, &configured_inputs).is_none()
        })
        .filter(|path| !matches!(lockfile_selections.get(*path), Some(Ok(_))))
        .cloned()
        .collect::<Vec<_>>();
    let mut ferris = if ferris_files.is_empty() {
        FerrisAffectedReport::default()
    } else {
        match runner.ripples(&options.root, &ferris_files) {
            Ok(ferris) => ferris,
            Err(_) => {
                return fail_wide_with_diff(
                    options,
                    runner,
                    diff,
                    Some(current_summary.clone()),
                    "cargo-ferris-wheel ripples failed",
                    cache_status,
                    base_reference,
                );
            }
        }
    };
    apply_configured_inputs(current_metadata, &mut ferris, &configured_inputs)?;
    let input_explanations = explain_inputs(
        &options.root,
        current_metadata,
        &mut ferris,
        &changed_file_inputs,
        &configured_inputs,
        &litmus_config,
        &lockfile_selections,
    );
    let mapped_paths = input_explanations
        .iter()
        .filter(|input| !input.failed_wide)
        .map(|input| input.path.as_str())
        .collect::<BTreeSet<_>>();
    diff.unknown_files
        .retain(|path| !mapped_paths.contains(path.as_str()));
    // An unattributed lockfile or workspace manifest widens its workspace even
    // when a package at the workspace root owns it.
    for input in input_explanations.iter().filter(|input| {
        input.failed_wide && matches!(input.kind, InputKind::CargoLock | InputKind::CargoManifest)
    }) {
        if !diff.unknown_files.contains(&input.path) {
            diff.unknown_files.push(input.path.clone());
        }
    }
    diff.inert_files = input_explanations
        .iter()
        .filter(|input| input.kind == InputKind::Inert)
        .map(|input| input.path.clone())
        .collect();
    let selection_inputs = changed_file_inputs
        .iter()
        .filter(|file| !diff.inert_files.contains(&file.path))
        .cloned()
        .collect::<Vec<_>>();

    // ferris-wheel reports only packages and their dependents, so a changed
    // file that belongs to a workspace without belonging to any package
    // (lockfile, workspace manifest, workspace-level data) has no ferris
    // signal even though the index knows its owner. Widening that owner is the
    // narrowest conservative answer; only files outside every indexed
    // workspace widen all of them.
    let indexed_workspaces = indexed_workspaces(current_metadata);
    // `.cargo/config.toml` and `rust-toolchain.toml` resolve by walking up the
    // directory tree, so they apply to every workspace beneath them rather
    // than to a single owner.
    let repository_scoped_uncertainty = input_explanations.iter().any(|input| {
        input.failed_wide
            && matches!(
                input.kind,
                InputKind::CargoConfig | InputKind::RustToolchain
            )
    });
    let mapped_uncertainty = if repository_scoped_uncertainty {
        None
    } else {
        workspace_uncertainty(&indexed_workspaces, &options.root, &diff.unknown_files)
    };
    let mut workspace_uncertainty = match mapped_uncertainty {
        Some(workspace_uncertainty) => workspace_uncertainty,
        None => {
            let reason = if repository_scoped_uncertainty {
                REASON_REPOSITORY_SCOPED_UNCERTAINTY
            } else {
                "one or more changed files could not be mapped to an affected workspace"
            };
            let mut report = fail_wide_with_diff(
                options,
                runner,
                diff,
                Some(current_summary.clone()),
                reason,
                cache_status,
                base_reference,
            )?;
            report.configured_inputs = configured_inputs;
            report.input_explanations = input_explanations;
            return Ok(report);
        }
    };
    let uncertain_workspaces = indexed_workspaces
        .iter()
        .filter(|workspace| workspace_uncertainty.contains_key(&workspace.name))
        .cloned()
        .collect();
    ferris.affected_workspaces =
        affected_workspaces_with_extra(&ferris.affected_workspaces, uncertain_workspaces);
    for input in &configured_inputs {
        if input.selection == RuleSelection::Workspace {
            for workspace in &input.workspaces {
                workspace_uncertainty
                    .entry(workspace.clone())
                    .or_default()
                    .push(input.path.clone());
            }
        }
    }

    let reason = if workspace_uncertainty.is_empty() {
        REASON_BUILD_FROM_FERRIS
    } else {
        REASON_BUILD_FROM_FERRIS_WITH_UNCERTAINTY
    };
    // A lockfile, or a workspace manifest that changes what members resolve,
    // selects packages for what they resolve or embed, not for the paths that
    // changed, so the narrowing below, which reasons from the owners of
    // changed paths, would discard them. That holds whether or not the file
    // was attributed: an unattributed one is no longer a known path of the
    // package that owns or embeds it.
    let lockfile_changed = lockfile_selections.iter().any(|(path, selection)| {
        matches!(cargo_input_kind(path), Some((InputKind::CargoLock, _)))
            || selection
                .as_ref()
                .map_or(true, |selection| !selection.packages.is_empty())
    });
    let mut test_selection = if !lockfile_changed
        && configured_inputs
            .iter()
            .all(|input| input.selection == RuleSelection::Ignore)
    {
        let ferris = exclude_test_only_dependents(current_metadata, &ferris, &diff);
        select_test_crates(
            current_metadata,
            &ferris,
            &diff,
            &workspace_uncertainty,
            &selection_inputs,
        )
    } else {
        select_test_crates_with_configured_inputs(
            current_metadata,
            &ferris,
            &diff,
            &workspace_uncertainty,
            &selection_inputs,
            true,
        )
    };
    if validate_nextest {
        validate_nextest_commands(
            options,
            &ferris.affected_workspaces,
            &mut test_selection,
            nextest,
        );
    }
    apply_test_selection_self_checks(
        current_metadata,
        &ferris,
        &diff,
        &workspace_uncertainty,
        &mut test_selection,
    );

    Ok(report_from_ferris(ReportFromFerris {
        ferris,
        diff,
        reason,
        failed_wide: false,
        current_index: Some(current_summary.clone()),
        workspace_uncertainty,
        test_selection,
        cache_status,
        base_index: base_reference,
        nextest_validation: if validate_nextest {
            NextestValidation::Performed
        } else {
            NextestValidation::Skipped
        },
        configured_inputs,
        input_explanations,
        uncertain_packages: uncertain_package_reports(current_metadata),
    }))
}

fn apply_configured_inputs(
    metadata: &IndexMetadata,
    ferris: &mut FerrisAffectedReport,
    inputs: &[ConfiguredInput],
) -> Result<()> {
    for input in inputs {
        match input.selection {
            RuleSelection::Workspace => {
                for workspace_name in &input.workspaces {
                    let Some(package) = metadata
                        .packages
                        .iter()
                        .find(|package| package.workspace == *workspace_name)
                    else {
                        return Err(crate::error::LitmusError::Config {
                            path: options_config_path(),
                            message: format!(
                                "configuration entry {} matched {} but workspace \
                                 {workspace_name:?} was not discovered",
                                input.rule_index + 1,
                                input.path
                            ),
                        });
                    };
                    insert_affected_workspace(
                        ferris,
                        AffectedWorkspace {
                            name: workspace_name.clone(),
                            path: package.workspace_path.clone(),
                        },
                    );
                }
            }
            RuleSelection::Packages => {
                for package_name in &input.packages {
                    let packages = metadata
                        .packages
                        .iter()
                        .filter(|package| package.name == *package_name)
                        .collect::<Vec<_>>();
                    if packages.is_empty() {
                        return Err(crate::error::LitmusError::Config {
                            path: options_config_path(),
                            message: format!(
                                "configuration entry {} matched {} but package {package_name:?} \
                                 was not discovered",
                                input.rule_index + 1,
                                input.path
                            ),
                        });
                    }
                    for package in packages {
                        insert_package_closure(metadata, ferris, &package.id);
                    }
                }
            }
            // Ignore rules select nothing and are resolved during input
            // explanation, where they mark the matched path inert.
            RuleSelection::Ignore => {}
        }
    }
    ferris.affected_crates.sort_by(|left, right| {
        left.workspace
            .cmp(&right.workspace)
            .then_with(|| left.name.cmp(&right.name))
    });
    ferris.directly_affected_crates.sort();
    Ok(())
}

fn explain_inputs(
    root: &Path,
    metadata: &IndexMetadata,
    ferris: &mut FerrisAffectedReport,
    changed_files: &[ChangedFileInput],
    configured_inputs: &[ConfiguredInput],
    config: &LitmusConfig,
    lockfile_selections: &LockfileSelections,
) -> Vec<InputExplanation> {
    let indexed_paths = metadata
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<BTreeSet<_>>();
    let mut explanations = Vec::new();
    for changed_file in changed_files {
        let path = &changed_file.path;
        let configured = configured_inputs
            .iter()
            .filter(|input| input.path == *path)
            .collect::<Vec<_>>();
        if !configured.is_empty() {
            if configured
                .iter()
                .all(|input| input.selection == RuleSelection::Ignore)
            {
                if let Some(reason) = inert_input_reason(path, metadata, config, configured_inputs)
                {
                    explanations.push(inert_explanation(path, &reason));
                }
                continue;
            }
            let configured_package_names = configured
                .iter()
                .flat_map(|input| input.packages.iter().cloned())
                .collect::<BTreeSet<_>>();
            let configured_workspaces = configured
                .iter()
                .flat_map(|input| input.workspaces.iter().cloned())
                .collect::<BTreeSet<_>>();
            let direct_ids = metadata
                .packages
                .iter()
                .filter(|package| configured_package_names.contains(&package.name))
                .map(|package| package.id.clone())
                .collect::<BTreeSet<_>>();
            let selected_ids = direct_ids
                .iter()
                .flat_map(|id| reverse_package_closure(metadata, id))
                .collect::<BTreeSet<_>>();
            let selected_packages = metadata
                .packages
                .iter()
                .filter(|package| {
                    selected_ids.contains(&package.id)
                        || configured_workspaces.contains(&package.workspace)
                })
                .collect::<Vec<_>>();
            explanations.push(InputExplanation {
                path: path.clone(),
                kind: InputKind::ConfiguredRepositoryInput,
                reason: "matched .cargo-litmus.toml repository input rule".to_string(),
                packages: selected_packages
                    .iter()
                    .map(|package| package.name.clone())
                    .collect(),
                direct_packages: configured_package_names.into_iter().collect(),
                dependency_chains: reverse_dependency_chains(metadata, &direct_ids),
                cargo_changes: Vec::new(),
                workspaces: selected_packages
                    .iter()
                    .map(|package| package.workspace.clone())
                    .chain(configured_workspaces)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                failed_wide: false,
            });
            continue;
        }

        if let Some((kind, reason)) = cargo_input_kind(path) {
            let cargo_changes = cargo_change_kinds(root, changed_file, &kind);
            if matches!(kind, InputKind::CargoConfig | InputKind::RustToolchain) {
                explanations.push(InputExplanation {
                    path: path.clone(),
                    kind,
                    reason: reason.to_string(),
                    packages: Vec::new(),
                    direct_packages: Vec::new(),
                    dependency_chains: Vec::new(),
                    cargo_changes,
                    workspaces: Vec::new(),
                    failed_wide: true,
                });
                continue;
            }
            let package = package_for_path(metadata, path);
            // A package that compiles the file's bytes, or may read it through
            // an include litmus cannot resolve, is affected whatever the
            // lockfile resolves to and whether or not the change is attributed.
            let readers = packages_reading(metadata, path);
            for reader in &readers {
                insert_package_closure(metadata, ferris, &reader.id);
            }
            let (reason, attributed, failed_wide) = match lockfile_selections.get(path) {
                Some(Ok(selection)) => {
                    let mut attributed = selection.packages.clone();
                    // Another workspace that depends on a member by path
                    // builds it with that member's workspace dependencies,
                    // but against its own lockfile, so a workspace manifest
                    // also reaches the member's dependents there.
                    if kind == InputKind::CargoManifest {
                        for (package_id, _) in &selection.packages {
                            for dependent in reverse_package_closure(metadata, package_id) {
                                if !attributed.iter().any(|(id, _)| *id == dependent) {
                                    attributed.push((dependent, false));
                                }
                            }
                        }
                    }
                    let packages_by_id = package_by_id(metadata);
                    for (package_id, directly_affected) in &attributed {
                        if let Some(package) = packages_by_id.get(package_id) {
                            insert_affected_package(ferris, package, *directly_affected);
                        }
                    }
                    (lockfile_reason(&kind, selection), attributed, false)
                }
                // An unattributed lockfile or workspace manifest governs every
                // member of its workspace, not only a package whose root
                // holds it.
                Some(Err(unattributed)) => {
                    let mut attributed = Vec::new();
                    for member in &unattributed.members {
                        for dependent in reverse_package_closure(metadata, member) {
                            if !attributed.iter().any(|(id, _)| *id == dependent) {
                                attributed.push((dependent, false));
                            }
                        }
                    }
                    let packages_by_id = package_by_id(metadata);
                    for (package_id, _) in &attributed {
                        if let Some(package) = packages_by_id.get(package_id) {
                            insert_affected_package(ferris, package, false);
                        }
                    }
                    (
                        format!("{reason}; {}", unattributed.reason),
                        attributed,
                        true,
                    )
                }
                None => (
                    reason.to_string(),
                    Vec::new(),
                    package.is_none() || kind == InputKind::CargoLock,
                ),
            };
            explanations.push(InputExplanation {
                cargo_changes,
                failed_wide,
                ..input_explanation_for_packages(
                    metadata,
                    path,
                    kind,
                    &reason,
                    readers,
                    &attributed,
                )
            });
            continue;
        }

        let reaches = metadata
            .compilation
            .readers(path)
            .map(|readers| readers.reaches.as_slice())
            .unwrap_or_default();
        if indexed_paths.contains(path.as_str()) || !reaches.is_empty() {
            let failed_wide = packages_compiling(metadata, path).is_empty();
            let packages = packages_reading(metadata, path);
            for package in &packages {
                insert_package_closure(metadata, ferris, &package.id);
            }
            let (kind, reason) = if reaches.contains(&Reach::PathModule) {
                (
                    InputKind::PathModule,
                    "referenced by an indexed #[path] module",
                )
            } else if reaches.contains(&Reach::Include) || reaches.contains(&Reach::IncludedData) {
                (
                    InputKind::IncludedSource,
                    "referenced by an indexed include macro",
                )
            } else {
                (
                    InputKind::RustSource,
                    "indexed Rust source maps to the packages that compile it and their reverse \
                     dependents",
                )
            };
            explanations.push(InputExplanation {
                failed_wide,
                ..input_explanation_for_packages(metadata, path, kind, reason, packages, &[])
            });
            continue;
        }

        // A file no package owns still selects every package with an include
        // litmus cannot resolve, which may read it.
        let select_uncertain = |ferris: &mut FerrisAffectedReport| {
            if !path.ends_with(".rs") {
                for package in uncertain_packages(metadata) {
                    insert_package_closure(metadata, ferris, &package.id);
                }
            }
        };
        if looks_generated_input(path) {
            select_uncertain(ferris);
            explanations.push(InputExplanation {
                path: path.clone(),
                kind: InputKind::Uncertain,
                reason: "generated or proc-macro output has no statically indexed source \
                         relationship"
                    .to_string(),
                packages: Vec::new(),
                direct_packages: Vec::new(),
                dependency_chains: Vec::new(),
                cargo_changes: Vec::new(),
                workspaces: Vec::new(),
                failed_wide: true,
            });
            continue;
        }

        if let Some(reason) = inert_input_reason(path, metadata, config, configured_inputs) {
            // The built-in inert list assumes no package reads the file, which
            // a package with an include litmus cannot resolve breaks.
            let readers = uncertain_packages(metadata).collect::<Vec<_>>();
            if path.ends_with(".rs") || readers.is_empty() {
                explanations.push(inert_explanation(path, &reason));
                continue;
            }
            for package in &readers {
                insert_package_closure(metadata, ferris, &package.id);
            }
            explanations.push(input_explanation_for_packages(
                metadata,
                path,
                InputKind::Uncertain,
                &format!("{reason}, but packages with includes litmus cannot resolve may read it"),
                readers,
                &[],
            ));
            continue;
        }

        if package_for_path(metadata, path).is_some() {
            let packages = packages_reading(metadata, path);
            for package in &packages {
                insert_package_closure(metadata, ferris, &package.id);
            }
            let (kind, reason) = if path.ends_with(".rs") {
                (
                    InputKind::RustSource,
                    "new or untracked Rust source is beneath a package root; selecting the \
                     package and reverse dependents",
                )
            } else {
                (
                    InputKind::PackageInput,
                    "non-Rust input is beneath a package root; selecting the package and reverse \
                     dependents",
                )
            };
            explanations.push(input_explanation_for_packages(
                metadata,
                path,
                kind,
                reason,
                packages,
                &[],
            ));
            continue;
        }

        select_uncertain(ferris);
        explanations.push(InputExplanation {
            path: path.clone(),
            kind: InputKind::Uncertain,
            reason: "input is not indexed, configured, included, or beneath a known package root"
                .to_string(),
            packages: Vec::new(),
            direct_packages: Vec::new(),
            dependency_chains: Vec::new(),
            cargo_changes: Vec::new(),
            workspaces: Vec::new(),
            failed_wide: true,
        });
    }
    explanations.sort_by(|left, right| left.path.cmp(&right.path));
    ferris.affected_crates.sort_by(|left, right| {
        left.workspace
            .cmp(&right.workspace)
            .then_with(|| left.name.cmp(&right.name))
    });
    ferris.directly_affected_crates.sort();
    ferris.directly_affected_crates.dedup();
    explanations
}

/// An inert path is a known non-input: it is reported so operators can see why
/// it selected nothing, but it contributes no packages or workspaces.
fn inert_explanation(path: &str, reason: &str) -> InputExplanation {
    InputExplanation {
        path: path.to_string(),
        kind: InputKind::Inert,
        reason: reason.to_string(),
        packages: Vec::new(),
        direct_packages: Vec::new(),
        dependency_chains: Vec::new(),
        cargo_changes: Vec::new(),
        workspaces: Vec::new(),
        failed_wide: false,
    }
}

fn looks_generated_input(path: &str) -> bool {
    path == "target"
        || path.starts_with("target/")
        || path.contains("/target/")
        || path.contains("/out/")
}

/// The shared half of input classification, used both to filter the
/// ferris-wheel request and to explain inputs. An inert path is one that no
/// build or test can consume:
///
/// - a configured rule always wins, and a non-ignore rule makes the path a real
///   input,
/// - Cargo inputs are never inert,
/// - indexed and embedded sources (`include!`, `include_str!`,
///   `include_bytes!`, `#[path]`) keep their mapped packages,
/// - files beneath a package root stay conservative: package code can read them
///   through paths litmus cannot index (`CARGO_MANIFEST_DIR`, computed paths),
///   so the package closure remains the answer.
fn inert_input_reason(
    path: &str,
    metadata: &IndexMetadata,
    config: &LitmusConfig,
    configured_inputs: &[ConfiguredInput],
) -> Option<String> {
    let configured = configured_inputs
        .iter()
        .filter(|input| input.path == path)
        .collect::<Vec<_>>();
    if !configured.is_empty() {
        return configured
            .iter()
            .all(|input| input.selection == RuleSelection::Ignore)
            .then(|| "matched a .cargo-litmus.toml ignore rule".to_string());
    }
    if cargo_input_kind(path).is_some() {
        return None;
    }
    if is_indexed_or_embedded_source(metadata, path) || package_for_path(metadata, path).is_some() {
        return None;
    }
    config
        .default_inert_paths
        .then(|| crate::inert::classify(path))
        .flatten()
        .map(str::to_string)
}

fn is_indexed_or_embedded_source(metadata: &IndexMetadata, path: &str) -> bool {
    metadata.files.iter().any(|file| file.path == path)
        || metadata.compilation.readers(path).is_some()
        || is_included_by_index(metadata, path)
}

/// Whether an indexed source names `path` in a literal include.
fn is_included_by_index(metadata: &IndexMetadata, path: &str) -> bool {
    metadata.source_dependencies.iter().any(|dependency| {
        dependency.origin == IncludeOrigin::File && dependency.target_path == path
    })
}

/// Packages whose module tree reaches `path`, plus the package whose
/// directory holds it.
fn packages_compiling<'a>(metadata: &'a IndexMetadata, path: &str) -> Vec<&'a PackageNode> {
    let mut ids = metadata
        .compilation
        .readers(path)
        .map(|readers| {
            readers
                .package_ids
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    if let Some(package) = package_for_path(metadata, path) {
        ids.insert(package.id.as_str());
    }
    metadata
        .packages
        .iter()
        .filter(|package| ids.contains(package.id.as_str()))
        .collect()
}

/// [`packages_compiling`], plus, for a file that is not Rust source, every
/// package with an include litmus cannot resolve, which may read it.
fn packages_reading<'a>(metadata: &'a IndexMetadata, path: &str) -> Vec<&'a PackageNode> {
    let mut packages = packages_compiling(metadata, path);
    if !path.ends_with(".rs") {
        for package in uncertain_packages(metadata) {
            if !packages.iter().any(|known| known.id == package.id) {
                packages.push(package);
            }
        }
    }
    packages
}

/// Packages with an include litmus cannot resolve, which may read any file.
fn uncertain_packages(metadata: &IndexMetadata) -> impl Iterator<Item = &PackageNode> {
    metadata.packages.iter().filter(|package| {
        metadata
            .compilation
            .uncertain
            .binary_search_by(|uncertain| uncertain.package_id.as_str().cmp(&package.id))
            .is_ok()
    })
}

/// Packages litmus cannot fully map, with why, for the report.
fn uncertain_package_reports(metadata: &IndexMetadata) -> Vec<UncertainPackageReport> {
    let packages = package_by_id(metadata);
    metadata
        .compilation
        .uncertain
        .iter()
        .filter_map(|uncertain| {
            let package = packages.get(&uncertain.package_id)?;
            Some(UncertainPackageReport {
                name: package.name.clone(),
                workspace: package.workspace.clone(),
                reasons: uncertain.reasons.clone(),
            })
        })
        .collect()
}

fn cargo_input_kind(path: &str) -> Option<(InputKind, &'static str)> {
    if path.ends_with("Cargo.toml") {
        Some((
            InputKind::CargoManifest,
            "Cargo manifest can change features, profiles, targets, dependencies, or workspace \
             membership",
        ))
    } else if path.ends_with("Cargo.lock") {
        Some((
            InputKind::CargoLock,
            "Cargo lockfile can change resolved transitive dependencies",
        ))
    } else if path.ends_with("build.rs") {
        Some((
            InputKind::BuildScript,
            "build script can consume undeclared inputs or change generated code",
        ))
    } else if path == ".cargo/config.toml"
        || path == ".cargo/config"
        || path.ends_with("/.cargo/config.toml")
        || path.ends_with("/.cargo/config")
    {
        Some((
            InputKind::CargoConfig,
            "Cargo configuration can change repository-wide builds, targets, rustflags, or runners",
        ))
    } else if path == "rust-toolchain.toml"
        || path == "rust-toolchain"
        || path.ends_with("/rust-toolchain.toml")
        || path.ends_with("/rust-toolchain")
    {
        Some((
            InputKind::RustToolchain,
            "Rust toolchain configuration can change compiler, component, and target behavior for \
             an entire workspace",
        ))
    } else {
        None
    }
}

fn cargo_change_kinds(
    root: &Path,
    changed_file: &ChangedFileInput,
    kind: &InputKind,
) -> Vec<CargoChangeKind> {
    match kind {
        InputKind::CargoManifest => {
            let contents = fs::read_to_string(root.join(&changed_file.path)).ok();
            manifest_change_kinds(contents.as_deref(), &changed_file.ranges)
        }
        InputKind::CargoLock => vec![CargoChangeKind::Lockfile],
        InputKind::BuildScript => vec![CargoChangeKind::BuildScript],
        InputKind::CargoConfig => vec![CargoChangeKind::CargoConfig],
        InputKind::RustToolchain => vec![CargoChangeKind::RustToolchain],
        _ => Vec::new(),
    }
}

fn manifest_change_kinds(
    contents: Option<&str>,
    ranges: &[ChangedLineRange],
) -> Vec<CargoChangeKind> {
    if ranges.is_empty() || contents.is_none() {
        return vec![
            CargoChangeKind::Features,
            CargoChangeKind::TargetSpecificDependencies,
            CargoChangeKind::Profiles,
            CargoChangeKind::WorkspaceInheritance,
            CargoChangeKind::ManifestOther,
        ];
    }
    let contents = contents.unwrap_or_default();
    let mut current_table = String::new();
    let mut kinds = BTreeSet::new();
    for (offset, line) in contents.lines().enumerate() {
        let line_number = offset + 1;
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            current_table = trimmed
                .trim_matches('[')
                .trim_matches(']')
                .trim()
                .to_string();
        }
        if !ranges
            .iter()
            .any(|range| range.start_line <= line_number && line_number <= range.end_line)
        {
            continue;
        }
        let kind = if current_table == "features"
            || current_table.ends_with(".features")
            || (trimmed.contains("features") && trimmed.contains('='))
        {
            CargoChangeKind::Features
        } else if current_table.starts_with("target.") && current_table.contains("dependencies") {
            CargoChangeKind::TargetSpecificDependencies
        } else if current_table == "profile" || current_table.starts_with("profile.") {
            CargoChangeKind::Profiles
        } else if current_table == "workspace"
            || current_table.starts_with("workspace.")
            || trimmed.contains("workspace = true")
        {
            CargoChangeKind::WorkspaceInheritance
        } else {
            CargoChangeKind::ManifestOther
        };
        kinds.insert(kind);
    }
    if kinds.is_empty() {
        kinds.insert(CargoChangeKind::ManifestOther);
    }
    kinds.into_iter().collect()
}

/// Diff ranges number only the lines a change adds, in the named head rather
/// than the checkout, and a removed or moved line can change what unchanged
/// lines mean. So a manifest keeps its ranges only when every compared copy
/// differs from its base in inert package metadata alone. Otherwise, or when
/// no base copy can be compared, it keeps none, which leaves any of its lines
/// possibly changed.
fn account_for_manifest_removals(
    options: &AffectedOptions,
    repo_root: &Path,
    snapshots: &CargoSnapshots,
    files: Vec<ChangedFileInput>,
) -> Vec<ChangedFileInput> {
    files
        .into_iter()
        .map(|mut file| {
            if file.ranges.is_empty()
                || !matches!(
                    cargo_input_kind(&file.path),
                    Some((InputKind::CargoManifest, _))
                )
            {
                return file;
            }
            let head = snapshots.changed.get(&file.path).and_then(Option::as_deref);
            let inert = compared_copies(options, repo_root, &file.path, head).is_ok_and(|copies| {
                copies
                    .iter()
                    .all(|(base, head)| manifest_difference_is_inert(base, head))
            });
            if !inert {
                file.ranges.clear();
            }
            file
        })
        .collect()
}

/// An explanation selecting `roots` and their reverse closures, plus each
/// `attributed` package id without its closure, flagged when the input affects
/// it directly. Dependency chains are traced from `roots` alone.
fn input_explanation_for_packages<'a>(
    metadata: &IndexMetadata,
    path: &str,
    kind: InputKind,
    reason: &str,
    roots: impl IntoIterator<Item = &'a PackageNode>,
    attributed: &[(String, bool)],
) -> InputExplanation {
    let root_ids = roots
        .into_iter()
        .map(|package| package.id.clone())
        .collect::<BTreeSet<_>>();
    let mut direct_ids = root_ids.clone();
    let mut selected_ids = root_ids
        .iter()
        .flat_map(|id| reverse_package_closure(metadata, id))
        .collect::<BTreeSet<_>>();
    for (package_id, directly_affected) in attributed {
        selected_ids.insert(package_id.clone());
        if *directly_affected {
            direct_ids.insert(package_id.clone());
        }
    }
    let direct_packages = metadata
        .packages
        .iter()
        .filter(|package| direct_ids.contains(&package.id))
        .map(|package| package.name.clone())
        .collect();
    let dependency_chains = reverse_dependency_chains(metadata, &root_ids);
    let selected = metadata
        .packages
        .iter()
        .filter(|package| selected_ids.contains(&package.id))
        .collect::<Vec<_>>();
    InputExplanation {
        path: path.to_string(),
        kind,
        reason: reason.to_string(),
        packages: selected
            .iter()
            .map(|package| package.name.clone())
            .collect(),
        direct_packages,
        dependency_chains,
        cargo_changes: Vec::new(),
        workspaces: selected
            .iter()
            .map(|package| package.workspace.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        failed_wide: false,
    }
}

fn reverse_dependency_chains(
    metadata: &IndexMetadata,
    direct_ids: &BTreeSet<String>,
) -> Vec<PackageDependencyChain> {
    let names = metadata
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package.name.as_str()))
        .collect::<BTreeMap<_, _>>();
    let closures = direct_ids
        .iter()
        .map(|direct| reverse_package_closure(metadata, direct))
        .collect::<Vec<_>>();
    let mut chains = metadata
        .package_dependencies
        .iter()
        .filter(|dependency| {
            closures.iter().any(|closure| {
                closure.contains(&dependency.package_id)
                    && closure.contains(&dependency.depends_on_package_id)
            })
        })
        .map(|dependency| PackageDependencyChain {
            from_package: names
                .get(dependency.depends_on_package_id.as_str())
                .copied()
                .unwrap_or(&dependency.depends_on_package_id)
                .to_string(),
            to_package: names
                .get(dependency.package_id.as_str())
                .copied()
                .unwrap_or(&dependency.package_id)
                .to_string(),
            relationship: format!("reverse Cargo {} dependency", dependency.kind),
        })
        .collect::<Vec<_>>();
    chains.sort_by(|left, right| {
        left.from_package
            .cmp(&right.from_package)
            .then_with(|| left.to_package.cmp(&right.to_package))
            .then_with(|| left.relationship.cmp(&right.relationship))
    });
    chains.dedup();
    chains
}

fn insert_package_closure(
    metadata: &IndexMetadata,
    ferris: &mut FerrisAffectedReport,
    direct_package_id: &str,
) {
    for package_id in reverse_package_closure(metadata, direct_package_id) {
        let Some(package) = metadata
            .packages
            .iter()
            .find(|package| package.id == package_id)
        else {
            continue;
        };
        insert_affected_package(ferris, package, package.id == direct_package_id);
    }
}

fn insert_affected_package(
    ferris: &mut FerrisAffectedReport,
    package: &PackageNode,
    directly_affected: bool,
) {
    let affected = AffectedCrate {
        name: package.name.clone(),
        workspace: package.workspace.clone(),
        is_directly_affected: directly_affected,
        is_standalone: false,
    };
    if let Some(existing) = ferris
        .affected_crates
        .iter_mut()
        .find(|krate| krate.name == affected.name && krate.workspace == affected.workspace)
    {
        existing.is_directly_affected |= directly_affected;
    } else {
        ferris.affected_crates.push(affected);
    }
    if directly_affected && !ferris.directly_affected_crates.contains(&package.name) {
        ferris.directly_affected_crates.push(package.name.clone());
    }
    insert_affected_workspace(
        ferris,
        AffectedWorkspace {
            name: package.workspace.clone(),
            path: package.workspace_path.clone(),
        },
    );
}

/// Changed lockfiles and workspace manifests, by path, mapped to the
/// workspace packages a comparison with the base revision attributes them to,
/// or to why none could be made.
type LockfileSelections = BTreeMap<String, std::result::Result<LockfileSelection, Unattributed>>;

/// Why a changed lockfile or workspace manifest could not be attributed.
#[derive(Clone, Debug)]
struct Unattributed {
    reason: String,
    /// Members of a workspace manifest's workspace, as package ids, whose
    /// dependents in other workspaces it may also affect.
    members: Vec<String>,
}

/// Changed lockfiles and manifests, and the lockfiles of workspaces whose
/// manifest changed, by path, as read before indexing.
struct CargoSnapshots {
    changed: BTreeMap<String, Option<String>>,
    workspace_lockfiles: BTreeMap<String, Option<String>>,
}

#[derive(Clone, Debug)]
struct LockfileSelection {
    /// Package ids in the lockfile's workspace whose locked dependency closure
    /// contains a changed package, each flagged when its own locked entry
    /// changed. The lockfile graph already closes this set over the
    /// workspace's reverse dependencies.
    packages: Vec<(String, bool)>,
    changed_packages: BTreeSet<String>,
}

fn snapshot_lockfiles(root: &Path, changed_files: &[ChangedFileInput]) -> CargoSnapshots {
    let read = |path: &str| (path.to_string(), fs::read_to_string(root.join(path)).ok());
    let mut snapshots = CargoSnapshots {
        changed: BTreeMap::new(),
        workspace_lockfiles: BTreeMap::new(),
    };
    for file in changed_files {
        match cargo_input_kind(&file.path) {
            Some((InputKind::CargoLock, _)) => {
                snapshots.changed.extend([read(&file.path)]);
            }
            Some((InputKind::CargoManifest, _)) => {
                snapshots.changed.extend([read(&file.path)]);
                if let Some(directory) = file.path.strip_suffix("Cargo.toml") {
                    let lockfile = format!("{directory}Cargo.lock");
                    snapshots.workspace_lockfiles.extend([read(&lockfile)]);
                }
            }
            _ => {}
        }
    }
    snapshots
}

fn select_lockfile_packages(
    options: &AffectedOptions,
    repo_root: &Path,
    metadata: &IndexMetadata,
    snapshots: &CargoSnapshots,
    configured_inputs: &[ConfiguredInput],
) -> LockfileSelections {
    snapshots
        .changed
        .iter()
        .filter(|(path, _)| !configured_inputs.iter().any(|input| input.path == **path))
        .filter_map(|(path, head)| {
            let selection = match cargo_input_kind(path)?.0 {
                InputKind::CargoLock => {
                    select_lockfile(options, repo_root, metadata, path, head.as_deref()).map_err(
                        |reason| Unattributed {
                            reason,
                            members: Vec::new(),
                        },
                    )
                }
                // A manifest without `[workspace]`, as of a member or a
                // standalone package, selects its own package instead.
                InputKind::CargoManifest => {
                    let declares_workspace = head.as_deref().is_some_and(|head| {
                        toml::from_str::<toml::Table>(head)
                            .map_or(true, |manifest| manifest.contains_key("workspace"))
                    });
                    if !declares_workspace {
                        return None;
                    }
                    let (workspace, workspace_root) =
                        workspace_rooted_at(options, metadata, path, "Cargo.toml").ok()?;
                    select_workspace_manifest(
                        options,
                        repo_root,
                        metadata,
                        path,
                        head.as_deref(),
                        snapshots,
                    )
                    .map_err(|reason| {
                        // Another workspace that depends on a member by path
                        // builds it with what the member inherits from this
                        // manifest. Only a change confined to tables that
                        // apply to builds rooted here, in a manifest whose
                        // readers are known, leaves those builds alone.
                        let local =
                            check_attributable(options, repo_root, metadata, path, workspace_root)
                                .is_ok()
                                && compared_copies(options, repo_root, path, head.as_deref())
                                    .is_ok_and(|copies| {
                                        copies.iter().all(|(base, head)| {
                                            changes_only_local_tables(base, head)
                                        })
                                    });
                        Unattributed {
                            reason,
                            members: if local {
                                Vec::new()
                            } else {
                                workspace_members(repo_root, metadata, &workspace, workspace_root)
                            },
                        }
                    })
                }
                _ => return None,
            };
            Some((path.clone(), selection))
        })
        .collect()
}

/// Every package that may be a member of the workspace rooted at
/// `workspace_root`, as package ids. The index places packages by directory,
/// so this takes in packages beneath it that a nested workspace claims, and
/// every package when the workspace may list members outside its directory.
fn workspace_members(
    repo_root: &Path,
    metadata: &IndexMetadata,
    workspace: &AffectedWorkspace,
    workspace_root: &str,
) -> Vec<String> {
    let outside = fs::read_to_string(repo_root.join(workspace_root).join("Cargo.toml"))
        .ok()
        .and_then(|manifest| workspace_lists_members_outside_its_directory(&manifest))
        != Some(false);
    metadata
        .packages
        .iter()
        .filter(|package| {
            outside
                || package.workspace_path == workspace.path
                || path_is_in_workspace(&package.root_path, workspace_root)
        })
        .map(|package| package.id.clone())
        .collect()
}

/// A lockfile only governs builds of its own workspace: other workspaces
/// compile the same path packages against their own lockfiles. So a
/// lockfile change selects members of that workspace and nothing beyond it.
fn select_lockfile(
    options: &AffectedOptions,
    repo_root: &Path,
    metadata: &IndexMetadata,
    path: &str,
    head: Option<&str>,
) -> std::result::Result<LockfileSelection, String> {
    let (workspace, workspace_root) = workspace_rooted_at(options, metadata, path, "Cargo.lock")?;
    check_attributable(options, repo_root, metadata, path, workspace_root)?;
    let mut change = LockfileChange::default();
    for (base, head) in compared_copies(options, repo_root, path, head)? {
        change.merge(lockfile_change(&base, &head).map_err(|uncertainty| uncertainty.to_string())?);
    }
    let packages = members_reached(&metadata.packages, &workspace.path, workspace_root, &change)?;
    // Every locked package is in the closure of some workspace member, so a
    // change that reaches none of them was not understood.
    if packages.is_empty() && !change.changed_packages.is_empty() {
        return Err("its changes reach no indexed member of its workspace".to_string());
    }
    Ok(LockfileSelection {
        packages,
        changed_packages: change.changed_packages,
    })
}

/// A workspace manifest changed only in `[workspace.dependencies]`, or in
/// the keys of the package at its root, affects the members whose resolved
/// closure contains a package a changed entry names, before or after the
/// change. A changed version or source shows in the lockfile, but a changed
/// feature does not, so the closure comes from the working-tree lockfile,
/// which the selected tests build against. Any other change to the manifest
/// can reach every member.
fn select_workspace_manifest(
    options: &AffectedOptions,
    repo_root: &Path,
    metadata: &IndexMetadata,
    path: &str,
    head: Option<&str>,
    snapshots: &CargoSnapshots,
) -> std::result::Result<LockfileSelection, String> {
    let (workspace, workspace_root) = workspace_rooted_at(options, metadata, path, "Cargo.toml")?;
    check_attributable(options, repo_root, metadata, path, workspace_root)?;
    let mut names = BTreeSet::new();
    for (base, head) in compared_copies(options, repo_root, path, head)? {
        names.extend(changed_workspace_dependencies(&base, &head)?);
    }
    if names.is_empty() {
        return Ok(LockfileSelection {
            packages: Vec::new(),
            changed_packages: names,
        });
    }
    let lockfile_path = format!(
        "{}Cargo.lock",
        path.strip_suffix("Cargo.toml").unwrap_or_default()
    );
    let lockfile = fs::read_to_string(repo_root.join(&lockfile_path))
        .map_err(|_| "its workspace lockfile is not readable".to_string())?;
    // Indexing runs `cargo metadata`, which rewrites a lockfile that no longer
    // matches its manifests, so the lockfile must be the one read before.
    if snapshots.workspace_lockfiles.get(&lockfile_path) != Some(&Some(lockfile.clone())) {
        return Err("its workspace lockfile changed on disk while the index was built".to_string());
    }
    // The lockfile must be the copy the change ends at, as for its own
    // attribution when the change includes it, and otherwise the checked-out
    // copy: a rewrite left in the working tree resolves packages the change
    // does not show.
    if snapshots.changed.contains_key(&lockfile_path) {
        compared_copies(options, repo_root, &lockfile_path, Some(&lockfile))
            .map_err(|reason| format!("its workspace lockfile cannot be compared: {reason}"))?;
    } else if file_at(repo_root, Some("HEAD"), &lockfile_path).as_deref() != Some(lockfile.as_str())
    {
        return Err("its workspace lockfile differs from the checked-out copy".to_string());
    }
    let change =
        dependency_change(&lockfile, &names).map_err(|uncertainty| uncertainty.to_string())?;
    let packages = members_reached(&metadata.packages, &workspace.path, workspace_root, &change)?;
    if packages.is_empty() && !change.changed_packages.is_empty() {
        return Err("its changes reach no indexed member of its workspace".to_string());
    }
    Ok(LockfileSelection {
        packages,
        changed_packages: names,
    })
}

/// Top-level manifest keys that configure the package a manifest declares.
/// The package owning the manifest is selected for them like any package
/// whose manifest changed.
const PACKAGE_MANIFEST_KEYS: &[&str] = &[
    "package",
    "lib",
    "bin",
    "example",
    "test",
    "bench",
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
    "target",
    "features",
    "badges",
    "lints",
];

/// The packages named by the `[workspace.dependencies]` entries that differ
/// between two copies of a workspace manifest, or why a difference outside
/// them and the root package's keys rules attribution out. An entry names its
/// package under `package`, or else under its own key. An added or removed
/// entry changes no build on its own: a member starts or stops inheriting it
/// only by changing its own manifest, which is an input of its own.
fn changed_workspace_dependencies(
    base: &str,
    head: &str,
) -> std::result::Result<BTreeSet<String>, String> {
    let parse = |manifest: &str| {
        toml::from_str::<toml::Table>(manifest).map_err(|_| "it does not parse".to_string())
    };
    let (mut base, mut head) = (parse(base)?, parse(head)?);
    let base_entries = take_workspace_dependencies(&mut base)?;
    let head_entries = take_workspace_dependencies(&mut head)?;
    strip_package_keys(&mut base);
    strip_package_keys(&mut head);
    if base != head {
        return Err("it changes more than [workspace.dependencies]".to_string());
    }
    let mut names = BTreeSet::new();
    for (key, base_entry) in &base_entries {
        let Some(head_entry) = head_entries.get(key) else {
            continue;
        };
        if base_entry == head_entry {
            continue;
        }
        for entry in [base_entry, head_entry] {
            let package = match entry {
                toml::Value::String(_) => Some(key.as_str()),
                toml::Value::Table(entry) => match entry.get("package") {
                    None => Some(key.as_str()),
                    Some(package) => package.as_str(),
                },
                _ => None,
            };
            let package = package
                .ok_or_else(|| format!("its workspace dependency {key} names no package"))?;
            names.insert(package.to_string());
        }
    }
    Ok(names)
}

/// Removes the keys that configure the package a manifest declares, keeping
/// whether it declares one and its `edition` and `resolver`, which set feature
/// resolution for the whole workspace.
fn strip_package_keys(manifest: &mut toml::Table) {
    let resolution = manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .map(|package| {
            package
                .iter()
                .filter(|(key, _)| matches!(key.as_str(), "edition" | "resolver"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<toml::Table>()
        });
    for key in PACKAGE_MANIFEST_KEYS {
        manifest.remove(*key);
    }
    if let Some(resolution) = resolution {
        manifest.insert("package".to_string(), toml::Value::Table(resolution));
    }
}

/// Whether two copies of a workspace manifest differ only in the keys of the
/// package at its root or in tables that apply only to builds rooted in its
/// workspace, so that a package another workspace builds by path is unaffected.
fn changes_only_local_tables(base: &str, head: &str) -> bool {
    let local = |manifest: &str| {
        let mut manifest = toml::from_str::<toml::Table>(manifest).ok()?;
        for key in PACKAGE_MANIFEST_KEYS
            .iter()
            .chain(&["profile", "patch", "replace"])
        {
            manifest.remove(*key);
        }
        if let Some(workspace) = manifest
            .get_mut("workspace")
            .and_then(toml::Value::as_table_mut)
        {
            for key in ["resolver", "default-members", "metadata"] {
                workspace.remove(key);
            }
        }
        Some(manifest)
    };
    matches!((local(base), local(head)), (Some(base), Some(head)) if base == head)
}

/// Removes a manifest's `[workspace.dependencies]` and returns its entries.
fn take_workspace_dependencies(
    manifest: &mut toml::Table,
) -> std::result::Result<toml::Table, String> {
    let Some(workspace) = manifest.get_mut("workspace") else {
        return Ok(toml::Table::new());
    };
    let workspace = workspace
        .as_table_mut()
        .ok_or("its [workspace] is not a table")?;
    match workspace.remove("dependencies") {
        None => Ok(toml::Table::new()),
        Some(toml::Value::Table(entries)) => Ok(entries),
        Some(_) => Err("its [workspace.dependencies] is not a table".to_string()),
    }
}

/// The indexed workspace whose root holds `path`, a file named `file_name`,
/// with that root relative to the repository.
fn workspace_rooted_at<'a>(
    options: &AffectedOptions,
    metadata: &IndexMetadata,
    path: &'a str,
    file_name: &str,
) -> std::result::Result<(AffectedWorkspace, &'a str), String> {
    // `cargo_input_kind` matches any name ending in `file_name`.
    let workspace_root = if path == file_name {
        ""
    } else {
        path.strip_suffix(file_name)
            .and_then(|directory| directory.strip_suffix('/'))
            .ok_or_else(|| format!("it is not named {file_name}"))?
    };
    let workspace = indexed_workspaces(metadata)
        .into_iter()
        .find(|workspace| {
            let workspace_path = repo_relative_workspace_path(&options.root, &workspace.path);
            workspace_path == workspace_root || (workspace_root.is_empty() && workspace_path == ".")
        })
        .ok_or("it is not at the root of an indexed workspace")?;
    Ok((workspace, workspace_root))
}

/// Why packages a file at the root of the workspace at `workspace_root`
/// affects cannot be told from the index, if they can't.
fn check_attributable(
    options: &AffectedOptions,
    repo_root: &Path,
    metadata: &IndexMetadata,
    path: &str,
    workspace_root: &str,
) -> std::result::Result<(), String> {
    // Sources are indexed only beneath the analysis root, so the packages
    // that embed the file are known only when the root takes in the whole
    // workspace.
    if !analysis_root_contains(&options.root, repo_root, workspace_root) {
        return Err("the analysis root does not contain its whole workspace".to_string());
    }
    // The index assigns packages to workspaces by directory, so it does not
    // place a member that lives elsewhere in this workspace.
    let workspace_manifest = Path::new(workspace_root).join("Cargo.toml");
    match fs::read_to_string(repo_root.join(workspace_manifest))
        .ok()
        .and_then(|manifest| workspace_lists_members_outside_its_directory(&manifest))
    {
        Some(false) => {}
        Some(true) => {
            return Err("its workspace has members outside the workspace directory".to_string());
        }
        None => return Err("its workspace manifest is not readable".to_string()),
    }
    // A source that embeds the file but that no package is known to compile
    // may be compiled by packages litmus cannot see.
    if metadata.source_dependencies.iter().any(|dependency| {
        dependency.origin == IncludeOrigin::File
            && dependency.target_path == path
            && packages_compiling(metadata, &dependency.source_path).is_empty()
    }) {
        return Err("a source file no known package compiles embeds it".to_string());
    }
    Ok(())
}

/// The copies of `path` to compare, each as `(base, head)`, given `head`, its
/// working-tree contents when the index was built.
fn compared_copies(
    options: &AffectedOptions,
    repo_root: &Path,
    path: &str,
    head: Option<&str>,
) -> std::result::Result<Vec<(String, String)>, String> {
    let head = head.ok_or("it is missing from the working tree")?;
    if fs::read_to_string(repo_root.join(path)).ok().as_deref() != Some(head) {
        return Err("it changed on disk while the index was built".to_string());
    }
    // Selected tests build the working tree, so its copy must be the one the
    // measured change ends at: an uncommitted or unstaged rewrite cannot
    // stand in for it.
    let mut heads = vec![head.to_string()];
    // The revision the checkout is compared against, when not the base.
    let mut checkout_base = None;
    let base_revision = match &options.change_source {
        Some(ChangeSource::Worktree) => "HEAD",
        Some(ChangeSource::Staged) => {
            if file_at(repo_root, None, path).as_deref() != Some(head) {
                return Err("the working-tree copy differs from the staged copy".to_string());
            }
            "HEAD"
        }
        Some(
            ChangeSource::Revisions {
                base,
                head: revision,
            }
            | ChangeSource::MergeBase {
                base,
                head: revision,
                ..
            },
        ) => {
            if file_at(repo_root, Some("HEAD"), path).as_deref() != Some(head) {
                return Err("the working-tree copy differs from the checked-out HEAD".to_string());
            }
            // The checkout may differ from the named head (CI commonly tests
            // a merge commit while naming the pull request's head), in which
            // case the file is attributed for both. A merge of the named head
            // is compared with the commit it merged into, so changes already
            // on that branch are not attributed to this one, and the named
            // head with the base, even when the merge took the named head's
            // copy: that copy can undo what the target branch changed.
            let requested = file_at(repo_root, Some(revision), path)
                .ok_or("the head revision has no readable copy")?;
            checkout_base = merge_target(repo_root, revision);
            if requested != head || checkout_base.is_some() {
                heads.push(requested);
            }
            base
        }
        _ => return Err("no base revision was given to compare it with".to_string()),
    };
    let base = file_at(repo_root, Some(base_revision), path)
        .ok_or("the base revision has no readable copy")?;
    // A file named as changed that is the same over the range was not changed
    // by what the range measures, so the range cannot explain it.
    if heads.iter().all(|head| *head == base) {
        return Err("it does not differ from the base revision".to_string());
    }
    let checkout_base = match checkout_base {
        Some(revision) => file_at(repo_root, Some(&revision), path)
            .ok_or("the merged-into revision has no readable copy")?,
        None => base.clone(),
    };
    Ok(heads
        .into_iter()
        .enumerate()
        .map(|(index, head)| {
            let base = if index == 0 { &checkout_base } else { &base };
            (base.clone(), head)
        })
        .collect())
}

/// The indexed packages of the workspace at `workspace_path` that a lockfile
/// change reaches, each flagged when its own locked entry changed. Workspaces
/// are told apart by path, because two can share a name. Fails when the
/// change reaches a package beneath `workspace_root` that the index files
/// under another workspace: a nested workspace can exclude such a package and
/// leave it a member of the outer one, which the index's directory-based
/// assignment cannot show.
fn members_reached(
    packages: &[PackageNode],
    workspace_path: &str,
    workspace_root: &str,
    change: &LockfileChange,
) -> std::result::Result<Vec<(String, bool)>, String> {
    let mut members = Vec::new();
    for package in packages
        .iter()
        .filter(|package| change.affected_path_packages.contains(&package.name))
    {
        if package.workspace_path == workspace_path {
            let changed = change.changed_path_packages.contains(&package.name);
            members.push((package.id.clone(), changed));
        } else if path_is_in_workspace(&package.root_path, workspace_root) {
            return Err(
                "it reaches a package beneath its workspace directory that is indexed under \
                 another workspace"
                    .to_string(),
            );
        }
    }
    Ok(members)
}

/// Whether the analysis root, a directory at or beneath the repository root,
/// contains `directory`, given relative to the repository.
fn analysis_root_contains(root: &Path, repo_root: &Path, directory: &str) -> bool {
    let (Ok(root), Ok(repo_root)) = (root.canonicalize(), repo_root.canonicalize()) else {
        return false;
    };
    root.strip_prefix(&repo_root)
        .is_ok_and(|root| path_is_in_workspace(directory, &normalize_path(&root.to_string_lossy())))
}

/// Whether a workspace manifest lists a member that may lie outside the
/// manifest's directory. Returns `None` when the manifest does not parse. A
/// package can only join a workspace from outside its directory by being
/// listed, so the member list is the whole answer. Any `..` counts, wherever
/// it appears: after a glob it can no longer be resolved by reading the
/// pattern.
fn workspace_lists_members_outside_its_directory(manifest: &str) -> Option<bool> {
    let manifest = toml::from_str::<toml::Table>(manifest).ok()?;
    let Some(members) = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
    else {
        return Some(false);
    };
    let mut outside = false;
    for member in members.as_array()? {
        outside |= Path::new(member.as_str()?)
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir));
    }
    Some(outside)
}

fn lockfile_reason(kind: &InputKind, selection: &LockfileSelection) -> String {
    const LISTED_CHANGES: usize = 10;
    let changed = &selection.changed_packages;
    let manifest = *kind == InputKind::CargoManifest;
    if changed.is_empty() {
        return if manifest {
            "workspace manifest changes leave every workspace dependency as it was, so they select \
             only the packages that own or read the manifest"
        } else {
            "lockfile changes leave every locked package as it was"
        }
        .to_string();
    }
    let mut listed = changed
        .iter()
        .take(LISTED_CHANGES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if changed.len() > LISTED_CHANGES {
        listed.push_str(&format!(", and {} more", changed.len() - LISTED_CHANGES));
    }
    if manifest {
        format!(
            "workspace dependency changes ({listed}) select the workspace packages whose locked \
             dependency closure contains a changed dependency"
        )
    } else {
        format!(
            "lockfile changes ({listed}) select the workspace packages whose locked dependency \
             closure contains a changed package"
        )
    }
}

fn insert_affected_workspace(ferris: &mut FerrisAffectedReport, workspace: AffectedWorkspace) {
    if !ferris
        .affected_workspaces
        .iter()
        .any(|existing| existing.name == workspace.name)
    {
        ferris.affected_workspaces.push(workspace.clone());
        ferris.affected_workspaces.sort();
    }
    if !ferris
        .directly_affected_workspaces
        .iter()
        .any(|existing| existing.name == workspace.name)
    {
        ferris.directly_affected_workspaces.push(workspace);
        ferris.directly_affected_workspaces.sort();
    }
}

fn options_config_path() -> PathBuf {
    PathBuf::from(crate::config::CONFIG_FILE_NAME)
}

fn workspace_uncertainty(
    affected_workspaces: &[AffectedWorkspace],
    root: &std::path::Path,
    unknown_files: &[String],
) -> Option<BTreeMap<String, Vec<String>>> {
    let mut unknown_files_by_workspace: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for unknown_file in unknown_files {
        let workspace = workspace_for_path(affected_workspaces, root, unknown_file)?;
        unknown_files_by_workspace
            .entry(workspace.name.clone())
            .or_default()
            .push(unknown_file.clone());
    }

    Some(unknown_files_by_workspace)
}

/// Every workspace the index knows about, whether or not ferris-wheel reported
/// it. Workspace-level inputs (lockfiles, workspace manifests, workspace data
/// directories) belong to a workspace without belonging to any package.
fn indexed_workspaces(metadata: &IndexMetadata) -> Vec<AffectedWorkspace> {
    metadata
        .packages
        .iter()
        .map(|package| AffectedWorkspace {
            name: package.workspace.clone(),
            path: package.workspace_path.clone(),
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn workspace_for_path<'a>(
    affected_workspaces: &'a [AffectedWorkspace],
    root: &std::path::Path,
    path: &str,
) -> Option<&'a AffectedWorkspace> {
    let normalized_path = normalize_path(path);
    affected_workspaces
        .iter()
        .filter_map(|workspace| {
            let workspace_path = repo_relative_workspace_path(root, &workspace.path);
            if path_is_in_workspace(&normalized_path, &workspace_path) {
                Some((workspace_path.len(), workspace))
            } else {
                None
            }
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, workspace)| workspace)
}

fn repo_relative_workspace_path(root: &std::path::Path, path: &str) -> String {
    let path = std::path::Path::new(path);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let relative = if path.is_absolute() {
        path.strip_prefix(&root).unwrap_or(path)
    } else {
        path
    };
    normalize_path(&relative.to_string_lossy())
}

fn normalize_path(path: &str) -> String {
    path.trim()
        .trim_start_matches("./")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

pub(crate) fn path_is_in_workspace(path: &str, workspace_path: &str) -> bool {
    workspace_path.is_empty()
        || workspace_path == "."
        || path == workspace_path
        || path.starts_with(&format!("{workspace_path}/"))
}

fn global_fail_wide_report(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
    diff: DiffResult,
    current_index: Option<IndexSummary>,
    reason: &str,
    cache_status: CacheStatus,
    base_index: Option<IndexReference>,
) -> Result<AffectedReport> {
    let ferris = runner.lineup(&options.root)?;
    let workspace_uncertainty = ferris
        .affected_workspaces
        .iter()
        .map(|workspace| (workspace.name.clone(), diff.unknown_files.clone()))
        .collect();
    let changed_file_paths = diff
        .changed_files
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    let test_selection = TestSelection::from_ferris(
        &ferris,
        reason,
        true,
        &workspace_uncertainty,
        &changed_file_paths,
    );
    Ok(report_from_ferris(ReportFromFerris {
        ferris,
        diff,
        reason,
        failed_wide: true,
        current_index,
        workspace_uncertainty,
        test_selection,
        cache_status,
        base_index,
        nextest_validation: NextestValidation::Skipped,
        configured_inputs: Vec::new(),
        input_explanations: Vec::new(),
        uncertain_packages: Vec::new(),
    }))
}

fn fail_wide_with_diff(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
    diff: DiffResult,
    current_index: Option<IndexSummary>,
    reason: &str,
    cache_status: CacheStatus,
    base_index: Option<IndexReference>,
) -> Result<AffectedReport> {
    global_fail_wide_report(
        options,
        runner,
        diff,
        current_index,
        reason,
        cache_status,
        base_index,
    )
}

struct ReportFromFerris<'a> {
    ferris: FerrisAffectedReport,
    diff: DiffResult,
    reason: &'a str,
    failed_wide: bool,
    current_index: Option<IndexSummary>,
    workspace_uncertainty: BTreeMap<String, Vec<String>>,
    test_selection: TestSelection,
    cache_status: CacheStatus,
    base_index: Option<IndexReference>,
    nextest_validation: NextestValidation,
    configured_inputs: Vec<ConfiguredInput>,
    input_explanations: Vec<InputExplanation>,
    uncertain_packages: Vec<UncertainPackageReport>,
}

fn report_from_ferris(input: ReportFromFerris<'_>) -> AffectedReport {
    let ReportFromFerris {
        ferris,
        diff,
        reason,
        failed_wide,
        current_index,
        workspace_uncertainty,
        test_selection,
        cache_status,
        base_index,
        nextest_validation,
        configured_inputs,
        input_explanations,
        uncertain_packages,
    } = input;
    let workspace_selections = workspace_selections(
        &ferris.affected_workspaces,
        &workspace_uncertainty,
        reason,
        failed_wide,
    );

    AffectedReport {
        schema_version: 1,
        nextest_validation,
        configured_inputs,
        input_explanations,
        affected_test_crates: test_selection.affected_test_crates,
        directly_affected_test_crates: test_selection.directly_affected_test_crates,
        selected_test_packages: test_selection.selected_test_packages,
        nextest_commands: test_selection.nextest_commands,
        test_selection_checks: test_selection.test_selection_checks,
        test_workspace_selections: test_selection.workspace_selections,
        test_selection_reason: test_selection.reason,
        test_failed_wide: test_selection.failed_wide,
        affected_crates: ferris.affected_crates,
        affected_workspaces: ferris.affected_workspaces,
        directly_affected_crates: ferris.directly_affected_crates,
        directly_affected_workspaces: ferris.directly_affected_workspaces,
        workspace_selections,
        changed_files: diff.changed_files,
        changed_items: diff.changed_items,
        unknown_files: diff.unknown_files,
        selection_reason: reason.to_string(),
        failed_wide,
        current_index,
        cache_status,
        base_index,
        uncertain_packages,
    }
}

fn workspace_selections(
    workspaces: &[AffectedWorkspace],
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    selection_reason: &str,
    global_failed_wide: bool,
) -> Vec<WorkspaceSelection> {
    workspaces
        .iter()
        .map(|workspace| {
            let unknown_files = workspace_uncertainty
                .get(&workspace.name)
                .cloned()
                .unwrap_or_default();
            let failed_wide = global_failed_wide || !unknown_files.is_empty();
            let reason = if global_failed_wide {
                selection_reason
            } else if failed_wide {
                REASON_WORKSPACE_INDEX_UNCERTAINTY
            } else {
                REASON_BUILD_FROM_FERRIS
            };
            WorkspaceSelection {
                workspace: workspace.clone(),
                failed_wide,
                selection_reason: reason.to_string(),
                unknown_files,
            }
        })
        .collect()
}

#[derive(Clone, Debug)]
struct TestSelection {
    affected_test_crates: Vec<AffectedCrate>,
    directly_affected_test_crates: Vec<String>,
    selected_test_packages: Vec<PackageSelectionReason>,
    nextest_commands: Vec<NextestCommand>,
    test_selection_checks: Vec<TestSelectionCheck>,
    workspace_selections: Vec<WorkspaceSelection>,
    reason: String,
    failed_wide: bool,
}

impl TestSelection {
    fn from_ferris(
        ferris: &FerrisAffectedReport,
        reason: &str,
        failed_wide: bool,
        workspace_uncertainty: &BTreeMap<String, Vec<String>>,
        changed_files: &[String],
    ) -> Self {
        let workspace_selections = workspace_selections(
            &ferris.affected_workspaces,
            workspace_uncertainty,
            reason,
            failed_wide,
        );
        let mut nextest_commands = if failed_wide {
            workspace_wide_nextest_commands(&ferris.affected_workspaces, reason, changed_files)
        } else {
            package_nextest_commands(&ferris.affected_crates, reason, changed_files)
        };
        apply_workspace_wide_commands(
            &mut nextest_commands,
            &ferris.affected_workspaces,
            &workspace_selections,
        );

        Self {
            affected_test_crates: ferris.affected_crates.clone(),
            directly_affected_test_crates: ferris.directly_affected_crates.clone(),
            selected_test_packages: package_selection_reasons(
                &ferris.affected_crates,
                reason,
                changed_files,
            ),
            test_selection_checks: Vec::new(),
            nextest_commands,
            workspace_selections,
            reason: reason.to_string(),
            failed_wide,
        }
    }
}

fn exclude_test_only_dependents(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    diff: &DiffResult,
) -> FerrisAffectedReport {
    // Test targets are not linked into the library that dependents consume, so
    // a package whose only changes are test sources cannot affect its
    // dependents. In a change that mixes production and test-only sources,
    // drop the dependents that only test-only packages reach; production
    // changes keep their full reverse closure.
    let production_package_ids = changed_production_package_ids(metadata, diff);
    if production_package_ids.is_empty() {
        return ferris.clone();
    }

    let mut propagating_package_ids = production_package_ids.clone();
    let mut test_only_package_ids = BTreeSet::new();
    for file in diff
        .changed_files
        .iter()
        .filter(|file| !diff.unknown_files.contains(&file.path))
        .filter(|file| !diff.inert_files.contains(&file.path))
    {
        if is_included_source(metadata, &file.path) {
            // Included sources change what every package compiling them builds.
            propagating_package_ids.extend(
                packages_compiling(metadata, &file.path)
                    .into_iter()
                    .map(|package| package.id.clone()),
            );
            continue;
        }
        let Some(package) = package_for_path(metadata, &file.path) else {
            continue;
        };
        if !propagating_package_ids.contains(&package.id) {
            test_only_package_ids.insert(package.id.clone());
        }
    }
    test_only_package_ids.retain(|package_id| !propagating_package_ids.contains(package_id));
    if test_only_package_ids.is_empty() {
        return ferris.clone();
    }

    let mut keep = propagating_package_ids.clone();
    for package_id in &propagating_package_ids {
        keep.extend(reverse_package_closure(metadata, package_id));
    }
    let mut dropped = BTreeSet::new();
    for package_id in &test_only_package_ids {
        dropped.extend(reverse_package_closure(metadata, package_id));
    }
    dropped.retain(|package_id| {
        !keep.contains(package_id) && !test_only_package_ids.contains(package_id)
    });
    if dropped.is_empty() {
        return ferris.clone();
    }

    let packages_by_id = package_by_id(metadata);
    let dropped_names = dropped
        .iter()
        .filter_map(|package_id| {
            packages_by_id
                .get(package_id)
                .map(|package| (package.workspace.clone(), package.name.clone()))
        })
        .collect::<BTreeSet<_>>();
    let dropped_leaf_names = dropped_names
        .iter()
        .map(|(_, name)| name.clone())
        .collect::<BTreeSet<_>>();

    let mut filtered = ferris.clone();
    filtered
        .affected_crates
        .retain(|krate| !dropped_names.contains(&(krate.workspace.clone(), krate.name.clone())));
    filtered
        .directly_affected_crates
        .retain(|name| !dropped_leaf_names.contains(name));
    filtered
}

/// Build scripts and manifest edits that touch features, dependencies, targets,
/// profiles, or workspace inheritance change the artifact dependents compile
/// against, so narrowing those changes to the owning package is unsafe. Edits
/// confined to inert metadata stay package-local.
fn package_build_inputs_propagate(
    metadata: &IndexMetadata,
    changed_files: &[ChangedFileInput],
) -> bool {
    let root = Path::new(&metadata.repo_root_hint);
    changed_files.iter().any(|file| {
        let Some((kind, _)) = cargo_input_kind(&file.path) else {
            return false;
        };
        match kind {
            InputKind::BuildScript => true,
            InputKind::CargoManifest => !manifest_edit_is_inert(
                fs::read_to_string(root.join(&file.path)).ok().as_deref(),
                &file.ranges,
            ),
            _ => false,
        }
    })
}

/// Manifest keys that cannot change what dependents compile. Keys Cargo hands
/// to compiled code as `CARGO_PKG_*` variables (`description`, `authors`,
/// `license`, `repository`, and the like) are not among them, since code and
/// macros can read them. Unrecognized tables and keys count as semantic, so
/// unknown edits widen instead of narrowing.
const INERT_MANIFEST_KEYS: &[&str] = &["categories", "documentation", "keywords", "publish"];

/// Whether two copies of a manifest differ only in inert package metadata:
/// the `[package]` keys in [`INERT_MANIFEST_KEYS`] and `[package.metadata]`.
/// A copy that does not parse counts as a semantic difference.
fn manifest_difference_is_inert(base: &str, head: &str) -> bool {
    let semantic = |manifest: &str| {
        let mut manifest = toml::from_str::<toml::Table>(manifest).ok()?;
        if let Some(package) = manifest
            .get_mut("package")
            .and_then(toml::Value::as_table_mut)
        {
            package.retain(|key, _| key != "metadata" && !INERT_MANIFEST_KEYS.contains(&key));
        }
        Some(manifest)
    };
    matches!((semantic(base), semantic(head)), (Some(base), Some(head)) if base == head)
}

fn manifest_edit_is_inert(contents: Option<&str>, ranges: &[ChangedLineRange]) -> bool {
    let (Some(contents), false) = (contents, ranges.is_empty()) else {
        return false;
    };
    let mut table = String::new();
    for (offset, line) in contents.lines().enumerate() {
        let line_number = offset + 1;
        let changed = ranges
            .iter()
            .any(|range| range.start_line <= line_number && line_number <= range.end_line);
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            table = trimmed.trim_matches(['[', ']']).trim().to_string();
            if changed && table != "package" && !table.starts_with("package.metadata") {
                return false;
            }
            continue;
        }
        if !changed {
            continue;
        }
        if table.starts_with("package.metadata") {
            continue;
        }
        if table != "package" {
            return false;
        }
        let key = trimmed.split('=').next().unwrap_or_default().trim();
        if !INERT_MANIFEST_KEYS.contains(&key) {
            return false;
        }
    }
    true
}

/// A changed file that is included (`include!`, `include_str!`,
/// `include_bytes!`), mounted through `#[path]`, or compiled by a package other
/// than the one whose directory holds it changes what those packages compile,
/// so narrowing based on the file's own target is unsafe.
fn is_included_source(metadata: &IndexMetadata, path: &str) -> bool {
    let owner = package_for_path(metadata, path);
    is_included_by_index(metadata, path)
        || metadata.compilation.readers(path).is_some_and(|readers| {
            readers.reaches.iter().any(|reach| {
                matches!(
                    reach,
                    Reach::PathModule | Reach::Include | Reach::IncludedData
                )
            }) || readers
                .package_ids
                .iter()
                .any(|id| owner.is_none_or(|owner| owner.id != *id))
        })
}

fn any_included_source(metadata: &IndexMetadata, paths: &[&str]) -> bool {
    paths.iter().any(|path| is_included_source(metadata, path))
}

fn select_test_crates(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    diff: &DiffResult,
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    changed_file_inputs: &[ChangedFileInput],
) -> TestSelection {
    select_test_crates_with_configured_inputs(
        metadata,
        ferris,
        diff,
        workspace_uncertainty,
        changed_file_inputs,
        false,
    )
}

fn select_test_crates_with_configured_inputs(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    diff: &DiffResult,
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    changed_file_inputs: &[ChangedFileInput],
    keep_ferris_selection: bool,
) -> TestSelection {
    let known_changed_paths = diff
        .changed_files
        .iter()
        .filter(|file| !diff.unknown_files.contains(&file.path))
        .filter(|file| !diff.inert_files.contains(&file.path))
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    let known_changed_path_strings = known_changed_paths
        .iter()
        .map(|path| (*path).to_string())
        .collect::<Vec<_>>();
    let changed_packages = known_changed_paths
        .iter()
        .flat_map(|path| packages_reading(metadata, path))
        .map(|package| package.id.clone())
        .collect::<BTreeSet<_>>();
    let test_source_packages = known_changed_paths
        .iter()
        .filter(|path| is_test_source_path(metadata, path))
        .filter_map(|path| package_for_path(metadata, path))
        .map(|package| package.id.clone())
        .collect::<BTreeSet<_>>();
    let changed_production_packages = changed_production_package_ids(metadata, diff);
    if keep_ferris_selection {
        return TestSelection::from_ferris(
            ferris,
            REASON_TEST_FERRIS_DAG,
            false,
            workspace_uncertainty,
            &known_changed_path_strings,
        );
    }
    let module_test_commands = module_test_commands(metadata, changed_file_inputs);
    if !module_test_commands.is_empty() {
        let module_package_ids = package_ids_for_commands(metadata, &module_test_commands);
        if module_test_commands.len() > max_module_commands(&module_package_ids) {
            return package_local_test_selection(
                metadata,
                ferris,
                &module_package_ids,
                workspace_uncertainty,
                REASON_TEST_MODULES,
                &known_changed_path_strings,
            );
        }
        return command_test_selection(
            metadata,
            ferris,
            workspace_uncertainty,
            module_test_commands,
            REASON_TEST_MODULES,
            &known_changed_path_strings,
        );
    }

    let included_source_changes = any_included_source(metadata, &known_changed_paths);
    let test_target_commands = test_target_commands(metadata, changed_file_inputs);
    if !test_target_commands.is_empty()
        && all_known_changes_are_test_sources(metadata, changed_file_inputs)
        && !included_source_changes
    {
        return command_test_selection(
            metadata,
            ferris,
            workspace_uncertainty,
            test_target_commands,
            REASON_TEST_TARGET,
            &known_changed_path_strings,
        );
    }

    if !changed_packages.is_empty()
        && changed_packages == test_source_packages
        && changed_production_packages.is_empty()
        && !included_source_changes
    {
        return package_local_test_selection(
            metadata,
            ferris,
            &test_source_packages,
            workspace_uncertainty,
            REASON_TEST_SOURCE_PACKAGE,
            &known_changed_path_strings,
        );
    }

    if !changed_packages.is_empty()
        && !included_source_changes
        && metadata.compilation.uncertain.is_empty()
        && known_changed_paths.iter().all(|path| {
            // Known Cargo inputs are not necessarily package-local inputs.
            is_package_metadata_or_build_file(metadata, path)
                && !matches!(cargo_input_kind(path), Some((InputKind::CargoLock, _)))
        })
        && !package_build_inputs_propagate(metadata, changed_file_inputs)
    {
        return package_local_test_selection(
            metadata,
            ferris,
            &changed_packages,
            workspace_uncertainty,
            REASON_TEST_PACKAGE_METADATA,
            &known_changed_path_strings,
        );
    }

    let selection_is_only_bin_entrypoints = !changed_packages.is_empty()
        && !included_source_changes
        && known_changed_paths
            .iter()
            .all(|path| bin_entrypoint_package(metadata, path).is_some());
    if !selection_is_only_bin_entrypoints {
        // Do not infer that production behavior is package-local from item visibility
        // or an unchanged Rust signature. Private code can be reached through
        // public callers, and downstream tests can observe that behavior. Trait
        // implementations, macro expansion, build output, and generated code
        // make a syntax-only proof even less reliable.
        return TestSelection::from_ferris(
            ferris,
            REASON_TEST_FERRIS_DAG,
            false,
            workspace_uncertainty,
            &known_changed_path_strings,
        );
    }

    let bin_entrypoint_packages = known_changed_paths
        .iter()
        .filter_map(|path| bin_entrypoint_package(metadata, path))
        .collect::<BTreeSet<_>>();
    package_local_test_selection(
        metadata,
        ferris,
        &bin_entrypoint_packages,
        workspace_uncertainty,
        REASON_TEST_BIN_PACKAGE,
        &known_changed_path_strings,
    )
}

fn package_local_test_selection(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    package_ids: &BTreeSet<String>,
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    reason: &str,
    changed_files: &[String],
) -> TestSelection {
    let packages_by_id = metadata
        .packages
        .iter()
        .map(|package| (package.id.clone(), package))
        .collect::<BTreeMap<_, _>>();
    let directly_affected = package_ids
        .iter()
        .filter_map(|package_id| packages_by_id.get(package_id).copied())
        .map(affected_crate_for_package)
        .collect::<Vec<_>>();
    let directly_affected_test_crates = directly_affected
        .iter()
        .map(|krate| krate.name.clone())
        .collect();
    let workspace_coverage = workspace_coverage_for_crates(metadata, ferris, &directly_affected);
    let mut workspace_selections = workspace_selections(
        &workspace_coverage.all_workspaces,
        workspace_uncertainty,
        reason,
        false,
    );
    mark_missing_owned_workspaces_wide(
        &mut workspace_selections,
        &workspace_coverage.missing_owned_workspaces,
    );
    let mut nextest_commands = package_nextest_commands(&directly_affected, reason, changed_files);
    apply_workspace_wide_commands(
        &mut nextest_commands,
        &workspace_coverage.all_workspaces,
        &workspace_selections,
    );

    TestSelection {
        selected_test_packages: package_selection_reasons(
            &directly_affected,
            reason,
            changed_files,
        ),
        nextest_commands,
        test_selection_checks: Vec::new(),
        affected_test_crates: directly_affected,
        directly_affected_test_crates,
        workspace_selections,
        reason: reason.to_string(),
        failed_wide: false,
    }
}

fn command_test_selection(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    mut commands: Vec<NextestCommand>,
    reason: &str,
    changed_files: &[String],
) -> TestSelection {
    let affected_test_crates = crates_for_commands(ferris, metadata, &commands);
    let workspace_coverage = workspace_coverage_for_crates(metadata, ferris, &affected_test_crates);
    let mut workspace_selections = workspace_selections(
        &workspace_coverage.all_workspaces,
        workspace_uncertainty,
        reason,
        false,
    );
    mark_missing_owned_workspaces_wide(
        &mut workspace_selections,
        &workspace_coverage.missing_owned_workspaces,
    );
    apply_workspace_wide_commands(
        &mut commands,
        &workspace_coverage.all_workspaces,
        &workspace_selections,
    );

    TestSelection {
        directly_affected_test_crates: affected_test_crates
            .iter()
            .map(|krate| krate.name.clone())
            .collect(),
        selected_test_packages: package_selection_reasons(
            &affected_test_crates,
            reason,
            changed_files,
        ),
        nextest_commands: commands,
        test_selection_checks: Vec::new(),
        affected_test_crates,
        workspace_selections,
        reason: reason.to_string(),
        failed_wide: false,
    }
}

struct WorkspaceCoverage {
    all_workspaces: Vec<AffectedWorkspace>,
    missing_owned_workspaces: Vec<AffectedWorkspace>,
}

fn workspace_coverage_for_crates(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    crates: &[AffectedCrate],
) -> WorkspaceCoverage {
    let selected_workspaces = workspaces_for_crates(metadata, crates);
    let ferris_workspace_names = ferris
        .affected_workspaces
        .iter()
        .map(|workspace| workspace.name.clone())
        .collect::<BTreeSet<_>>();
    let missing_owned_workspaces = selected_workspaces
        .into_iter()
        .filter(|workspace| !ferris_workspace_names.contains(&workspace.name))
        .collect::<Vec<_>>();
    let all_workspaces = affected_workspaces_with_extra(
        &ferris.affected_workspaces,
        missing_owned_workspaces.clone(),
    );

    WorkspaceCoverage {
        all_workspaces,
        missing_owned_workspaces,
    }
}

fn mark_missing_owned_workspaces_wide(
    workspace_selections: &mut [WorkspaceSelection],
    missing_workspaces: &[AffectedWorkspace],
) {
    if missing_workspaces.is_empty() {
        return;
    }
    let missing_names = missing_workspaces
        .iter()
        .map(|workspace| workspace.name.clone())
        .collect::<BTreeSet<_>>();
    for selection in workspace_selections {
        if missing_names.contains(&selection.workspace.name) {
            selection.failed_wide = true;
            selection.selection_reason = "owning package workspace was not selected by ferris; \
                                          running full workspace tests"
                .to_string();
        }
    }
}

fn apply_test_selection_self_checks(
    metadata: &IndexMetadata,
    ferris: &FerrisAffectedReport,
    diff: &DiffResult,
    workspace_uncertainty: &BTreeMap<String, Vec<String>>,
    test_selection: &mut TestSelection,
) {
    if test_selection.reason != REASON_TEST_FERRIS_DAG
        && test_selection.reason != REASON_TEST_SOURCE_PACKAGE
    {
        return;
    }

    let production_package_ids = changed_production_package_ids(metadata, diff);
    if production_package_ids.is_empty() {
        return;
    }

    let packages_by_id = package_by_id(metadata);
    let packages_by_ref = package_by_ref(metadata);
    let selected = selected_test_package_refs(&test_selection.affected_test_crates);

    let mut checks = Vec::new();
    let mut missing_workspaces = BTreeSet::<AffectedWorkspace>::new();
    for package_id in production_package_ids {
        let Some(package) = packages_by_id.get(&package_id) else {
            continue;
        };
        let expected_dependents = expected_dependent_refs(metadata, &packages_by_id, &package_id);
        let selected_dependents = selected_dependent_refs(&expected_dependents, &selected);
        let missing_dependents = expected_dependents
            .difference(&selected_dependents)
            .cloned()
            .collect::<Vec<_>>();
        missing_workspaces.extend(missing_dependent_workspaces(
            &missing_dependents,
            &packages_by_ref,
        ));
        let result = if missing_dependents.is_empty() {
            "ok"
        } else {
            "missing_dependents"
        };
        checks.push(TestSelectionCheck {
            changed_package: package_ref_for_package(package),
            expected_dependents: expected_dependents.into_iter().collect(),
            selected_dependents: selected_dependents.into_iter().collect(),
            missing_dependents,
            result: result.to_string(),
        });
    }

    let missing_count = checks
        .iter()
        .map(|check| check.missing_dependents.len())
        .sum::<usize>();
    let wide_workspace_names = missing_dependent_workspace_names(&checks);
    test_selection.test_selection_checks = checks;
    if missing_count == 0 {
        return;
    }

    test_selection.reason = REASON_TEST_SELF_CHECK_FAILED.to_string();
    let changed_files = diff
        .changed_files
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    let self_check_workspaces = affected_workspaces_with_extra(
        &ferris.affected_workspaces,
        missing_workspaces.into_iter().collect(),
    );
    let mut workspace_selections = workspace_selections(
        &self_check_workspaces,
        workspace_uncertainty,
        REASON_TEST_FERRIS_DAG,
        false,
    );
    for selection in &mut workspace_selections {
        if wide_workspace_names.contains(&selection.workspace.name) {
            selection.failed_wide = true;
            selection.selection_reason = REASON_TEST_SELF_CHECK_FAILED.to_string();
        }
    }
    test_selection.failed_wide = workspace_selections
        .iter()
        .all(|selection| selection.failed_wide);

    let self_check_crates = crates_for_self_check(
        metadata,
        &test_selection.affected_test_crates,
        &workspace_selections,
    );
    let mut nextest_commands = package_nextest_commands_excluding_workspaces(
        &self_check_crates,
        REASON_TEST_FERRIS_DAG,
        &changed_files,
        &wide_workspace_names,
    );
    apply_workspace_wide_commands(
        &mut nextest_commands,
        &self_check_workspaces,
        &workspace_selections,
    );

    test_selection.nextest_commands = nextest_commands;
    test_selection.affected_test_crates = self_check_crates;
    test_selection.directly_affected_test_crates = test_selection
        .affected_test_crates
        .iter()
        .map(|krate| krate.name.clone())
        .collect();
    test_selection.selected_test_packages = package_selection_reasons(
        &test_selection.affected_test_crates,
        REASON_TEST_SELF_CHECK_FAILED,
        &changed_files,
    );
    test_selection.workspace_selections = workspace_selections;
}

fn missing_dependent_workspace_names(checks: &[TestSelectionCheck]) -> BTreeSet<String> {
    checks
        .iter()
        .flat_map(|check| check.missing_dependents.iter())
        .map(|package| package.workspace.clone())
        .collect()
}

fn crates_for_self_check(
    metadata: &IndexMetadata,
    selected_crates: &[AffectedCrate],
    workspace_selections: &[WorkspaceSelection],
) -> Vec<AffectedCrate> {
    let mut crates_by_key = selected_crates
        .iter()
        .map(|krate| ((krate.workspace.clone(), krate.name.clone()), krate.clone()))
        .collect::<BTreeMap<_, _>>();
    for selection in workspace_selections {
        if !selection.failed_wide {
            continue;
        }
        for krate in crates_for_workspaces(
            metadata,
            std::slice::from_ref(&selection.workspace),
            &selection.selection_reason,
        ) {
            crates_by_key.insert((krate.workspace.clone(), krate.name.clone()), krate);
        }
    }
    crates_by_key.into_values().collect()
}

fn package_nextest_commands_excluding_workspaces(
    crates: &[AffectedCrate],
    reason: &str,
    changed_files: &[String],
    workspace_names: &BTreeSet<String>,
) -> Vec<NextestCommand> {
    package_nextest_commands_for_crates(
        crates
            .iter()
            .filter(|krate| !workspace_names.contains(&krate.workspace)),
        reason,
        changed_files,
    )
}

fn package_by_id(metadata: &IndexMetadata) -> BTreeMap<String, &PackageNode> {
    metadata
        .packages
        .iter()
        .map(|package| (package.id.clone(), package))
        .collect()
}

fn package_by_ref(metadata: &IndexMetadata) -> BTreeMap<PackageRef, &PackageNode> {
    metadata
        .packages
        .iter()
        .map(|package| (package_ref_for_package(package), package))
        .collect()
}

fn selected_test_package_refs(crates: &[AffectedCrate]) -> BTreeSet<PackageRef> {
    crates
        .iter()
        .map(|krate| package_ref(krate.workspace.clone(), krate.name.clone()))
        .collect()
}

fn expected_dependent_refs(
    metadata: &IndexMetadata,
    packages_by_id: &BTreeMap<String, &PackageNode>,
    package_id: &str,
) -> BTreeSet<PackageRef> {
    reverse_package_closure(metadata, package_id)
        .into_iter()
        .filter_map(|id| {
            packages_by_id
                .get(&id)
                .map(|package| package_ref_for_package(package))
        })
        .collect()
}

fn selected_dependent_refs(
    expected_dependents: &BTreeSet<PackageRef>,
    selected_packages: &BTreeSet<PackageRef>,
) -> BTreeSet<PackageRef> {
    expected_dependents
        .intersection(selected_packages)
        .cloned()
        .collect()
}

fn missing_dependent_workspaces(
    missing_dependents: &[PackageRef],
    packages_by_ref: &BTreeMap<PackageRef, &PackageNode>,
) -> BTreeSet<AffectedWorkspace> {
    missing_dependents
        .iter()
        .filter_map(|missing| {
            packages_by_ref
                .get(missing)
                .map(|package| affected_workspace_for_package(package))
        })
        .collect()
}

fn affected_workspaces_with_extra(
    workspaces: &[AffectedWorkspace],
    extra: Vec<AffectedWorkspace>,
) -> Vec<AffectedWorkspace> {
    // Workspace identity is its name: ferris-wheel reports absolute paths
    // while the index reports workspace-relative ones, so path equality cannot
    // be used to merge the two sources.
    let mut seen = BTreeSet::new();
    let mut merged = Vec::new();
    for workspace in workspaces.iter().chain(extra.iter()) {
        if seen.insert(workspace.name.clone()) {
            merged.push(workspace.clone());
        }
    }
    merged
}

fn affected_workspace_for_package(package: &PackageNode) -> AffectedWorkspace {
    AffectedWorkspace {
        name: package.workspace.clone(),
        path: package.workspace_path.clone(),
    }
}

fn affected_crate_for_package(package: &PackageNode) -> AffectedCrate {
    AffectedCrate {
        name: package.name.clone(),
        workspace: package.workspace.clone(),
        is_directly_affected: true,
        is_standalone: package.workspace == package.name
            && package.workspace_path == package.root_path,
    }
}

fn workspaces_for_crates(
    metadata: &IndexMetadata,
    crates: &[AffectedCrate],
) -> Vec<AffectedWorkspace> {
    let selected = crates
        .iter()
        .map(|krate| (krate.workspace.clone(), krate.name.clone()))
        .collect::<BTreeSet<_>>();
    metadata
        .packages
        .iter()
        .filter(|package| selected.contains(&(package.workspace.clone(), package.name.clone())))
        .map(affected_workspace_for_package)
        .collect()
}

fn crates_for_workspaces(
    metadata: &IndexMetadata,
    workspaces: &[AffectedWorkspace],
    reason: &str,
) -> Vec<AffectedCrate> {
    let workspace_names = workspaces
        .iter()
        .map(|workspace| workspace.name.clone())
        .collect::<BTreeSet<_>>();
    metadata
        .packages
        .iter()
        .filter(|package| workspace_names.contains(&package.workspace))
        .map(|package| AffectedCrate {
            is_directly_affected: reason == REASON_TEST_SELF_CHECK_FAILED,
            ..affected_crate_for_package(package)
        })
        .collect()
}

fn changed_production_package_ids(metadata: &IndexMetadata, diff: &DiffResult) -> BTreeSet<String> {
    diff.changed_files
        .iter()
        .filter(|file| !diff.unknown_files.contains(&file.path))
        .filter(|file| !diff.inert_files.contains(&file.path))
        .flat_map(|file| {
            let owner = package_for_path(metadata, &file.path);
            if owner.is_some_and(|owner| {
                is_test_source_path(metadata, &file.path)
                    || bin_entrypoint_package(metadata, &file.path).as_deref() == Some(&owner.id)
            }) {
                return Vec::new();
            }
            packages_reading(metadata, &file.path)
                .into_iter()
                .map(|package| package.id.clone())
                .collect()
        })
        .collect()
}

fn reverse_package_closure(metadata: &IndexMetadata, package_id: &str) -> BTreeSet<String> {
    let mut reverse_dependencies = BTreeMap::<String, Vec<String>>::new();
    for dependency in &metadata.package_dependencies {
        reverse_dependencies
            .entry(dependency.depends_on_package_id.clone())
            .or_default()
            .push(dependency.package_id.clone());
    }

    let mut visited = BTreeSet::from([package_id.to_string()]);
    let mut pending = vec![package_id.to_string()];
    while let Some(current) = pending.pop() {
        for dependent in reverse_dependencies.get(&current).into_iter().flatten() {
            if visited.insert(dependent.clone()) {
                pending.push(dependent.clone());
            }
        }
    }
    visited
}

fn package_ref_for_package(package: &PackageNode) -> PackageRef {
    package_ref(package.workspace.clone(), package.name.clone())
}

fn package_ref(workspace: String, name: String) -> PackageRef {
    PackageRef { name, workspace }
}

fn module_test_commands(
    metadata: &IndexMetadata,
    changed_files: &[ChangedFileInput],
) -> Vec<NextestCommand> {
    let mut modules = BTreeMap::<(String, String, String), Vec<String>>::new();
    for changed_file in changed_files {
        if changed_file.ranges.is_empty() {
            return Vec::new();
        }
        let Some(package) = package_for_path(metadata, &changed_file.path) else {
            return Vec::new();
        };
        if !is_package_src_path(package, &changed_file.path)
            || is_included_source(metadata, &changed_file.path)
        {
            return Vec::new();
        }
        let Some(module_filters) =
            changed_test_module_filters(metadata, &changed_file.path, &changed_file.ranges)
        else {
            return Vec::new();
        };
        for module_filter in module_filters {
            modules
                .entry((
                    package.workspace.clone(),
                    package.name.clone(),
                    module_filter,
                ))
                .or_default()
                .push(changed_file.path.clone());
        }
    }

    modules
        .into_iter()
        .map(
            |((workspace, package, module_filter), changed_files)| NextestCommand {
                args: vec!["-p".to_string(), package, module_filter.clone()],
                ..nextest_command(
                    workspace,
                    NextestCommandMode::Module,
                    REASON_TEST_MODULES,
                    changed_files,
                    Some(module_filter),
                )
            },
        )
        .collect()
}

fn test_target_commands(
    metadata: &IndexMetadata,
    changed_files: &[ChangedFileInput],
) -> Vec<NextestCommand> {
    let mut commands = Vec::new();
    for changed_file in changed_files {
        let Some((package, target)) = test_target_for_path(metadata, &changed_file.path) else {
            continue;
        };
        let args = vec![
            "-p".to_string(),
            package.name.clone(),
            "--test".to_string(),
            target.name.clone(),
        ];
        commands.push(NextestCommand {
            args,
            ..nextest_command(
                package.workspace.clone(),
                NextestCommandMode::TestTarget,
                REASON_TEST_TARGET,
                vec![changed_file.path.clone()],
                None,
            )
        });
    }
    commands
}

fn nextest_command(
    workspace: String,
    mode: NextestCommandMode,
    reason: &str,
    changed_files: Vec<String>,
    module_filter: Option<String>,
) -> NextestCommand {
    NextestCommand {
        workspace,
        args: Vec::new(),
        mode,
        module_filter,
        widened_from: None,
        matched_tests: Vec::new(),
        reason: reason.to_string(),
        changed_files,
    }
}

fn changed_test_module_filters(
    metadata: &IndexMetadata,
    path: &str,
    ranges: &[ChangedLineRange],
) -> Option<Vec<String>> {
    if ranges.is_empty() {
        return None;
    }
    let file = files_by_path(metadata).get(path).copied()?;
    let mut selected = BTreeSet::new();
    for range in ranges {
        let module = metadata
            .items
            .iter()
            .filter(|item| item.file_id == file.id && item.is_test && item.kind == ItemKind::Mod)
            .filter(|item| item_fully_contains_range(item, range))
            .max_by_key(|item| item.name.len())?;
        selected.insert(module_filter(metadata, path, &module.name));
    }
    Some(selected.into_iter().collect())
}

fn item_fully_contains_range(item: &ItemNode, range: &ChangedLineRange) -> bool {
    item.span.start_line <= range.start_line && item.span.end_line >= range.end_line
}

fn module_filter(metadata: &IndexMetadata, path: &str, module_name: &str) -> String {
    let Some(package) = package_for_path(metadata, path) else {
        return module_name.to_string();
    };
    let Some(module_path) =
        package_relative_path(package, path).and_then(|path| path.strip_prefix("src/"))
    else {
        return module_name.to_string();
    };
    let module_path = module_path.trim_end_matches(".rs");
    let module_path = if module_path == "lib" || module_path == "main" {
        ""
    } else {
        module_path
            .trim_end_matches("/mod")
            .trim_end_matches("/lib")
            .trim_end_matches("/main")
    }
    .replace('/', "::");
    if module_path.is_empty() {
        module_name.to_string()
    } else {
        format!("{module_path}::{module_name}")
    }
}

fn package_ids_for_commands(
    metadata: &IndexMetadata,
    commands: &[NextestCommand],
) -> BTreeSet<String> {
    command_package_names(commands)
        .into_iter()
        .filter_map(|(workspace, package_name)| {
            metadata
                .packages
                .iter()
                .find(|package| package.workspace == workspace && package.name == package_name)
                .map(|package| package.id.clone())
        })
        .collect()
}

fn command_package_names(commands: &[NextestCommand]) -> BTreeSet<(String, String)> {
    commands
        .iter()
        .filter_map(|command| {
            let package_name = package_arg(&command.args)?;
            Some((command.workspace.clone(), package_name))
        })
        .collect()
}

fn max_module_commands(package_ids: &BTreeSet<String>) -> usize {
    package_ids.len().max(1) * 8
}

fn all_known_changes_are_test_sources(
    metadata: &IndexMetadata,
    changed_files: &[ChangedFileInput],
) -> bool {
    !changed_files.is_empty()
        && changed_files
            .iter()
            .all(|file| is_test_source_path(metadata, &file.path))
}

fn crates_for_commands(
    ferris: &FerrisAffectedReport,
    metadata: &IndexMetadata,
    commands: &[NextestCommand],
) -> Vec<AffectedCrate> {
    let package_names = command_package_names(commands);
    let mut selected = ferris
        .affected_crates
        .iter()
        .filter(|krate| package_names.contains(&(krate.workspace.clone(), krate.name.clone())))
        .cloned()
        .collect::<Vec<_>>();
    let existing = selected
        .iter()
        .map(|krate| (krate.workspace.clone(), krate.name.clone()))
        .collect::<BTreeSet<_>>();
    selected.extend(package_names.into_iter().filter_map(|(workspace, name)| {
        if existing.contains(&(workspace.clone(), name.clone())) {
            return None;
        }
        metadata
            .packages
            .iter()
            .any(|package| package.workspace == workspace && package.name == name)
            .then_some(AffectedCrate {
                name,
                workspace,
                is_directly_affected: true,
                is_standalone: false,
            })
    }));
    selected
}

fn package_nextest_commands(
    crates: &[AffectedCrate],
    reason: &str,
    changed_files: &[String],
) -> Vec<NextestCommand> {
    package_nextest_commands_for_crates(crates.iter(), reason, changed_files)
}

fn package_nextest_commands_for_crates<'a>(
    crates: impl IntoIterator<Item = &'a AffectedCrate>,
    reason: &str,
    changed_files: &[String],
) -> Vec<NextestCommand> {
    let mut packages_by_workspace = BTreeMap::<String, BTreeSet<String>>::new();
    for krate in crates {
        packages_by_workspace
            .entry(krate.workspace.clone())
            .or_default()
            .insert(krate.name.clone());
    }

    packages_by_workspace
        .into_iter()
        .map(|(workspace, packages)| NextestCommand {
            args: packages
                .into_iter()
                .flat_map(|package| ["-p".to_string(), package])
                .collect(),
            ..nextest_command(
                workspace,
                NextestCommandMode::Package,
                reason,
                changed_files.to_vec(),
                None,
            )
        })
        .collect()
}

fn validate_nextest_commands(
    options: &AffectedOptions,
    workspaces: &[AffectedWorkspace],
    test_selection: &mut TestSelection,
    nextest: &impl NextestRunner,
) {
    let workspace_paths = workspaces
        .iter()
        .map(|workspace| (workspace.name.clone(), workspace.path.clone()))
        .collect::<BTreeMap<_, _>>();
    for command in &mut test_selection.nextest_commands {
        if command.mode != NextestCommandMode::Module {
            continue;
        }
        let Some(workspace_path) = workspace_paths.get(&command.workspace) else {
            widen_module_command(command);
            continue;
        };
        match nextest.list_tests(&options.root, workspace_path, &command.args) {
            Ok(matches) if !matches.is_empty() => command.matched_tests = matches,
            Ok(_) | Err(_) => widen_module_command(command),
        }
    }
    apply_workspace_wide_commands(
        &mut test_selection.nextest_commands,
        workspaces,
        &test_selection.workspace_selections,
    );
}

fn widen_module_command(command: &mut NextestCommand) {
    let Some(package) = package_arg(&command.args) else {
        command.args.clear();
        command.widened_from = Some(command.mode.clone());
        command.mode = NextestCommandMode::WorkspaceWide;
        command.module_filter = None;
        command.reason =
            "module filter validation failed; running full workspace tests".to_string();
        return;
    };
    command.args = vec!["-p".to_string(), package];
    command.widened_from = Some(command.mode.clone());
    command.mode = NextestCommandMode::Package;
    command.module_filter = None;
    command.matched_tests.clear();
    command.reason =
        "module filter validation matched no tests; widening to package tests".to_string();
}

fn package_arg(args: &[String]) -> Option<String> {
    args.windows(2)
        .find(|window| window[0] == "-p")
        .map(|window| window[1].clone())
}

fn apply_workspace_wide_commands(
    commands: &mut Vec<NextestCommand>,
    workspaces: &[AffectedWorkspace],
    selections: &[WorkspaceSelection],
) {
    let wide_workspaces = selections
        .iter()
        .filter(|selection| selection.failed_wide)
        .map(|selection| selection.workspace.name.clone())
        .collect::<BTreeSet<_>>();
    if wide_workspaces.is_empty() {
        return;
    }
    commands.retain(|command| !wide_workspaces.contains(&command.workspace));
    commands.extend(
        workspaces
            .iter()
            .filter(|workspace| wide_workspaces.contains(&workspace.name))
            .map(|workspace| {
                let selection = selections
                    .iter()
                    .find(|selection| selection.workspace.name == workspace.name);
                let changed_files = selection
                    .map(|selection| selection.unknown_files.clone())
                    .unwrap_or_default();
                let reason = selection
                    .map(|selection| selection.selection_reason.as_str())
                    .unwrap_or(REASON_WORKSPACE_LOCAL_UNCERTAINTY);
                nextest_command(
                    workspace.name.clone(),
                    NextestCommandMode::WorkspaceWide,
                    reason,
                    changed_files,
                    None,
                )
            }),
    );
}

fn workspace_wide_nextest_commands(
    workspaces: &[AffectedWorkspace],
    reason: &str,
    changed_files: &[String],
) -> Vec<NextestCommand> {
    workspaces
        .iter()
        .map(|workspace| {
            nextest_command(
                workspace.name.clone(),
                NextestCommandMode::WorkspaceWide,
                reason,
                changed_files.to_vec(),
                None,
            )
        })
        .collect()
}

fn package_selection_reasons(
    crates: &[AffectedCrate],
    reason: &str,
    changed_files: &[String],
) -> Vec<PackageSelectionReason> {
    crates
        .iter()
        .map(|krate| PackageSelectionReason {
            name: krate.name.clone(),
            workspace: krate.workspace.clone(),
            reason: reason.to_string(),
            changed_files: changed_files.to_vec(),
        })
        .collect()
}

/// Whether a target that `expected` rejects compiles `path`.
fn compiled_by_target_other_than(
    metadata: &IndexMetadata,
    path: &str,
    expected: impl Fn(&TargetNode) -> bool,
) -> bool {
    metadata.compilation.readers(path).is_some_and(|readers| {
        readers.target_ids.iter().any(|target_id| {
            metadata
                .targets
                .iter()
                .find(|target| target.id == *target_id)
                .is_some_and(|target| !expected(target))
        })
    })
}

/// The package whose binary target is rooted at `path`, unless a target other
/// than a binary also compiles it.
fn bin_entrypoint_package(metadata: &IndexMetadata, path: &str) -> Option<String> {
    if compiled_by_target_other_than(metadata, path, TargetNode::is_bin) {
        return None;
    }
    metadata
        .targets
        .iter()
        .find(|target| target.is_bin() && target.src_path == path)
        .map(|target| target.package_id.clone())
}

pub(crate) fn package_for_path<'a>(
    metadata: &'a IndexMetadata,
    path: &str,
) -> Option<&'a PackageNode> {
    metadata
        .packages
        .iter()
        .filter(|package| path_is_in_workspace(path, &package.root_path))
        .max_by_key(|package| package.root_path.len())
}

fn package_relative_path<'a>(package: &PackageNode, path: &'a str) -> Option<&'a str> {
    let relative = path.strip_prefix(&package.root_path)?;
    if package.root_path.is_empty() {
        Some(relative)
    } else {
        relative.strip_prefix('/')
    }
}

fn is_package_metadata_or_build_file(metadata: &IndexMetadata, path: &str) -> bool {
    package_for_path(metadata, path).is_some_and(|package| {
        path == package.manifest_path
            || matches!(
                package_relative_path(package, path),
                Some("Cargo.lock" | "build.rs")
            )
    })
}

fn is_package_src_path(package: &PackageNode, path: &str) -> bool {
    package_relative_path(package, path)
        .is_some_and(|path| path == "src.rs" || path.starts_with("src/"))
}

/// Sources of targets that are not linked into the library other packages
/// consume: integration tests, benches, and examples. Changes there cannot
/// change a dependent's compiled artifact.
fn is_test_source_path(metadata: &IndexMetadata, path: &str) -> bool {
    // A file that a library, binary, or build script compiles is not test-only,
    // wherever it lives.
    if compiled_by_target_other_than(metadata, path, |target| {
        target
            .kind
            .iter()
            .all(|kind| matches!(kind.as_str(), "test" | "bench" | "example"))
    }) {
        return false;
    }
    let package = package_for_path(metadata, path);
    let relative_path = package.and_then(|package| package_relative_path(package, path));
    let in_tests_directory = relative_path.is_some_and(|path| path.starts_with("tests/"));
    let mut is_test_target_source = false;
    for target in &metadata.targets {
        let is_test_only = target
            .kind
            .iter()
            .any(|kind| matches!(kind.as_str(), "test" | "bench" | "example"));
        if is_test_only {
            is_test_target_source |= target.src_path == path;
            continue;
        }
        // A production target can load ordinary child modules from tests/.
        // Without source ownership proof, keep the whole directory conservative.
        if target.src_path == path
            || (in_tests_directory
                && package.is_some_and(|package| {
                    target.package_id == package.id
                        && package_relative_path(package, &target.src_path)
                            .is_some_and(|path| path.starts_with("tests/"))
                }))
        {
            return false;
        }
    }
    is_test_target_source || relative_path == Some("tests.rs") || in_tests_directory
}

fn test_target_for_path<'a>(
    metadata: &'a IndexMetadata,
    path: &str,
) -> Option<(&'a PackageNode, &'a crate::model::TargetNode)> {
    let target = metadata
        .targets
        .iter()
        .find(|target| target.is_test() && target.src_path == path)?;
    let package = metadata
        .packages
        .iter()
        .find(|package| package.id == target.package_id)?;
    Some((package, target))
}

fn fail_wide(
    options: &AffectedOptions,
    runner: &impl FerrisRunner,
    current: Option<(IndexMetadata, IndexSummary)>,
    reason: &str,
    cache_status: CacheStatus,
    base_index: Option<IndexReference>,
) -> Result<AffectedReport> {
    let selected_files = selected_changed_file_inputs(options)
        .into_iter()
        .map(|file| file.path)
        .collect::<Vec<_>>();
    let current_summary = current.as_ref().map(|(_, summary)| summary.clone());
    let diff = match current {
        Some((current, _)) => diff_current_index(&current, &selected_files),
        None => DiffResult {
            changed_files: Vec::new(),
            changed_items: Vec::new(),
            unknown_files: selected_files,
            inert_files: BTreeSet::new(),
        },
    };
    fail_wide_with_diff(
        options,
        runner,
        diff,
        current_summary,
        reason,
        cache_status,
        base_index,
    )
}

fn selected_changed_file_inputs(options: &AffectedOptions) -> Vec<ChangedFileInput> {
    let mut files = options.changed_files.clone();
    files.extend(
        options
            .files
            .iter()
            .cloned()
            .map(ChangedFileInput::path_only),
    );
    merge_changed_file_inputs(files)
}

#[derive(Clone, Debug)]
pub struct DiffResult {
    changed_files: Vec<ChangedFile>,
    changed_items: Vec<ChangedItem>,
    unknown_files: Vec<String>,
    /// Paths classified as unable to affect a build or test. They stay in
    /// `changed_files` for reporting but never influence selection.
    inert_files: BTreeSet<String>,
}

pub fn diff_current_index(current: &IndexMetadata, changed_paths: &[String]) -> DiffResult {
    let current_files = files_by_path(current);

    let mut changed_files = Vec::new();
    let mut unknown_files = Vec::new();

    for path in changed_paths {
        match current_files.get(path) {
            Some(file) => {
                changed_files.push(ChangedFile {
                    path: path.clone(),
                    status: FileChangeStatus::Unknown,
                    before_hash: None,
                    after_hash: Some(file.hash.clone()),
                    before_byte_len: None,
                    after_byte_len: Some(file.byte_len),
                });
            }
            None => {
                if !is_package_metadata_or_build_file(current, path) {
                    unknown_files.push(path.clone());
                }
                changed_files.push(ChangedFile {
                    path: path.clone(),
                    status: FileChangeStatus::Unknown,
                    before_hash: None,
                    after_hash: None,
                    before_byte_len: None,
                    after_byte_len: None,
                });
            }
        }
    }

    DiffResult {
        changed_files,
        changed_items: Vec::new(),
        unknown_files,
        inert_files: BTreeSet::new(),
    }
}

pub fn diff_indexes(
    before: &IndexMetadata,
    after: &IndexMetadata,
    changed_paths: &[String],
) -> DiffResult {
    let before_files = files_by_path(before);
    let after_files = files_by_path(after);
    let mut changed_files = Vec::new();
    let mut changed_items = Vec::new();
    let mut unknown_files = Vec::new();

    for path in changed_paths {
        let before_file = before_files.get(path).copied();
        let after_file = after_files.get(path).copied();
        let mut file_item_changes = diff_items_for_file(before, after, path);
        let status = match (before_file, after_file) {
            (None, None) => {
                if !is_package_metadata_or_build_file(before, path)
                    && !is_package_metadata_or_build_file(after, path)
                {
                    unknown_files.push(path.clone());
                }
                FileChangeStatus::Unknown
            }
            (None, Some(_)) => FileChangeStatus::Added,
            (Some(_), None) => FileChangeStatus::Removed,
            (Some(before), Some(after)) if before.hash == after.hash => {
                FileChangeStatus::UnchangedStructureModified
            }
            (Some(_), Some(_)) if file_item_changes.is_empty() => {
                FileChangeStatus::UnchangedStructureModified
            }
            (Some(_), Some(_)) => FileChangeStatus::Modified,
        };

        changed_items.append(&mut file_item_changes);
        changed_files.push(ChangedFile {
            path: path.clone(),
            status,
            before_hash: before_file.map(|file| file.hash.clone()),
            after_hash: after_file.map(|file| file.hash.clone()),
            before_byte_len: before_file.map(|file| file.byte_len),
            after_byte_len: after_file.map(|file| file.byte_len),
        });
    }

    DiffResult {
        changed_files,
        changed_items,
        unknown_files,
        inert_files: BTreeSet::new(),
    }
}

fn diff_items_for_file(
    before: &IndexMetadata,
    after: &IndexMetadata,
    path: &str,
) -> Vec<ChangedItem> {
    let before_items = items_for_file_by_key(before, path);
    let after_items = items_for_file_by_key(after, path);
    let keys = before_items
        .keys()
        .chain(after_items.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();

    for key in keys {
        match (before_items.get(&key), after_items.get(&key)) {
            (Some(before), Some(after))
                if before.visibility != after.visibility || before.span != after.span =>
            {
                changes.push(ChangedItem {
                    path: path.to_string(),
                    status: ItemChangeStatus::Modified,
                    before: Some(item_summary(before)),
                    after: Some(item_summary(after)),
                });
            }
            (Some(_), Some(_)) => {}
            (Some(before), None) => changes.push(ChangedItem {
                path: path.to_string(),
                status: ItemChangeStatus::Removed,
                before: Some(item_summary(before)),
                after: None,
            }),
            (None, Some(after)) => changes.push(ChangedItem {
                path: path.to_string(),
                status: ItemChangeStatus::Added,
                before: None,
                after: Some(item_summary(after)),
            }),
            (None, None) => {}
        }
    }

    changes
}

fn items_for_file_by_key<'a>(
    metadata: &'a IndexMetadata,
    path: &str,
) -> BTreeMap<(ItemKind, String), &'a ItemNode> {
    let files = files_by_path(metadata);
    let Some(file) = files.get(path) else {
        return BTreeMap::new();
    };
    metadata
        .items
        .iter()
        .filter(|item| item.file_id == file.id)
        .map(|item| ((item.kind.clone(), item.name.clone()), item))
        .collect()
}

fn item_summary(item: &ItemNode) -> ItemSummary {
    ItemSummary {
        kind: item.kind.clone(),
        name: item.name.clone(),
        visibility: item.visibility.clone(),
        span: item.span.clone(),
    }
}

fn files_by_path(metadata: &IndexMetadata) -> BTreeMap<String, &FileNode> {
    metadata
        .files
        .iter()
        .map(|file| (file.path.clone(), file))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::file_id;
    use crate::model::{
        Edge, INDEX_VERSION, ItemNode, ModuleDeclarationNode, PackageDependency, PackageNode,
        SpanRange, TargetNode,
    };
    use crate::nextest::NextestRunner;

    struct EmptyNextestRunner;

    impl NextestRunner for EmptyNextestRunner {
        fn list_tests(
            &self,
            _root: &std::path::Path,
            _workspace_path: &str,
            _args: &[String],
        ) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    fn metadata(path: &str, hash: &str) -> IndexMetadata {
        let file = FileNode {
            id: file_id(path),
            path: path.to_string(),
            hash: hash.to_string(),
            byte_len: hash.len() as u64,
        };
        IndexMetadata {
            version: INDEX_VERSION,
            tool_version: "test".to_string(),
            repo_root_hint: ".".to_string(),
            git_head: Some("head".to_string()),
            rust_file_list_hash: "rust".to_string(),
            tracked_file_list_hash: "tracked".to_string(),
            cargo_metadata_hash: "cargo".to_string(),
            generated_at_unix_ms: 0,
            files: vec![file],
            items: Vec::new(),
            packages: Vec::new(),
            targets: Vec::new(),
            package_dependencies: Vec::new(),
            module_declarations: Vec::new(),
            source_dependencies: Vec::new(),
            edges: Vec::<Edge>::new(),
            compilation: Default::default(),
        }
    }

    fn push_file(metadata: &mut IndexMetadata, path: &str) {
        metadata.files.push(FileNode {
            id: file_id(path),
            path: path.to_string(),
            hash: format!("hash:{path}"),
            byte_len: path.len() as u64,
        });
    }

    fn metadata_with_item(path: &str, hash: &str, name: &str, start_line: usize) -> IndexMetadata {
        let mut metadata = metadata(path, hash);
        let file_id = metadata.files[0].id.clone();
        metadata.items.push(ItemNode {
            id: format!("{path}:{name}:{start_line}"),
            file_id,
            kind: ItemKind::Fn,
            name: name.to_string(),
            visibility: "pub".to_string(),
            span: SpanRange {
                start_line,
                start_column: 1,
                end_line: start_line + 2,
                end_column: 1,
            },
            parent_item_id: None,
            is_test: false,
        });
        metadata
    }

    fn package_metadata(path: &str) -> IndexMetadata {
        let mut metadata = metadata(path, "hash");
        metadata.packages = vec![
            package_node("pkg-bin", "api-bin", "nodes", "api-bin"),
            package_node("pkg-lib", "api-lib", "nodes", "api-lib"),
        ];
        metadata.targets = vec![
            target_node(
                "target-bin",
                "pkg-bin",
                "api-bin",
                "bin",
                "api-bin/src/main.rs",
            ),
            target_node(
                "target-lib",
                "pkg-lib",
                "api_lib",
                "lib",
                "api-lib/src/lib.rs",
            ),
            target_node(
                "target-http-auth",
                "pkg-lib",
                "http_auth",
                "test",
                "api-lib/tests/the_tests/http_auth.rs",
            ),
        ];
        metadata.package_dependencies = vec![PackageDependency {
            package_id: "pkg-bin".to_string(),
            depends_on_package_id: "pkg-lib".to_string(),
            name: "api-lib".to_string(),
            depends_on_path: "api-lib".to_string(),
            kind: "normal".to_string(),
            target: None,
        }];
        metadata
    }

    #[test]
    fn conditional_path_modules_map_changes_to_every_consuming_package() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        let parsed = crate::parser::parse_rust_file(
            "api-lib/src/lib.rs",
            &metadata.files[0],
            r#"
#[cfg_attr(unix, path = "../../api-bin/tests/unix.rs")]
#[cfg_attr(not(unix), cfg_attr(feature = "portable", path = "../../api-bin/tests/portable.rs"))]
mod platform;
"#,
        )
        .unwrap();
        let file_id = metadata.files[0].id.clone();
        metadata.module_declarations = parsed
            .module_declarations
            .into_iter()
            .map(|declaration| ModuleDeclarationNode {
                file_id: file_id.clone(),
                name: declaration.name,
                scopes: declaration.scopes,
                paths: declaration.paths,
                unconditional_path: declaration.unconditional_path,
            })
            .collect();

        for path in [
            "api-bin/tests/unix.rs",
            "api-bin/tests/portable.rs",
            "api-lib/src/platform.rs",
            "api-lib/src/platform/mod.rs",
        ] {
            push_file(&mut metadata, path);
            metadata.compilation = crate::compilation::compilation_index(&metadata, Path::new("."));
            let mut ferris = FerrisAffectedReport::default();
            let explanations = explain_inputs(
                Path::new("."),
                &metadata,
                &mut ferris,
                &[ChangedFileInput {
                    path: path.to_string(),
                    ranges: Vec::new(),
                }],
                &[],
                &LitmusConfig::default(),
                &LockfileSelections::new(),
            );

            assert_eq!(explanations.len(), 1);
            let explanation = &explanations[0];
            assert_eq!(explanation.kind, InputKind::PathModule, "{path}");
            assert!(!explanation.failed_wide, "{path}");
            assert!(
                explanation
                    .direct_packages
                    .iter()
                    .any(|name| name == "api-lib"),
                "{path} must select its conditional module consumer"
            );
            if path.starts_with("api-bin/") {
                assert!(
                    explanation
                        .direct_packages
                        .iter()
                        .any(|name| name == "api-bin")
                );
            }
            let selected = ferris
                .affected_crates
                .iter()
                .map(|krate| krate.name.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(selected, BTreeSet::from(["api-bin", "api-lib"]), "{path}");
            assert!(is_included_source(&metadata, path), "{path}");
        }
    }

    fn push_test_module(
        metadata: &mut IndexMetadata,
        name: &str,
        start_line: usize,
        end_line: usize,
    ) {
        metadata.items.push(ItemNode {
            id: format!("test-module:{name}:{start_line}"),
            file_id: metadata.files[0].id.clone(),
            kind: ItemKind::Mod,
            name: name.to_string(),
            visibility: "private".to_string(),
            span: SpanRange {
                start_line,
                start_column: 1,
                end_line,
                end_column: 1,
            },
            parent_item_id: None,
            is_test: true,
        });
    }

    fn ferris_report() -> FerrisAffectedReport {
        FerrisAffectedReport {
            affected_crates: vec![
                affected_crate("nodes", "api-bin", true),
                affected_crate("nodes", "api-lib", false),
            ],
            affected_workspaces: vec![workspace("nodes")],
            directly_affected_crates: vec!["api-bin".to_string()],
            directly_affected_workspaces: vec![workspace("nodes")],
        }
    }

    fn ferris_report_for_api_lib_test() -> FerrisAffectedReport {
        FerrisAffectedReport {
            affected_crates: vec![
                affected_crate("nodes", "api-bin", false),
                affected_crate("nodes", "api-lib", true),
            ],
            affected_workspaces: vec![workspace("nodes")],
            directly_affected_crates: vec!["api-lib".to_string()],
            directly_affected_workspaces: vec![workspace("nodes")],
        }
    }

    fn ferris_report_without_api_bin_crate() -> FerrisAffectedReport {
        FerrisAffectedReport {
            affected_crates: vec![affected_crate("nodes", "api-lib", true)],
            affected_workspaces: vec![workspace("nodes")],
            directly_affected_crates: vec!["api-lib".to_string()],
            directly_affected_workspaces: vec![workspace("nodes")],
        }
    }

    fn ferris_report_without_nodes_workspace() -> FerrisAffectedReport {
        FerrisAffectedReport {
            affected_crates: vec![affected_crate("other", "other", true)],
            affected_workspaces: vec![workspace("other")],
            directly_affected_crates: vec!["other".to_string()],
            directly_affected_workspaces: vec![workspace("other")],
        }
    }

    fn cross_workspace_metadata() -> IndexMetadata {
        let mut metadata = metadata("core/math/src/lib.rs", "hash");
        metadata.packages = vec![
            package_node("pkg-math", "math", "core", "core/math"),
            package_node("pkg-state", "state", "sdk", "sdk/state"),
            package_node("pkg-api", "api", "nodes", "nodes/api"),
        ];
        metadata.package_dependencies = vec![
            PackageDependency {
                package_id: "pkg-state".to_string(),
                depends_on_package_id: "pkg-math".to_string(),
                name: "math".to_string(),
                depends_on_path: "core/math".to_string(),
                kind: "normal".to_string(),
                target: None,
            },
            PackageDependency {
                package_id: "pkg-api".to_string(),
                depends_on_package_id: "pkg-state".to_string(),
                name: "state".to_string(),
                depends_on_path: "sdk/state".to_string(),
                kind: "normal".to_string(),
                target: None,
            },
        ];
        metadata
    }

    fn package_node(id: &str, name: &str, workspace_name: &str, root_path: &str) -> PackageNode {
        PackageNode {
            id: id.to_string(),
            name: name.to_string(),
            workspace: workspace_name.to_string(),
            workspace_path: workspace_name.to_string(),
            manifest_path: format!("{root_path}/Cargo.toml"),
            root_path: root_path.to_string(),
        }
    }

    fn target_node(
        id: &str,
        package_id: &str,
        name: &str,
        kind: &str,
        src_path: &str,
    ) -> TargetNode {
        TargetNode {
            id: id.to_string(),
            package_id: package_id.to_string(),
            name: name.to_string(),
            kind: vec![kind.to_string()],
            test: true,
            src_path: src_path.to_string(),
        }
    }

    fn affected_crate(workspace: &str, name: &str, is_directly_affected: bool) -> AffectedCrate {
        AffectedCrate {
            name: name.to_string(),
            workspace: workspace.to_string(),
            is_directly_affected,
            is_standalone: false,
        }
    }

    fn workspace(name: &str) -> AffectedWorkspace {
        AffectedWorkspace {
            name: name.to_string(),
            path: name.to_string(),
        }
    }

    /// The index files a member outside the workspace directory under another
    /// workspace, so such a member must be detected.
    #[test]
    fn workspace_member_outside_the_workspace_directory_is_detected() {
        let detect = workspace_lists_members_outside_its_directory;
        assert_eq!(
            detect("[workspace]\nmembers = [\"api\", \"../foo\"]\n"),
            Some(true)
        );
        // `**` can match nothing, which leaves `../outside`.
        assert_eq!(
            detect("[workspace]\nmembers = [\"**/../outside\"]\n"),
            Some(true)
        );
        assert_eq!(
            detect("[workspace]\nmembers = [\"api\", \"./crates/*\"]\n"),
            Some(false)
        );
    }

    /// A lockfile selects only members of its own workspace, told apart by
    /// path because two workspaces can share a name, and fails when it reaches
    /// a package beneath its directory that the index files under a nested
    /// workspace.
    #[test]
    fn lockfile_selects_only_members_of_its_own_workspace() {
        let packages = [
            package_at("api", "east/services", "east/services/api"),
            package_at("api", "west/services", "west/services/api"),
            package_at(
                "member",
                "west/services/nested",
                "west/services/nested/member",
            ),
            package_at("elsewhere", "other", "other/elsewhere"),
        ];
        let reached = |names: &[&str]| {
            let change = LockfileChange {
                affected_path_packages: names.iter().map(ToString::to_string).collect(),
                ..LockfileChange::default()
            };
            members_reached(&packages, "west/services", "west/services", &change)
        };

        assert_eq!(
            reached(&["api"]),
            Ok(vec![("path+west/services/api".to_string(), false)])
        );
        // A path dependency in another workspace's directory is tested
        // against that workspace's lockfile.
        assert_eq!(
            reached(&["api", "elsewhere"]),
            Ok(vec![("path+west/services/api".to_string(), false)])
        );
        assert!(reached(&["api", "member"]).is_err());
    }

    /// A package whose workspace is named after the last directory of
    /// `workspace_path`.
    fn package_at(name: &str, workspace_path: &str, root_path: &str) -> PackageNode {
        let workspace = workspace_path.rsplit('/').next().unwrap_or(workspace_path);
        PackageNode {
            id: format!("path+{root_path}"),
            name: name.to_string(),
            workspace: workspace.to_string(),
            workspace_path: workspace_path.to_string(),
            manifest_path: format!("{root_path}/Cargo.toml"),
            root_path: root_path.to_string(),
        }
    }

    #[test]
    fn current_index_diff_reports_known_file_without_item_diagnostics() {
        let after = metadata("src/lib.rs", "after");

        let diff = diff_current_index(&after, &["src/lib.rs".to_string()]);

        assert_eq!(diff.changed_files[0].status, FileChangeStatus::Unknown);
        assert!(diff.unknown_files.is_empty());
        assert!(diff.changed_items.is_empty());
    }

    #[test]
    fn current_index_diff_reports_unknown_file() {
        let after = metadata("src/lib.rs", "after");

        let diff = diff_current_index(&after, &["Cargo.toml".to_string()]);

        assert_eq!(diff.changed_files[0].status, FileChangeStatus::Unknown);
        assert_eq!(diff.unknown_files, vec!["Cargo.toml"]);
        assert!(diff.changed_items.is_empty());
    }

    #[test]
    fn base_current_diff_reports_comment_only_file_change() {
        let before = metadata_with_item("src/lib.rs", "before", "root", 1);
        let after = metadata_with_item("src/lib.rs", "after", "root", 1);

        let diff = diff_indexes(&before, &after, &["src/lib.rs".to_string()]);

        assert_eq!(
            diff.changed_files[0].status,
            FileChangeStatus::UnchangedStructureModified
        );
        assert!(diff.changed_items.is_empty());
    }

    #[test]
    fn base_current_diff_reports_modified_item_span() {
        let before = metadata_with_item("src/lib.rs", "before", "root", 1);
        let after = metadata_with_item("src/lib.rs", "after", "root", 3);

        let diff = diff_indexes(&before, &after, &["src/lib.rs".to_string()]);

        assert_eq!(diff.changed_files[0].status, FileChangeStatus::Modified);
        assert_eq!(diff.changed_items.len(), 1);
        assert_eq!(diff.changed_items[0].status, ItemChangeStatus::Modified);
    }

    #[test]
    fn base_current_diff_reports_added_and_removed_files() {
        let before = metadata("src/old.rs", "old");
        let after = metadata("src/new.rs", "new");

        let diff = diff_indexes(
            &before,
            &after,
            &["src/old.rs".to_string(), "src/new.rs".to_string()],
        );

        assert_eq!(diff.changed_files[0].status, FileChangeStatus::Removed);
        assert_eq!(diff.changed_files[1].status, FileChangeStatus::Added);
    }

    #[test]
    fn bin_entrypoint_test_selection_stays_on_owning_package() {
        let metadata = package_metadata("api-bin/src/main.rs");
        let diff = diff_current_index(&metadata, &["api-bin/src/main.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        assert_eq!(selection.affected_test_crates.len(), 1);
        assert_eq!(selection.affected_test_crates[0].name, "api-bin");
    }

    #[test]
    fn bin_entrypoint_selection_uses_litmus_package_when_ferris_omits_crate() {
        let metadata = package_metadata("api-bin/src/main.rs");
        let diff = diff_current_index(&metadata, &["api-bin/src/main.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_without_api_bin_crate(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        assert_eq!(selection.affected_test_crates.len(), 1);
        assert_eq!(selection.affected_test_crates[0].name, "api-bin");
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p".to_string(), "api-bin".to_string()]
        );
    }

    #[test]
    fn package_local_selection_widens_when_ferris_omits_owning_workspace() {
        let metadata = package_metadata("api-bin/src/main.rs");
        let diff = diff_current_index(&metadata, &["api-bin/src/main.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_without_nodes_workspace(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        let nodes = selection
            .workspace_selections
            .iter()
            .find(|selection| selection.workspace.name == "nodes")
            .unwrap();
        assert!(nodes.failed_wide);
        assert!(
            selection
                .nextest_commands
                .iter()
                .any(|command| command.workspace == "nodes"
                    && command.mode == NextestCommandMode::WorkspaceWide)
        );
    }

    #[test]
    fn ferris_selection_emits_workspace_wide_command_for_local_uncertainty() {
        let ferris = ferris_report();
        let selection = TestSelection::from_ferris(
            &ferris,
            REASON_TEST_FERRIS_DAG,
            false,
            &BTreeMap::from([("nodes".to_string(), vec!["schema.json".to_string()])]),
            &["schema.json".to_string()],
        );

        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::WorkspaceWide
        );
        assert_eq!(selection.nextest_commands[0].workspace, "nodes");
    }

    #[test]
    fn package_manifest_change_selects_owning_package_tests() {
        let metadata = package_metadata("api-lib/src/lib.rs");
        let diff = diff_current_index(&metadata, &["api-lib/Cargo.toml".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        assert!(diff.unknown_files.is_empty());
        assert_eq!(selection.reason, REASON_TEST_PACKAGE_METADATA);
        assert_eq!(selection.affected_test_crates.len(), 1);
        assert_eq!(selection.affected_test_crates[0].name, "api-lib");
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p".to_string(), "api-lib".to_string()]
        );
    }

    #[test]
    fn package_lockfile_change_keeps_dependency_selection() {
        let metadata = package_metadata("api-lib/src/lib.rs");
        let paths = ["api-lib/Cargo.lock".to_string()];
        for diff in [
            diff_current_index(&metadata, &paths),
            diff_indexes(&metadata, &metadata, &paths),
        ] {
            assert!(diff.unknown_files.is_empty());
            let selection = select_test_crates(
                &metadata,
                &ferris_report_for_api_lib_test(),
                &diff,
                &BTreeMap::<String, Vec<String>>::new(),
                &[],
            );
            let selected = selection
                .affected_test_crates
                .iter()
                .map(|krate| krate.name.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(selected, BTreeSet::from(["api-lib", "api-bin"]));
            assert!(!selection.failed_wide);
        }
    }

    #[test]
    fn build_script_change_keeps_dependency_selection() {
        let metadata = package_metadata("api-lib/build.rs");
        let diff = diff_current_index(&metadata, &["api-lib/build.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput::path_only("api-lib/build.rs")],
        );

        assert!(diff.unknown_files.is_empty());
        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
        assert_eq!(selection.affected_test_crates.len(), 2);
    }

    #[test]
    fn manifest_edits_are_inert_only_for_package_metadata() {
        let manifest = "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \
                        \"2021\"\nkeywords = [\"api\"]\n\n[dependencies]\nhelper = { path = \
                        \"../helper\" }\n";
        let range = |start_line: usize, end_line: usize| ChangedLineRange {
            start_line,
            end_line,
        };

        assert!(manifest_edit_is_inert(Some(manifest), &[range(5, 5)]));
        assert!(!manifest_edit_is_inert(Some(manifest), &[range(7, 8)]));
        assert!(!manifest_edit_is_inert(Some(manifest), &[range(3, 3)]));
        assert!(!manifest_edit_is_inert(Some(manifest), &[]));
        assert!(!manifest_edit_is_inert(None, &[range(5, 5)]));
    }

    #[test]
    fn workspace_dependency_changes_name_the_packages_of_changed_entries() {
        let base = "[workspace]\nmembers = [\"a\"]\n\n[workspace.dependencies]\nserde = \
                    \"1\"\ntokio = \"1\"\nrenamed = { package = \"real\", version = \"1\" }\n";
        let head = "[workspace]\nmembers = [\"a\"] # comment\n\n[workspace.dependencies]\nserde = \
                    \"1\"\ntokio = { version = \"1\", features = [\"rt\"] }\nrenamed = { package \
                    = \"other\", version = \"1\" }\nadded = \"2\"\n";
        assert_eq!(
            changed_workspace_dependencies(base, head),
            Ok(["other", "real", "tokio"].map(String::from).into())
        );
        let root_package = format!("[package]\nname = \"root\"\nversion = \"0.1.0\"\n\n{base}");
        assert_eq!(
            changed_workspace_dependencies(
                &root_package,
                &format!(
                    "{}\n[dependencies]\nserde = \"1\"\n",
                    root_package.replace("0.1.0", "0.2.0")
                )
            ),
            Ok(BTreeSet::new())
        );
        assert_eq!(
            changed_workspace_dependencies(base, &format!("{base}# comment only\n")),
            Ok(BTreeSet::new())
        );
        assert!(
            changed_workspace_dependencies(
                base,
                &format!("{base}\n[profile.dev]\nopt-level = 1\n")
            )
            .is_err()
        );
        assert!(
            changed_workspace_dependencies(base, &base.replace("[\"a\"]", "[\"a\", \"b\"]"))
                .is_err()
        );
        let edition = |edition: &str| {
            format!("[package]\nname = \"root\"\nedition = \"{edition}\"\n\n{base}")
        };
        assert!(changed_workspace_dependencies(&edition("2018"), &edition("2021")).is_err());
        assert!(changed_workspace_dependencies(&edition("2021"), base).is_err());
        assert!(changes_only_local_tables(
            &edition("2021"),
            &format!("{}\n[profile.dev]\nopt-level = 1\n", edition("2024"))
        ));
        assert!(!changes_only_local_tables(
            base,
            &base.replace(
                "[workspace.dependencies]",
                "[workspace.package]\nversion = \"1.0.0\"\n\n[workspace.dependencies]"
            )
        ));
        assert!(!changes_only_local_tables(
            base,
            &base.replace("[\"a\"]", "[\"a\", \"b\"]")
        ));
        assert!(
            changed_workspace_dependencies(
                base,
                &base.replace("serde = \"1\"", "serde = { package = 1 }")
            )
            .is_err()
        );
    }

    #[test]
    fn command_selection_widens_when_ferris_omits_owning_workspace() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_test_module(&mut metadata, "tests", 10, 20);
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_without_nodes_workspace(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/src/lib.rs".to_string(),
                ranges: vec![ChangedLineRange {
                    start_line: 12,
                    end_line: 12,
                }],
            }],
        );

        let nodes = selection
            .workspace_selections
            .iter()
            .find(|selection| selection.workspace.name == "nodes")
            .unwrap();
        assert!(nodes.failed_wide);
        assert!(
            selection
                .nextest_commands
                .iter()
                .any(|command| command.workspace == "nodes"
                    && command.mode == NextestCommandMode::WorkspaceWide)
        );
    }

    #[test]
    fn production_implementation_change_keeps_conservative_dependency_selection() {
        let metadata = package_metadata("api-lib/src/lib.rs");
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        let names = selection
            .affected_test_crates
            .iter()
            .map(|krate| krate.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["api-bin", "api-lib"]);
        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p", "api-bin", "-p", "api-lib"]
        );
    }

    #[test]
    fn production_and_test_changes_in_same_package_select_dependents() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_file(&mut metadata, "api-lib/tests/the_tests/http_auth.rs");
        let changed_paths = vec![
            "api-lib/src/lib.rs".to_string(),
            "api-lib/tests/the_tests/http_auth.rs".to_string(),
        ];
        let diff = diff_current_index(&metadata, &changed_paths);
        let changed_files = changed_paths
            .iter()
            .cloned()
            .map(ChangedFileInput::path_only)
            .collect::<Vec<_>>();
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &changed_files,
        );

        let names = selection
            .affected_test_crates
            .iter()
            .map(|krate| krate.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["api-bin", "api-lib"]);
        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
    }

    #[test]
    fn mixed_changes_in_test_touched_packages_use_dependency_selection() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        for path in [
            "api-lib/tests/the_tests/http_auth.rs",
            "api-bin/src/commands.rs",
            "api-bin/tests/cli.rs",
        ] {
            push_file(&mut metadata, path);
        }
        let changed_paths = vec![
            "api-lib/src/lib.rs".to_string(),
            "api-lib/tests/the_tests/http_auth.rs".to_string(),
            "api-bin/src/commands.rs".to_string(),
            "api-bin/tests/cli.rs".to_string(),
        ];
        let diff = diff_current_index(&metadata, &changed_paths);
        let changed_files = changed_paths
            .iter()
            .cloned()
            .map(ChangedFileInput::path_only)
            .collect::<Vec<_>>();
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &changed_files,
        );

        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
    }

    #[test]
    fn package_commands_are_consolidated_without_crossing_workspaces() {
        let crates = vec![
            affected_crate("nodes", "db", false),
            affected_crate("tools", "zero-test-bin", false),
            affected_crate("nodes", "api", true),
            affected_crate("nodes", "db", false),
        ];

        let commands = package_nextest_commands(&crates, "reason", &["src/lib.rs".to_string()]);

        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].workspace, "nodes");
        assert_eq!(commands[0].args, vec!["-p", "api", "-p", "db"]);
        assert_eq!(commands[0].mode, NextestCommandMode::Package);
        assert_eq!(commands[1].workspace, "tools");
        assert_eq!(commands[1].args, vec!["-p", "zero-test-bin"]);
    }

    #[test]
    fn package_command_consolidation_respects_wide_workspaces() {
        let crates = vec![
            affected_crate("nodes", "api", true),
            affected_crate("nodes", "db", false),
            affected_crate("tools", "cli", false),
        ];

        let commands = package_nextest_commands_excluding_workspaces(
            &crates,
            "reason",
            &[],
            &BTreeSet::from(["nodes".to_string()]),
        );

        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].workspace, "tools");
        assert_eq!(commands[0].args, vec!["-p", "cli"]);
    }

    #[test]
    fn production_self_check_accepts_complete_reverse_package_closure() {
        let metadata = package_metadata("api-lib/src/lib.rs");
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let ferris = ferris_report();
        let mut selection = select_test_crates(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        apply_test_selection_self_checks(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &mut selection,
        );

        assert!(!selection.failed_wide);
        assert_eq!(selection.test_selection_checks.len(), 1);
        assert_eq!(selection.test_selection_checks[0].result, "ok");
        let expected = selection.test_selection_checks[0]
            .expected_dependents
            .iter()
            .map(|package| package.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(expected, vec!["api-bin", "api-lib"]);
    }

    #[test]
    fn production_self_check_widens_when_dependent_package_is_missing() {
        let metadata = package_metadata("api-lib/src/lib.rs");
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let mut ferris = ferris_report_for_api_lib_test();
        ferris
            .affected_crates
            .retain(|krate| krate.name == "api-lib");
        let mut selection = select_test_crates(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        apply_test_selection_self_checks(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &mut selection,
        );

        assert!(selection.failed_wide);
        assert_eq!(selection.reason, REASON_TEST_SELF_CHECK_FAILED);
        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::WorkspaceWide
        );
        assert_eq!(
            selection.test_selection_checks[0].missing_dependents,
            vec![PackageRef {
                name: "api-bin".to_string(),
                workspace: "nodes".to_string(),
            }]
        );
        let selected_names = selection
            .affected_test_crates
            .iter()
            .map(|krate| krate.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(selected_names, vec!["api-bin", "api-lib"]);
        assert_eq!(selection.selected_test_packages.len(), 2);
    }

    #[test]
    fn production_self_check_rejects_test_source_shortcut_bypassing_dependents() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_file(&mut metadata, "api-lib/tests/the_tests/http_auth.rs");
        let diff = diff_current_index(
            &metadata,
            &[
                "api-lib/src/lib.rs".to_string(),
                "api-lib/tests/the_tests/http_auth.rs".to_string(),
            ],
        );
        let ferris = ferris_report_for_api_lib_test();
        let mut selection = package_local_test_selection(
            &metadata,
            &ferris,
            &BTreeSet::from(["pkg-lib".to_string()]),
            &BTreeMap::<String, Vec<String>>::new(),
            REASON_TEST_SOURCE_PACKAGE,
            &[],
        );

        apply_test_selection_self_checks(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &mut selection,
        );

        assert_eq!(selection.reason, REASON_TEST_SELF_CHECK_FAILED);
        assert_eq!(
            selection.test_selection_checks[0].missing_dependents,
            vec![PackageRef {
                name: "api-bin".to_string(),
                workspace: "nodes".to_string(),
            }]
        );
    }

    #[test]
    fn production_self_check_catches_missing_cross_workspace_dependents() {
        let metadata = cross_workspace_metadata();
        let diff = diff_current_index(&metadata, &["core/math/src/lib.rs".to_string()]);
        let ferris = FerrisAffectedReport {
            affected_crates: vec![affected_crate("core", "math", true)],
            affected_workspaces: vec![workspace("core"), workspace("sdk"), workspace("nodes")],
            directly_affected_crates: vec!["math".to_string()],
            directly_affected_workspaces: vec![workspace("core")],
        };
        let mut selection = select_test_crates(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        apply_test_selection_self_checks(
            &metadata,
            &ferris,
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &mut selection,
        );

        assert!(!selection.failed_wide);
        let missing = selection.test_selection_checks[0]
            .missing_dependents
            .iter()
            .map(|package| format!("{}/{}", package.workspace, package.name))
            .collect::<Vec<_>>();
        assert_eq!(missing, vec!["nodes/api", "sdk/state"]);
        let commands = selection
            .nextest_commands
            .iter()
            .map(|command| (command.workspace.as_str(), &command.mode))
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            vec![
                ("core", &NextestCommandMode::Package),
                ("sdk", &NextestCommandMode::WorkspaceWide),
                ("nodes", &NextestCommandMode::WorkspaceWide),
            ]
        );
    }

    #[test]
    fn test_only_changes_stay_on_owning_package() {
        let metadata = package_metadata("api-lib/tests/the_tests/http_auth.rs");
        let diff = diff_current_index(
            &metadata,
            &["api-lib/tests/the_tests/http_auth.rs".to_string()],
        );
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[],
        );

        assert_eq!(selection.affected_test_crates.len(), 1);
        assert_eq!(selection.affected_test_crates[0].name, "api-lib");
        assert_eq!(selection.reason, REASON_TEST_SOURCE_PACKAGE);
    }

    #[test]
    fn changed_lines_inside_src_test_module_select_module_filter() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_test_module(&mut metadata, "tests", 10, 20);
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/src/lib.rs".to_string(),
                ranges: vec![ChangedLineRange {
                    start_line: 12,
                    end_line: 12,
                }],
            }],
        );

        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(selection.affected_test_crates.len(), 1);
        assert_eq!(selection.affected_test_crates[0].name, "api-lib");
        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::Module
        );
        assert_eq!(
            selection.nextest_commands[0].module_filter.as_deref(),
            Some("tests")
        );
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p", "api-lib", "tests"]
        );
    }

    #[test]
    fn changed_lines_inside_nested_src_test_module_select_nested_module_filter() {
        let mut metadata = package_metadata("api-lib/src/http.rs");
        push_test_module(&mut metadata, "tests", 10, 20);
        let diff = diff_current_index(&metadata, &["api-lib/src/http.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/src/http.rs".to_string(),
                ranges: vec![ChangedLineRange {
                    start_line: 12,
                    end_line: 12,
                }],
            }],
        );

        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::Module
        );
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p", "api-lib", "http::tests"]
        );
    }

    #[test]
    fn mixed_src_test_module_and_production_edit_uses_package_dag_selection() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_test_module(&mut metadata, "tests", 10, 20);
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/src/lib.rs".to_string(),
                ranges: vec![
                    ChangedLineRange {
                        start_line: 5,
                        end_line: 5,
                    },
                    ChangedLineRange {
                        start_line: 12,
                        end_line: 12,
                    },
                ],
            }],
        );

        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
        assert_eq!(selection.affected_test_crates.len(), 2);
        assert!(
            selection
                .nextest_commands
                .iter()
                .all(|command| command.mode == NextestCommandMode::Package)
        );
    }

    #[test]
    fn unknown_line_ranges_do_not_select_module_filter() {
        let mut metadata = package_metadata("api-lib/src/lib.rs");
        push_test_module(&mut metadata, "tests", 10, 20);
        let diff = diff_current_index(&metadata, &["api-lib/src/lib.rs".to_string()]);
        let selection = select_test_crates(
            &metadata,
            &ferris_report(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/src/lib.rs".to_string(),
                ranges: Vec::new(),
            }],
        );

        assert_eq!(selection.reason, REASON_TEST_FERRIS_DAG);
        assert!(
            selection
                .nextest_commands
                .iter()
                .all(|command| command.mode == NextestCommandMode::Package)
        );
    }

    #[test]
    fn changed_lines_in_integration_test_file_helper_select_test_target() {
        let metadata = package_metadata("api-lib/tests/the_tests/http_auth.rs");
        let diff = diff_current_index(
            &metadata,
            &["api-lib/tests/the_tests/http_auth.rs".to_string()],
        );
        let selection = select_test_crates(
            &metadata,
            &ferris_report_for_api_lib_test(),
            &diff,
            &BTreeMap::<String, Vec<String>>::new(),
            &[ChangedFileInput {
                path: "api-lib/tests/the_tests/http_auth.rs".to_string(),
                ranges: vec![ChangedLineRange {
                    start_line: 2,
                    end_line: 2,
                }],
            }],
        );

        assert_eq!(selection.nextest_commands.len(), 1);
        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::TestTarget
        );
        assert_eq!(
            selection.nextest_commands[0].args,
            vec!["-p", "api-lib", "--test", "http_auth"]
        );
    }

    #[test]
    fn module_command_validation_widens_to_package_when_no_tests_match() {
        let mut selection = TestSelection {
            affected_test_crates: Vec::new(),
            directly_affected_test_crates: Vec::new(),
            selected_test_packages: Vec::new(),
            nextest_commands: vec![NextestCommand {
                workspace: "nodes".to_string(),
                args: vec![
                    "-p".to_string(),
                    "api-lib".to_string(),
                    "missing".to_string(),
                ],
                mode: NextestCommandMode::Module,
                module_filter: Some("missing".to_string()),
                widened_from: None,
                matched_tests: Vec::new(),
                reason: "module".to_string(),
                changed_files: vec!["api-lib/tests/http.rs".to_string()],
            }],
            test_selection_checks: Vec::new(),
            workspace_selections: Vec::new(),
            reason: "module".to_string(),
            failed_wide: false,
        };

        validate_nextest_commands(
            &AffectedOptions {
                root: PathBuf::from("."),
                files: Vec::new(),
                changed_files: Vec::new(),
                base_cache: None,
                current_cache: None,
                change_source: None,
            },
            &[AffectedWorkspace {
                name: "nodes".to_string(),
                path: "nodes".to_string(),
            }],
            &mut selection,
            &EmptyNextestRunner,
        );

        assert_eq!(
            selection.nextest_commands[0].mode,
            NextestCommandMode::Package
        );
        assert_eq!(
            selection.nextest_commands[0].widened_from,
            Some(NextestCommandMode::Module)
        );
        assert_eq!(selection.nextest_commands[0].args, vec!["-p", "api-lib"]);
    }

    #[test]
    fn workspace_insertion_deduplicates_absolute_and_relative_paths_by_name() {
        let mut ferris = FerrisAffectedReport {
            affected_crates: Vec::new(),
            directly_affected_crates: Vec::new(),
            affected_workspaces: vec![AffectedWorkspace {
                name: "cargo-litmus".to_string(),
                path: "/repo/sandbox/cargo-litmus".to_string(),
            }],
            directly_affected_workspaces: Vec::new(),
        };

        insert_affected_workspace(
            &mut ferris,
            AffectedWorkspace {
                name: "cargo-litmus".to_string(),
                path: "sandbox/cargo-litmus".to_string(),
            },
        );

        assert_eq!(ferris.affected_workspaces.len(), 1);
        assert_eq!(ferris.directly_affected_workspaces.len(), 1);
    }

    #[test]
    fn workspace_merge_deduplicates_absolute_and_relative_paths_by_name() {
        let ferris_workspaces = vec![AffectedWorkspace {
            name: "nodes".to_string(),
            path: "/repo/nodes".to_string(),
        }];
        let indexed_workspaces = vec![
            AffectedWorkspace {
                name: "nodes".to_string(),
                path: "nodes".to_string(),
            },
            AffectedWorkspace {
                name: "sdk".to_string(),
                path: "sdk".to_string(),
            },
        ];

        let merged = affected_workspaces_with_extra(&ferris_workspaces, indexed_workspaces);

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].path, "/repo/nodes");
        assert_eq!(merged[1].name, "sdk");
    }

    #[test]
    fn manifest_changes_report_semantic_sections_distinctly() {
        let contents = "[features]\ndefault = []\n[target.'cfg(unix)'.dependencies]\nlibc = \
                        \"1\"\n[profile.release]\nlto = true\n[workspace.dependencies]\nserde = \
                        \"1\"\n";
        let ranges = [2, 4, 6, 8]
            .into_iter()
            .map(|line| ChangedLineRange {
                start_line: line,
                end_line: line,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            manifest_change_kinds(Some(contents), &ranges),
            vec![
                CargoChangeKind::Features,
                CargoChangeKind::TargetSpecificDependencies,
                CargoChangeKind::Profiles,
                CargoChangeKind::WorkspaceInheritance,
            ]
        );
    }

    #[test]
    fn manifest_differences_are_inert_only_in_package_metadata() {
        let base = "[package]\nname = \"api\"\nkeywords = [\"old\"]\ndescription = \
                    \"api\"\n\n[package.metadata.docs]\nall = true\n\n[dependencies] # \
                    sorted\nhelper = \"1\"\n\n[features]\nextra = []\n";
        let inert = |head: &str| manifest_difference_is_inert(base, head);

        assert!(inert(&base.replace("\"old\"", "\"new\"")));
        assert!(inert(&base.replace("all = true", "all = false")));
        assert!(inert(&base.replace("# sorted", "# kept sorted")));
        // Cargo hands the description to compiled code as CARGO_PKG_DESCRIPTION.
        assert!(!inert(
            &base.replace("description = \"api\"", "description = \"API\"")
        ));
        assert!(!inert(&base.replace("helper = \"1\"\n", "")));
        assert!(!inert(
            &base.replace("helper = \"1\"\n", "helper = \"1\"\nother = \"1\"\n")
        ));
        assert!(!inert(&base.replace("extra = []\n", "")));
        assert!(!inert(&base.replace("\n[features]\nextra = []\n", "")));
        // Dropping the metadata header moves `all` into `[package]`.
        assert!(!inert(&base.replace("\n[package.metadata.docs]\n", "\n")));
        assert!(!inert("[package"));
    }

    #[test]
    fn manifest_ranges_are_dropped_without_a_base_copy() {
        let root = tempfile::TempDir::new().expect("temp dir");
        let manifest = "[package]\nname = \"api\"\ndescription = \"api\"\n";
        fs::create_dir_all(root.path().join("api")).expect("create package dir");
        fs::write(root.path().join("api/Cargo.toml"), manifest).expect("write manifest");
        let line = ChangedLineRange {
            start_line: 3,
            end_line: 3,
        };
        let options = AffectedOptions {
            root: root.path().to_path_buf(),
            files: Vec::new(),
            changed_files: Vec::new(),
            base_cache: None,
            current_cache: None,
            change_source: None,
        };
        let snapshots = CargoSnapshots {
            changed: BTreeMap::from([("api/Cargo.toml".to_string(), Some(manifest.to_string()))]),
            workspace_lockfiles: BTreeMap::new(),
        };
        let files = ["api/Cargo.toml", "api/src/lib.rs"].map(|path| ChangedFileInput {
            path: path.to_string(),
            ranges: vec![line.clone()],
        });

        let files =
            account_for_manifest_removals(&options, root.path(), &snapshots, files.to_vec());

        assert!(files[0].ranges.is_empty());
        assert_eq!(files[1].ranges, vec![line]);
    }
}

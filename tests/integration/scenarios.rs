//! End-to-end accuracy scenarios for cargo-litmus.
//!
//! Each scenario synthesizes a multi-workspace monorepo, builds a base index,
//! commits a change, and runs the real `cargo-litmus affected` binary against
//! it. Expectations are two-sided:
//!
//! - `required`: packages whose tests MUST be selected. A violation is a false
//!   negative and always a bug.
//! - `allowed`: packages that MAY be selected. A violation is over-selection
//!   beyond the scenario's declared conservative allowance.
//!
//! Scenarios using the default scripted ferris-wheel report the same
//! reverse-transitive dependency closure upstream ferris-wheel computes, so
//! failures point at litmus's own narrowing and widening logic.

use std::fs;

use crate::support::{
    CommandExpectation, CommandMode, Expect, FerrisCrate, FerrisPayload, FerrisWorkspace, Monorepo,
    check, check_selection, check_with_ferris, check_with_wrapped_cargo, create, delete, edit, pkg,
    rename, target, ws,
};

#[test]
fn leaf_change_selects_only_owning_package() {
    let monorepo = Monorepo::new(vec![ws("core").package(pkg("math"))]);
    check(
        "leaf_change_selects_only_owning_package",
        monorepo,
        &[edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n")],
        &Expect::exact(&[target("core/math")]).note("no dependents exist"),
    );
}

#[test]
fn dependent_in_same_workspace_is_selected() {
    let monorepo = Monorepo::new(vec![
        ws("core")
            .package(pkg("math"))
            .package(pkg("app").dep("math")),
    ]);
    check(
        "dependent_in_same_workspace_is_selected",
        monorepo,
        &[edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n")],
        &Expect::exact(&[target("core/math"), target("core/app")]),
    );
}

#[test]
fn cross_workspace_dependents_do_not_pull_in_unrelated_workspaces() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
        ws("nodes").package(
            pkg("api")
                .dep_at("state", "../../sdk/state")
                .dep_at("unrelated", "../../sdk/unrelated"),
        ),
    ]);
    check(
        "cross_workspace_dependents_do_not_pull_in_unrelated_workspaces",
        monorepo,
        &[edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n")],
        &Expect::exact(&[
            target("core/math"),
            target("sdk/state"),
            target("nodes/api"),
        ])
        .note("sdk/unrelated is not on the dependency path and must stay unselected"),
    );
}

#[test]
fn dev_dependency_holder_is_selected_but_nothing_extra() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("leaf")),
        ws("app")
            .package(pkg("consumer").dev_dep_at("leaf", "../../core/leaf"))
            .package(pkg("top").dep("consumer")),
    ]);
    check(
        "dev_dependency_holder_is_selected_but_nothing_extra",
        monorepo,
        &[edit("core/leaf/src/lib.rs", "pub fn leaf() -> u32 { 2 }\n")],
        &Expect::exact(&[
            target("core/leaf"),
            target("app/consumer"),
            target("app/top"),
        ])
        .note("scripted ferris reports dev-dependent holders and their dependents"),
    );
}

#[test]
fn build_dependency_change_selects_builder_and_its_dependents() {
    let monorepo = Monorepo::new(vec![
        ws("tools").package(pkg("codegen")),
        ws("generated")
            .package(pkg("gen").build_dep_at("codegen", "../../tools/codegen"))
            .package(pkg("downstream").dep("gen")),
    ]);
    check(
        "build_dependency_change_selects_builder_and_its_dependents",
        monorepo,
        &[edit(
            "tools/codegen/src/lib.rs",
            "pub fn codegen() -> u32 { 2 }\n",
        )],
        &Expect::exact(&[
            target("tools/codegen"),
            target("generated/gen"),
            target("generated/downstream"),
        ]),
    );
}

#[test]
fn optional_feature_activated_dependency_closure_is_selected() {
    let monorepo = Monorepo::new(vec![
        ws("lib")
            .package(pkg("leaf"))
            .package(
                pkg("holder")
                    .optional_dep("leaf")
                    .feature("leafy", &["dep:leaf"]),
            )
            .package(pkg("user").dep_with_features("holder", &["leafy"])),
    ]);
    check(
        "optional_feature_activated_dependency_closure_is_selected",
        monorepo,
        &[edit("lib/leaf/src/lib.rs", "pub fn leaf() -> u32 { 2 }\n")],
        &Expect::exact(&[target("lib/leaf"), target("lib/holder"), target("lib/user")])
            .note("feature activation keeps the optional edge live"),
    );
}

#[test]
fn test_module_change_narrows_to_module_filter() {
    let base_lib = "pub fn adds(left: u32, right: u32) -> u32 {\n    left + \
                    right\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    \
                    fn adds_numbers() {\n        assert_eq!(adds(1, 2), 3);\n    }\n}\n";
    let changed_lib =
        "pub fn adds(left: u32, right: u32) -> u32 {\n    left + right\n}\n\n#[cfg(test)]\nmod \
         tests {\n    use super::*;\n\n    #[test]\n    fn adds_numbers() {\n        \
         assert_eq!(adds(1, 2), 3);\n    }\n\n    #[test]\n    fn adds_zero() {\n        \
         assert_eq!(adds(0, 0), 0);\n    }\n}\n";
    let monorepo = Monorepo::new(vec![
        ws("core")
            .package(pkg("math").lib_source(base_lib))
            .package(pkg("app").dep("math")),
    ]);
    check(
        "test_module_change_narrows_to_module_filter",
        monorepo,
        &[edit("core/math/src/lib.rs", changed_lib)],
        &Expect::exact(&[target("core/math")])
            .require_command(CommandExpectation::new("core", CommandMode::Module).package("math"))
            .note("a change inside #[cfg(test)] cannot affect dependents"),
    );
}

#[test]
fn integration_test_file_change_selects_only_owning_test_target() {
    let monorepo = Monorepo::new(vec![
        ws("app").package(pkg("helper")).package(
            pkg("consumer")
                .dev_dep("helper")
                .file("tests/integration.rs", "#[test]\nfn works() {}\n"),
        ),
    ]);
    check(
        "integration_test_file_change_selects_only_owning_test_target",
        monorepo,
        &[edit(
            "app/consumer/tests/integration.rs",
            "#[test]\nfn works() {}\n\n#[test]\nfn also_works() {}\n",
        )],
        &Expect::exact(&[target("app/consumer")]).require_command(
            CommandExpectation::new("app", CommandMode::TestTarget).package("consumer"),
        ),
    );
}

#[test]
fn inert_manifest_change_in_leaf_stays_package_local() {
    let monorepo = Monorepo::new(vec![ws("core").package(pkg("math"))]);
    check(
        "inert_manifest_change_in_leaf_stays_package_local",
        monorepo,
        &[edit(
            "core/math/Cargo.toml",
            "[package]\nname = \"math\"\nversion = \"0.1.0\"\nedition = \"2021\"\nkeywords = \
             [\"math\"]\n",
        )],
        &Expect::exact(&[target("core/math")])
            .note("an inert manifest edit selects the owning package, not the workspace"),
    );
}

#[test]
fn package_data_file_change_stays_within_dependency_closure() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").file("fixtures/data.json", "{\"version\": 1}\n"))
            .package(pkg("client").dep("api")),
    ]);
    check(
        "package_data_file_change_stays_within_dependency_closure",
        monorepo,
        &[edit("app/api/fixtures/data.json", "{\"version\": 2}\n")],
        &Expect::exact(&[target("app/api"), target("app/client")])
            .note("package inputs map to their owning package without workspace-wide uncertainty"),
    );
}

#[test]
fn untouched_workspaces_stay_unselected() {
    let monorepo = Monorepo::new(vec![
        ws("alpha").package(pkg("alpha-core")),
        ws("beta").package(pkg("beta-core")),
        ws("gamma").package(pkg("gamma-core")),
    ]);
    check(
        "untouched_workspaces_stay_unselected",
        monorepo,
        &[edit(
            "alpha/alpha-core/src/lib.rs",
            "pub fn alpha_core() -> u32 { 2 }\n",
        )],
        &Expect::exact(&[target("alpha/alpha-core")]).forbid_global_fail_wide(),
    );
}

#[test]
fn renamed_source_file_keeps_selection_narrow() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(
            pkg("math")
                .lib_source("mod extra;\n\npub fn adds() -> u32 { 1 }\n")
                .file("src/extra.rs", "pub fn extra() -> u32 { 2 }\n"),
        ),
    ]);
    check(
        "renamed_source_file_keeps_selection_narrow",
        monorepo,
        &[
            rename("core/math/src/extra.rs", "core/math/src/renamed.rs"),
            edit(
                "core/math/src/lib.rs",
                "mod renamed;\n\npub fn adds() -> u32 { 1 }\n",
            ),
        ],
        &Expect::exact(&[target("core/math")]),
    );
}

#[test]
fn deleted_source_file_keeps_selection_narrow() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(
            pkg("math")
                .lib_source("mod extra;\n\npub fn adds() -> u32 { 1 }\n")
                .file("src/extra.rs", "pub fn extra() -> u32 { 2 }\n"),
        ),
    ]);
    check(
        "deleted_source_file_keeps_selection_narrow",
        monorepo,
        &[
            delete("core/math/src/extra.rs"),
            edit("core/math/src/lib.rs", "pub fn adds() -> u32 { 1 }\n"),
        ],
        &Expect::exact(&[target("core/math")]),
    );
}

#[test]
fn generated_input_widens_only_its_own_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    check(
        "generated_input_widens_only_its_own_workspace",
        monorepo,
        &[create(
            "core/math/target/generated.rs",
            "pub fn generated() {}\n",
        )],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .require_command(CommandExpectation::new("core", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide()
            .note("generated inputs widen the owning workspace only"),
    );
}

#[test]
fn unmapped_file_outside_workspaces_stays_conservative() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    check(
        "unmapped_file_outside_workspaces_stays_conservative",
        monorepo,
        &[create("configs/market.toml", "tick_size = 1\n")],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .require_global_fail_wide()
            .note(
                "a data file outside every workspace has no provable owner and can be read at \
                 runtime; widening to all workspaces is the sanctioned conservative fallback \
                 (false negatives are never acceptable)",
            ),
    );
}

#[test]
fn mixed_test_only_change_does_not_pull_in_its_dependents() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("shared"))
            .package(pkg("api").dep("shared"))
            .package(pkg("reporter").dep("shared")),
    ]);
    check(
        "mixed_test_only_change_does_not_pull_in_its_dependents",
        monorepo,
        &[
            edit("app/api/src/lib.rs", "pub fn api() -> u32 { 2 }\n"),
            edit(
                "app/shared/tests/smoke.rs",
                "#[test]\nfn smoke() {}\n\n#[test]\nfn extra() {}\n",
            ),
        ],
        &Expect::exact(&[target("app/api"), target("app/shared")]).note(
            "a test-target change in shared cannot affect shared's dependents; only shared's own \
             tests and the production closure of api are required",
        ),
    );
}

#[test]
fn workspace_manifest_change_widens_only_its_own_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("core").lockfile().package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    let payload = workspace_level_payload(&monorepo, "core");
    check_with_ferris(
        "workspace_manifest_change_widens_only_its_own_workspace",
        monorepo,
        &[edit(
            "core/Cargo.toml",
            "[workspace]\nmembers = [\"math\"]\nresolver = \"2\"\n\n[profile.dev]\nopt-level = 1\n",
        )],
        &Expect::exact(&[target("core/math")])
            .require_command(CommandExpectation::new("core", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide()
            .note("a profile change can reach every member; widening must stay in that workspace"),
        Some(payload),
    );
}

/// Only `core` and its dependent `api` resolve the changed workspace
/// dependency, so `cli` and a workspace-wide run are left out. Adding an
/// entry no member uses selects nothing.
#[test]
fn workspace_dependency_change_selects_only_members_that_resolve_it() {
    let manifest = |entries: &str| {
        format!(
            "[workspace]\nmembers = [\"core\", \"api\", \"cli\"]\nresolver = \
             \"2\"\n\n[workspace.dependencies]\ncore = {{ path = \"core\"{entries}\n"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .file("Cargo.toml", &manifest(" }"))
            .package(pkg("core").feature("extra", &[]))
            .package(pkg("api").manifest_extra("[dependencies]\ncore = { workspace = true }"))
            .package(pkg("cli")),
    ]);
    check(
        "workspace_dependency_change_selects_only_members_that_resolve_it",
        monorepo,
        &[edit(
            "svc/Cargo.toml",
            &manifest(", features = [\"extra\"] }\nunused = \"1\""),
        )],
        &Expect::exact(&[target("svc/core"), target("svc/api")]).forbid_global_fail_wide(),
    );
}

#[test]
fn workspace_lockfile_change_widens_only_its_own_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .lockfile()
            .package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    let lockfile =
        fs::read_to_string(monorepo.root().join("sdk/Cargo.lock")).expect("read lockfile");
    let changed_lockfile = lockfile.replace(
        "name = \"state\"\nversion = \"0.1.0\"",
        "name = \"state\"\nversion = \"0.1.1\"",
    );
    assert_ne!(
        lockfile, changed_lockfile,
        "lockfile bump must change content"
    );
    let payload = workspace_level_payload(&monorepo, "sdk");
    check_with_ferris(
        "workspace_lockfile_change_widens_only_its_own_workspace",
        monorepo,
        &[edit("sdk/Cargo.lock", &changed_lockfile)],
        &Expect::exact(&[target("sdk/state")])
            .require_command(CommandExpectation::new("sdk", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide()
            .note(
                "the edited lockfile disagrees with its manifests, so cargo rewrites it and it \
                 cannot be attributed; widening must stay in that workspace",
            ),
        Some(payload),
    );
}

/// The lockfile records the new edge from `cli` to `core`; comparing it with
/// the base lockfile attributes the change to `cli` alone instead of widening
/// the workspace, and `core`'s other dependent stays unselected.
#[test]
fn workspace_lockfile_change_selects_only_members_whose_resolution_changed() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("api").dep("core"))
            .package(pkg("cli")),
    ]);
    let manifest =
        fs::read_to_string(monorepo.root().join("svc/cli/Cargo.toml")).expect("read manifest");
    let lockfile =
        fs::read_to_string(monorepo.root().join("svc/Cargo.lock")).expect("read lockfile");
    check(
        "workspace_lockfile_change_selects_only_members_whose_resolution_changed",
        monorepo,
        &[
            edit(
                "svc/cli/Cargo.toml",
                &format!("{manifest}\n[dependencies]\ncore = {{ path = \"../core\" }}\n"),
            ),
            edit(
                "svc/Cargo.lock",
                &with_locked_dependency(&lockfile, "cli", "core"),
            ),
        ],
        &Expect::exact(&[target("svc/cli")])
            .require_command(CommandExpectation::new("svc", CommandMode::Package).package("cli"))
            .forbid_global_fail_wide()
            .note("only cli's locked dependency list changed"),
    );
}

/// Commits `workspace`'s lockfile without `package`'s edge to `dependency` and
/// returns the authoritative copy. Committing that copy afterwards is a change
/// to the lockfile alone that the manifests agree with, so cargo leaves it be.
fn rewind_locked_dependency(
    monorepo: &Monorepo,
    workspace: &str,
    package: &str,
    dependency: &str,
) -> String {
    let path = format!("{workspace}/Cargo.lock");
    let lockfile = fs::read_to_string(monorepo.root().join(&path)).expect("read lockfile");
    let (entry, locked) = locked_edge(package, dependency);
    assert!(lockfile.contains(&locked), "{lockfile}");
    monorepo.write(&path, &lockfile.replace(&locked, &entry));
    lockfile
}

/// A test-only edit in `tool` does not narrow selection to the owners of
/// changed paths, which would drop `cli`, the lockfile's attributed member.
#[test]
fn lockfile_selection_survives_a_test_only_edit_in_another_package() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(pkg("tool").file("tests/smoke.rs", "#[test]\nfn smoke() {}\n")),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    check(
        "lockfile_selection_survives_a_test_only_edit_in_another_package",
        monorepo,
        &[
            edit("svc/Cargo.lock", &lockfile),
            edit(
                "svc/tool/tests/smoke.rs",
                "#[test]\nfn smoke() {\n    assert_eq!(1, 1);\n}\n",
            ),
        ],
        &Expect::exact(&[target("svc/cli"), target("svc/tool")]).forbid_global_fail_wide(),
    );
}

/// Pruning the dependents of a package with only test edits keeps `api`,
/// which the lockfile reaches through `core`.
#[test]
fn lockfile_selection_survives_pruning_of_test_only_dependents() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("util"))
            .package(
                pkg("core")
                    .dep("util")
                    .file("tests/it.rs", "#[test]\nfn core_works() {}\n"),
            )
            .package(pkg("api").dep("core"))
            .package(pkg("worker")),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "core", "util");
    check(
        "lockfile_selection_survives_pruning_of_test_only_dependents",
        monorepo,
        &[
            edit("svc/Cargo.lock", &lockfile),
            edit(
                "svc/core/tests/it.rs",
                "#[test]\nfn core_works() {\n    assert_eq!(1, 1);\n}\n",
            ),
            edit("svc/worker/src/lib.rs", "pub fn worker() -> u32 { 2 }\n"),
        ],
        &Expect::exact(&[target("svc/core"), target("svc/api"), target("svc/worker")])
            .forbid_global_fail_wide(),
    );
}

/// `audit` compiles the lockfile's bytes, so it is affected by a change that
/// resolves nothing differently for it.
#[test]
fn lockfile_change_selects_a_package_that_embeds_the_lockfile() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(
                pkg("audit")
                    .lib_source("pub const LOCKFILE: &str = include_str!(\"../../Cargo.lock\");\n"),
            ),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    check(
        "lockfile_change_selects_a_package_that_embeds_the_lockfile",
        monorepo,
        &[edit("svc/Cargo.lock", &lockfile)],
        &Expect::exact(&[target("svc/cli"), target("svc/audit")]).forbid_global_fail_wide(),
    );
}

/// `decoders` reads its own files through a macro whose path litmus cannot
/// see in full, but every such file lies inside `decoders`, so a lockfile
/// change that reaches only `cli` leaves `decoders` and its dependent `app`
/// alone.
#[test]
fn lockfile_change_ignores_includes_confined_to_their_package() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(
                pkg("decoders")
                    .lib_source(
                        "macro_rules! idl {\n    ($path:literal) => { \
                         include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/idl/\", $path)) \
                         };\n}\npub const TOKEN: &[u8] = idl!(\"token.json\");\n",
                    )
                    .file("idl/token.json", "{}\n"),
            )
            .package(pkg("app").dep("decoders")),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    check(
        "lockfile_change_ignores_includes_confined_to_their_package",
        monorepo,
        &[edit("svc/Cargo.lock", &lockfile)],
        &Expect::exact(&[target("svc/cli")]).forbid_global_fail_wide(),
    );
}

/// `--staged` measures the index, but the selected tests build the working
/// tree, so a staged lockfile that differs from it cannot be attributed.
#[test]
fn staged_lockfile_that_differs_from_the_working_tree_widens_its_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli")),
    ]);
    monorepo.commit("base");
    let lockfile =
        fs::read_to_string(monorepo.root().join("svc/Cargo.lock")).expect("read lockfile");
    monorepo.write(
        "svc/Cargo.lock",
        &with_locked_dependency(&lockfile, "cli", "core"),
    );
    monorepo.stage("svc/Cargo.lock");
    monorepo.write("svc/Cargo.lock", &lockfile);
    check_selection(
        "staged_lockfile_that_differs_from_the_working_tree_widens_its_workspace",
        &monorepo,
        "",
        &["--staged"],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/core"), target("svc/cli")])
            .require_command(CommandExpectation::new("svc", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide(),
    );
}

/// A lockfile change at the `--head` revision is attributed even when the
/// checkout no longer has it.
#[test]
fn lockfile_change_at_a_head_the_checkout_lacks_is_attributed() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("api").dep("core"))
            .package(pkg("cli")),
    ]);
    let base = monorepo.commit("base");
    let lockfile =
        fs::read_to_string(monorepo.root().join("svc/Cargo.lock")).expect("read lockfile");
    monorepo.write(
        "svc/Cargo.lock",
        &with_locked_dependency(&lockfile, "cli", "core"),
    );
    let head = monorepo.commit("head");
    monorepo.write("svc/Cargo.lock", &lockfile);
    monorepo.commit("checkout");
    check_selection(
        "lockfile_change_at_a_head_the_checkout_lacks_is_attributed",
        &monorepo,
        "",
        &["--base", &base, "--head", &head],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/cli")]).forbid_global_fail_wide(),
    );
}

/// An unattributed lockfile widens its own workspace and also selects
/// `audit`, which embeds it from another workspace, even alongside a
/// test-only edit in `helper`.
#[test]
fn unattributed_lockfile_selects_a_package_in_another_workspace_that_embeds_it() {
    let monorepo = Monorepo::new(vec![
        ws("svc").lockfile().package(pkg("core")),
        ws("tools")
            .package(pkg("audit").lib_source(
                "pub const LOCKFILE: &str = include_str!(\"../../../svc/Cargo.lock\");\n",
            ))
            .package(pkg("helper").file("tests/smoke.rs", "#[test]\nfn smoke() {}\n")),
    ]);
    monorepo.commit("base");
    check_selection(
        "unattributed_lockfile_selects_a_package_in_another_workspace_that_embeds_it",
        &monorepo,
        "",
        &["--files", "svc/Cargo.lock", "tools/helper/tests/smoke.rs"],
        &["svc/Cargo.lock", "tools/helper/tests/smoke.rs"],
        &Expect::exact(&[
            target("svc/core"),
            target("tools/audit"),
            target("tools/helper"),
        ])
        .require_command(CommandExpectation::new("svc", CommandMode::WorkspaceWide))
        .forbid_global_fail_wide(),
    );
}

/// `helper/src/embed.rs` embeds the lockfile and `audit` mounts that file as
/// a module without depending on `helper`, so both read the lockfile.
#[test]
fn lockfile_change_selects_every_package_that_compiles_an_embedding_source() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(pkg("helper").file(
                "src/embed.rs",
                "pub const LOCKFILE: &str = include_str!(\"../../Cargo.lock\");\n",
            ))
            .package(
                pkg("audit").lib_source("#[path = \"../../helper/src/embed.rs\"]\nmod embed;\n"),
            ),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    check(
        "lockfile_change_selects_every_package_that_compiles_an_embedding_source",
        monorepo,
        &[edit("svc/Cargo.lock", &lockfile)],
        &Expect::exact(&[target("svc/cli"), target("svc/helper"), target("svc/audit")])
            .forbid_global_fail_wide(),
    );
}

/// `audit` includes `shared/embed.rs`, which lies outside `--root` and so is
/// read from disk to find that it embeds the lockfile.
#[test]
fn lockfile_embedded_through_an_include_outside_the_root_selects_its_compiler() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(pkg("audit").lib_source("include!(\"../../../shared/embed.rs\");\n")),
    ]);
    monorepo.write(
        "shared/embed.rs",
        "pub const LOCKFILE: &str = include_str!(\"../svc/Cargo.lock\");\n",
    );
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    let base = monorepo.commit("base");
    monorepo.write("svc/Cargo.lock", &lockfile);
    let head = monorepo.commit("head");
    check_selection(
        "lockfile_embedded_through_an_include_outside_the_root_selects_its_compiler",
        &monorepo,
        "svc",
        &["--base", &base, "--head", &head],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/cli"), target("svc/audit")]).forbid_global_fail_wide(),
    );
}

/// `audit`'s library target lies outside `--root`, so its source is read from
/// disk to find that it embeds the lockfile.
#[test]
fn lockfile_embedded_by_a_target_outside_the_root_selects_its_compiler() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli").dep("core"))
            .package(pkg("audit").manifest_extra("[lib]\npath = \"../../shared/audit.rs\"")),
    ]);
    monorepo.write(
        "shared/audit.rs",
        "pub const LOCKFILE: &str = include_str!(\"../svc/Cargo.lock\");\n",
    );
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    let base = monorepo.commit("base");
    monorepo.write("svc/Cargo.lock", &lockfile);
    let head = monorepo.commit("head");
    check_selection(
        "lockfile_embedded_by_a_target_outside_the_root_selects_its_compiler",
        &monorepo,
        "svc",
        &["--base", &base, "--head", &head],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/cli"), target("svc/audit")]).forbid_global_fail_wide(),
    );
}

/// `audit`'s library target is rooted at `helper`'s source, so editing that
/// source changes both libraries.
#[test]
fn source_shared_through_a_custom_target_root_selects_every_compiler() {
    let monorepo =
        Monorepo::new(vec![ws("svc").package(pkg("helper")).package(
            pkg("audit").manifest_extra("[lib]\npath = \"../helper/src/lib.rs\""),
        )]);
    check(
        "source_shared_through_a_custom_target_root_selects_every_compiler",
        monorepo,
        &[edit(
            "svc/helper/src/lib.rs",
            "pub fn helper() -> u32 { 2 }\n",
        )],
        &Expect::exact(&[target("svc/helper"), target("svc/audit")]).forbid_global_fail_wide(),
    );
}

/// Sources outside `--root` are not indexed, so a lockfile there cannot be
/// attributed.
#[test]
fn lockfile_of_a_workspace_outside_the_root_widens_that_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("svc").package(pkg("core")),
        ws("other")
            .lockfile()
            .package(pkg("lib"))
            .package(pkg("app").dep("lib")),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "other", "app", "lib");
    let base = monorepo.commit("base");
    monorepo.write("other/Cargo.lock", &lockfile);
    let head = monorepo.commit("head");
    check_selection(
        "lockfile_of_a_workspace_outside_the_root_widens_that_workspace",
        &monorepo,
        "svc",
        &["--base", &base, "--head", &head],
        &["other/Cargo.lock"],
        &Expect::exact(&[target("other/lib"), target("other/app")])
            .require_command(CommandExpectation::new("other", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide(),
    );
}

/// A lockfile named with `--files` but unchanged over the measured range
/// cannot be attributed.
#[test]
fn lockfile_named_as_changed_but_unchanged_over_the_range_widens_its_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("cli")),
    ]);
    monorepo.commit("base");
    check_selection(
        "lockfile_named_as_changed_but_unchanged_over_the_range_widens_its_workspace",
        &monorepo,
        "",
        &["--worktree", "--files", "svc/Cargo.lock"],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/core"), target("svc/cli")])
            .require_command(CommandExpectation::new("svc", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide(),
    );
}

/// Changed paths are relative to the repository, not to `--root`, and other
/// workspaces' sources are read from disk.
#[test]
fn lockfile_is_attributed_when_root_is_a_subdirectory() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("api").dep("core"))
            .package(pkg("cli").dep("core")),
        ws("other").package(pkg("tool")),
    ]);
    let lockfile = rewind_locked_dependency(&monorepo, "svc", "cli", "core");
    let base = monorepo.commit("base");
    monorepo.write("svc/Cargo.lock", &lockfile);
    let head = monorepo.commit("head");
    check_selection(
        "lockfile_is_attributed_when_root_is_a_subdirectory",
        &monorepo,
        "svc",
        &["--base", &base, "--head", &head],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/cli")]).forbid_global_fail_wide(),
    );
}

/// `sdk/state` builds `core/math` with `core`'s workspace dependencies, so a
/// feature change there reaches it although `sdk`'s lockfile is untouched.
#[test]
fn workspace_dependency_change_reaches_dependents_in_other_workspaces() {
    let manifest = |features: &str| {
        format!(
            "[workspace]\nmembers = [\"util\", \"math\", \"other\"]\nresolver = \
             \"2\"\n\n[workspace.dependencies]\nutil = {{ path = \"util\"{features} }}\n"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("core")
            .lockfile()
            .file("Cargo.toml", &manifest(""))
            .package(pkg("util").feature("loud", &[]))
            .package(pkg("math").manifest_extra("[dependencies]\nutil = { workspace = true }"))
            .package(pkg("other")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    check(
        "workspace_dependency_change_reaches_dependents_in_other_workspaces",
        monorepo,
        &[edit(
            "core/Cargo.toml",
            &manifest(", features = [\"loud\"]"),
        )],
        &Expect::exact(&[
            target("core/util"),
            target("core/math"),
            target("sdk/state"),
        ])
        .forbid_global_fail_wide(),
    );
}

/// `[workspace.package]` is inherited wherever a member is built, so a change
/// that cannot be attributed still reaches `sdk/state` through `core/math`.
#[test]
fn unattributed_workspace_manifest_reaches_dependents_in_other_workspaces() {
    let manifest = |package: &str| {
        format!(
            "[workspace]\nmembers = [\"util\", \"math\", \"other\"]\nresolver = \
             \"2\"\n{package}\n[workspace.dependencies]\nutil = {{ path = \"util\" }}\n"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("core")
            .lockfile()
            .file("Cargo.toml", &manifest(""))
            .package(pkg("util"))
            .package(pkg("math").manifest_extra("[dependencies]\nutil = { workspace = true }"))
            .package(pkg("other")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    check(
        "unattributed_workspace_manifest_reaches_dependents_in_other_workspaces",
        monorepo,
        &[edit(
            "core/Cargo.toml",
            &manifest("\n[workspace.package]\nlicense = \"MIT\"\n"),
        )],
        &Expect::exact(&[
            target("core/util"),
            target("core/math"),
            target("core/other"),
            target("sdk/state"),
        ])
        .require_command(CommandExpectation::new("core", CommandMode::WorkspaceWide))
        .forbid_global_fail_wide(),
    );
}

/// A root package's dependents in other workspaces stay selected when its
/// workspace manifest cannot be attributed, even beside a test-only edit that
/// would otherwise narrow the selection.
#[test]
fn unattributed_root_package_manifest_keeps_its_dependents() {
    let root = |extra: &str| {
        format!(
            "[package]\nname = \"rootpkg\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[workspace]\nmembers = [\"member\"]\nresolver = \"2\"\n{extra}"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("rootpkg")
            .lockfile()
            .file("Cargo.toml", &root(""))
            .file("src/lib.rs", "pub fn rootpkg() -> u32 { 1 }\n")
            .package(pkg("member")),
        ws("w2").package(pkg("other")),
        ws("w3").package(pkg("consumer").dep_at("rootpkg", "../../rootpkg")),
    ]);
    check(
        "unattributed_root_package_manifest_keeps_its_dependents",
        monorepo,
        &[
            edit(
                "rootpkg/Cargo.toml",
                &root(
                    "\n[profile.dev]\nopt-level = 1\n\n[dependencies]\nmember = { path = \
                     \"member\" }\n",
                ),
            ),
            edit(
                "w2/other/tests/smoke.rs",
                "#[test]\nfn smoke() {\n    assert_eq!(1, 1);\n}\n",
            ),
        ],
        &Expect::exact(&[
            target("rootpkg/member"),
            target("w2/other"),
            target("w3/consumer"),
        ])
        .require_command(CommandExpectation::new(
            "rootpkg",
            CommandMode::WorkspaceWide,
        ))
        .forbid_global_fail_wide(),
    );
}

/// A workspace manifest that changes no workspace dependency needs no
/// lockfile, so a metadata edit to its root package stays with that package.
#[test]
fn root_package_metadata_edit_needs_no_workspace_lockfile() {
    let root = |description: &str| {
        format!(
            "[package]\nname = \"rooted\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n{description}\n[workspace]\nmembers = [\"leaf\"]\nresolver = \"2\"\n"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("rooted")
            .file("Cargo.toml", &root(""))
            .file("src/lib.rs", "pub fn rooted() -> u32 { 1 }\n")
            .package(pkg("leaf")),
    ]);
    check(
        "root_package_metadata_edit_needs_no_workspace_lockfile",
        monorepo,
        &[edit(
            "rooted/Cargo.toml",
            &root("keywords = [\"rooted\"]\n"),
        )],
        &Expect::exact(&[target("rooted/rooted")]).forbid_global_fail_wide(),
    );
}

/// A standalone package's manifest declares no workspace, so a metadata edit
/// stays with the package as for any member.
#[test]
fn standalone_package_manifest_edit_stays_package_local() {
    let solo = |description: &str| {
        format!(
            "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{description}"
        )
    };
    let monorepo = Monorepo::new(vec![
        ws("solo")
            .file("Cargo.toml", &solo(""))
            .file("src/lib.rs", "pub fn solo() -> u32 { 1 }\n"),
        ws("app").package(pkg("consumer").dep_at("solo", "../../solo")),
    ]);
    check(
        "standalone_package_manifest_edit_stays_package_local",
        monorepo,
        &[edit("solo/Cargo.toml", &solo("keywords = [\"solo\"]\n"))],
        &Expect::exact(&[target("solo/solo")]).forbid_global_fail_wide(),
    );
}

/// CI checks out the merge of the pull request into `master`, whose lockfile
/// also carries `master`'s own change since the pull request branched
/// (`api`'s edge). Only the pull request's change (`cli`'s edge) is
/// attributed.
#[test]
fn merge_checkout_attributes_only_the_merged_branch_lockfile_change() {
    let monorepo = Monorepo::new(vec![
        ws("svc")
            .lockfile()
            .package(pkg("core"))
            .package(pkg("api").dep("core"))
            .package(pkg("cli").dep("core")),
    ]);
    let full = fs::read_to_string(monorepo.root().join("svc/Cargo.lock")).expect("read lockfile");
    let (api_entry, api_locked) = locked_edge("api", "core");
    let (cli_entry, cli_locked) = locked_edge("cli", "core");
    assert!(
        full.contains(&api_locked) && full.contains(&cli_locked),
        "{full}"
    );
    let without_api = full.replace(&api_locked, &api_entry);
    let without_cli = full.replace(&cli_locked, &cli_entry);
    monorepo.write(
        "svc/Cargo.lock",
        &without_api.replace(&cli_locked, &cli_entry),
    );
    let base = monorepo.commit("base");
    monorepo.write("svc/Cargo.lock", &without_api);
    let pull = monorepo.commit("pull request");
    monorepo.write("svc/Cargo.lock", &without_cli);
    let master = monorepo.commit_with_parents("master", &[&base]);
    monorepo.write("svc/Cargo.lock", &full);
    monorepo.commit_with_parents("merge", &[&master, &pull]);
    check_selection(
        "merge_checkout_attributes_only_the_merged_branch_lockfile_change",
        &monorepo,
        "",
        &["--base", &base, "--head", &pull],
        &["svc/Cargo.lock"],
        &Expect::exact(&[target("svc/cli")]).forbid_global_fail_wide(),
    );
}

/// `lockfile` with an edge from `package`, which locks no dependencies, to
/// `dependency`.
fn with_locked_dependency(lockfile: &str, package: &str, dependency: &str) -> String {
    let (entry, locked) = locked_edge(package, dependency);
    assert!(lockfile.contains(&format!("{entry}\n")), "{lockfile}");
    lockfile.replace(&entry, &locked)
}

/// `package`'s locked entry without and with its edge to `dependency`.
fn locked_edge(package: &str, dependency: &str) -> (String, String) {
    let entry = format!("name = \"{package}\"\nversion = \"0.1.0\"\n");
    let locked = format!("{entry}dependencies = [\n \"{dependency}\",\n]\n");
    (entry, locked)
}

/// ferris reports a workspace as affected without naming any crate, the shape a
/// workspace-level input produces.
fn workspace_level_payload(monorepo: &Monorepo, workspace: &str) -> FerrisPayload {
    let workspace_payload = FerrisWorkspace {
        name: workspace.to_string(),
        path: monorepo.workspace_path(workspace),
    };
    FerrisPayload {
        affected_crates: Vec::new(),
        affected_workspaces: vec![workspace_payload.clone()],
        directly_affected_crates: Vec::new(),
        directly_affected_workspaces: vec![workspace_payload],
    }
}

#[test]
fn target_specific_dependency_change_selects_holder() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("helper"))
            .package(pkg("api").manifest_extra(
                "[target.'cfg(unix)'.dependencies]\nhelper = { path = \"../helper\" }",
            ))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "target_specific_dependency_change_selects_holder",
        monorepo,
        &[edit(
            "app/helper/src/lib.rs",
            "pub fn helper() -> u32 { 2 }\n",
        )],
        &Expect::exact(&[
            target("app/helper"),
            target("app/api"),
            target("app/consumer"),
        ])
        .note(
            "a target-specific dependency edge is only visible through Cargo metadata, so the \
             index closure must repair the scripted ferris report",
        ),
    );
}

#[test]
fn wrapped_cargo_dispatch_failure_does_not_widen_selection() {
    let monorepo = Monorepo::new(vec![
        ws("core")
            .package(pkg("math"))
            .package(pkg("app").dep("math")),
    ]);
    check_with_wrapped_cargo(
        "wrapped_cargo_dispatch_failure_does_not_widen_selection",
        monorepo,
        &[edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n")],
        &Expect::exact(&[target("core/math"), target("core/app")])
            .forbid_global_fail_wide()
            .note(
                "direct cargo-ferris-wheel invocation must not depend on Cargo's \
                 external-subcommand dispatch, which fails under build-cache wrappers",
            ),
    );
}

#[test]
fn included_test_source_change_selects_consumers() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(
                pkg("api")
                    .lib_source("include!(\"../tests/shared.rs\");\n\npub fn api() -> u32 { 1 }\n")
                    .file("tests/shared.rs", "pub fn shared_helper() -> u32 { 2 }\n"),
            )
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "included_test_source_change_selects_consumers",
        monorepo,
        &[edit(
            "app/api/tests/shared.rs",
            "pub fn shared_helper() -> u32 { 3 }\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "a test-directory file that the library includes via include! changes the library, so \
             dependents must stay selected",
        ),
    );
}

#[test]
fn integration_test_change_in_leaf_package_stays_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("shared").file("tests/it.rs", "#[test]\nfn shared_works() {}\n"))
            .package(pkg("api").dep("shared")),
    ]);
    check(
        "integration_test_change_in_leaf_package_stays_local",
        monorepo,
        &[edit(
            "app/shared/tests/it.rs",
            "#[test]\nfn shared_works() {}\n\n#[test]\nfn shared_also_works() {}\n",
        )],
        &Expect::exact(&[target("app/shared")]).note(
            "integration test targets are not linked into the library, so dependents stay \
             unselected",
        ),
    );
}

#[test]
fn build_script_change_selects_package_and_dependents_only() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("codegen").file("build.rs", "fn main() {}\n"))
            .package(pkg("consumer").dep("codegen"))
            .package(pkg("unrelated")),
    ]);
    check(
        "build_script_change_selects_package_and_dependents_only",
        monorepo,
        &[edit(
            "app/codegen/build.rs",
            "fn main() {\n    // regenerated\n}\n",
        )],
        &Expect::exact(&[target("app/codegen"), target("app/consumer")]).note(
            "build scripts can change generated code for dependents, but not for unrelated crates",
        ),
    );
}

#[test]
fn build_script_change_in_leaf_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("codegen").file("build.rs", "fn main() {}\n"))
            .package(pkg("unrelated")),
    ]);
    check(
        "build_script_change_in_leaf_stays_package_local",
        monorepo,
        &[edit(
            "app/codegen/build.rs",
            "fn main() {\n    // regenerated\n}\n",
        )],
        &Expect::exact(&[target("app/codegen")]).forbid_global_fail_wide(),
    );
}

#[test]
fn include_macro_source_outside_packages_selects_consumer_closure() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").lib_source(
                "include!(\"../../shared/generated.rs\");\n\npub fn api() -> u32 { 1 }\n",
            ))
            .package(pkg("consumer").dep("api"))
            .file("shared/generated.rs", "pub fn generated() -> u32 { 7 }\n"),
    ]);
    check(
        "include_macro_source_outside_packages_selects_consumer_closure",
        monorepo,
        &[edit(
            "app/shared/generated.rs",
            "pub fn generated() -> u32 { 8 }\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "an included source outside every package still selects its consumers and their \
             closure",
        ),
    );
}

#[test]
fn include_str_data_file_selects_owning_package_closure() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(
                pkg("api")
                    .lib_source(
                        "const QUERY: &str = include_str!(\"../templates/query.sql\");\n\npub fn \
                         api() -> u32 { 1 }\n",
                    )
                    .file("templates/query.sql", "select 1;\n"),
            )
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "include_str_data_file_selects_owning_package_closure",
        monorepo,
        &[edit("app/api/templates/query.sql", "select 2;\n")],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "included data files select the consuming package and its closure without widening",
        ),
    );
}

#[test]
fn wide_workspace_selects_only_the_dependency_path() {
    let monorepo = Monorepo::new(vec![
        ws("platform")
            .package(pkg("core"))
            .package(pkg("service-a").dep("core"))
            .package(pkg("service-b").dep("service-a"))
            .package(pkg("sibling-one"))
            .package(pkg("sibling-two"))
            .package(pkg("sibling-three")),
    ]);
    check(
        "wide_workspace_selects_only_the_dependency_path",
        monorepo,
        &[edit(
            "platform/core/src/lib.rs",
            "pub fn core() -> u32 { 2 }\n",
        )],
        &Expect::exact(&[
            target("platform/core"),
            target("platform/service-a"),
            target("platform/service-b"),
        ])
        .note("sibling crates in the same workspace are not on the dependency path"),
    );
}

#[test]
fn bench_change_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("perf").file("benches/perf.rs", "fn main() {}\n"))
            .package(pkg("consumer").dep("perf")),
    ]);
    check(
        "bench_change_stays_package_local",
        monorepo,
        &[edit(
            "app/perf/benches/perf.rs",
            "fn main() {\n    // tuned\n}\n",
        )],
        &Expect::exact(&[target("app/perf")])
            .note("bench targets are not linked into the library, so dependents stay unselected"),
    );
}

#[test]
fn example_change_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("demo").file("examples/demo.rs", "fn main() {}\n"))
            .package(pkg("consumer").dep("demo")),
    ]);
    check(
        "example_change_stays_package_local",
        monorepo,
        &[edit(
            "app/demo/examples/demo.rs",
            "fn main() {\n    // demo\n}\n",
        )],
        &Expect::exact(&[target("app/demo")])
            .note("example targets are not linked into the library, so dependents stay unselected"),
    );
}

#[test]
fn semantic_manifest_change_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("helper"))
            .package(pkg("api"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "semantic_manifest_change_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nhelper = { path = \"../helper\" }\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "adding a dependency can change api's behavior for dependents, so the closure stays",
        ),
    );
}

#[test]
fn inert_manifest_change_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "inert_manifest_change_stays_package_local",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\nkeywords = \
             [\"api\"]\n",
        )],
        &Expect::exact(&[target("app/api")])
            .note("edits confined to inert metadata do not change what dependents compile"),
    );
}

#[test]
fn inert_manifest_change_that_replaces_metadata_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").manifest_extra("keywords = [\"old\"]"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "inert_manifest_change_that_replaces_metadata_stays_package_local",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\nkeywords = \
             [\"new\"]\n",
        )],
        &Expect::exact(&[target("app/api")])
            .note("a metadata line it removes is as inert as the one it adds"),
    );
}

/// Cargo hands `description` to compiled code as `CARGO_PKG_DESCRIPTION`, so a
/// dependent's tests can observe it.
#[test]
fn cargo_exposed_metadata_change_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "cargo_exposed_metadata_change_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndescription = \
             \"api crate\"\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]),
    );
}

/// The merge resolves a conflict by keeping the pull request's manifest, which
/// only adds keywords, and so drops the default feature `master` added. The
/// merge is compared with `master` as well as the pull request's own change.
#[test]
fn merge_checkout_that_undoes_a_target_branch_manifest_change_selects_dependents() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").feature("extra", &[]))
            .package(pkg("consumer").dep("api")),
    ]);
    let path = "app/api/Cargo.toml";
    let manifest = fs::read_to_string(monorepo.root().join(path)).expect("read manifest");
    let base = monorepo.commit("base");
    let pull_request = manifest.replace("[package]\n", "[package]\nkeywords = [\"api\"]\n");
    monorepo.write(path, &pull_request);
    let pull = monorepo.commit("pull request");
    monorepo.write(path, &format!("{manifest}default = [\"extra\"]\n"));
    let master = monorepo.commit_with_parents("master", &[&base]);
    monorepo.write(path, &pull_request);
    monorepo.commit_with_parents("merge", &[&master, &pull]);
    check_selection(
        "merge_checkout_that_undoes_a_target_branch_manifest_change_selects_dependents",
        &monorepo,
        "",
        &["--base", &base, "--head", &pull],
        &[path],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).forbid_global_fail_wide(),
    );
}

#[test]
fn inert_manifest_addition_with_removed_dependency_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("helper"))
            .package(pkg("api").dep("helper"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "inert_manifest_addition_with_removed_dependency_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\nkeywords = \
             [\"api\"]\n\n[dependencies]\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "removing a dependency changes what api builds with even though the only added line \
             is inert",
        ),
    );
}

#[test]
fn inert_manifest_addition_with_removed_feature_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").feature("extra", &[]))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "inert_manifest_addition_with_removed_feature_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\nkeywords = \
             [\"api\"]\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")])
            .note("removing a feature table changes what dependents can enable on api"),
    );
}

#[test]
fn manifest_and_library_changes_keep_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api"))
            .package(pkg("consumer").dep("api"))
            .package(pkg("unrelated")),
    ]);
    check(
        "manifest_and_library_changes_keep_dependents_selected",
        monorepo,
        &[
            edit(
                "app/api/Cargo.toml",
                "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndescription \
                 = \"api crate\"\n",
            ),
            edit("app/api/src/lib.rs", "pub fn api() -> u32 { 2 }\n"),
        ],
        &Expect::exact(&[target("app/api"), target("app/consumer")])
            .note("package metadata cannot hide a production change in the same package"),
    );
}

#[test]
fn bin_and_library_changes_keep_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").file("src/main.rs", "fn main() {}\n"))
            .package(pkg("consumer").dep("api"))
            .package(pkg("unrelated")),
    ]);
    check(
        "bin_and_library_changes_keep_dependents_selected",
        monorepo,
        &[
            edit(
                "app/api/src/main.rs",
                "fn main() { println!(\"changed\"); }\n",
            ),
            edit("app/api/src/lib.rs", "pub fn api() -> u32 { 2 }\n"),
        ],
        &Expect::exact(&[target("app/api"), target("app/consumer")])
            .note("a binary entrypoint cannot hide a library change in the same package"),
    );
}

#[test]
fn bin_entrypoint_only_change_stays_package_local() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(pkg("api").file("src/main.rs", "fn main() {}\n"))
            .package(pkg("consumer").dep("api")),
    ]);
    check(
        "bin_entrypoint_only_change_stays_package_local",
        monorepo,
        &[edit(
            "app/api/src/main.rs",
            "fn main() { println!(\"changed\"); }\n",
        )],
        &Expect::exact(&[target("app/api")])
            .note("a binary entrypoint not included elsewhere cannot affect library consumers"),
    );
}

#[test]
fn included_bin_entrypoint_change_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(
                pkg("api")
                    .lib_source("include!(\"main.rs\");\n\npub fn api() -> u32 { 1 }\n")
                    .file("src/main.rs", "pub fn main() {}\n"),
            )
            .package(pkg("consumer").dep("api"))
            .package(pkg("unrelated")),
    ]);
    check(
        "included_bin_entrypoint_change_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/src/main.rs",
            "pub fn main() { println!(\"changed\"); }\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]).note(
            "a binary entrypoint included by the library also changes production library code",
        ),
    );
}

#[test]
fn included_manifest_change_keeps_dependents_selected() {
    let monorepo = Monorepo::new(vec![
        ws("app")
            .package(
                pkg("api")
                    .lib_source("pub const MANIFEST: &str = include_str!(\"../Cargo.toml\");\n"),
            )
            .package(pkg("consumer").dep("api"))
            .package(pkg("unrelated")),
    ]);
    check(
        "included_manifest_change_keeps_dependents_selected",
        monorepo,
        &[edit(
            "app/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndescription = \
             \"embedded metadata\"\n",
        )],
        &Expect::exact(&[target("app/api"), target("app/consumer")]),
    );
}

#[test]
fn scripted_ferris_under_report_is_repaired_from_index_closure() {
    let monorepo = Monorepo::new(vec![
        ws("core")
            .package(pkg("math"))
            .package(pkg("app").dep("math")),
    ]);
    let workspace_path = monorepo.workspace_path("core");
    let payload = FerrisPayload {
        affected_crates: vec![FerrisCrate {
            name: "math".to_string(),
            workspace: "core".to_string(),
            is_directly_affected: true,
            is_standalone: false,
        }],
        affected_workspaces: vec![FerrisWorkspace {
            name: "core".to_string(),
            path: workspace_path.clone(),
        }],
        directly_affected_crates: vec!["math".to_string()],
        directly_affected_workspaces: vec![FerrisWorkspace {
            name: "core".to_string(),
            path: workspace_path,
        }],
    };
    check_with_ferris(
        "scripted_ferris_under_report_is_repaired_from_index_closure",
        monorepo,
        &[edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n")],
        &Expect::exact(&[target("core/math"), target("core/app")]).note(
            "when ferris omits a dependent, the index-derived reverse closure must still be \
             selected without widening the workspace",
        ),
        Some(payload),
    );
}

/// ferris-wheel reports no packages for a workspace-level file, so the
/// workspace itself is the only owner litmus can recover. That owner must come
/// from the index, not from ferris's (empty) affected-workspace list.
#[test]
fn workspace_lockfile_change_without_ferris_signal_stays_in_own_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .lockfile()
            .package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    let lockfile =
        fs::read_to_string(monorepo.root().join("sdk/Cargo.lock")).expect("read lockfile");
    let changed_lockfile = lockfile.replace(
        "name = \"state\"\nversion = \"0.1.0\"",
        "name = \"state\"\nversion = \"0.1.1\"",
    );
    assert_ne!(
        lockfile, changed_lockfile,
        "lockfile bump must change content"
    );
    check(
        "workspace_lockfile_change_without_ferris_signal_stays_in_own_workspace",
        monorepo,
        &[edit("sdk/Cargo.lock", &changed_lockfile)],
        &Expect::exact(&[target("sdk/state")])
            .require_command(CommandExpectation::new("sdk", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide()
            .note(
                "a workspace lockfile has no owning package; widening must stay inside that \
                 workspace even when ferris reports nothing for it",
            ),
    );
}

#[test]
fn workspace_data_file_change_without_ferris_signal_stays_in_own_workspace() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .file("db/migrations/0001_init.sql", "select 1;\n")
            .package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    check(
        "workspace_data_file_change_without_ferris_signal_stays_in_own_workspace",
        monorepo,
        &[edit("sdk/db/migrations/0001_init.sql", "select 2;\n")],
        &Expect::exact(&[target("sdk/state")])
            .require_command(CommandExpectation::new("sdk", CommandMode::WorkspaceWide))
            .forbid_global_fail_wide()
            .note(
                "a workspace-level data file has no owning package; the containing workspace is \
                 the narrowest owner the index can prove",
            ),
    );
}

#[test]
fn documentation_change_outside_workspaces_selects_nothing() {
    let monorepo = Monorepo::new(vec![ws("core").package(pkg("math"))]);
    check(
        "documentation_change_outside_workspaces_selects_nothing",
        monorepo,
        &[create("docs/notes.md", "release notes\n")],
        &Expect::exact::<&str>(&[]).forbid_global_fail_wide().note(
            "prose cannot be compiled, executed, or read by a build without an indexed include \
             relationship",
        ),
    );
}

/// `audit` embeds the guide through a `macro_rules!` wrapper litmus cannot
/// see through, so an edit to an otherwise inert file still selects it.
#[test]
fn inert_file_selects_packages_with_unresolved_includes() {
    let monorepo = Monorepo::new(vec![ws("core").package(pkg("math")).package(
        pkg("audit").lib_source(
            "macro_rules! embed {\n    ($path:literal) => { include_str!($path) };\n}\npub const \
             GUIDE: &str = embed!(\"../../../docs/guide.md\");\n",
        ),
    )]);
    check(
        "inert_file_selects_packages_with_unresolved_includes",
        monorepo,
        &[create("docs/guide.md", "guide\n")],
        &Expect::exact(&[target("core/audit")]).forbid_global_fail_wide(),
    );
}

#[test]
fn documentation_change_does_not_widen_a_rust_change() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    check(
        "documentation_change_does_not_widen_a_rust_change",
        monorepo,
        &[
            edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n"),
            create("docs/notes.md", "release notes\n"),
            create("sdk/README.md", "sdk docs\n"),
        ],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note(
                "documentation, including a README inside a workspace, must not add workspaces or \
                 packages beyond the Rust change's closure",
            ),
    );
}

#[test]
fn ci_metadata_change_does_not_widen_a_rust_change() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    check(
        "ci_metadata_change_does_not_widen_a_rust_change",
        monorepo,
        &[
            edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n"),
            create(".github/workflows/ci.yaml", "name: ci\n"),
            create(".agents/skills/review/SKILL.md", "# review\n"),
        ],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note("CI and agent metadata are never read by a Rust build or test"),
    );
}

#[test]
fn javascript_source_change_outside_workspaces_selects_nothing() {
    let monorepo = Monorepo::new(vec![ws("core").package(pkg("math"))]);
    check(
        "javascript_source_change_outside_workspaces_selects_nothing",
        monorepo,
        &[create("web/src/main.tsx", "export const app = 1;\n")],
        &Expect::exact::<&str>(&[]).forbid_global_fail_wide().note(
            "JavaScript and TypeScript sources are never built or run by Cargo; repos whose \
             builds read them map them with [[rules]]",
        ),
    );
}

#[test]
fn javascript_source_change_does_not_widen_a_rust_change() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    check(
        "javascript_source_change_does_not_widen_a_rust_change",
        monorepo,
        &[
            edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n"),
            create("web/src/main.ts", "export const app = 1;\n"),
        ],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note(
                "a JavaScript or TypeScript tree outside every workspace must not add workspaces \
                 or packages beyond the Rust change's closure",
            ),
    );
}

#[test]
fn configured_ignore_rule_marks_repo_specific_paths_inert() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    monorepo.write(
        ".cargo-litmus.toml",
        "[[rules]]\npaths = [\"ts/**\"]\nselection = \"ignore\"\n",
    );
    check(
        "configured_ignore_rule_marks_repo_specific_paths_inert",
        monorepo,
        &[
            edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n"),
            create("ts/app.ts", "export const x = 1;\n"),
        ],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note(
                "an ignore rule, and the configuration file itself, must not widen selection or \
                 disable narrowing",
            ),
    );
}

#[test]
fn configured_mapping_beats_broad_ignore_rule() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    monorepo.write(
        ".cargo-litmus.toml",
        "[[rules]]\npaths = [\"ts/**\"]\nselection = \"ignore\"\n\n[[rules]]\npaths = \
         [\"ts/tests/mocks/**\"]\npackages = [\"math\"]\nselection = \"packages\"\n",
    );
    check(
        "configured_mapping_beats_broad_ignore_rule",
        monorepo,
        &[create("ts/tests/mocks/account.json", "{}\n")],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note(
                "a path matched by both an ignore rule and a packages rule stays a real input; \
                 the mapping selects the consuming package instead of dropping or widening",
            ),
    );
}

#[test]
fn javascript_source_under_package_root_stays_conservative() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    check(
        "javascript_source_under_package_root_stays_conservative",
        monorepo,
        &[create(
            "core/math/src/gen/tables.ts",
            "export const table = [1];\n",
        )],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .forbid_global_fail_wide()
            .note(
                "inert classification stops at package roots: package code can read sibling files \
                 through CARGO_MANIFEST_DIR, so the JavaScript class must not swallow them",
            ),
    );
}

#[test]
fn configured_ignore_rule_keeps_module_narrowing() {
    let base_lib = "pub fn adds(left: u32, right: u32) -> u32 {\n    left + \
                    right\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    \
                    fn adds_numbers() {\n        assert_eq!(adds(1, 2), 3);\n    }\n}\n";
    let changed_lib =
        "pub fn adds(left: u32, right: u32) -> u32 {\n    left + right\n}\n\n#[cfg(test)]\nmod \
         tests {\n    use super::*;\n\n    #[test]\n    fn adds_numbers() {\n        \
         assert_eq!(adds(1, 2), 3);\n    }\n\n    #[test]\n    fn adds_zero() {\n        \
         assert_eq!(adds(0, 0), 0);\n    }\n}\n";
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math").lib_source(base_lib)),
        ws("sdk")
            .package(pkg("state").dep_at("math", "../../core/math"))
            .package(pkg("unrelated")),
    ]);
    monorepo.write(
        ".cargo-litmus.toml",
        "[[rules]]\npaths = [\"ts/**\"]\nselection = \"ignore\"\n",
    );
    check(
        "configured_ignore_rule_keeps_module_narrowing",
        monorepo,
        &[
            edit("core/math/src/lib.rs", changed_lib),
            create("ts/app.ts", "export const x = 1;\n"),
        ],
        &Expect::exact(&[target("core/math")])
            .require_command(CommandExpectation::new("core", CommandMode::Module).package("math"))
            .forbid_global_fail_wide()
            .note(
                "an ignore rule cannot force the ferris closure; the test-module change must stay \
                 a module filter",
            ),
    );
}

#[test]
fn package_readme_change_keeps_package_closure() {
    let monorepo = Monorepo::new(vec![
        ws("core")
            .package(pkg("math").file("README.md", "math notes\n"))
            .package(pkg("app").dep("math")),
    ]);
    check(
        "package_readme_change_keeps_package_closure",
        monorepo,
        &[edit("core/math/README.md", "math notes, revised\n")],
        &Expect::exact(&[target("core/math"), target("core/app")])
            .forbid_global_fail_wide()
            .note(
                "a file beneath a package root stays conservative: package code can read it \
                 through paths litmus cannot index (CARGO_MANIFEST_DIR, computed paths), so the \
                 owning package's closure remains the answer",
            ),
    );
}

#[test]
fn mixed_change_widens_each_file_to_its_own_owner() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
        ws("tools")
            .file("db/schema.sql", "select 1;\n")
            .package(pkg("cli")),
    ]);
    check(
        "mixed_change_widens_each_file_to_its_own_owner",
        monorepo,
        &[
            edit("core/math/src/lib.rs", "pub fn math() -> u32 { 2 }\n"),
            edit("tools/db/schema.sql", "select 2;\n"),
        ],
        &Expect::exact(&[
            target("core/math"),
            target("sdk/state"),
            target("tools/cli"),
        ])
        .require_command(CommandExpectation::new("tools", CommandMode::WorkspaceWide))
        .forbid_global_fail_wide()
        .note(
            "a workspace-level data file must widen its own workspace even when ferris reports \
             only the Rust change's workspaces; partial mapping must not fail wide",
        ),
    );
}

#[test]
fn nested_cargo_config_stays_conservative() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    monorepo.write("sdk/.cargo/config.toml", "[build]\nrustflags = []\n");
    check(
        "nested_cargo_config_stays_conservative",
        monorepo,
        &[edit(
            "sdk/.cargo/config.toml",
            "[build]\nrustflags = [\"-Copt-level=2\"]\n",
        )],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .require_global_fail_wide()
            .note(
                "Cargo configuration resolves by walking up the directory tree and can be merged \
                 with ancestors, so it widens every workspace rather than one owner",
            ),
    );
}

#[test]
fn default_inert_paths_disabled_keeps_documentation_conservative() {
    let monorepo = Monorepo::new(vec![
        ws("core").package(pkg("math")),
        ws("sdk").package(pkg("state").dep_at("math", "../../core/math")),
    ]);
    monorepo.write(".cargo-litmus.toml", "default-inert-paths = false\n");
    check(
        "default_inert_paths_disabled_keeps_documentation_conservative",
        monorepo,
        &[create("docs/notes.md", "release notes\n")],
        &Expect::exact(&[target("core/math"), target("sdk/state")])
            .require_global_fail_wide()
            .note(
                "with the built-in classes disabled, an unmapped file widens to every workspace \
                 again",
            ),
    );
}

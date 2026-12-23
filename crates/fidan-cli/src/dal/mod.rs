mod api;
mod archive;
mod config;
#[cfg(test)]
mod credential_tests;
mod resolver;
use resolver::PackageResolver;

use crate::prompts::prompt_yes_no;
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use fidan_diagnostics::{Severity, render_message_to_stderr};
use fidan_driver::dal::{
    DalCliMeta, DalDependencySpec, DalLock, DalManifest, cli_binary_stem, global_bin_dir,
    global_dal_dir, global_lock_path, global_package_store, global_roots_path, local_bin_dir,
    local_package_store, lock_dal_operation, module_dir_name, package_install_dir,
    project_root_or_fallback, prune_lock_to_dependencies, read_dependency_roots_if_exists,
    read_lock_from_path, read_lock_if_exists, read_manifest, read_manifest_if_exists,
    validate_feature_name, validate_package_name, write_global_state, write_project_state,
};
#[cfg(test)]
use fidan_driver::dal::{
    DalLockedPackage, lock_path, write_dependency_roots, write_lock, write_lock_to_path,
    write_manifest,
};
use fidan_driver::install::ensure_persistent_path_entry;
use fidan_driver::{
    CompileOptions, ExecutionMode, Session, compile, compile_file_to_mir, resolve_fidan_home,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use self::api::DalClient;
use self::archive::{build_package_archive, install_downloaded_package};

#[derive(Subcommand)]
pub(crate) enum DalCommand {
    /// Store a Dal API token in the OS keychain for CLI use
    Login {
        /// Dal API token from the dashboard
        #[arg(long)]
        token: Option<String>,
        /// Override the Dal registry base URL
        #[arg(long)]
        registry: Option<String>,
    },
    /// Remove the stored Dal API token from the OS keychain
    Logout {
        /// Override the Dal registry whose saved token is removed
        #[arg(long)]
        registry: Option<String>,
    },
    /// Show the currently authenticated Dal account
    Whoami {
        /// Override the Dal registry base URL
        #[arg(long)]
        registry: Option<String>,
    },
    /// Search Dal packages
    Search {
        query: String,
        #[arg(long, default_value = "1")]
        page: u32,
        #[arg(long, default_value = "10")]
        per_page: u32,
        #[arg(long)]
        registry: Option<String>,
    },
    /// Show package metadata and versions
    Info {
        package: String,
        #[arg(long)]
        registry: Option<String>,
    },
    /// Download and vendor a package into an importable local module layout
    Add {
        package: String,
        /// SemVer requirement or exact version
        #[arg(long)]
        version: Option<String>,
        /// Parent directory to install into (default: current directory)
        #[arg(long)]
        into: Option<PathBuf>,
        /// Install into the global FIDAN_HOME package store instead of the project-local .dal store
        #[arg(long, conflicts_with = "into")]
        global: bool,
        /// Overwrite an existing installed package directory
        #[arg(long)]
        force: bool,
        #[arg(long)]
        registry: Option<String>,
    },
    /// Remove an installed package from the managed local/global DAL stores
    Remove {
        package: String,
        /// Parent directory used with `dal add --into`
        #[arg(long)]
        into: Option<PathBuf>,
        /// Remove from the global FIDAN_HOME package store
        #[arg(long, conflicts_with = "into")]
        global: bool,
        /// Skip the interactive confirmation prompt
        #[arg(long)]
        confirm: bool,
    },
    /// Build a canonical Dal .tar.gz archive locally without publishing
    Package {
        /// Package project directory containing `dal.toml`
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Output archive path (default: {name}-{version}.tar.gz in current dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Build and publish the current package to Dal
    Publish {
        /// Package project directory containing `dal.toml`
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        registry: Option<String>,
    },
    /// Yank a published package version
    Yank {
        package: String,
        version: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        registry: Option<String>,
    },
    /// Unyank a published package version
    Unyank {
        package: String,
        version: String,
        #[arg(long)]
        registry: Option<String>,
    },
}

pub(crate) fn run(command: DalCommand) -> Result<()> {
    match command {
        DalCommand::Login { token, registry } => run_login(token, registry),
        DalCommand::Logout { registry } => run_logout(registry),
        DalCommand::Whoami { registry } => run_whoami(registry),
        DalCommand::Search {
            query,
            page,
            per_page,
            registry,
        } => run_search(&query, page, per_page, registry),
        DalCommand::Info { package, registry } => run_info(&package, registry),
        DalCommand::Add {
            package,
            version,
            into,
            global,
            force,
            registry,
        } => run_add(&package, version.as_deref(), into, global, force, registry),
        DalCommand::Remove {
            package,
            into,
            global,
            confirm,
        } => run_remove(&package, into, global, confirm),
        DalCommand::Package { path, output } => run_package(&path, output),
        DalCommand::Publish { path, registry } => run_publish(&path, registry),
        DalCommand::Yank {
            package,
            version,
            reason,
            registry,
        } => run_yank(&package, &version, reason.as_deref(), registry),
        DalCommand::Unyank {
            package,
            version,
            registry,
        } => run_unyank(&package, &version, registry),
    }
}

fn run_login(token: Option<String>, registry: Option<String>) -> Result<()> {
    let registry = config::resolve_registry(registry.as_deref())?;
    let token = match token {
        Some(token) => token,
        None => prompt_token()?,
    };

    let client = DalClient::new(registry.clone(), Some(token.clone()))?;
    let user = client.whoami().context(
        "Dal token verification failed — make sure you pasted a valid API token from the dashboard",
    )?;

    config::store_token(&registry, &token)?;

    println!(
        "Logged in to {} as {}{}",
        registry,
        user.username,
        user.display_name
            .as_deref()
            .map(|name| format!(" ({name})"))
            .unwrap_or_default()
    );

    Ok(())
}

fn run_logout(registry: Option<String>) -> Result<()> {
    let registry = config::resolve_registry(registry.as_deref())?;
    config::clear_token(&registry)?;
    println!("Dal API token for {registry} removed from the OS keychain.");
    Ok(())
}

fn run_whoami(registry: Option<String>) -> Result<()> {
    let client = authenticated_client(registry)?;
    let user = client.whoami()?;

    let mut rows = vec![("username", user.username), ("email", user.email)];
    if let Some(display_name) = user.display_name {
        rows.push(("display name", display_name));
    }

    let label_width = rows
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);
    let lines = rows
        .into_iter()
        .map(|(label, value)| format!("{label:<width$}  {value}", width = label_width))
        .collect::<Vec<_>>();

    render_message_to_stderr(Severity::Note, "dal", &lines.join("\n"));
    Ok(())
}
fn run_search(query: &str, page: u32, per_page: u32, registry: Option<String>) -> Result<()> {
    let registry = config::resolve_registry(registry.as_deref())?;
    let client = DalClient::new(registry, None)?;
    let results = client.search(query, page, per_page)?;

    if results.items.is_empty() {
        println!("No packages found for `{query}`.");
        return Ok(());
    }

    println!(
        "Page {}/{} — {} result(s)",
        results.page, results.pages, results.total
    );
    for item in results.items {
        println!(
            "- {}{}",
            item.name,
            item.latest_version
                .as_deref()
                .map(|version| format!(" @ {version}"))
                .unwrap_or_default()
        );
        if let Some(description) = item.description {
            println!("  {}", description.trim());
        }
        println!("  downloads: {}", item.downloads);
    }

    Ok(())
}

fn run_info(package: &str, registry: Option<String>) -> Result<()> {
    let registry = config::resolve_registry(registry.as_deref())?;
    let client = DalClient::new(registry, None)?;
    let info = client.package_info(package)?;
    let versions = client.versions(package)?;

    println!("name: {}", info.name);
    if let Some(description) = info.description {
        println!("description: {}", description);
    }
    if let Some(license) = info.license {
        println!("license: {}", license);
    }
    if let Some(repository) = info.repository {
        println!("repository: {}", repository);
    }
    if let Some(homepage) = info.homepage {
        println!("homepage: {}", homepage);
    }
    println!("downloads: {}", info.downloads);
    println!();
    println!("versions:");
    for version in versions {
        println!(
            "- {}{}{}",
            version.version,
            if version.yanked { " [yanked]" } else { "" },
            version
                .yank_reason
                .as_deref()
                .map(|reason| format!(" — {}", reason))
                .unwrap_or_default()
        );
    }

    Ok(())
}

fn parse_package_request(raw: &str) -> Result<(String, Vec<String>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("package name must not be empty");
    }
    let Some(open) = raw.find('[') else {
        validate_package_name(raw)?;
        return Ok((raw.to_string(), vec![]));
    };
    let Some(close) = raw.strip_suffix(']').map(|_| raw.len() - 1) else {
        bail!("invalid package feature syntax `{raw}`; expected `name[feature]`");
    };
    if close < open {
        bail!("invalid package feature syntax `{raw}`");
    }
    let package = raw[..open].trim();
    validate_package_name(package)?;
    let feature_text = &raw[open + 1..close];
    let mut features = Vec::new();
    for feature in feature_text.split(',') {
        let feature = feature.trim();
        if feature.is_empty() {
            bail!("invalid package feature syntax `{raw}`");
        }
        validate_feature_name(feature)?;
        if !features.iter().any(|existing| existing == feature) {
            features.push(feature.to_string());
        }
    }
    Ok((package.to_string(), features))
}

fn run_add(
    package_arg: &str,
    version_req: Option<&str>,
    into: Option<PathBuf>,
    global: bool,
    force: bool,
    registry: Option<String>,
) -> Result<()> {
    let (package, requested_features) = parse_package_request(package_arg)?;
    let registry = config::resolve_registry(registry.as_deref())?;
    let client = DalClient::new(registry, None)?;
    if global && into.is_some() {
        bail!("`--global` cannot be used together with `--into`");
    }

    let cwd = std::env::current_dir().context("cannot determine cwd")?;
    let project_root = project_root_or_fallback(&cwd);
    let global_home = if global {
        Some(resolve_fidan_home()?)
    } else {
        None
    };
    let operation_root = if let Some(path) = &into {
        path.clone()
    } else if let Some(home) = &global_home {
        global_dal_dir(home)
    } else {
        project_root.join(".dal")
    };
    let _operation = lock_dal_operation(&operation_root)?;
    let existing_manifest = if into.is_none() && !global {
        read_manifest_if_exists(&project_root)?
    } else {
        None
    };
    let existing_global_roots = if into.is_none() && global {
        read_dependency_roots_if_exists(&global_roots_path(
            global_home.as_ref().expect("global home is set"),
        ))?
    } else {
        None
    };

    let mut requested_requirements: BTreeMap<String, DalDependencySpec> = BTreeMap::new();
    if let Some(manifest) = &existing_manifest {
        for (name, req) in fidan_driver::dal::resolve_manifest_dependencies(manifest, &[])? {
            requested_requirements.insert(name.clone(), req.clone());
        }
    }
    if let Some(roots) = &existing_global_roots {
        for (name, req) in &roots.dependencies {
            requested_requirements.insert(name.clone(), req.clone());
        }
    }

    let existing_spec = requested_requirements.get(&package).cloned();
    let top_requirement = version_req
        .map(ToOwned::to_owned)
        .or_else(|| {
            existing_spec
                .as_ref()
                .map(|spec| spec.version_req().to_string())
        })
        .unwrap_or_else(|| "*".to_string());
    let top_features = if requested_features.is_empty() {
        existing_spec
            .as_ref()
            .map(|spec| spec.features().to_vec())
            .unwrap_or_default()
    } else {
        requested_features
    };
    requested_requirements.insert(
        package.clone(),
        DalDependencySpec::detailed(top_requirement, top_features),
    );

    let existing_lock = if global {
        let path = global_lock_path(global_home.as_ref().expect("global home is set"));
        if path.exists() {
            Some(read_lock_from_path(&path)?)
        } else {
            None
        }
    } else if into.is_none() {
        read_lock_if_exists(&project_root)?
    } else {
        None
    };
    let resolver = PackageResolver::new(&client, existing_lock.as_ref());
    let resolved = resolver.resolve_all(&package, &requested_requirements)?;

    let install_root = if let Some(into_dir) = &into {
        into_dir.clone()
    } else if global {
        global_package_store(global_home.as_ref().expect("global home is set"))
    } else {
        local_package_store(&project_root)
    };
    fs::create_dir_all(&install_root)
        .with_context(|| format!("cannot create {}", install_root.display()))?;

    for package_state in resolved.packages.values() {
        let archive = resolved
            .archives
            .get(&package_state.name)
            .with_context(|| {
                format!("resolved archives did not contain `{}`", package_state.name)
            })?;
        install_downloaded_package(
            archive,
            &package_state.name,
            &package_state.version,
            &install_root,
            force,
        )?;
    }

    let manifest_requirement = version_req
        .map(ToOwned::to_owned)
        .or_else(|| {
            existing_manifest.as_ref().and_then(|manifest| {
                manifest
                    .dependencies
                    .get(&package)
                    .map(|spec| spec.version_req().to_string())
            })
        })
        .unwrap_or_else(|| format!("={}", resolved.top_version));

    let requested_package = resolved
        .packages
        .get(&package)
        .with_context(|| format!("resolved package graph did not contain `{package}`"))?;
    let installed_to = package_install_dir(&install_root, &package, &requested_package.version);
    let import_name = module_dir_name(&package);

    // Prepare the fallible CLI build before committing any dependency metadata, so a
    // compile failure preserves the consumer's manifest, lockfile and previous binary.
    let mut prepared_cli = None;
    if into.is_none()
        && let Some(cli_meta) =
            read_manifest_if_exists(&installed_to)?.and_then(|manifest| manifest.cli)
    {
        let binary_root = if global {
            global_bin_dir(global_home.as_ref().expect("global home is set"))
        } else {
            local_bin_dir(&project_root)
        };
        prepared_cli = Some(stage_package_cli(&installed_to, &cli_meta, &binary_root)?);
    }

    let mut cli_promotion = None;
    if let Some(staged) = prepared_cli {
        let backup = promote_staged_cli(&staged)?;
        cli_promotion = Some((staged, backup));
    }

    let state_result = if into.is_none() && !global {
        let mut manifest = existing_manifest.unwrap_or(DalManifest {
            package: fidan_driver::dal::DalPackageMeta {
                name: project_root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("local-project")
                    .to_string(),
                version: "0.1.0".to_string(),
                readme: Some("README.md".to_string()),
                fidan: None,
                additional_metadata: BTreeMap::new(),
            },
            dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            features: BTreeMap::new(),
            cli: None,
        });
        let features = requested_requirements
            .get(&package)
            .map(|spec| spec.features().to_vec())
            .unwrap_or_default();
        manifest.dependencies.insert(
            package.clone(),
            DalDependencySpec::detailed(manifest_requirement, features),
        );
        write_project_state(&project_root, &manifest, &resolved.to_lock())
    } else if into.is_none() && global {
        let mut roots = existing_global_roots.unwrap_or_default();
        let features = requested_requirements
            .get(&package)
            .map(|spec| spec.features().to_vec())
            .unwrap_or_default();
        roots.dependencies.insert(
            package.clone(),
            DalDependencySpec::detailed(manifest_requirement, features),
        );
        write_global_state(
            global_home.as_ref().expect("global home is set"),
            &roots,
            &resolved.to_lock(),
        )
    } else {
        Ok(None)
    };
    if let Err(error) = state_result {
        if let Some((staged, backup)) = cli_promotion.as_ref()
            && let Err(rollback_error) = rollback_promotion(&staged.target, backup.as_deref())
        {
            bail!(
                "metadata commit failed ({error:#}); CLI rollback also failed ({rollback_error:#})"
            );
        }
        return Err(error);
    }
    let retained_metadata_backup = state_result.expect("state result handled above");
    report_retained_metadata_backup(retained_metadata_backup);

    let mut extra_note = None;
    if let Some((staged, backup)) = cli_promotion {
        // The transaction is committed: finalize the promoted binary by
        // removing the retained backup. A cleanup failure must not roll
        // back a completed transaction; surface it as a note instead.
        if let Some(backup_path) = backup
            && let Err(error) = fs::remove_file(&backup_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            render_message_to_stderr(
                Severity::Note,
                "dal",
                &format!(
                    "update committed; retained previous binary `{}` could not be removed: {error}",
                    backup_path.display()
                ),
            );
        }
        if global {
            let binary_root = global_bin_dir(global_home.as_ref().expect("global home is set"));
            ensure_persistent_path_entry(&binary_root).with_context(|| {
                format!(
                    "failed to add `{}` to the persistent PATH",
                    binary_root.display()
                )
            })?;
        }
        extra_note = Some(format!("Built CLI binary at {}", staged.target.display()));
    }

    println!(
        "Installed {}@{} into {}",
        package,
        requested_package.version,
        installed_to.display()
    );
    println!("Import it in Fidan with: use {import_name}");
    if let Some(note) = extra_note {
        println!("{note}");
    }

    Ok(())
}

fn run_remove(package: &str, into: Option<PathBuf>, global: bool, confirm: bool) -> Result<()> {
    validate_package_name(package)?;
    if global && into.is_some() {
        bail!("`--global` cannot be used together with `--into`");
    }

    let scope = if let Some(into_dir) = &into {
        format!("custom install root `{}`", into_dir.display())
    } else if global {
        "global DAL store".to_string()
    } else {
        "local project DAL store".to_string()
    };

    if !confirm && !prompt_yes_no(&format!("remove `{package}` from the {scope}?"), false)? {
        println!("Cancelled.");
        return Ok(());
    }

    if let Some(into_dir) = into {
        let _operation = lock_dal_operation(&into_dir)?;
        let target_dir = into_dir.join(module_dir_name(package));
        if !target_dir.exists() {
            bail!(
                "package `{package}` is not installed under `{}`",
                into_dir.display()
            );
        }
        fs::remove_dir_all(&target_dir)
            .with_context(|| format!("cannot remove {}", target_dir.display()))?;
        println!("Removed {} from {}", package, target_dir.display());
        return Ok(());
    }

    if global {
        let home = resolve_fidan_home()?;
        remove_global_package(package, &home)
    } else {
        let cwd = std::env::current_dir().context("cannot determine cwd")?;
        let project_root = project_root_or_fallback(&cwd);
        remove_local_package(package, &project_root)
    }
}

#[derive(Debug, Clone)]
struct RemovedInstalledPackage {
    install_dir: PathBuf,
}

fn remove_local_package(package: &str, project_root: &Path) -> Result<()> {
    let _operation = lock_dal_operation(&project_root.join(".dal"))?;
    let mut manifest = read_manifest(project_root)
        .with_context(|| format!("cannot remove `{package}` without a local `dal.toml`"))?;
    let Some(_) = manifest.dependencies.remove(package) else {
        bail!("package `{package}` is not a direct dependency in this project");
    };

    let existing_lock = read_lock_if_exists(project_root)?.unwrap_or_default();
    let next_lock = prune_lock_to_dependencies(&existing_lock, &manifest.dependencies)?;
    let install_root = local_package_store(project_root);
    let removed_packages = removed_installed_packages(&existing_lock, &next_lock, &install_root);

    report_retained_metadata_backup(write_project_state(project_root, &manifest, &next_lock)?);
    let removed_cli = remove_package_cli_binary(
        package,
        &existing_lock,
        &install_root,
        &local_bin_dir(project_root),
    )?;

    remove_installed_packages(&removed_packages)?;
    cleanup_empty_local_layout(project_root)?;

    println!(
        "Removed direct dependency `{package}` from {}",
        project_root.display()
    );
    if !removed_packages.is_empty() {
        println!("Pruned {} installed package(s).", removed_packages.len());
    }
    if removed_cli {
        println!("Removed local CLI binary for `{package}`.");
    }
    Ok(())
}

fn remove_global_package(package: &str, home: &Path) -> Result<()> {
    let _operation = lock_dal_operation(&global_dal_dir(home))?;
    let roots_path = global_roots_path(home);
    let lock_path = global_lock_path(home);
    let install_root = global_package_store(home);
    let bin_root = global_bin_dir(home);

    let mut roots = read_dependency_roots_if_exists(&roots_path)?.unwrap_or_default();
    let existing_lock = if lock_path.exists() {
        read_lock_from_path(&lock_path)?
    } else {
        DalLock::default()
    };

    let removed_direct_root = roots.dependencies.remove(package).is_some();
    if !removed_direct_root && !install_root.join(module_dir_name(package)).exists() {
        bail!("package `{package}` is not installed globally");
    }

    let next_lock = if removed_direct_root {
        prune_lock_to_dependencies(&existing_lock, &roots.dependencies)?
    } else {
        existing_lock.clone()
    };
    let removed_packages = if removed_direct_root {
        removed_installed_packages(&existing_lock, &next_lock, &install_root)
    } else {
        vec![RemovedInstalledPackage {
            install_dir: install_root.join(module_dir_name(package)),
        }]
    };

    if removed_direct_root {
        report_retained_metadata_backup(write_global_state(home, &roots, &next_lock)?);
    }
    let removed_cli = remove_package_cli_binary(package, &existing_lock, &install_root, &bin_root)?;

    remove_installed_packages(&removed_packages)?;
    cleanup_empty_dir_if_possible(&install_root)?;
    cleanup_empty_global_bin(home, &bin_root)?;

    println!(
        "Removed global package `{package}` from {}",
        install_root.display()
    );
    if !removed_packages.is_empty() {
        println!("Pruned {} installed package(s).", removed_packages.len());
    }
    if removed_cli {
        println!("Removed global CLI binary for `{package}`.");
    }
    Ok(())
}

fn removed_installed_packages(
    old_lock: &DalLock,
    new_lock: &DalLock,
    store_root: &Path,
) -> Vec<RemovedInstalledPackage> {
    let retained = new_lock
        .packages
        .iter()
        .map(|pkg| pkg.name.clone())
        .collect::<BTreeSet<_>>();

    old_lock
        .packages
        .iter()
        .filter(|pkg| !retained.contains(&pkg.name))
        .map(|pkg| RemovedInstalledPackage {
            install_dir: package_install_dir(store_root, &pkg.name, &pkg.version),
        })
        .collect()
}

fn remove_installed_packages(packages: &[RemovedInstalledPackage]) -> Result<()> {
    for package in packages {
        if package.install_dir.exists() {
            fs::remove_dir_all(&package.install_dir)
                .with_context(|| format!("cannot remove {}", package.install_dir.display()))?;
            if let Some(parent) = package.install_dir.parent() {
                cleanup_empty_dir_if_possible(parent)?;
            }
        }
    }
    Ok(())
}

fn remove_package_cli_binary(
    package: &str,
    lock: &DalLock,
    store_root: &Path,
    bin_root: &Path,
) -> Result<bool> {
    let Some(locked) = lock.packages.iter().find(|entry| entry.name == package) else {
        return Ok(false);
    };
    let package_root = package_install_dir(store_root, &locked.name, &locked.version);
    let Some(manifest) = read_manifest_if_exists(&package_root)? else {
        return Ok(false);
    };
    let Some(cli) = manifest.cli else {
        return Ok(false);
    };

    let mut removed = false;
    for candidate in cli_binary_candidates(bin_root, &cli)? {
        if candidate.exists() {
            fs::remove_file(&candidate)
                .with_context(|| format!("cannot remove {}", candidate.display()))?;
            removed = true;
        }
    }

    if removed {
        cleanup_empty_dir_if_possible(bin_root)?;
    }
    Ok(removed)
}

fn cli_binary_candidates(bin_root: &Path, cli: &DalCliMeta) -> Result<Vec<PathBuf>> {
    let stem = cli_binary_stem(cli)?;
    let raw = bin_root.join(&stem);
    let mut candidates = vec![fidan_driver::executable_path(&raw)];
    if !candidates.contains(&raw) {
        candidates.push(raw);
    }
    #[cfg(target_os = "windows")]
    {
        let legacy = bin_root.join(format!("{stem}.exe"));
        if !candidates.contains(&legacy) {
            candidates.push(legacy);
        }
    }
    Ok(candidates)
}

fn cleanup_empty_local_layout(project_root: &Path) -> Result<()> {
    let dal_dir = fidan_driver::dal::local_dal_dir(project_root);
    cleanup_empty_dir_if_possible(&local_package_store(project_root))?;
    cleanup_empty_dir_if_possible(&local_bin_dir(project_root))?;
    cleanup_empty_dir_if_possible(&dal_dir)
}

fn cleanup_empty_global_bin(home: &Path, bin_root: &Path) -> Result<()> {
    if !bin_root.is_dir() {
        remove_global_bin_path_if_needed(bin_root)?;
        return Ok(());
    }

    let has_entries = fs::read_dir(bin_root)
        .with_context(|| format!("cannot read {}", bin_root.display()))?
        .next()
        .transpose()?
        .is_some();
    if !has_entries {
        remove_global_bin_path_if_needed(bin_root)?;
        cleanup_empty_dir_if_possible(bin_root)?;
        cleanup_empty_dir_if_possible(&global_dal_dir(home))?;
    }
    Ok(())
}

#[cfg(not(test))]
fn remove_global_bin_path_if_needed(bin_root: &Path) -> Result<()> {
    fidan_driver::install::remove_persistent_path_entry(bin_root)?;
    Ok(())
}

#[cfg(test)]
fn remove_global_bin_path_if_needed(_bin_root: &Path) -> Result<()> {
    Ok(())
}

fn cleanup_empty_dir_if_possible(path: &Path) -> Result<()> {
    if !path.is_dir() {
        return Ok(());
    }
    let is_empty = fs::read_dir(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .next()
        .transpose()?
        .is_none();
    if is_empty {
        fs::remove_dir(path).with_context(|| format!("cannot remove {}", path.display()))?;
    }
    Ok(())
}

fn run_package(path: &std::path::Path, output: Option<PathBuf>) -> Result<()> {
    let built = build_package_archive(path)?;
    let out_path = match output {
        Some(path) => path,
        None => std::env::current_dir()
            .context("cannot determine cwd")?
            .join(&built.archive_name),
    };

    fs::write(&out_path, &built.archive_bytes)
        .with_context(|| format!("cannot write {}", out_path.display()))?;

    println!(
        "Packaged {}@{} -> {}",
        built.manifest.package.name,
        built.manifest.package.version,
        out_path.display()
    );

    Ok(())
}

struct StagedCli {
    staged: PathBuf,
    target: PathBuf,
}

fn report_retained_metadata_backup(backup: Option<PathBuf>) {
    if let Some(path) = backup {
        render_message_to_stderr(
            Severity::Note,
            "dal",
            &format!(
                "metadata committed; original backup retained at `{}`",
                path.display()
            ),
        );
    }
}

/// Unique middle segment for staging/backup file names (pid + nanosecond nonce).
fn staged_cli_nonce() -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nonce}", std::process::id())
}

/// Compile a package's CLI to a staging path without touching any existing binary.
///
/// The staging file name already carries the platform executable suffix, so the
/// compiler backend uses it verbatim instead of appending `.exe` on Windows.
fn stage_package_cli(package_root: &Path, cli: &DalCliMeta, bin_root: &Path) -> Result<StagedCli> {
    fs::create_dir_all(bin_root)
        .with_context(|| format!("cannot create {}", bin_root.display()))?;
    let entry_path = package_root.join(fidan_driver::dal::remap_source_relative_path(Path::new(
        &cli.entry,
    )));
    if !entry_path.is_file() {
        bail!(
            "installed package CLI entry `{}` was not found at `{}`",
            cli.entry,
            entry_path.display()
        );
    }
    let stem = cli_binary_stem(cli)?;
    let target = fidan_driver::executable_path(&bin_root.join(&stem));
    // Keep the nonce before a final extension so the backend's .o/.obj path is unique too.
    let extension = if cfg!(windows) { "exe" } else { "tmp" };
    let staged = bin_root.join(format!(
        "{stem}.fidan-new-{}.{extension}",
        staged_cli_nonce()
    ));
    let frontend = compile_file_to_mir(&entry_path)?;
    let opts = CompileOptions {
        input: entry_path.clone(),
        output: Some(staged.clone()),
        mode: ExecutionMode::Build,
        ..Default::default()
    };
    compile(&Session::new(), frontend.mir, frontend.interner, &opts)
        .map_err(|error| cleanup_staged_cli(&staged, error))
        .with_context(|| format!("cannot build package CLI `{stem}`"))?;
    Ok(StagedCli { staged, target })
}

fn cleanup_staged_cli(staged: &Path, mut error: anyhow::Error) -> anyhow::Error {
    let object = staged.with_extension(if cfg!(windows) { "obj" } else { "o" });
    for path in [staged, object.as_path()] {
        if let Err(cleanup) = fs::remove_file(path)
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            error = error.context(format!(
                "CLI staging cleanup failed; artifact retained at `{}`: {cleanup}",
                path.display()
            ));
        }
    }
    error
}

/// Move a staged CLI into place, backing up any previous binary.
///
/// Returns the backup path when an existing binary was replaced; the caller can
/// pass it to [`rollback_promotion`] if a later step fails.
fn promote_staged_cli(staged: &StagedCli) -> Result<Option<PathBuf>> {
    let promotion = (|| {
        let backup = if staged.target.exists() {
            let file_name = staged
                .target
                .file_name()
                .and_then(|name| name.to_str())
                .context("CLI binary target has no file name")?;
            let suffix = if cfg!(windows) { ".exe" } else { "" };
            let backup = staged
                .target
                .parent()
                .context("CLI binary target has no parent")?
                .join(format!(
                    "{file_name}.fidan-old-{}{suffix}",
                    staged_cli_nonce()
                ));
            fs::rename(&staged.target, &backup).with_context(|| {
                format!("cannot back up previous CLI `{}`", staged.target.display())
            })?;
            Some(backup)
        } else {
            None
        };
        if let Err(error) = fs::rename(&staged.staged, &staged.target) {
            if let Some(backup_path) = &backup
                && let Err(restore_error) = fs::rename(backup_path, &staged.target)
            {
                bail!(
                    "CLI install failed ({error}); rollback failed ({restore_error}); previous binary preserved at {}",
                    backup_path.display()
                );
            }
            return Err(error.into());
        }
        Ok(backup)
    })();
    promotion.map_err(|error| cleanup_staged_cli(&staged.staged, error))
}

/// Undo a successful [`promote_staged_cli`]: restore the backed-up binary, or
/// remove the newly promoted one when no binary existed before.
fn rollback_promotion(target: &Path, backup: Option<&Path>) -> Result<()> {
    match backup {
        Some(backup_path) => fs::rename(backup_path, target).with_context(|| {
            format!(
                "cannot restore previous CLI `{}`; original retained at `{}`",
                target.display(),
                backup_path.display()
            )
        }),
        None => match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "cannot remove newly promoted CLI `{}`; no previous binary existed",
                    target.display()
                )
            }),
        },
    }
}

fn run_publish(path: &std::path::Path, registry: Option<String>) -> Result<()> {
    let built = build_package_archive(path)?;
    let client = authenticated_client(registry)?;
    let response = client.publish(
        &built.manifest.package.name,
        &built.archive_name,
        built.archive_bytes,
    )?;

    println!(
        "{} {}@{}",
        response.message, response.package, response.version
    );

    Ok(())
}

fn run_yank(
    package: &str,
    version: &str,
    reason: Option<&str>,
    registry: Option<String>,
) -> Result<()> {
    let client = authenticated_client(registry)?;
    let response = client.yank(package, version, reason)?;
    println!("{}", response.message);
    Ok(())
}

fn run_unyank(package: &str, version: &str, registry: Option<String>) -> Result<()> {
    let client = authenticated_client(registry)?;
    let response = client.unyank(package, version)?;
    println!("{}", response.message);
    Ok(())
}

fn authenticated_client(registry: Option<String>) -> Result<DalClient> {
    let registry = config::resolve_registry(registry.as_deref())?;
    let token = config::resolve_token(&registry, None)?
        .with_context(|| format!(
            "No Dal API token found for {registry}. Run `fidan dal login` again, then verify with `fidan dal whoami`."
        ))?;
    DalClient::new(registry, Some(token))
}

fn prompt_token() -> Result<String> {
    let token = read_masked_token("Paste your Dal API token: ")?;
    if token.is_empty() {
        bail!("Dal API token must not be empty");
    }
    Ok(token)
}

fn read_masked_token(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush().ok();

    enable_raw_mode().context("failed to enable terminal raw mode for secure token input")?;
    let _raw_mode = RawModeGuard;

    let mut token = String::new();
    loop {
        match read().context("failed to read API token from stdin")? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('c') | KeyCode::Char('C') => {
                            println!();
                            bail!("Dal login cancelled");
                        }
                        KeyCode::Char('w')
                        | KeyCode::Char('W')
                        | KeyCode::Char('\u{17}')
                        | KeyCode::Backspace => {
                            erase_masked_chars(delete_last_word(&mut token));
                        }
                        KeyCode::Char(ch) if ch.is_control() => {}
                        _ => {}
                    }
                    continue;
                }

                match key.code {
                    KeyCode::Enter => {
                        println!();
                        return Ok(token.trim().to_string());
                    }
                    KeyCode::Backspace if token.pop().is_some() => {
                        erase_masked_chars(1);
                    }
                    KeyCode::Char('\u{17}') => {
                        erase_masked_chars(delete_last_word(&mut token));
                    }
                    KeyCode::Char(ch) if !ch.is_control() => {
                        token.push(ch);
                        print!("*");
                        io::stdout().flush().ok();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn delete_last_word(token: &mut String) -> usize {
    let trailing_ws = token
        .chars()
        .rev()
        .take_while(|ch| ch.is_whitespace())
        .count();
    for _ in 0..trailing_ws {
        token.pop();
    }

    let word_len = token
        .chars()
        .rev()
        .take_while(|ch| !ch.is_whitespace())
        .count();
    for _ in 0..word_len {
        token.pop();
    }

    trailing_ws + word_len
}

fn erase_masked_chars(count: usize) {
    for _ in 0..count {
        print!("\u{8} \u{8}");
    }
    if count > 0 {
        io::stdout().flush().ok();
    }
}

struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidan_driver::dal::{DalDependencyRoots, DalPackageMeta};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn remove_local_package_updates_manifest_lock_and_cli() -> Result<()> {
        let project_root = make_temp_dir("fidan_dal_remove_local");
        let mut manifest = DalManifest {
            package: DalPackageMeta {
                name: "consumer".to_string(),
                version: "0.1.0".to_string(),
                readme: Some("README.md".to_string()),
                fidan: None,
                additional_metadata: BTreeMap::new(),
            },
            dependencies: BTreeMap::from([(
                "tool-package".to_string(),
                DalDependencySpec::simple("=1.0.0"),
            )]),
            optional_dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            features: BTreeMap::new(),
            cli: None,
        };
        write_manifest(&project_root, &manifest)?;
        write_lock(
            &project_root,
            &DalLock {
                schema_version: 1,
                packages: vec![
                    DalLockedPackage {
                        checksum: None,
                        fidan: None,
                        name: "tool-package".to_string(),
                        module: "tool_package".to_string(),
                        version: "1.0.0".to_string(),
                        dependencies: BTreeMap::from([(
                            "leaf-package".to_string(),
                            "=1.0.0".to_string(),
                        )]),
                        features: vec![],
                    },
                    DalLockedPackage {
                        checksum: None,
                        fidan: None,
                        name: "leaf-package".to_string(),
                        module: "leaf_package".to_string(),
                        version: "1.0.0".to_string(),
                        dependencies: BTreeMap::new(),
                        features: vec![],
                    },
                ],
            },
        )?;
        write_installed_package(
            &package_install_dir(&local_package_store(&project_root), "tool-package", "1.0.0"),
            true,
        )?;
        write_installed_package(
            &package_install_dir(&local_package_store(&project_root), "leaf-package", "1.0.0"),
            false,
        )?;
        let binary = cli_binary_path(&local_bin_dir(&project_root), "tool-package");
        fs::create_dir_all(binary.parent().expect("bin parent"))?;
        fs::write(&binary, b"stub")?;

        remove_local_package("tool-package", &project_root)?;

        manifest = read_manifest(&project_root)?;
        assert!(!manifest.dependencies.contains_key("tool-package"));
        assert!(!lock_path(&project_root).exists());
        assert!(!binary.exists());
        assert!(!local_package_store(&project_root).exists());
        Ok(())
    }

    #[test]
    fn remove_global_package_updates_global_metadata_and_cli() -> Result<()> {
        let home = make_temp_dir("fidan_dal_remove_global");
        write_dependency_roots(
            &global_roots_path(&home),
            &DalDependencyRoots {
                dependencies: BTreeMap::from([(
                    "tool-package".to_string(),
                    DalDependencySpec::simple("=1.0.0"),
                )]),
            },
        )?;
        write_lock_to_path(
            &global_lock_path(&home),
            &DalLock {
                schema_version: 1,
                packages: vec![
                    DalLockedPackage {
                        checksum: None,
                        fidan: None,
                        name: "tool-package".to_string(),
                        module: "tool_package".to_string(),
                        version: "1.0.0".to_string(),
                        dependencies: BTreeMap::from([(
                            "leaf-package".to_string(),
                            "=1.0.0".to_string(),
                        )]),
                        features: vec![],
                    },
                    DalLockedPackage {
                        checksum: None,
                        fidan: None,
                        name: "leaf-package".to_string(),
                        module: "leaf_package".to_string(),
                        version: "1.0.0".to_string(),
                        dependencies: BTreeMap::new(),
                        features: vec![],
                    },
                ],
            },
        )?;
        write_installed_package(
            &package_install_dir(&global_package_store(&home), "tool-package", "1.0.0"),
            true,
        )?;
        write_installed_package(
            &package_install_dir(&global_package_store(&home), "leaf-package", "1.0.0"),
            false,
        )?;
        let binary = cli_binary_path(&global_bin_dir(&home), "tool-package");
        fs::create_dir_all(binary.parent().expect("bin parent"))?;
        fs::write(&binary, b"stub")?;

        remove_global_package("tool-package", &home)?;

        assert!(!global_roots_path(&home).exists());
        assert!(!global_lock_path(&home).exists());
        assert!(!binary.exists());
        assert!(!global_package_store(&home).exists());
        Ok(())
    }

    #[test]
    fn parse_package_request_supports_feature_suffix() -> Result<()> {
        let (package, features) = parse_package_request("torch[pybindings,gpu]")?;
        assert_eq!(package, "torch");
        assert_eq!(features, vec!["pybindings".to_string(), "gpu".to_string()]);
        Ok(())
    }

    #[test]
    fn parse_package_request_rejects_invalid_feature_syntax() {
        let err = parse_package_request("torch[pybindings").expect_err("missing ] should fail");
        assert!(
            err.to_string().contains("invalid package feature syntax"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn failed_cli_promotion_cleans_its_staged_object_and_restores_original() -> Result<()> {
        let root = make_temp_dir("fidan_cli_promotion_cleanup");
        let staged = StagedCli {
            staged: root.join("tool.fidan-new-TEST.exe"),
            target: root.join("tool.exe"),
        };
        fs::write(&staged.target, b"original executable")?;
        let object = staged
            .staged
            .with_extension(if cfg!(windows) { "obj" } else { "o" });
        fs::write(&object, b"staged object")?;

        assert!(promote_staged_cli(&staged).is_err());
        assert_eq!(fs::read(&staged.target)?, b"original executable");
        assert!(!object.exists(), "failed promotion must remove its object");
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn denied_cli_promotion_cleans_prepared_executable_and_object() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let root = make_temp_dir("fidan_cli_locked_promotion");
        let staged = StagedCli {
            staged: root.join("tool.fidan-new-TEST.exe"),
            target: root.join("tool.exe"),
        };
        fs::write(&staged.target, b"original executable")?;
        fs::write(&staged.staged, b"prepared executable")?;
        let object = staged.staged.with_extension("obj");
        fs::write(&object, b"prepared object")?;
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&staged.target)?;

        assert!(promote_staged_cli(&staged).is_err());
        assert_eq!(fs::read(&staged.target)?, b"original executable");
        assert!(
            !staged.staged.exists(),
            "failed first rename must remove staging"
        );
        assert!(!object.exists());
        drop(held);
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn failed_cli_rollback_identifies_preserved_backup_and_target() -> Result<()> {
        let root = make_temp_dir("fidan_cli_rollback_recovery");
        let target = root.join("tool.exe");
        let backup = root.join("tool.fidan-old-TEST.exe");
        fs::create_dir(&target)?;
        fs::write(target.join("held"), b"prevent replacement")?;
        fs::write(&backup, b"original executable")?;

        let error = rollback_promotion(&target, Some(&backup)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(&backup.display().to_string()), "{message}");
        assert!(message.contains(&target.display().to_string()), "{message}");
        assert_eq!(fs::read(&backup)?, b"original executable");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn denied_cli_promotion_reports_staging_when_cleanup_is_also_denied() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let root = make_temp_dir("fidan_cli_staging_recovery");
        let staged = StagedCli {
            staged: root.join("tool.fidan-new-TEST.exe"),
            target: root.join("tool.exe"),
        };
        fs::write(&staged.target, b"original executable")?;
        fs::write(&staged.staged, b"prepared executable")?;
        let held_target = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&staged.target)?;
        let held_staged = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&staged.staged)?;

        let error = promote_staged_cli(&staged).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(&staged.staged.display().to_string()),
            "{message}"
        );
        assert!(
            message.contains(&staged.target.display().to_string()),
            "{message}"
        );
        assert_eq!(fs::read(&staged.target)?, b"original executable");
        assert_eq!(fs::read(&staged.staged)?, b"prepared executable");
        drop(held_staged);
        drop(held_target);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn write_installed_package(root: &Path, with_cli: bool) -> Result<()> {
        fs::create_dir_all(root)?;
        let package_name = root
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("pkg")
            .replace('_', "-");
        let manifest = DalManifest {
            package: DalPackageMeta {
                name: package_name.clone(),
                version: "1.0.0".to_string(),
                readme: Some("README.md".to_string()),
                fidan: None,
                additional_metadata: BTreeMap::new(),
            },
            dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            features: BTreeMap::new(),
            cli: with_cli.then(|| DalCliMeta {
                entry: "src/main.fdn".to_string(),
                name: Some(package_name),
            }),
        };
        write_manifest(root, &manifest)?;
        Ok(())
    }

    fn cli_binary_path(bin_root: &Path, stem: &str) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            bin_root.join(format!("{stem}.exe"))
        }

        #[cfg(not(target_os = "windows"))]
        {
            bin_root.join(stem)
        }
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nonce));
        fs::create_dir_all(&dir).expect("failed to create temp test dir");
        #[cfg(unix)]
        let dir = std::fs::canonicalize(dir).expect("canonical temporary fixture");
        dir
    }
}

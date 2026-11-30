use crate::{
    packages::{Package, Paths, build_artifact, checked, clone_aur, compare_versions, find_exact},
    updates,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
};

pub fn resolve(paths: &Paths, checkout: &Path, package: &Package) -> Result<()> {
    resolve_recipe(paths, checkout, package, &mut vec![package.base.clone()])
}

fn resolve_recipe(
    paths: &Paths,
    checkout: &Path,
    package: &Package,
    active: &mut Vec<String>,
) -> Result<()> {
    let output = checked(
        Command::new("makepkg")
            .arg("--printsrcinfo")
            .current_dir(checkout)
            .output()
            .context("Starting makepkg")?,
        "Reading build dependencies",
    )?;
    let metadata = std::str::from_utf8(&output.stdout)?;
    for dependency in recipe_dependencies(metadata, std::env::consts::ARCH) {
        if is_installed(dependency)? || in_sync_repos(dependency)? {
            continue;
        }
        let name = dependency_name(dependency);
        let candidate = find_exact(name)?
            .with_context(|| format!("{dependency} is unavailable from configured repositories and has no exact AUR package; install a provider and retry"))?;
        ensure!(
            !active.contains(&candidate.base),
            "AUR dependency cycle: {} → {} (needed by {})",
            active.join(" → "),
            candidate.base,
            package.name
        );
        ensure!(
            version_satisfies(&candidate.version, dependency)?,
            "AUR package {} is version {}, which does not satisfy {dependency}",
            candidate.name,
            candidate.version
        );
        print!(
            "{} requires {dependency}. Build and install {} {} from AUR package base {}? [y/N] ",
            package.name, candidate.name, candidate.version, candidate.base
        );
        io::stdout().flush()?;
        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        ensure!(
            matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "AUR dependency {dependency} was declined"
        );
        active.push(candidate.base.clone());
        let installed = install_dependency(paths, &candidate, dependency, active);
        active.pop();
        installed?;
    }
    Ok(())
}

fn recipe_dependencies<'a>(metadata: &'a str, arch: &str) -> BTreeSet<&'a str> {
    let arch_keys = ["depends", "makedepends", "checkdepends"].map(|key| format!("{key}_{arch}"));
    metadata
        .lines()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once(" = ")?;
            (matches!(key, "depends" | "makedepends" | "checkdepends")
                || arch_keys.iter().any(|arch_key| arch_key == key))
            .then_some(value.trim())
            .filter(|value| !value.is_empty())
        })
        .collect()
}

fn dependency_name(dependency: &str) -> &str {
    dependency.split(['<', '=', '>']).next().unwrap_or_default()
}

fn version_satisfies(version: &str, dependency: &str) -> Result<bool> {
    let constraint = &dependency[dependency_name(dependency).len()..];
    if constraint.is_empty() {
        return Ok(true);
    }
    let (operation, minimum) = [">=", "<=", "=", ">", "<"]
        .into_iter()
        .find_map(|op| constraint.strip_prefix(op).map(|version| (op, version)))
        .with_context(|| format!("Invalid dependency constraint {dependency}"))?;
    ensure!(
        !minimum.is_empty(),
        "Invalid dependency constraint {dependency}"
    );
    let order = compare_versions(version, minimum)?;
    Ok(match operation {
        ">=" => order >= 0,
        "<=" => order <= 0,
        "=" => order == 0,
        ">" => order > 0,
        "<" => order < 0,
        _ => unreachable!(),
    })
}

fn is_installed(dependency: &str) -> Result<bool> {
    let output = Command::new("pacman")
        .args(["-T", "--", dependency])
        .output()
        .context("Checking installed dependencies")?;
    if output.status.code() == Some(127)
        && String::from_utf8_lossy(&output.stdout).trim() == dependency
    {
        return Ok(false);
    }
    checked(output, "Checking installed dependencies").map(|_| true)
}

fn in_sync_repos(dependency: &str) -> Result<bool> {
    let output = Command::new("pacman")
        .args(["-Sp", "--print-format", "%n", "--", dependency])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .context("Checking configured pacman repositories")?;
    let missing = format!("error: target not found: {dependency}");
    if !output.status.success()
        && String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line == missing)
    {
        return Ok(false);
    }
    checked(output, "Checking configured pacman repositories").map(|_| true)
}

fn install_dependency(
    paths: &Paths,
    package: &Package,
    dependency: &str,
    active: &mut Vec<String>,
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let checkout = temp.path().join("checkout");
    clone_aur(&package.base, &checkout)?;
    let commit = updates::clean_origin_commit(&checkout)?
        .context("The dependency checkout does not match its AUR origin")?;
    resolve_recipe(paths, &checkout, package, active)?;
    if is_installed(dependency)? {
        return Ok(());
    }

    let (artifact, version) =
        build_artifact(&checkout, &temp.path().join("packages"), &package.name)?;
    ensure!(
        version_satisfies(&version, dependency)?,
        "Built {} {version}, which does not satisfy {dependency}",
        package.name
    );
    if is_installed(dependency)? {
        return Ok(());
    }
    let before = updates::snapshot()?;
    let mut pacman = Command::new("sudo");
    pacman.args(["pacman", "-U"]);
    if !before.contains_key(&package.name) {
        pacman.arg("--asdeps");
    }
    let status = pacman
        .arg("--")
        .arg(&artifact)
        .status()
        .context("Installing AUR dependency")?;
    ensure!(status.success(), "pacman exited with {status}");
    if !is_installed(dependency)? {
        bail!("pacman still reports {dependency} missing after installation");
    }
    updates::record_install(
        paths,
        std::slice::from_ref(package),
        Some(&commit),
        &before,
        &updates::snapshot()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_versioned_build_dependencies_and_ignores_optional_or_other_arch_entries() {
        let metadata = "\
pkgbase = hermes-agent-desktop-bin
    depends = electron44
    depends = hermes-agent>=0.23.5
    makedepends_x86_64 = gcc
    makedepends_aarch64 = clang
    checkdepends = pytest
    optdepends = tray-app: optional
pkgname = hermes-agent-desktop-bin
    depends = electron44";
        assert_eq!(
            recipe_dependencies(metadata, "x86_64"),
            BTreeSet::from(["electron44", "gcc", "hermes-agent>=0.23.5", "pytest"])
        );
        assert_eq!(dependency_name("hermes-agent>=0.23.5"), "hermes-agent");
    }

    #[test]
    fn checks_version_constraints_with_arch_version_ordering() -> Result<()> {
        assert!(version_satisfies("0.23.5-1", "hermes-agent>=0.23.5")?);
        assert!(!version_satisfies("0.23.4-2", "hermes-agent>=0.23.5")?);
        assert!(version_satisfies("1:0.1-1", "example>1.0")?);
        assert!(version_satisfies("2.0-2", "example<=2.0-2")?);
        Ok(())
    }
}

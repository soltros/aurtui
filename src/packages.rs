use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::NamedTempFile;

const AUR: &str = "https://aur.archlinux.org";

pub fn aur_url(base: &str) -> String {
    format!("{AUR}/{base}.git")
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub base: String,
    #[serde(skip)]
    pub version: String,
    #[serde(skip)]
    pub description: String,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Selection {
    pub packages: BTreeMap<String, Package>,
}

#[derive(Clone)]
pub struct Paths {
    pub selection: PathBuf,
    pub clones: PathBuf,
    pub backup: PathBuf,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?);
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        Ok(Self {
            selection: home.join(".config/aurtui/package_selection.json"),
            clones: data.join("aurtui/packages"),
            backup: home.join("aur_pkgbuilds"),
        })
    }
}

fn valid_name(name: &str) -> bool {
    !name.starts_with(['-', '.'])
        && !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@._+-".contains(&c))
}

impl Package {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_name(&self.name) && valid_name(&self.base),
            "Invalid package name or base"
        );
        Ok(())
    }
}

impl Selection {
    pub fn read(path: &Path) -> Result<Self> {
        let selection: Self = serde_json::from_slice(
            &fs::read(path).with_context(|| format!("Reading {}", path.display()))?,
        )
        .with_context(|| format!("Parsing {}", path.display()))?;
        for (name, package) in &selection.packages {
            package.validate()?;
            ensure!(
                name == &package.name,
                "Selection key {name} differs from package name"
            );
        }
        Ok(selection)
    }

    pub fn write(&self, path: &Path, replace: bool) -> Result<()> {
        let mut json = serde_json::to_vec_pretty(self)?;
        json.push(b'\n');
        write_file(path, &json, replace)
    }
}

pub fn write_file(path: &Path, contents: &[u8], replace: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    let published = if replace {
        temp.persist(path)
    } else {
        temp.persist_noclobber(path)
    };
    published.with_context(|| format!("Writing {}", path.display()))?;
    Ok(())
}

pub fn checked(output: Output, operation: &str) -> Result<Output> {
    ensure!(
        output.status.success(),
        "{operation}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Hit {
    name: String,
    package_base: String,
    version: String,
    description: Option<String>,
}
#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    results: Vec<Hit>,
    error: Option<String>,
}

pub fn find_exact(name: &str) -> Result<Option<Package>> {
    ensure!(valid_name(name), "Invalid AUR package name: {name}");
    let mut curl = Command::new("curl");
    curl.args(["--get", "--data-urlencode"])
        .arg(format!("arg[]={name}"))
        .arg(format!("{AUR}/rpc/v5/info"));
    Ok(aur_request(curl, "AUR dependency lookup")?
        .into_iter()
        .find(|package| package.name == name))
}

pub fn search(query: &str) -> Result<Vec<Package>> {
    let mut curl = Command::new("curl");
    curl.args(["--globoff", "--variable"])
        .arg(format!("query={query}"))
        .arg("--expand-url")
        .arg(format!(
            "{AUR}/rpc/v5/search/{{{{query:url}}}}?by=name-desc"
        ));
    let mut packages = aur_request(curl, "AUR search")?;
    packages.sort_by(|a, b| (a.name != query, &a.name).cmp(&(b.name != query, &b.name)));
    Ok(packages)
}

fn aur_request(mut curl: Command, operation: &str) -> Result<Vec<Package>> {
    let output = checked(
        curl.args(["--fail", "--silent", "--show-error", "--max-time", "20"])
            .output()
            .context("Starting curl")?,
        operation,
    )?;
    let response: Response =
        serde_json::from_slice(&output.stdout).context("Decoding AUR response")?;
    if let Some(error) = response.error {
        bail!("{operation}: {error}");
    }
    let packages = response
        .results
        .into_iter()
        .map(|hit| Package {
            name: hit.name,
            base: hit.package_base,
            version: hit.version,
            description: hit.description.unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    for package in &packages {
        package.validate()?;
    }
    Ok(packages)
}

pub fn clone_package(paths: &Paths, package: &Package) -> Result<PathBuf> {
    package.validate()?;
    let target = paths.clones.join(&package.base);
    let url = aur_url(&package.base);
    fs::create_dir_all(&paths.clones)?;
    if !target.exists() {
        let temp = tempfile::tempdir_in(&paths.clones)?;
        let checkout = temp.path().join("checkout");
        clone_aur(&package.base, &checkout)?;
        if let Err(error) = fs::rename(checkout, &target)
            && !target.is_dir()
        {
            return Err(error).with_context(|| format!("Publishing {}", target.display()));
        }
    }

    validate_checkout(&target, &url)?;
    Ok(target)
}

pub fn clone_aur(base: &str, checkout: &Path) -> Result<()> {
    ensure!(valid_name(base), "Invalid AUR package base: {base}");
    checked(
        Command::new("git")
            .args(["clone", "--", &aur_url(base)])
            .arg(checkout)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .context("Starting git clone")?,
        &format!("Cloning {base}"),
    )?;
    Ok(())
}

fn validate_checkout(target: &Path, url: &str) -> Result<()> {
    ensure!(
        target.symlink_metadata()?.is_dir() && target.join(".git").exists(),
        "{} is not a Git checkout directory",
        target.display()
    );
    let origin = checked(
        Command::new("git")
            .args(["config", "--local", "--get", "remote.origin.url"])
            .current_dir(target)
            .output()?,
        "Reading checkout origin",
    )?;
    ensure!(
        String::from_utf8_lossy(&origin.stdout).trim() == url,
        "Unexpected origin in {}",
        target.display()
    );
    ensure!(
        target.join("PKGBUILD").is_file(),
        "{} has no PKGBUILD",
        target.display()
    );
    Ok(())
}

fn cached_checkout(paths: &Paths, package: &Package) -> Result<PathBuf> {
    package.validate()?;
    let checkout = paths.clones.join(&package.base);
    validate_checkout(&checkout, &aur_url(&package.base))
        .with_context(|| format!("Cached checkout for {} is unavailable", package.base))?;
    Ok(checkout)
}

pub fn remove_cached(paths: &Paths, package: &Package) -> Result<()> {
    let _lock = crate::updates::lock(paths)?;
    let checkout = cached_checkout(paths, package)?;
    fs::remove_dir_all(&checkout)
        .with_context(|| format!("Removing cached checkout {}", checkout.display()))
}

pub fn cached_packages(paths: &Paths) -> Result<Vec<Package>> {
    let entries = match fs::read_dir(&paths.clones) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("Reading download cache"),
    };
    let mut packages = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(base) = name.to_str().filter(|name| valid_name(name)) else {
            continue;
        };
        let checkout = entry.path();
        if validate_checkout(&checkout, &aur_url(base)).is_err() {
            continue;
        }
        let metadata = match fs::read_to_string(checkout.join(".SRCINFO")) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("Reading .SRCINFO for {base}"));
            }
        };
        packages.extend(recipe_packages(base, &metadata));
    }
    packages.sort_by(|a, b| (&a.name, &a.base).cmp(&(&b.name, &b.base)));
    Ok(packages)
}

fn recipe_packages(base: &str, metadata: &str) -> Vec<Package> {
    let mut names: Vec<_> = metadata
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "pkgname")
        .map(|(_, name)| name.trim())
        .filter(|name| valid_name(name))
        .collect();
    if names.is_empty() {
        names.push(base);
    }
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| Package {
            name: name.into(),
            base: base.into(),
            version: String::new(),
            description: String::new(),
        })
        .collect()
}

pub fn installed() -> Result<HashSet<String>> {
    let output = checked(
        Command::new("pacman")
            .arg("-Qq")
            .output()
            .context("Starting pacman")?,
        "Querying installed packages",
    )?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

pub fn is_installed(package: &Package) -> Result<bool> {
    Ok(installed()?.contains(&package.name))
}

pub struct Import {
    pub missing: Vec<Package>,
    pub errors: Vec<String>,
    pub count: usize,
}

pub fn import(paths: &Paths, source: &Path) -> Result<Import> {
    let incoming = Selection::read(source)?;
    merge(paths, incoming.packages.values().cloned())?;

    let mut errors = Vec::new();
    let mut ready = Vec::new();
    for package in incoming.packages.into_values() {
        match clone_package(paths, &package) {
            Ok(_) => ready.push(package),
            Err(error) => errors.push(format!("{}: {error:#}", package.name)),
        }
    }
    let count = ready.len();
    match installed() {
        Ok(installed) => ready.retain(|package| !installed.contains(&package.name)),
        Err(error) => {
            ready.clear();
            errors.push(format!("{error:#}"));
        }
    }
    Ok(Import {
        missing: ready,
        errors,
        count,
    })
}

pub fn load(paths: &Paths) -> Result<Selection> {
    if paths.selection.try_exists()? {
        Selection::read(&paths.selection)
    } else {
        Ok(Selection::default())
    }
}

pub fn install(paths: &Paths, package: &Package, cached_only: bool) -> Result<()> {
    let _lock = crate::updates::lock(paths)?;
    let checkout = if cached_only {
        cached_checkout(paths, package)?
    } else {
        clone_package(paths, package)?
    };
    let commit = crate::updates::clean_origin_commit(&checkout)?;
    let installed_before = crate::updates::snapshot()?;
    ensure!(
        !cached_only || !installed_before.contains_key(&package.name),
        "{} is already installed",
        package.name
    );
    crate::dependencies::resolve(paths, &checkout, package)?;
    let before = crate::updates::snapshot()?;
    let status = Command::new("makepkg")
        .args(["-sri", "--needed"])
        .current_dir(checkout)
        .status()
        .context("Starting makepkg")?;
    ensure!(status.success(), "makepkg exited with {status}");
    let installed = installed()?;
    let siblings = repo_packages(paths, package, &installed);
    // Record the selected package even if listing split-package artifacts fails.
    let built: Vec<_> = siblings
        .as_deref()
        .unwrap_or_default()
        .iter()
        .cloned()
        .chain(installed.contains(&package.name).then(|| package.clone()))
        .collect();
    merge(paths, built.iter().cloned())?;
    crate::updates::record_install(
        paths,
        &built,
        commit.as_deref(),
        &before,
        &crate::updates::snapshot()?,
    )?;
    ensure!(
        installed.contains(&package.name),
        "{} is missing after makepkg",
        package.name
    );
    siblings?;
    Ok(())
}

pub fn uninstall(paths: &Paths, package: &Package) -> Result<()> {
    package.validate()?;
    let _lock = crate::updates::lock(paths)?;
    load(paths)?;
    ensure!(
        is_installed(package)?,
        "{} is already uninstalled",
        package.name
    );
    let status = Command::new("sudo")
        .args(["pacman", "-R", "--", &package.name])
        .status()
        .context("Starting pacman removal")?;
    ensure!(status.success(), "pacman exited with {status}");
    ensure!(
        !is_installed(package)?,
        "{} is still installed",
        package.name
    );

    edit_selection(paths, |selection| {
        selection.packages.remove(&package.name).is_some()
    })
    .context("Package was uninstalled, but the saved list could not be updated")?;
    crate::updates::forget_install(paths, &package.name)
        .context("Package was uninstalled, but its update record could not be cleared")?;
    Ok(())
}

fn merge(paths: &Paths, packages: impl IntoIterator<Item = Package>) -> Result<()> {
    edit_selection(paths, |selection| {
        selection.packages.extend(
            packages
                .into_iter()
                .map(|package| (package.name.clone(), package)),
        );
        true
    })
}

fn edit_selection(paths: &Paths, edit: impl FnOnce(&mut Selection) -> bool) -> Result<()> {
    let directory = paths
        .selection
        .parent()
        .context("Missing config directory")?;
    fs::create_dir_all(directory)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(".selection.lock"))?;
    lock.lock()?;
    let mut selection = load(paths)?;
    if edit(&mut selection) {
        selection.write(&paths.selection, true)?;
    }
    Ok(())
}

fn repo_packages(
    paths: &Paths,
    package: &Package,
    installed: &HashSet<String>,
) -> Result<Vec<Package>> {
    let output = checked(
        Command::new("makepkg")
            .arg("--packagelist")
            .current_dir(paths.clones.join(&package.base))
            .output()?,
        "Listing built packages",
    )?;
    let mut siblings = Vec::new();
    for line in String::from_utf8(output.stdout)?.lines() {
        let Some(filename) = Path::new(line).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // Package filenames end in pkgver-pkgrel-arch.pkg.tar[.compression].
        if let Some(name) = filename.rsplitn(4, '-').nth(3)
            && valid_name(name)
            && installed.contains(name)
            && name != package.name
        {
            siblings.push(Package {
                name: name.into(),
                ..package.clone()
            });
        }
    }
    Ok(siblings)
}

pub fn build_artifact(
    checkout: &Path,
    destination: &Path,
    name: &str,
) -> Result<(PathBuf, String)> {
    fs::create_dir(destination)?;
    let status = Command::new("makepkg")
        .arg("-s")
        .env("PKGDEST", destination)
        .current_dir(checkout)
        .status()
        .context("Starting makepkg")?;
    ensure!(status.success(), "makepkg exited with {status}");

    let mut matches = Vec::new();
    for entry in fs::read_dir(destination)? {
        let path = entry?.path();
        let Some(filename) = path.file_name().and_then(|filename| filename.to_str()) else {
            continue;
        };
        if filename.ends_with(".sig") || !filename.contains(".pkg.tar") {
            continue;
        }
        let output = checked(
            Command::new("pacman")
                .args(["-Qp", "--"])
                .arg(&path)
                .output()?,
            "Reading built package metadata",
        )?;
        let info = std::str::from_utf8(&output.stdout)?.trim();
        if let Some((_, version)) = info.split_once(' ').filter(|(package, _)| *package == name) {
            matches.push((path, version.to_owned()));
        }
    }
    ensure!(
        matches.len() == 1,
        "Expected one built package named {name}"
    );
    Ok(matches.pop().expect("one matching artifact"))
}

pub fn compare_versions(left: &str, right: &str) -> Result<i32> {
    let output = checked(
        Command::new("vercmp").args([left, right]).output()?,
        "Comparing package versions",
    )?;
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

pub fn export_recipe(paths: &Paths, source: &Path, base: &str, replace: bool) -> Result<PathBuf> {
    ensure!(valid_name(base), "Invalid recipe directory name: {base}");
    let root = checked(
        Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&paths.backup)
            .output()
            .context("Opening aur_pkgbuilds checkout")?,
        "Locating aur_pkgbuilds checkout",
    )?;
    ensure!(
        Path::new(String::from_utf8(root.stdout)?.trim()) == paths.backup.canonicalize()?,
        "{} is not the checkout root",
        paths.backup.display()
    );
    let directory = paths.backup.join(base);
    if let Ok(metadata) = directory.symlink_metadata() {
        ensure!(
            metadata.is_dir(),
            "{} must be a directory",
            directory.display()
        );
    }
    let destination = directory.join("PKGBUILD");
    write_file(
        &destination,
        &fs::read(source).with_context(|| format!("Reading {}", source.display()))?,
        replace,
    )?;
    Ok(destination)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cache_lists_each_split_package_by_name() {
        let metadata = "pkgbase = example\n\tpkgver = 1.0\n\npkgname = example-cli\n\n\
                        pkgname = example-gui\n\npkgname = example-gui\n";
        let packages = recipe_packages("example", metadata);
        assert_eq!(
            packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["example-cli", "example-gui"]
        );
        assert!(packages.iter().all(|package| package.base == "example"));
        assert_eq!(recipe_packages("example-cli", "")[0].name, "example-cli");
    }

    #[test]
    fn removal_uses_the_package_base_and_checks_the_origin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            selection: dir.path().join("package_selection.json"),
            clones: dir.path().join("cache"),
            backup: dir.path().join("recipes"),
        };
        let checkout = paths.clones.join("example");
        fs::create_dir_all(&checkout)?;
        fs::write(checkout.join("PKGBUILD"), "# cached recipe")?;
        fs::write(&paths.selection, r#"{"packages":{}}"#)?;
        checked(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&checkout)
                .output()?,
            "Initializing fixture checkout",
        )?;
        let set_origin = |url: &str| -> Result<()> {
            checked(
                Command::new("git")
                    .args(["config", "--local", "remote.origin.url", url])
                    .current_dir(&checkout)
                    .output()?,
                "Setting fixture origin",
            )?;
            Ok(())
        };
        let pending = recipe_packages("example", "pkgname = example-cli");
        set_origin("https://example.invalid/recipe.git")?;
        assert!(remove_cached(&paths, &pending[0]).is_err());
        assert!(checkout.join("PKGBUILD").is_file());

        set_origin(&aur_url("example"))?;
        remove_cached(&paths, &pending[0])?;
        assert!(!checkout.exists());
        assert_eq!(fs::read_to_string(&paths.selection)?, r#"{"packages":{}}"#);
        Ok(())
    }

    #[test]
    fn cached_build_requires_an_existing_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            selection: dir.path().join("package_selection.json"),
            clones: dir.path().join("cache"),
            backup: dir.path().join("recipes"),
        };
        let pending = recipe_packages("example", "");
        let error = install(&paths, &pending[0], true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cached checkout for example is unavailable")
        );
        assert!(!paths.clones.exists());
        Ok(())
    }
}

use crate::packages::{Package, Paths, aur_url, checked, write_file};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Installed {
    version: String,
    build_date: String,
    install_date: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Receipt {
    package: Package,
    commit: String,
    installed: Installed,
}

#[derive(Clone)]
pub struct Update {
    receipt: Receipt,
    commit: String,
}

impl Update {
    pub fn row(&self) -> Package {
        Package {
            version: self.receipt.installed.version.clone(),
            description: format!(
                "AUR commit {} → {}",
                &self.receipt.commit[..8],
                &self.commit[..8]
            ),
            ..self.receipt.package.clone()
        }
    }
}

type Receipts = BTreeMap<String, Receipt>;

fn valid_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read(paths: &Paths) -> Result<Receipts> {
    let path = paths.selection.with_file_name("installed_aur.json");
    let receipts = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Receipts>(&bytes)
            .with_context(|| format!("Parsing {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    for (name, receipt) in &receipts {
        receipt.package.validate()?;
        ensure!(
            name == &receipt.package.name && valid_commit(&receipt.commit),
            "Invalid install record for {name}"
        );
    }
    Ok(receipts)
}

pub fn lock(paths: &Paths) -> Result<File> {
    let file = paths.selection.with_file_name(".install.lock");
    fs::create_dir_all(file.parent().context("Missing config directory")?)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)?;
    lock.lock()?;
    Ok(lock)
}

pub fn snapshot() -> Result<HashMap<String, Installed>> {
    let output = checked(
        Command::new("pacman")
            .arg("-Qi")
            .env("LC_ALL", "C")
            .env("TZ", "UTC0")
            .output()
            .context("Starting pacman")?,
        "Reading local package metadata",
    )?;
    Ok(parse_installed(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_installed(metadata: &str) -> HashMap<String, Installed> {
    let mut installed = HashMap::new();
    for block in metadata.split("\n\n") {
        let field = |key: &str| {
            block
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find_map(|(label, value)| (label.trim_end() == key).then(|| value.trim()))
        };
        if let (Some(name), Some(version), Some(build_date), Some(install_date)) = (
            field("Name"),
            field("Version"),
            field("Build Date"),
            field("Install Date"),
        ) {
            installed.insert(
                name.to_owned(),
                Installed {
                    version: version.into(),
                    build_date: build_date.into(),
                    install_date: install_date.into(),
                },
            );
        }
    }
    installed
}

fn git(checkout: &Path, args: &[&str]) -> Result<String> {
    let output = checked(
        Command::new("git")
            .args(args)
            .current_dir(checkout)
            .output()?,
        "Reading package Git checkout",
    )?;
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub fn clean_origin_commit(checkout: &Path) -> Result<Option<String>> {
    if !git(
        checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return Ok(None);
    }
    let head = git(checkout, &["rev-parse", "HEAD"])?;
    let upstream = git(checkout, &["rev-parse", "refs/remotes/origin/HEAD"]);
    Ok((valid_commit(&head) && upstream.is_ok_and(|upstream| upstream == head)).then_some(head))
}

// Called with the install lock held. An unchanged pacman record can come from
// makepkg --needed skipping an existing package.
pub fn record_install(
    paths: &Paths,
    packages: &[Package],
    commit: Option<&str>,
    before: &HashMap<String, Installed>,
    after: &HashMap<String, Installed>,
) -> Result<()> {
    let mut receipts = read(paths)?;
    let mut changed = false;
    for package in packages {
        let Some(installed) = after.get(&package.name) else {
            continue;
        };
        if before.get(&package.name) == Some(installed) {
            continue;
        }
        if let Some(commit) = commit {
            receipts.insert(
                package.name.clone(),
                Receipt {
                    package: package.clone(),
                    commit: commit.into(),
                    installed: installed.clone(),
                },
            );
            changed = true;
        } else {
            changed |= receipts.remove(&package.name).is_some();
        }
    }
    if changed {
        let mut json = serde_json::to_vec_pretty(&receipts)?;
        json.push(b'\n');
        write_file(
            &paths.selection.with_file_name("installed_aur.json"),
            &json,
            true,
        )?;
    }
    Ok(())
}

pub fn check(paths: &Paths) -> Result<(Vec<Update>, Vec<String>)> {
    let receipts = read(paths)?;
    if receipts.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    Ok(find_updates(receipts, &snapshot()?, remote_head))
}

fn remote_head(base: &str) -> Result<String> {
    let output = checked(
        Command::new("git")
            .args([
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=15",
                "ls-remote",
                "--exit-code",
                &aur_url(base),
                "HEAD",
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()?,
        "Checking AUR repository",
    )?;
    let text = std::str::from_utf8(&output.stdout)?;
    let (commit, reference) = text
        .trim_end()
        .split_once('\t')
        .context("Missing remote HEAD")?;
    ensure!(
        valid_commit(commit) && reference == "HEAD",
        "Invalid remote HEAD"
    );
    Ok(commit.into())
}

fn find_updates(
    receipts: Receipts,
    installed: &HashMap<String, Installed>,
    mut remote_head: impl FnMut(&str) -> Result<String>,
) -> (Vec<Update>, Vec<String>) {
    let mut updates = Vec::new();
    let mut errors = Vec::new();
    let mut heads = HashMap::new();
    for receipt in receipts.into_values() {
        if installed.get(&receipt.package.name) != Some(&receipt.installed) {
            continue;
        }
        let head = heads
            .entry(receipt.package.base.clone())
            .or_insert_with(|| match remote_head(&receipt.package.base) {
                Ok(commit) => Some(commit),
                Err(error) => {
                    errors.push(format!("{}: {error:#}", receipt.package.base));
                    None
                }
            });
        if let Some(commit) = head.as_ref().filter(|commit| **commit != receipt.commit) {
            updates.push(Update {
                receipt,
                commit: commit.clone(),
            });
        }
    }
    (updates, errors)
}

pub fn install(paths: &Paths, update: &Update) -> Result<()> {
    let _lock = lock(paths)?;
    let receipt = &update.receipt;
    let name = &receipt.package.name;
    ensure!(
        read(paths)?.get(name) == Some(receipt),
        "Install record changed; check for updates again"
    );
    let before = snapshot()?;
    ensure!(
        before.get(name) == Some(&receipt.installed),
        "{name} has changed outside aurtui"
    );

    let temp = tempfile::tempdir()?;
    let checkout = temp.path().join("checkout");
    let artifacts = temp.path().join("packages");
    fs::create_dir(&artifacts)?;
    let url = aur_url(&receipt.package.base);
    checked(
        Command::new("git")
            .args(["clone", "--", &url])
            .arg(&checkout)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()?,
        "Cloning update",
    )?;
    ensure!(
        git(&checkout, &["rev-parse", "HEAD"])? == update.commit,
        "The AUR repository changed; check for updates again"
    );
    git(
        &checkout,
        &[
            "merge-base",
            "--is-ancestor",
            &receipt.commit,
            &update.commit,
        ],
    )
    .context("Upstream history diverged from the installed commit")?;

    let status = Command::new("makepkg")
        .arg("-s")
        .env("PKGDEST", &artifacts)
        .current_dir(&checkout)
        .status()
        .context("Building update")?;
    ensure!(status.success(), "makepkg exited with {status}");

    let mut matching = Vec::new();
    for entry in fs::read_dir(&artifacts)? {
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
            matching.push((path, version.to_owned()));
        }
    }
    let [(artifact, version)] = matching.as_slice() else {
        anyhow::bail!("Expected one built package named {name}");
    };
    let output = checked(
        Command::new("vercmp")
            .args([version, &receipt.installed.version])
            .output()?,
        "Comparing package versions",
    )?;
    ensure!(
        std::str::from_utf8(&output.stdout)?.trim().parse::<i32>()? >= 0,
        "Refusing to downgrade {name} from {} to {version}",
        receipt.installed.version
    );
    ensure!(
        snapshot()?.get(name) == Some(&receipt.installed),
        "{name} changed during the build"
    );

    // Install the selected artifact only, even if makepkg built a split package.
    let status = Command::new("sudo")
        .args(["pacman", "-U", "--"])
        .arg(artifact)
        .status()
        .context("Starting pacman upgrade")?;
    ensure!(status.success(), "pacman exited with {status}");
    let after = snapshot()?;
    ensure!(
        after
            .get(name)
            .is_some_and(|new| new.version == *version && Some(new) != before.get(name)),
        "pacman did not install a new build of {name}"
    );
    record_install(
        paths,
        std::slice::from_ref(&receipt.package),
        Some(&update.commit),
        &before,
        &after,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, base: &str) -> Package {
        Package {
            name: name.into(),
            base: base.into(),
            version: String::new(),
            description: String::new(),
        }
    }

    fn installed(date: &str) -> Installed {
        Installed {
            version: "1.0-1".into(),
            build_date: date.into(),
            install_date: date.into(),
        }
    }

    #[test]
    fn only_an_unchanged_recorded_install_triggers_a_remote_lookup() {
        let commit = "a".repeat(40);
        let new_commit = "b".repeat(40);
        let tracked = [
            package("split-one", "original-base"),
            package("split-two", "original-base"),
            package("replaced", "replaced-base"),
            package("removed", "removed-base"),
        ];
        let receipts = tracked
            .into_iter()
            .map(|package| {
                (
                    package.name.clone(),
                    Receipt {
                        package,
                        commit: commit.clone(),
                        installed: installed("first"),
                    },
                )
            })
            .collect();
        let installed = HashMap::from([
            ("split-one".into(), installed("first")),
            ("split-two".into(), installed("first")),
            ("replaced".into(), installed("second")),
            ("local-recipe".into(), installed("first")),
        ]);
        let mut lookups = Vec::new();
        let (updates, errors) = find_updates(receipts, &installed, |base| {
            lookups.push(base.to_owned());
            Ok(new_commit.clone())
        });
        assert_eq!(lookups, ["original-base"]);
        assert_eq!(
            updates
                .iter()
                .map(|update| update.row().name)
                .collect::<Vec<_>>(),
            ["split-one", "split-two"]
        );
        assert!(errors.is_empty());
    }

    #[test]
    fn skipped_makepkg_install_never_enrolls_an_existing_package() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            selection: dir.path().join("package_selection.json"),
            clones: dir.path().join("packages"),
            backup: dir.path().join("aur_pkgbuilds"),
        };
        let candidate = package("already-installed", "base");
        let original = HashMap::from([(candidate.name.clone(), installed("first"))]);
        let commit = "a".repeat(40);
        record_install(
            &paths,
            std::slice::from_ref(&candidate),
            Some(&commit),
            &original,
            &original,
        )?;
        assert!(read(&paths)?.is_empty());
        let replacement = HashMap::from([(candidate.name.clone(), installed("second"))]);
        record_install(
            &paths,
            std::slice::from_ref(&candidate),
            Some(&commit),
            &original,
            &replacement,
        )?;
        assert_eq!(
            read(&paths)?[&candidate.name].installed,
            installed("second")
        );
        record_install(
            &paths,
            std::slice::from_ref(&candidate),
            None,
            &replacement,
            &original,
        )?;
        assert!(read(&paths)?.is_empty());
        Ok(())
    }

    #[test]
    fn parses_pacman_metadata_for_multiple_packages() {
        let metadata = "Name            : one\nVersion         : 2:1.0-1\nBuild Date      : 01:00\nInstall Date    : 02:00\n\n\
                        Name            : two\nVersion         : 1.0-1\nBuild Date      : 03:00\nInstall Date    : 04:00\n\n";
        let snapshot = parse_installed(metadata);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot["one"].version, "2:1.0-1");
        assert_eq!(snapshot["two"].install_date, "04:00");
    }
}

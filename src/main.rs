mod dependencies;
mod packages;
mod updates;

use anyhow::{Context, Result};
use packages::{Package, Paths};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, List, ListState, Paragraph, Wrap},
};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

enum Input {
    Search,
    Import,
    ExportSelection,
    RecipeSource,
    RecipeName(PathBuf),
}

impl Input {
    fn title(&self) -> &'static str {
        match self {
            Self::Search => "Search AUR",
            Self::Import => "Import selection · JSON path",
            Self::ExportSelection => "Export selection · JSON path",
            Self::RecipeSource => "Export local PKGBUILD · file or directory",
            Self::RecipeName(_) => "Export local PKGBUILD · destination directory name",
        }
    }
}

enum Backup {
    Selection(PathBuf),
    Recipe { source: PathBuf, base: String },
}

impl Backup {
    fn destination(&self, paths: &Paths) -> PathBuf {
        match self {
            Self::Selection(destination) => destination.clone(),
            Self::Recipe { base, .. } => paths.backup.join(base).join("PKGBUILD"),
        }
    }

    fn save(&self, paths: &Paths, replace: bool) -> Result<PathBuf> {
        match self {
            Self::Selection(destination) => {
                packages::load(paths)?.write(destination, replace)?;
                Ok(destination.clone())
            }
            Self::Recipe { source, base } => packages::export_recipe(paths, source, base, replace),
        }
    }
}

enum Confirm {
    Build(Package),
    Update(updates::Update),
    Restore,
    Replace(Backup),
    RemoveCached(Package),
    Uninstall(Package),
}

enum Finished {
    Search(Vec<Package>),
    Clone(PathBuf),
    Cached(Vec<Package>, HashSet<String>),
    Import(packages::Import),
    Updates(Vec<updates::Update>, Vec<String>),
}

enum BuildTask {
    Package(Package),
    Update(updates::Update),
}

enum Pane {
    Search,
    Saved,
    Cache,
    Updates(Vec<updates::Update>),
}

struct App {
    paths: Paths,
    query: String,
    input: Option<(Input, String)>,
    results: Vec<Package>,
    installed: HashSet<String>,
    pane: Pane,
    list: ListState,
    status: String,
    confirm: Option<Confirm>,
    job: Option<Receiver<Result<Finished>>>,
    missing: Vec<Package>,
}

impl App {
    fn new(paths: Paths) -> Self {
        Self {
            paths,
            query: String::new(),
            input: None,
            results: Vec::new(),
            installed: HashSet::new(),
            pane: Pane::Search,
            list: ListState::default(),
            status: "Press / to search or C to open downloaded recipes.".into(),
            confirm: None,
            job: None,
            missing: Vec::new(),
        }
    }

    fn set_results(&mut self, results: Vec<Package>, pane: Pane) {
        self.list = ListState::default().with_selected((!results.is_empty()).then_some(0));
        self.results = results;
        self.pane = pane;
    }

    fn start(
        &mut self,
        status: &str,
        run: impl FnOnce(Paths) -> Result<Finished> + Send + 'static,
    ) {
        let (send, receive) = mpsc::channel();
        let paths = self.paths.clone();
        thread::spawn(move || {
            let _ = send.send(run(paths));
        });
        self.status = status.into();
        self.job = Some(receive);
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("Worker stopped")),
        };
        self.job = None;
        match result {
            Ok(Finished::Search(results)) => {
                self.status = format!("{} result(s)", results.len());
                self.set_results(results, Pane::Search);
            }
            Ok(Finished::Clone(path)) => {
                self.status = format!("Checkout ready at {}", path.display())
            }
            Ok(Finished::Cached(packages, installed)) => {
                self.status = if packages.is_empty() {
                    "No downloaded recipes.".into()
                } else {
                    format!("{} cached package(s).", packages.len())
                };
                self.installed = installed;
                self.set_cache_results(packages);
            }
            Ok(Finished::Import(report)) => {
                self.status = format!(
                    "{} checkout(s) ready. {} package(s) missing.",
                    report.count,
                    report.missing.len()
                );
                if !report.errors.is_empty() {
                    self.status
                        .push_str(&format!(" {}", report.errors.join(" | ")));
                }
                self.missing = report.missing;
                if !self.missing.is_empty() {
                    self.confirm = Some(Confirm::Restore);
                }
                if let Err(error) = self.show_saved() {
                    self.status.push_str(&format!(" {error:#}"));
                }
            }
            Ok(Finished::Updates(updates, errors)) => {
                self.status = format!("{} update(s) for aurtui installs.", updates.len());
                if !errors.is_empty() {
                    self.status.push_str(&format!(
                        " {} check(s) failed. {}",
                        errors.len(),
                        errors.join(" | ")
                    ));
                }
                self.set_results(
                    updates.iter().map(updates::Update::row).collect(),
                    Pane::Updates(updates),
                );
            }
            Err(error) => self.status = format!("{error:#}"),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [search, results, details, status, keys] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        let (title, value) = self
            .input
            .as_ref()
            .map(|(input, text)| (input.title(), text.as_str()))
            .unwrap_or(("Search AUR · /", &self.query));
        let display = if self.input.is_some() {
            format!("{value}▏")
        } else {
            value.to_owned()
        };
        frame.render_widget(
            Paragraph::new(display).block(Block::bordered().title(title)),
            search,
        );
        let rows = self.results.iter().map(|package| {
            if matches!(self.pane, Pane::Saved | Pane::Cache)
                && self.installed.contains(&package.name)
            {
                format!("✓ INSTALLED   {}", package.name)
            } else if package.version.is_empty() {
                package.name.clone()
            } else {
                format!("{}   {}", package.name, package.version)
            }
        });
        frame.render_stateful_widget(
            List::new(rows)
                .block(Block::bordered().title(match self.pane {
                    Pane::Search => "AUR results",
                    Pane::Saved => "Saved packages",
                    Pane::Cache => "Cached recipes",
                    Pane::Updates(_) => "AUR updates",
                }))
                .highlight_symbol("› ")
                .highlight_style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            results,
            &mut self.list,
        );
        let selected = self
            .list
            .selected()
            .and_then(|index| self.results.get(index));
        let description = selected
            .map(|package| format!("Package base: {}\n{}", package.base, package.description))
            .unwrap_or_default();
        let prompt = match &self.confirm {
            Some(Confirm::Build(package)) => {
                format!("Build and install {} with makepkg? [y/N]", package.name)
            }
            Some(Confirm::Update(update)) => {
                let package = update.row();
                format!(
                    "Build and install the update for {}? [y/N]\n{}",
                    package.name, package.description
                )
            }
            Some(Confirm::Restore) => format!(
                "Build and install {} missing package(s)? [y/N]\n{}",
                self.missing.len(),
                self.missing
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(Confirm::Replace(backup)) => format!(
                "Replace {}? [y/N]",
                backup.destination(&self.paths).display()
            ),
            Some(Confirm::Uninstall(package)) => format!(
                "Uninstall {} and remove it from the saved list? [y/N]",
                package.name
            ),
            Some(Confirm::RemoveCached(package)) => format!(
                "Delete the cached checkout for {} and its local files? [y/N]",
                package.base
            ),
            None => description,
        };
        frame.render_widget(
            Paragraph::new(prompt)
                .wrap(Wrap { trim: true })
                .block(Block::bordered().title(if self.confirm.is_some() {
                    "Confirm"
                } else {
                    "Package"
                })),
            details,
        );
        frame.render_widget(
            Paragraph::new(self.status.as_str())
                .wrap(Wrap { trim: true })
                .block(Block::bordered().title("Status")),
            status,
        );
        let help = if self.confirm.is_some() {
            "Y Confirm   N / Esc Cancel"
        } else if self.job.is_some() {
            "Working…   Ctrl+C Quit"
        } else if self.input.is_some() {
            "Enter Submit   Esc Back   Ctrl+U Clear   Ctrl+C Quit"
        } else if matches!(self.pane, Pane::Updates(_)) {
            "↑↓ Select   B Apply Update   U Check Again   C Cache   S Saved   / Search   Q Quit"
        } else if matches!(self.pane, Pane::Cache) {
            "↑↓ Select   B Build Cached   R Remove   C Refresh   S Saved   / Search   Q Quit"
        } else if matches!(self.pane, Pane::Saved) {
            "↑↓ Select   B Build   R Uninstall   C Cache   E Export JSON   / Search   Q Quit"
        } else {
            "/ Search   ↑↓ Select   D Clone   B Build   C Cache   S Saved   U Updates\nI Import   E Export JSON   P Export PKGBUILD   L Local PKGBUILD   Q Quit"
        };
        frame.render_widget(
            Paragraph::new(help).style(Style::default().fg(Color::Cyan)),
            keys,
        );
    }

    fn submit(&mut self, input: Input, value: String) -> Result<()> {
        let value = value.trim();
        if value.is_empty() {
            self.input = Some((input, String::new()));
            return Ok(());
        }
        match input {
            Input::Search => {
                self.query = value.to_owned();
                let query = self.query.clone();
                self.set_results(Vec::new(), Pane::Search);
                self.start("Searching the AUR…", move |_| {
                    Ok(Finished::Search(packages::search(&query)?))
                });
            }
            Input::Import => {
                let source = expand(value)?;
                self.start(
                    "Importing selection and cloning package bases…",
                    move |paths| Ok(Finished::Import(packages::import(&paths, &source)?)),
                );
            }
            Input::ExportSelection => self.backup(Backup::Selection(expand(value)?))?,
            Input::RecipeSource => {
                let mut source = expand(value)?;
                if source.is_dir() {
                    source = source.join("PKGBUILD");
                }
                source = source.canonicalize().context("Opening local PKGBUILD")?;
                anyhow::ensure!(source.is_file(), "{} is not a file", source.display());
                let base = source
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_owned();
                self.input = Some((Input::RecipeName(source), base));
            }
            Input::RecipeName(source) => self.backup(Backup::Recipe {
                source,
                base: value.into(),
            })?,
        }
        Ok(())
    }

    fn backup(&mut self, backup: Backup) -> Result<()> {
        if backup.destination(&self.paths).try_exists()? {
            self.confirm = Some(Confirm::Replace(backup));
        } else {
            self.save(backup, false)?;
        }
        Ok(())
    }

    fn save(&mut self, backup: Backup, replace: bool) -> Result<()> {
        let destination = backup.save(&self.paths, replace)?;
        self.status = format!("Exported to {}", destination.display());
        Ok(())
    }

    fn action(&mut self, key: char) -> Result<()> {
        let selected = self
            .list
            .selected()
            .and_then(|index| self.results.get(index))
            .cloned();
        match key.to_ascii_lowercase() {
            '/' => self.input = Some((Input::Search, self.query.clone())),
            's' => {
                self.show_saved()?;
                self.status = format!("{} saved package(s)", self.results.len());
            }
            'c' => self.start("Reading downloaded recipes…", |paths| {
                Ok(Finished::Cached(
                    packages::cached_packages(&paths)?,
                    packages::installed()?,
                ))
            }),
            'u' => self.start("Checking AUR repositories for updates…", |paths| {
                let (updates, errors) = updates::check(&paths)?;
                Ok(Finished::Updates(updates, errors))
            }),
            'd' if matches!(self.pane, Pane::Search | Pane::Saved) => {
                if let Some(package) = selected {
                    self.start("Cloning package base…", move |paths| {
                        Ok(Finished::Clone(packages::clone_package(&paths, &package)?))
                    });
                }
            }
            'b' => {
                if let Pane::Updates(updates) = &self.pane {
                    if let Some(update) = self.list.selected().and_then(|index| updates.get(index))
                    {
                        self.confirm = Some(Confirm::Update(update.clone()));
                    }
                } else if let Some(package) = selected {
                    if matches!(self.pane, Pane::Cache) && self.installed.contains(&package.name) {
                        self.status = format!("{} is already installed.", package.name);
                    } else {
                        self.confirm = Some(Confirm::Build(package));
                    }
                }
            }
            'r' if matches!(self.pane, Pane::Cache | Pane::Saved) => {
                if let Some(package) = selected {
                    self.installed = packages::installed()?;
                    if self.installed.contains(&package.name) {
                        self.confirm = Some(Confirm::Uninstall(package));
                    } else if matches!(self.pane, Pane::Cache) {
                        self.confirm = Some(Confirm::RemoveCached(package));
                    } else {
                        self.status = format!("{} is already uninstalled.", package.name);
                    }
                }
            }
            'i' => self.input = Some((Input::Import, String::new())),
            'e' => self.input = Some((Input::ExportSelection, "package_selection.json".into())),
            'p' if !matches!(self.pane, Pane::Updates(_)) => {
                if let Some(package) = selected {
                    self.backup(Backup::Recipe {
                        source: self.paths.clones.join(&package.base).join("PKGBUILD"),
                        base: package.base,
                    })?;
                }
            }
            'l' => self.input = Some((Input::RecipeSource, String::new())),
            _ => {}
        }
        Ok(())
    }

    fn show_saved(&mut self) -> Result<()> {
        let selection = packages::load(&self.paths)?;
        self.installed = packages::installed()?;
        self.set_results(selection.packages.into_values().collect(), Pane::Saved);
        Ok(())
    }

    fn set_cache_results(&mut self, pending: Vec<Package>) {
        let previous = self.list.selected().unwrap_or_default();
        self.set_results(pending, Pane::Cache);
        if !self.results.is_empty() {
            self.list.select(Some(previous.min(self.results.len() - 1)));
        }
    }

    fn remove_cached(&mut self, package: &Package) -> Result<()> {
        packages::remove_cached(&self.paths, package)?;
        let mut pending = std::mem::take(&mut self.results);
        pending.retain(|cached| cached.base != package.base);
        self.set_cache_results(pending);
        self.status = format!("Removed cached checkout for {}", package.base);
        Ok(())
    }

    fn uninstall(&mut self, terminal: &mut DefaultTerminal, package: &Package) -> Result<()> {
        ratatui::restore();
        let result = packages::uninstall(&self.paths, package);
        if let Err(error) = &result {
            println!("{error:#}");
        }
        return_to_ui(terminal)?;
        if matches!(self.pane, Pane::Saved) {
            self.show_saved()?;
        } else {
            self.installed = packages::installed()?;
        }
        result?;
        self.status = format!("Uninstalled {}", package.name);
        Ok(())
    }

    fn build(
        &mut self,
        terminal: &mut DefaultTerminal,
        mut queue: VecDeque<BuildTask>,
        restore: bool,
    ) -> Result<()> {
        packages::load(&self.paths)?;
        ratatui::restore();
        let mut outcomes = Vec::new();
        while let Some(task) = queue.pop_front() {
            let (name, result) = match task {
                BuildTask::Package(package) => {
                    if restore && packages::is_installed(&package).unwrap_or(false) {
                        continue;
                    }
                    println!("\nBuilding {}", package.name);
                    let result = packages::install(
                        &self.paths,
                        &package,
                        matches!(self.pane, Pane::Cache) && !restore,
                    );
                    (package.name, result)
                }
                BuildTask::Update(update) => {
                    let name = update.row().name;
                    println!("\nBuilding the update for {name}");
                    let result = updates::install(&self.paths, &update);
                    if result.is_ok()
                        && let Pane::Updates(remaining) = &mut self.pane
                    {
                        remaining.retain(|update| update.row().name != name);
                        let remaining = std::mem::take(remaining);
                        self.set_results(
                            remaining.iter().map(updates::Update::row).collect(),
                            Pane::Updates(remaining),
                        );
                    }
                    (name, result)
                }
            };
            let result = match result {
                Ok(()) => format!("Installed {name}"),
                Err(error) => format!("{name}: {error:#}"),
            };
            println!("{result}");
            outcomes.push(result);
        }
        return_to_ui(terminal)?;
        self.status = if outcomes.is_empty() {
            "Packages already installed.".into()
        } else {
            outcomes.join(" | ")
        };
        if matches!(self.pane, Pane::Saved) {
            self.show_saved()?;
        } else if matches!(self.pane, Pane::Cache) {
            self.installed = packages::installed()?;
            self.set_cache_results(packages::cached_packages(&self.paths)?);
        }
        Ok(())
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            self.poll();
            terminal.draw(|frame| self.draw(frame))?;
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            if self.job.is_some() {
                continue;
            }
            let result = if let Some(confirm) = self.confirm.take() {
                match key.code {
                    KeyCode::Char('y' | 'Y') => match confirm {
                        Confirm::Build(package) => {
                            self.build(terminal, [BuildTask::Package(package)].into(), false)
                        }
                        Confirm::Update(update) => {
                            self.build(terminal, [BuildTask::Update(update)].into(), false)
                        }
                        Confirm::Restore => {
                            let queue = std::mem::take(&mut self.missing)
                                .into_iter()
                                .map(BuildTask::Package)
                                .collect();
                            self.build(terminal, queue, true)
                        }
                        Confirm::Replace(backup) => self.save(backup, true),
                        Confirm::RemoveCached(package) => self.remove_cached(&package),
                        Confirm::Uninstall(package) => self.uninstall(terminal, &package),
                    },
                    KeyCode::Esc | KeyCode::Char('n' | 'N') => Ok(()),
                    _ => {
                        self.confirm = Some(confirm);
                        Ok(())
                    }
                }
            } else if let Some((_, text)) = &mut self.input {
                match key.code {
                    KeyCode::Enter => {
                        let (input, text) = self.input.take().expect("input is open");
                        self.submit(input, text)
                    }
                    KeyCode::Esc => {
                        self.input = None;
                        Ok(())
                    }
                    KeyCode::Backspace => {
                        text.pop();
                        Ok(())
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        text.clear();
                        Ok(())
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        text.push(c);
                        Ok(())
                    }
                    _ => Ok(()),
                }
            } else {
                match key.code {
                    KeyCode::Char('q' | 'Q') => return Ok(()),
                    KeyCode::Char(c) => self.action(c),
                    KeyCode::Up | KeyCode::Down if !self.results.is_empty() => {
                        let current = self.list.selected().unwrap_or(0);
                        let next = if key.code == KeyCode::Up {
                            current.saturating_sub(1)
                        } else {
                            (current + 1).min(self.results.len() - 1)
                        };
                        self.list.select(Some(next));
                        Ok(())
                    }
                    _ => Ok(()),
                }
            };
            if let Err(error) = result {
                self.status = format!("{error:#}");
            }
        }
    }
}

fn return_to_ui(terminal: &mut DefaultTerminal) -> Result<()> {
    println!("\nPress Enter to return to aurtui.");
    let _ = std::io::stdin().read_line(&mut String::new());
    *terminal = ratatui::try_init()?;
    Ok(())
}

fn expand(input: &str) -> Result<PathBuf> {
    if let Some(path) = input.strip_prefix("~/") {
        return Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(path));
    }
    Ok(PathBuf::from(input))
}

fn main() -> Result<()> {
    let mut app = App::new(Paths::new()?);
    let mut terminal = ratatui::try_init()?;
    let result = app.run(&mut terminal);
    ratatui::restore();
    result
}

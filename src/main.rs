mod packages;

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
    collections::VecDeque,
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
    Restore,
    Replace(Backup),
}

enum Finished {
    Search(Vec<Package>),
    Clone(PathBuf),
    Import(packages::Import),
}

struct App {
    paths: Paths,
    query: String,
    input: Option<(Input, String)>,
    results: Vec<Package>,
    saved: bool,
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
            input: Some((Input::Search, String::new())),
            results: Vec::new(),
            saved: false,
            list: ListState::default(),
            status: "Enter a package name or description.".into(),
            confirm: None,
            job: None,
            missing: Vec::new(),
        }
    }

    fn set_results(&mut self, results: Vec<Package>, saved: bool) {
        self.list = ListState::default().with_selected((!results.is_empty()).then_some(0));
        self.results = results;
        self.saved = saved;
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
                self.set_results(results, false);
            }
            Ok(Finished::Clone(path)) => {
                self.status = format!("Checkout ready at {}", path.display())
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
                if let Ok(selection) = packages::load(&self.paths) {
                    self.set_results(selection.packages.into_values().collect(), true);
                }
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
            if package.version.is_empty() {
                package.name.clone()
            } else {
                format!("{}   {}", package.name, package.version)
            }
        });
        frame.render_stateful_widget(
            List::new(rows)
                .block(Block::bordered().title(if self.saved {
                    "Saved packages"
                } else {
                    "AUR results"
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
        } else {
            "/ Search   ↑↓ Select   D Clone   B Build   S Saved\nI Import   E Export JSON   P Export PKGBUILD   L Local PKGBUILD   Q Quit"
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
                self.set_results(Vec::new(), false);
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
                let selection = packages::load(&self.paths)?;
                self.status = format!("{} saved package(s)", selection.packages.len());
                self.set_results(selection.packages.into_values().collect(), true);
            }
            'd' => {
                if let Some(package) = selected {
                    self.start("Cloning package base…", move |paths| {
                        Ok(Finished::Clone(packages::clone_package(&paths, &package)?))
                    });
                }
            }
            'b' => {
                if let Some(package) = selected {
                    self.confirm = Some(Confirm::Build(package));
                }
            }
            'i' => self.input = Some((Input::Import, String::new())),
            'e' => self.input = Some((Input::ExportSelection, "package_selection.json".into())),
            'p' => {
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

    fn build(
        &mut self,
        terminal: &mut DefaultTerminal,
        mut queue: VecDeque<Package>,
        restore: bool,
    ) -> Result<()> {
        packages::load(&self.paths)?;
        ratatui::restore();
        let mut outcomes = Vec::new();
        while let Some(package) = queue.pop_front() {
            if restore && packages::is_installed(&package).unwrap_or(false) {
                continue;
            }
            println!("\nBuilding {}", package.name);
            let result = match packages::install(&self.paths, &package) {
                Ok(()) => format!("Installed {}", package.name),
                Err(error) => format!("{}: {error:#}", package.name),
            };
            println!("{result}");
            outcomes.push(result);
        }
        println!("\nPress Enter to return to aurtui.");
        let _ = std::io::stdin().read_line(&mut String::new());
        *terminal = ratatui::try_init()?;
        self.status = if outcomes.is_empty() {
            "Packages already installed.".into()
        } else {
            outcomes.join(" | ")
        };
        if self.saved {
            let selection = packages::load(&self.paths)?;
            self.set_results(selection.packages.into_values().collect(), true);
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
                        Confirm::Build(package) => self.build(terminal, [package].into(), false),
                        Confirm::Restore => {
                            let queue = std::mem::take(&mut self.missing).into();
                            self.build(terminal, queue, true)
                        }
                        Confirm::Replace(backup) => self.save(backup, true),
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

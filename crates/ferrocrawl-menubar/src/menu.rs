//! What the menu says, computed from a snapshot.
//!
//! The menu always has the same entries in the same order; only texts, enabled states and check
//! marks change. The shell can therefore update it in place, even while it is open.

use std::path::{Path, PathBuf};

use fc_service::{State, Status};

use crate::probe::{Dependencies, Engine, Reach};
use crate::runner::Job;

/// What a menu item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Run(Job),
    OpenUrl,
    CopyUrl,
    CopyKeyHelp,
    AddToClaude,
    CopyClaudeCommand,
    CopyMcpJson,
    Doctor,
    OpenLog,
    ShowLogFolder,
    Settings,
    EditConfig,
    ToggleLogin,
    ToggleAppLogin,
    Quit,
}

/// One menu entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// Text that can't be chosen.
    Info(String),
    Item {
        action: Action,
        label: String,
        enabled: bool,
    },
    Check {
        action: Action,
        label: String,
        enabled: bool,
        checked: bool,
    },
    Submenu {
        label: String,
        entries: Vec<Entry>,
    },
    Separator,
}

/// How the status icon looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Running,
    Stopped,
    Busy,
    Attention,
}

/// Everything the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `Err`: the state can't be read.
    pub status: Result<Status, String>,
    pub dependencies: Dependencies,
    /// The `ferrocrawl` binary, if found.
    pub binary: Option<PathBuf>,
    /// The URL of a service that isn't running.
    pub configured_url: String,
    pub home: PathBuf,
    /// The command in progress.
    pub busy: Option<Job>,
    /// The app itself starts at login.
    pub app_login: bool,
    /// Claude Code's `claude` program was found.
    pub claude: bool,
}

impl Snapshot {
    /// The API's URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.status
            .as_ref()
            .ok()
            .and_then(|s| s.url.as_deref())
            .unwrap_or(&self.configured_url)
    }

    fn state(&self) -> Option<State> {
        self.status.as_ref().ok().map(|s| s.state)
    }

    /// The status icon.
    #[must_use]
    pub fn glyph(&self) -> Glyph {
        if self.busy.is_some_and(|job| job != Job::Doctor) {
            return Glyph::Busy;
        }
        match self.state() {
            Some(State::Running) => Glyph::Running,
            Some(State::Stopped) => Glyph::Stopped,
            Some(State::Starting | State::Stopping) => Glyph::Busy,
            Some(State::Unhealthy) | None => Glyph::Attention,
        }
    }

    fn headline(&self) -> String {
        if let Some(job) = self.busy.filter(|job| *job != Job::Doctor) {
            return format!("Ferrocrawl: {}", job.progress());
        }
        let status = match &self.status {
            Ok(status) => status,
            Err(_) => return "Ferrocrawl: status unknown".into(),
        };
        let state = match status.state {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Starting => "starting…",
            State::Stopping => "stopping…",
            State::Unhealthy => "unhealthy",
        };
        match &status.version {
            Some(version) => format!("Ferrocrawl {version}: {state}"),
            None => format!("Ferrocrawl: {state}"),
        }
    }

    fn detail(&self) -> String {
        match &self.status {
            Err(problem) => clip(problem),
            Ok(status) => match &status.problem {
                Some(problem) => clip(problem),
                None if status.restart_needed => "Settings changed: restart to apply".into(),
                None => match (status.uptime_secs, status.jobs) {
                    (Some(up), Some(jobs)) => {
                        format!(
                            "Up {}, {} active {}",
                            uptime(up),
                            jobs.running,
                            if jobs.running == 1 { "job" } else { "jobs" }
                        ) + &match jobs.queued {
                            0 => String::new(),
                            n => format!(", {n} queued"),
                        }
                    }
                    (Some(up), None) => format!("Up {}", uptime(up)),
                    _ => "Not running".into(),
                },
            },
        }
    }

    /// The whole menu.
    #[must_use]
    pub fn menu(&self) -> Vec<Entry> {
        let item = |action, label: &str, enabled| Entry::Item {
            action,
            label: label.into(),
            enabled,
        };
        let state = self.state();
        let idle = self.busy.is_none() && self.binary.is_some();
        // What agents are given: the program and where the API answers.
        let connectable = self.binary.is_some() && !self.url().is_empty();
        let alive = state.is_some_and(|s| s != State::Stopped);
        let config = self
            .status
            .as_ref()
            .map_or_else(|_| String::new(), |s| tilde(&s.config, &self.home));
        let login = self.status.as_ref().is_ok_and(|s| s.start_at_login);
        vec![
            Entry::Info(self.headline()),
            Entry::Info(match &self.binary {
                Some(_) => self.detail(),
                None => "The ferrocrawl program was not found (run `just deploy`)".into(),
            }),
            Entry::Info(match self.url() {
                "" => "API URL unknown".into(),
                url => format!("{url}{}", self.auth_note()),
            }),
            Entry::Separator,
            item(
                Action::Run(Job::Start),
                "Start",
                idle && state == Some(State::Stopped),
            ),
            item(Action::Run(Job::Stop), "Stop", idle && alive),
            item(Action::Run(Job::Restart), "Restart", idle && alive),
            Entry::Separator,
            item(Action::OpenUrl, "Open API Base URL", alive),
            item(Action::CopyUrl, "Copy API URL", !self.url().is_empty()),
            item(Action::CopyKeyHelp, "Copy API Key Help", true),
            Entry::Submenu {
                label: "Connect an AI Agent".into(),
                entries: vec![
                    item(
                        Action::AddToClaude,
                        match (self.claude, self.needs_key()) {
                            (false, _) => "Add to Claude Code (claude not found)",
                            (true, true) => {
                                "Add to Claude Code (needs your API key: copy the command)"
                            }
                            (true, false) => "Add to Claude Code",
                        },
                        self.claude && !self.needs_key() && connectable,
                    ),
                    item(
                        Action::CopyClaudeCommand,
                        "Copy “claude mcp add” Command",
                        connectable,
                    ),
                    item(
                        Action::CopyMcpJson,
                        "Copy MCP JSON Configuration",
                        connectable,
                    ),
                ],
            },
            Entry::Separator,
            Entry::Info(engine_text(&self.dependencies.engine)),
            Entry::Info(self.search_text()),
            Entry::Info(self.llm_text()),
            item(
                Action::Doctor,
                if self.busy == Some(Job::Doctor) {
                    "Running Doctor…"
                } else {
                    "Run Doctor…"
                },
                idle,
            ),
            Entry::Submenu {
                label: "Logs".into(),
                entries: vec![
                    item(Action::OpenLog, "Open Log", true),
                    item(Action::ShowLogFolder, "Show in Finder", true),
                ],
            },
            Entry::Separator,
            item(Action::Settings, "Settings…", true),
            item(Action::EditConfig, "Edit Config File", true),
            Entry::Info(format!("Config: {config}")),
            Entry::Check {
                action: Action::ToggleLogin,
                label: "Start Service at Login".into(),
                enabled: idle,
                checked: login,
            },
            Entry::Check {
                action: Action::ToggleAppLogin,
                label: "Show This Menu at Login".into(),
                enabled: true,
                checked: self.app_login,
            },
            Entry::Separator,
            item(
                Action::Quit,
                if alive {
                    "Quit Menu (Service Keeps Running)"
                } else {
                    "Quit Menu"
                },
                true,
            ),
        ]
    }

    /// Whether clients must send an API key, which the app never knows.
    #[must_use]
    pub fn needs_key(&self) -> bool {
        self.status.as_ref().is_ok_and(|s| s.auth == Some(true))
    }

    fn auth_note(&self) -> &'static str {
        match self.status.as_ref().ok().and_then(|s| s.auth) {
            Some(true) => " (API key required)",
            Some(false) => " (no API key needed)",
            None => "",
        }
    }

    fn search_text(&self) -> String {
        let d = &self.dependencies;
        match d.search {
            Reach::Unknown => "Search: checking…".into(),
            Reach::Off => "Search: off".into(),
            Reach::Up => format!("Search: {} reachable at {}", d.search_name, d.search_url),
            Reach::Down => format!(
                "Search: {} not reachable at {}",
                d.search_name, d.search_url
            ),
        }
    }

    fn llm_text(&self) -> String {
        let d = &self.dependencies;
        match d.llm {
            Reach::Unknown => "Language model: checking…".into(),
            Reach::Off => "Language model: off".into(),
            Reach::Up => format!("Language model: {} reachable", d.llm_model),
            Reach::Down => format!("Language model: {} not reachable", d.llm_model),
        }
    }
}

fn engine_text(engine: &Engine) -> String {
    match engine {
        Engine::Unknown => "Browser engine: checking…".into(),
        Engine::Off => "Browser engine: off".into(),
        Engine::NotInstalled => "Browser engine: Docker is not installed".into(),
        Engine::NotRunning { tool } => format!("Browser engine: {tool} is not running"),
        Engine::MissingImages { images, .. } => {
            format!("Browser engine: build {} (just images)", images.join(", "))
        }
        Engine::Ready { tool, version } => format!("Browser engine: ready ({tool} {version})"),
    }
}

/// One short line.
fn clip(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() <= 90 {
        return line.into();
    }
    line.chars().take(89).collect::<String>() + "…"
}

fn uptime(secs: u64) -> String {
    let (days, hours, minutes) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (days, hours) {
        (0, 0) => format!("{minutes} min"),
        (0, h) => format!("{h} h {minutes} min"),
        (d, h) => format!("{d} d {h} h"),
    }
}

fn tilde(path: &Path, home: &Path) -> String {
    path.strip_prefix(home).map_or_else(
        |_| path.display().to_string(),
        |rest| format!("~/{}", rest.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_service::JobCounts;

    fn snapshot(state: State) -> Snapshot {
        let up = state != State::Stopped;
        Snapshot {
            status: Ok(Status {
                state,
                pid: up.then_some(42),
                version: up.then(|| "1.2.3".into()),
                url: up.then(|| "http://127.0.0.1:4002".into()),
                bind: None,
                admin_bind: None,
                auth: up.then_some(false),
                uptime_secs: up.then_some(3 * 3600 + 120),
                config: "/Users/a/Library/f.toml".into(),
                restart_needed: false,
                checks: None,
                jobs: up.then_some(JobCounts {
                    running: 1,
                    queued: 2,
                }),
                start_at_login: true,
                launchd: false,
                stale: false,
                log: "/l".into(),
                problem: None,
            }),
            dependencies: Dependencies::default(),
            binary: Some("/b/ferrocrawl".into()),
            configured_url: "http://127.0.0.1:3002".into(),
            home: "/Users/a".into(),
            busy: None,
            app_login: false,
            claude: true,
        }
    }

    fn flat(entries: &[Entry]) -> Vec<Entry> {
        entries
            .iter()
            .flat_map(|e| match e {
                Entry::Submenu { entries, .. } => flat(entries),
                other => vec![other.clone()],
            })
            .collect()
    }

    fn enabled(snapshot: &Snapshot, wanted: Action) -> bool {
        flat(&snapshot.menu())
            .into_iter()
            .find_map(|e| match e {
                Entry::Item {
                    action, enabled, ..
                }
                | Entry::Check {
                    action, enabled, ..
                } if action == wanted => Some(enabled),
                _ => None,
            })
            .unwrap()
    }

    fn text(snapshot: &Snapshot) -> String {
        flat(&snapshot.menu())
            .iter()
            .map(|e| match e {
                Entry::Info(label) | Entry::Item { label, .. } | Entry::Check { label, .. } => {
                    label.clone()
                }
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    const RUN: [Action; 3] = [
        Action::Run(Job::Start),
        Action::Run(Job::Stop),
        Action::Run(Job::Restart),
    ];

    #[test]
    fn commands_match_the_state() {
        for (state, expected) in [
            (State::Stopped, [true, false, false]),
            (State::Starting, [false, true, true]),
            (State::Running, [false, true, true]),
            (State::Unhealthy, [false, true, true]),
            (State::Stopping, [false, true, true]),
        ] {
            let s = snapshot(state);
            assert_eq!(RUN.map(|a| enabled(&s, a)), expected, "{state:?}");
            assert_eq!(enabled(&s, Action::OpenUrl), state != State::Stopped);
        }
        let mut busy = snapshot(State::Running);
        busy.busy = Some(Job::Restart);
        assert_eq!(RUN.map(|a| enabled(&busy, a)), [false; 3]);
        assert!(text(&busy).contains("Restarting…"));
        assert!(enabled(&busy, Action::Quit) && enabled(&busy, Action::Settings));
        let mut lost = snapshot(State::Stopped);
        lost.binary = None;
        assert_eq!(RUN.map(|a| enabled(&lost, a)), [false; 3]);
        assert!(text(&lost).contains("not found"));
    }

    #[test]
    fn a_running_service_is_described() {
        let shown = text(&snapshot(State::Running));
        for part in [
            "Ferrocrawl 1.2.3: running",
            "Up 3 h 2 min, 1 active job, 2 queued",
            "http://127.0.0.1:4002 (no API key needed)",
            "Config: ~/Library/f.toml",
        ] {
            assert!(shown.contains(part), "{part}\n{shown}");
        }
    }

    #[test]
    fn claude_code_is_one_click_away_unless_a_key_or_claude_is_missing() {
        let mut s = snapshot(State::Stopped);
        assert!(
            enabled(&s, Action::AddToClaude),
            "a stopped service can be added"
        );
        s.claude = false;
        assert!(!enabled(&s, Action::AddToClaude) && text(&s).contains("claude not found"));
        assert!(enabled(&s, Action::CopyClaudeCommand) && enabled(&s, Action::CopyMcpJson));
        let mut s = snapshot(State::Running);
        if let Ok(status) = &mut s.status {
            status.auth = Some(true);
        }
        assert!(!enabled(&s, Action::AddToClaude));
        assert!(text(&s).contains("needs your API key") && text(&s).contains("API key required"));
        s.status = Err("x".into());
        s.binary = None;
        assert!(!enabled(&s, Action::AddToClaude));
    }

    #[test]
    fn without_a_readable_configuration_there_is_no_address_to_hand_out() {
        let mut s = snapshot(State::Stopped);
        s.configured_url = String::new();
        assert!(text(&s).contains("API URL unknown"));
        for action in [
            Action::CopyUrl,
            Action::AddToClaude,
            Action::CopyClaudeCommand,
            Action::CopyMcpJson,
        ] {
            assert!(!enabled(&s, action), "{action:?}");
        }
        assert!(enabled(&s, Action::Settings) && enabled(&s, Action::EditConfig));
    }

    #[test]
    fn quitting_says_that_the_service_keeps_running() {
        assert!(text(&snapshot(State::Running)).contains("Service Keeps Running"));
        assert!(!text(&snapshot(State::Stopped)).contains("Service Keeps Running"));
    }

    #[test]
    fn problems_and_pending_changes_are_shown() {
        let mut s = snapshot(State::Unhealthy);
        if let Ok(status) = &mut s.status {
            status.problem = Some(format!("/livez: {}\nmore", "x".repeat(200)));
        }
        let shown = text(&s);
        assert!(shown.contains("/livez: xx") && shown.contains('…') && !shown.contains("more"));
        let mut s = snapshot(State::Running);
        if let Ok(status) = &mut s.status {
            status.restart_needed = true;
        }
        assert!(text(&s).contains("restart to apply"));
        s.status = Err("no access".into());
        assert!(text(&s).contains("no access"));
        assert_eq!(s.glyph(), Glyph::Attention);
    }

    #[test]
    fn dependencies_are_described() {
        let mut s = snapshot(State::Running);
        assert!(text(&s).contains("Browser engine: checking…"));
        s.dependencies = Dependencies {
            engine: Engine::MissingImages {
                tool: "docker",
                images: vec!["ferrocrawl-browser:latest".into()],
            },
            search: Reach::Down,
            search_name: "SearXNG",
            search_url: "http://localhost:8080".into(),
            llm: Reach::Up,
            llm_model: "m".into(),
        };
        let shown = text(&s);
        assert!(shown.contains("build ferrocrawl-browser:latest (just images)"));
        assert!(shown.contains("SearXNG not reachable at http://localhost:8080"));
        assert!(shown.contains("Language model: m reachable"));
    }

    /// Entry kinds and actions, without texts and states.
    fn shape(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .flat_map(|e| match e {
                Entry::Info(_) => vec!["info".into()],
                Entry::Separator => vec!["-".into()],
                Entry::Item { action, .. } => vec![format!("{action:?}")],
                Entry::Check { action, .. } => vec![format!("check {action:?}")],
                Entry::Submenu { entries, .. } => {
                    let mut all = vec!["submenu".into()];
                    all.extend(shape(entries));
                    all
                }
            })
            .collect()
    }

    #[test]
    fn the_menu_keeps_its_shape_so_it_can_be_updated_in_place() {
        let expected = shape(&snapshot(State::Running).menu());
        let mut error = snapshot(State::Stopped);
        error.status = Err("x".into());
        error.binary = None;
        error.busy = Some(Job::Doctor);
        for s in [snapshot(State::Stopped), snapshot(State::Unhealthy), error] {
            assert_eq!(shape(&s.menu()), expected);
        }
    }

    #[test]
    fn the_icon_follows_the_state() {
        assert_eq!(snapshot(State::Running).glyph(), Glyph::Running);
        assert_eq!(snapshot(State::Stopped).glyph(), Glyph::Stopped);
        assert_eq!(snapshot(State::Starting).glyph(), Glyph::Busy);
        let mut s = snapshot(State::Running);
        s.busy = Some(Job::Doctor);
        assert_eq!(
            s.glyph(),
            Glyph::Running,
            "doctor doesn't change the service"
        );
        s.busy = Some(Job::Stop);
        assert_eq!(s.glyph(), Glyph::Busy);
    }
}
